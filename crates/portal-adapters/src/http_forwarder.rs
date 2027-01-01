//! Connection-pooled, streaming HTTP/HTTPS reverse-proxy adapter implementing [`UpstreamForwarder`].

use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{Method, Request, Uri};
use http_body_util::BodyExt;
use http_body_util::combinators::UnsyncBoxBody;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Histogram, Meter};
use opentelemetry::propagation::Injector;
use portal_core::gateway::model::{GatewayError, HttpMethod, UpstreamRequest, UpstreamResponse};
use portal_core::gateway::ports::UpstreamForwarder;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::AdapterError;
use crate::instrument::Outcome;

/// Type-erased streaming HTTP body error.
pub type BodyError = Box<dyn std::error::Error + Send + Sync>;

/// Type-erased streaming HTTP body used across the gateway data plane.
pub type ProxyBody = UnsyncBoxBody<Bytes, BodyError>;

const HOP_BY_HOP_HEADERS: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Pooled streaming HTTP/HTTPS client implementing [`UpstreamForwarder`].
#[derive(Clone)]
pub struct HyperForwarder {
    client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    upstream_timeout: Duration,
    request_duration: Histogram<f64>,
}

const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 256;

impl HyperForwarder {
    /// Builds a connection-pooled HTTP/HTTPS forwarder with explicit connect and request timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Config`] if the platform TLS root store cannot be loaded.
    pub fn new(
        connect_timeout: Duration,
        upstream_timeout: Duration,
    ) -> Result<Self, AdapterError> {
        Self::with_pool_max_idle_per_host(
            connect_timeout,
            upstream_timeout,
            DEFAULT_POOL_MAX_IDLE_PER_HOST,
        )
    }

    /// Builds a connection-pooled HTTP/HTTPS forwarder with an explicit per-host idle pool size.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Config`] if the platform TLS root store cannot be loaded.
    pub fn with_pool_max_idle_per_host(
        connect_timeout: Duration,
        upstream_timeout: Duration,
        pool_max_idle_per_host: usize,
    ) -> Result<Self, AdapterError> {
        let meter = opentelemetry::global::meter("portal");
        Self::with_meter_and_pool(
            &meter,
            connect_timeout,
            upstream_timeout,
            pool_max_idle_per_host,
        )
    }

    /// Builds a forwarder recording client RED metrics on the given OpenTelemetry [`Meter`].
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Config`] if the platform TLS root store cannot be loaded.
    pub fn with_meter(
        meter: &Meter,
        connect_timeout: Duration,
        upstream_timeout: Duration,
    ) -> Result<Self, AdapterError> {
        Self::with_meter_and_pool(
            meter,
            connect_timeout,
            upstream_timeout,
            DEFAULT_POOL_MAX_IDLE_PER_HOST,
        )
    }

    /// Builds a forwarder with an explicit [`Meter`] and per-host idle connection pool size.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Config`] if the platform TLS root store cannot be loaded.
    pub fn with_meter_and_pool(
        meter: &Meter,
        connect_timeout: Duration,
        upstream_timeout: Duration,
        pool_max_idle_per_host: usize,
    ) -> Result<Self, AdapterError> {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(connect_timeout));
        http.set_nodelay(true);

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let https = HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(provider)
            .map_err(|err| AdapterError::Config(format!("failed to load native TLS roots: {err}")))?
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http);

        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(pool_max_idle_per_host)
            .build(https);
        let request_duration = meter
            .f64_histogram("http.client.request.duration")
            .with_unit("s")
            .with_description("Duration of outbound HTTP client requests to upstream services.")
            .build();
        Ok(Self {
            client,
            upstream_timeout,
            request_duration,
        })
    }

    fn record_metric(
        &self,
        started: Instant,
        service: &str,
        rule: &str,
        method: &'static str,
        outcome: Outcome,
    ) {
        let mut attrs = Vec::with_capacity(5);
        attrs.push(KeyValue::new("service", service.to_owned()));
        attrs.push(KeyValue::new("rule", rule.to_owned()));
        attrs.push(KeyValue::new("http.request.method", method));
        attrs.push(KeyValue::new("outcome", outcome.as_str()));
        if let Outcome::Failed(Some(code)) = outcome {
            attrs.push(KeyValue::new("error.type", code));
        }
        self.request_duration
            .record(started.elapsed().as_secs_f64(), &attrs);
    }
}

/// Ensures cancelled `forward()` futures still record an outcome and metric.
struct ClientCallGuard<'a> {
    forwarder: &'a HyperForwarder,
    started: Instant,
    service: String,
    rule: String,
    method: &'static str,
    span: tracing::Span,
    finished: bool,
}

impl ClientCallGuard<'_> {
    fn finish(mut self, outcome: Outcome) {
        self.finished = true;
        self.span.record("outcome", outcome.as_str());
        self.forwarder.record_metric(
            self.started,
            &self.service,
            &self.rule,
            self.method,
            outcome,
        );
    }
}

impl Drop for ClientCallGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let outcome = Outcome::Failed(Some("cancelled"));
            self.span.record("outcome", outcome.as_str());
            self.forwarder.record_metric(
                self.started,
                &self.service,
                &self.rule,
                self.method,
                outcome,
            );
        }
    }
}

struct HeaderInjector<'a>(&'a mut http::HeaderMap);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, val);
        }
    }
}

#[async_trait]
impl UpstreamForwarder<ProxyBody> for HyperForwarder {
    #[tracing::instrument(
        name = "http_forwarder.forward",
        skip_all,
        fields(
            service = %request.service_name,
            rule = %request.rule_name,
            method = %request.method,
            outcome = tracing::field::Empty,
        )
    )]
    async fn forward(
        &self,
        request: UpstreamRequest<ProxyBody>,
    ) -> Result<UpstreamResponse<ProxyBody>, GatewayError> {
        let call_guard = ClientCallGuard {
            forwarder: self,
            started: Instant::now(),
            service: request.service_name.clone(),
            rule: request.rule_name.clone(),
            method: request.method.as_str(),
            span: tracing::Span::current(),
            finished: false,
        };

        let uri = match build_upstream_uri(&request) {
            Ok(uri) => uri,
            Err(err) => {
                call_guard.finish(Outcome::Failed(Some("invalid_request")));
                return Err(err);
            }
        };
        let method = to_http_method(request.method);

        let mut headers = http::HeaderMap::new();
        copy_sanitized_request_headers(&request, &mut headers);

        let mut outbound = match Request::builder()
            .method(method)
            .uri(uri)
            .body(request.body)
        {
            Ok(req) => req,
            Err(err) => {
                call_guard.finish(Outcome::Failed(Some("invalid_request")));
                return Err(GatewayError::BadGateway(format!(
                    "failed to build upstream request: {err}"
                )));
            }
        };
        *outbound.headers_mut() = headers;

        let response = match tokio::time::timeout(
            self.upstream_timeout,
            self.client.request(outbound),
        )
        .await
        {
            Ok(Ok(resp)) => {
                call_guard.finish(Outcome::Succeeded);
                resp
            }
            Ok(Err(err)) => {
                let code = if err.is_connect() {
                    "connect"
                } else {
                    "upstream_io"
                };
                call_guard.finish(Outcome::Failed(Some(code)));
                return Err(GatewayError::BadGateway(format!("upstream error: {err}")));
            }
            Err(_) => {
                call_guard.finish(Outcome::Failed(Some("timeout")));
                return Err(GatewayError::GatewayTimeout);
            }
        };

        let status = response.status().as_u16();
        let headers = sanitize_response_headers(response.headers());
        let body = response
            .into_body()
            .map_err(|err| Box::new(err) as BodyError)
            .boxed_unsync();

        Ok(UpstreamResponse {
            status,
            headers,
            body,
        })
    }
}

fn build_upstream_uri(request: &UpstreamRequest<ProxyBody>) -> Result<Uri, GatewayError> {
    let base = request.upstream_base_url.as_str();
    let authority_end = base
        .find("://")
        .map(|i| i + 3)
        .and_then(|start| base[start..].find('/').map(|offset| start + offset))
        .unwrap_or(base.len());
    let origin = &base[..authority_end];

    let full = match &request.raw_query {
        Some(q) if !q.is_empty() => format!("{origin}{}?{q}", request.upstream_path),
        _ => format!("{origin}{}", request.upstream_path),
    };

    full.parse::<Uri>()
        .map_err(|err| GatewayError::BadGateway(format!("invalid upstream uri: {err}")))
}

const fn to_http_method(method: HttpMethod) -> Method {
    match method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
        HttpMethod::Put => Method::PUT,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
        HttpMethod::Head => Method::HEAD,
        HttpMethod::Options => Method::OPTIONS,
    }
}

fn connection_header_tokens(headers: &[(String, String)]) -> Option<Vec<&str>> {
    let mut tokens: Option<Vec<&str>> = None;
    for (name, val) in headers {
        if name.eq_ignore_ascii_case("connection") {
            for part in val.split(',') {
                let token = part.trim();
                if !token.is_empty() {
                    tokens.get_or_insert_with(Vec::new).push(token);
                }
            }
        }
    }
    tokens
}

fn is_hop_by_hop(name: &str, extra_tokens: Option<&[&str]>) -> bool {
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|h| h.eq_ignore_ascii_case(name))
        || extra_tokens.is_some_and(|tokens| tokens.iter().any(|t| t.eq_ignore_ascii_case(name)))
}

fn copy_sanitized_request_headers(request: &UpstreamRequest<ProxyBody>, out: &mut http::HeaderMap) {
    let extra_hop = connection_header_tokens(&request.headers);
    let mut existing_xff: Option<String> = None;
    out.reserve(request.headers.len());

    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("x-forwarded-host")
            || name.eq_ignore_ascii_case("x-forwarded-proto")
            || is_hop_by_hop(name, extra_hop.as_deref())
        {
            continue;
        }
        if name.eq_ignore_ascii_case("x-forwarded-for") {
            existing_xff = Some(match existing_xff {
                Some(prev) => format!("{prev}, {value}"),
                None => value.clone(),
            });
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            out.append(hn, hv);
        }
    }

    if let Some(ip) = &request.client_ip {
        let xff = match existing_xff {
            Some(prev) => format!("{prev}, {ip}"),
            None => ip.clone(),
        };
        if let Ok(hv) = HeaderValue::from_str(&xff) {
            out.insert(HeaderName::from_static("x-forwarded-for"), hv);
        }
    } else if let Some(prev) = existing_xff
        && let Ok(hv) = HeaderValue::from_str(&prev)
    {
        out.insert(HeaderName::from_static("x-forwarded-for"), hv);
    }

    if let Some(host) = &request.original_host
        && let Ok(hv) = HeaderValue::from_str(host)
    {
        out.insert(HeaderName::from_static("x-forwarded-host"), hv);
    }

    if let Some(proto) = &request.original_proto
        && let Ok(hv) = HeaderValue::from_str(proto)
    {
        out.insert(HeaderName::from_static("x-forwarded-proto"), hv);
    }

    let span = tracing::Span::current();
    if !span.is_disabled() {
        let cx = span.context();
        opentelemetry::global::get_text_map_propagator(|prop| {
            prop.inject_context(&cx, &mut HeaderInjector(out));
        });
    }
}

fn sanitize_response_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    let mut extra_hop: Option<Vec<&str>> = None;
    for val in headers.get_all(http::header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for part in s.split(',') {
                let token = part.trim();
                if !token.is_empty() {
                    extra_hop.get_or_insert_with(Vec::new).push(token);
                }
            }
        }
    }

    let mut sanitized = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        if is_hop_by_hop(k.as_str(), extra_hop.as_deref()) {
            continue;
        }
        if let Ok(s) = v.to_str() {
            sanitized.push((k.as_str().to_owned(), s.to_owned()));
        }
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use http_body_util::Full;
    use portal_core::gateway::model::UpstreamBaseUrl;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn empty_body() -> ProxyBody {
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed_unsync()
    }

    fn text_body(s: &'static str) -> ProxyBody {
        Full::new(Bytes::from_static(s.as_bytes()))
            .map_err(|never| match never {})
            .boxed_unsync()
    }

    #[tokio::test]
    async fn forwards_streaming_request_strips_hop_by_hop_and_sets_forwarded_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = "HTTP/1.1 201 Created\r\nContent-Length: 7\r\nConnection: close, x-resp-hop\r\nX-Resp-Hop: secret\r\nX-Upstream: yes\r\n\r\ncreated";
            socket.write_all(resp.as_bytes()).await.unwrap();
            req_text
        });

        let forwarder =
            HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap();
        let upstream_url = UpstreamBaseUrl::parse(&format!("http://{addr}/prefix")).unwrap();
        let resp = forwarder
            .forward(UpstreamRequest {
                rule_name: "r1".into(),
                service_name: "svc1".into(),
                method: HttpMethod::Post,
                upstream_base_url: upstream_url,
                upstream_path: "/prefix/items".into(),
                raw_query: Some("q=1".into()),
                headers: vec![
                    ("connection".into(), "x-hop-secret".into()),
                    ("x-hop-secret".into(), "drop-me".into()),
                    ("x-forwarded-for".into(), "198.51.100.1".into()),
                    ("x-forwarded-host".into(), "evil.example.com".into()),
                    ("x-app-header".into(), "keep-me".into()),
                ],
                client_ip: Some("203.0.113.9".into()),
                original_host: Some("gw.example.com".into()),
                original_proto: Some("https".into()),
                body: text_body("payload"),
                allowed_upgrades: vec![],
            })
            .await
            .unwrap();

        assert_eq!(resp.status, 201);
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "x-upstream" && v == "yes")
        );
        assert!(
            !resp
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("connection"))
        );
        assert!(
            !resp
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-resp-hop"))
        );

        let bytes = resp.body.collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"created");

        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("POST /prefix/items?q=1 HTTP/1.1\r\n"));
        assert!(!raw_req.to_ascii_lowercase().contains("x-hop-secret"));
        assert!(!raw_req.to_ascii_lowercase().contains("evil.example.com"));
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-app-header: keep-me")
        );
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-forwarded-for: 198.51.100.1, 203.0.113.9")
        );
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-forwarded-host: gw.example.com")
        );
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-forwarded-proto: https")
        );
        assert!(raw_req.ends_with("payload"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn injects_w3c_traceparent_and_emits_forward_span() {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::propagation::TraceContextPropagator;
        use opentelemetry_sdk::trace::SdkTracerProvider;
        use tracing::Instrument as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        let provider = SdkTracerProvider::builder().build();
        let otel_layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("test"));
        let subscriber = tracing_subscriber::registry().with(otel_layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            req_text
        });

        let forwarder =
            HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap();
        let parent_span = tracing::info_span!("test_parent");
        let resp = forwarder
            .forward(UpstreamRequest {
                rule_name: "trace-rule".into(),
                service_name: "trace-svc".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{addr}")).unwrap(),
                upstream_path: "/ping".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: empty_body(),
                allowed_upgrades: vec![],
            })
            .instrument(parent_span)
            .await
            .unwrap();
        assert_eq!(resp.status, 200);

        let raw_req = server.await.unwrap();
        assert!(
            raw_req.to_ascii_lowercase().contains("traceparent: 00-"),
            "expected W3C traceparent header in outbound request:\n{raw_req}"
        );
    }

    #[tokio::test]
    async fn returns_gateway_timeout_when_upstream_stalls_and_bad_gateway_when_closed() {
        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let _stall = tokio::spawn(async move {
            let (_socket, _) = slow_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let forwarder =
            HyperForwarder::new(Duration::from_millis(500), Duration::from_millis(50)).unwrap();
        let err = forwarder
            .forward(UpstreamRequest {
                rule_name: "slow".into(),
                service_name: "slow-svc".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{slow_addr}")).unwrap(),
                upstream_path: "/".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: empty_body(),
                allowed_upgrades: vec![],
            })
            .await
            .unwrap_err();
        assert_eq!(err, GatewayError::GatewayTimeout);

        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let err2 = forwarder
            .forward(UpstreamRequest {
                rule_name: "down".into(),
                service_name: "down-svc".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{closed_addr}"))
                    .unwrap(),
                upstream_path: "/".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: empty_body(),
                allowed_upgrades: vec![],
            })
            .await
            .unwrap_err();
        assert!(matches!(err2, GatewayError::BadGateway(_)));
    }

    #[tokio::test]
    async fn records_client_request_duration_aggregated_by_rule_and_service() {
        use std::sync::Arc;

        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::error::OTelSdkResult;
        use opentelemetry_sdk::metrics::MetricResult;
        use opentelemetry_sdk::metrics::data::{Histogram, ResourceMetrics};
        use opentelemetry_sdk::metrics::reader::MetricReader;
        use opentelemetry_sdk::metrics::{ManualReader, SdkMeterProvider};

        #[derive(Clone, Debug)]
        struct SharedReader(Arc<ManualReader>);

        impl MetricReader for SharedReader {
            fn register_pipeline(
                &self,
                pipeline: std::sync::Weak<opentelemetry_sdk::metrics::Pipeline>,
            ) {
                self.0.register_pipeline(pipeline);
            }
            fn collect(&self, rm: &mut ResourceMetrics) -> MetricResult<()> {
                self.0.collect(rm)
            }
            fn force_flush(&self) -> OTelSdkResult {
                self.0.force_flush()
            }
            fn shutdown(&self) -> OTelSdkResult {
                self.0.shutdown()
            }
            fn temporality(
                &self,
                kind: opentelemetry_sdk::metrics::InstrumentKind,
            ) -> opentelemetry_sdk::metrics::Temporality {
                self.0.temporality(kind)
            }
        }

        let reader = SharedReader(Arc::new(ManualReader::builder().build()));
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        let meter = meter_provider.meter("test");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        });

        let forwarder =
            HyperForwarder::with_meter(&meter, Duration::from_secs(1), Duration::from_millis(50))
                .unwrap();

        let resp = forwarder
            .forward(UpstreamRequest {
                rule_name: "orders-create".into(),
                service_name: "orders-svc".into(),
                method: HttpMethod::Post,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{addr}")).unwrap(),
                upstream_path: "/orders".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: empty_body(),
                allowed_upgrades: vec![],
            })
            .await
            .unwrap();
        assert_eq!(resp.status, 200);

        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let _ = forwarder
            .forward(UpstreamRequest {
                rule_name: "orders-fail".into(),
                service_name: "orders-svc".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{closed_addr}"))
                    .unwrap(),
                upstream_path: "/orders".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: empty_body(),
                allowed_upgrades: vec![],
            })
            .await
            .unwrap_err();

        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let _stall = tokio::spawn(async move {
            let (_socket, _) = slow_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let _ = forwarder
            .forward(UpstreamRequest {
                rule_name: "orders-slow".into(),
                service_name: "orders-svc".into(),
                method: HttpMethod::Delete,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{slow_addr}")).unwrap(),
                upstream_path: "/orders".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: empty_body(),
                allowed_upgrades: vec![],
            })
            .await
            .unwrap_err();

        let mut rm = ResourceMetrics {
            resource: opentelemetry_sdk::Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let metric = rm
            .scope_metrics
            .iter()
            .flat_map(|sm| sm.metrics.iter())
            .find(|m| m.name == "http.client.request.duration")
            .expect("expected http.client.request.duration metric");
        let hist = metric
            .data
            .as_any()
            .downcast_ref::<Histogram<f64>>()
            .expect("expected Histogram<f64>");
        assert_eq!(hist.data_points.len(), 3);

        let has_point =
            |rule: &str, method: &str, outcome: &str, error_type: Option<&str>| {
                hist.data_points.iter().any(|dp| {
                    let err_matches = match error_type {
                        Some(expected) => dp.attributes.iter().any(|kv| {
                            kv.key.as_str() == "error.type" && kv.value.as_str() == expected
                        }),
                        None => !dp
                            .attributes
                            .iter()
                            .any(|kv| kv.key.as_str() == "error.type"),
                    };
                    dp.count == 1
                        && err_matches
                        && dp
                            .attributes
                            .iter()
                            .any(|kv| kv.key.as_str() == "rule" && kv.value.as_str() == rule)
                        && dp.attributes.iter().any(|kv| {
                            kv.key.as_str() == "service" && kv.value.as_str() == "orders-svc"
                        })
                        && dp.attributes.iter().any(|kv| {
                            kv.key.as_str() == "http.request.method" && kv.value.as_str() == method
                        })
                        && dp
                            .attributes
                            .iter()
                            .any(|kv| kv.key.as_str() == "outcome" && kv.value.as_str() == outcome)
                })
            };
        assert!(has_point("orders-create", "POST", "succeeded", None));
        assert!(has_point("orders-fail", "GET", "failed", Some("connect")));
        assert!(has_point(
            "orders-slow",
            "DELETE",
            "failed",
            Some("timeout")
        ));
    }

    #[test]
    fn with_pool_max_idle_per_host_builds_client() {
        let forwarder = HyperForwarder::with_pool_max_idle_per_host(
            Duration::from_secs(1),
            Duration::from_secs(2),
            256,
        );
        assert!(forwarder.is_ok());
    }

    #[test]
    fn sanitize_response_headers_skips_allocation_without_connection_and_strips_nominated() {
        assert!(connection_header_tokens(&[]).is_none());

        let mut map = http::HeaderMap::new();
        map.insert("content-type", HeaderValue::from_static("application/json"));
        map.insert("connection", HeaderValue::from_static("keep-alive, X-Hop"));
        map.insert("x-hop", HeaderValue::from_static("secret"));
        map.insert("x-keep", HeaderValue::from_static("ok"));

        let sanitized = sanitize_response_headers(&map);
        assert_eq!(
            sanitized,
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-keep".to_owned(), "ok".to_owned()),
            ]
        );
    }
}
