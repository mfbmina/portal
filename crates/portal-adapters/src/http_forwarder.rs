//! Connection-pooled, streaming HTTP/HTTPS reverse-proxy adapter implementing [`UpstreamForwarder`].

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{Method, Request, StatusCode, Uri};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Histogram, Meter, UpDownCounter};
use opentelemetry::propagation::Injector;
use portal_core::gateway::model::{
    GatewayError, HttpMethod, UpgradeProtocol, UpstreamRequest, UpstreamResponse, UpstreamTransport,
};
use portal_core::gateway::ports::UpstreamForwarder;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::AdapterError;
use crate::instrument::Outcome;

/// Type-erased streaming HTTP body error.
pub type BodyError = Box<dyn std::error::Error + Send + Sync>;

/// Type-erased streaming HTTP body used across the gateway data plane.
pub type ProxyBody = UnsyncBoxBody<Bytes, BodyError>;

/// HTTP body paired with an optional client-side [`hyper::upgrade::OnUpgrade`] handle.
#[derive(Debug)]
pub struct ForwardBody {
    /// Streaming HTTP body.
    pub body: ProxyBody,
    /// Client upgrade future extracted from the incoming request, if `Connection: Upgrade` was sent.
    pub on_upgrade: Option<hyper::upgrade::OnUpgrade>,
}

impl ForwardBody {
    /// Wraps a [`ProxyBody`] with no upgrade handle.
    #[must_use]
    pub fn new(body: ProxyBody) -> Self {
        Self {
            body,
            on_upgrade: None,
        }
    }

    /// Wraps a [`ProxyBody`] with an optional client upgrade handle.
    #[must_use]
    pub fn with_upgrade(body: ProxyBody, on_upgrade: Option<hyper::upgrade::OnUpgrade>) -> Self {
        Self { body, on_upgrade }
    }
}

impl From<ProxyBody> for ForwardBody {
    fn from(body: ProxyBody) -> Self {
        Self::new(body)
    }
}

#[derive(Debug)]
struct IdleTimeoutError(Duration);

impl std::fmt::Display for IdleTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "upstream stream idle timeout after {} ms",
            self.0.as_millis()
        )
    }
}

impl std::error::Error for IdleTimeoutError {}

struct StreamGuard {
    _permit: OwnedSemaphorePermit,
    started: Instant,
    service: String,
    rule: String,
    streams_active: UpDownCounter<i64>,
    stream_duration: Histogram<f64>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let attrs = [
            KeyValue::new("service", self.service.clone()),
            KeyValue::new("rule", self.rule.clone()),
        ];
        self.streams_active.add(-1, &attrs);
        self.stream_duration
            .record(self.started.elapsed().as_secs_f64(), &attrs);
    }
}

struct IdleTimeoutBody<B> {
    inner: Pin<Box<B>>,
    idle_timeout: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    shutdown_fut: Option<Pin<Box<dyn Future<Output = bool> + Send>>>,
    already_stopped: bool,
    _stream_guard: Option<StreamGuard>,
}

impl<B> IdleTimeoutBody<B> {
    fn new(
        inner: B,
        idle_timeout: Duration,
        shutdown: Option<watch::Receiver<bool>>,
        stream_guard: Option<StreamGuard>,
    ) -> Self {
        let mut shutdown_fut: Option<Pin<Box<dyn Future<Output = bool> + Send>>> = None;
        let mut already_stopped = false;
        if let Some(mut rx) = shutdown {
            if *rx.borrow() {
                already_stopped = true;
            } else {
                shutdown_fut = Some(Box::pin(async move { rx.wait_for(|&v| v).await.is_ok() }));
            }
        }
        Self {
            inner: Box::pin(inner),
            idle_timeout,
            sleep: Box::pin(tokio::time::sleep(idle_timeout)),
            shutdown_fut,
            already_stopped,
            _stream_guard: stream_guard,
        }
    }
}

impl<B> http_body::Body for IdleTimeoutBody<B>
where
    B: http_body::Body,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    type Data = B::Data;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if self.already_stopped {
            return Poll::Ready(None);
        }
        if let Some(fut) = &mut self.shutdown_fut {
            match fut.as_mut().poll(cx) {
                Poll::Ready(true) => {
                    self.already_stopped = true;
                    self.shutdown_fut = None;
                    return Poll::Ready(None);
                }
                Poll::Ready(false) => {
                    self.shutdown_fut = None;
                }
                Poll::Pending => {}
            }
        }

        if self.sleep.is_elapsed() {
            return Poll::Ready(Some(Err(Box::new(IdleTimeoutError(self.idle_timeout)))));
        }

        match self.inner.as_mut().poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let deadline = tokio::time::Instant::now() + self.idle_timeout;
                self.sleep.as_mut().reset(deadline);
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(Box::new(err)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => match self.sleep.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    Poll::Ready(Some(Err(Box::new(IdleTimeoutError(self.idle_timeout)))))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

fn is_streaming_response<B: http_body::Body>(response: &http::Response<B>) -> bool {
    if response.body().is_end_stream() {
        return false;
    }
    let is_sse = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("text/event-stream"));
    is_sse
        || !response
            .headers()
            .contains_key(http::header::CONTENT_LENGTH)
}

/// Extracts a [`hyper::upgrade::OnUpgrade`] handle when the incoming request carries
/// `Connection: upgrade` and an `Upgrade` header.
pub fn extract_upgrade<B>(req: &mut http::Request<B>) -> Option<hyper::upgrade::OnUpgrade> {
    let has_connection_upgrade = req
        .headers()
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(has_upgrade_token);
    let has_upgrade = has_connection_upgrade && req.headers().contains_key(http::header::UPGRADE);
    has_upgrade.then(|| hyper::upgrade::on(req))
}

/// Extracts the `:protocol` value from an HTTP/2 Extended CONNECT request, if present.
#[must_use]
pub fn extract_extended_connect_protocol<B>(req: &http::Request<B>) -> Option<&str> {
    req.extensions()
        .get::<hyper::ext::Protocol>()
        .map(hyper::ext::Protocol::as_str)
}

/// Extracts [`hyper::upgrade::OnUpgrade`] from an HTTP/2 Extended CONNECT request.
pub fn extract_extended_connect_upgrade<B>(
    req: &mut http::Request<B>,
) -> Option<hyper::upgrade::OnUpgrade> {
    req.extensions()
        .get::<hyper::ext::Protocol>()
        .is_some()
        .then(|| hyper::upgrade::on(req))
}

fn has_upgrade_token(header_val: &str) -> bool {
    header_val
        .split(',')
        .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
}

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

const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 256;
const DEFAULT_UPGRADE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_MAX_CONCURRENT_UPGRADES: usize = 1_024;
const DEFAULT_MAX_CONCURRENT_STREAMS: usize = 1_024;

#[derive(Clone)]
struct CachedClients {
    client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    http1_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    h2c_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    h2_tls_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
}

impl CachedClients {
    fn build(
        connect_timeout: Duration,
        pool_max_idle_per_host: usize,
    ) -> Result<Self, AdapterError> {
        Ok(Self {
            client: build_http_client(
                connect_timeout,
                pool_max_idle_per_host,
                HttpVersionMode::Auto,
            )?,
            // HTTP/1.1-only connector for `101 Switching Protocols` upgrades so `https://`
            // upstreams never negotiate ALPN `h2` when an HTTP/1.1 upgrade is requested.
            http1_client: build_http_client(
                connect_timeout,
                pool_max_idle_per_host,
                HttpVersionMode::Http1Only,
            )?,
            h2c_client: build_http_client(
                connect_timeout,
                pool_max_idle_per_host,
                HttpVersionMode::Http2CleartextOnly,
            )?,
            h2_tls_client: build_http_client(
                connect_timeout,
                pool_max_idle_per_host,
                HttpVersionMode::Http2TlsOnly,
            )?,
        })
    }
}

/// Pooled streaming HTTP/HTTPS client implementing [`UpstreamForwarder`].
#[derive(Clone)]
pub struct HyperForwarder {
    client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    http1_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    h2c_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    h2_tls_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>,
    default_connect_timeout: Duration,
    pool_max_idle_per_host: usize,
    client_cache: Arc<RwLock<HashMap<u64, CachedClients>>>,
    upstream_timeout: Duration,
    upgrade_idle_timeout: Duration,
    max_concurrent_upgrades: usize,
    upgrade_semaphore: Arc<Semaphore>,
    max_concurrent_streams: usize,
    stream_semaphore: Arc<Semaphore>,
    shutdown: Option<watch::Receiver<bool>>,
    request_duration: Histogram<f64>,
    upgrades_active: UpDownCounter<i64>,
    upgrade_duration: Histogram<f64>,
    streams_active: UpDownCounter<i64>,
    stream_duration: Histogram<f64>,
}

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
        let defaults = CachedClients::build(connect_timeout, pool_max_idle_per_host)?;
        let client = defaults.client;
        let http1_client = defaults.http1_client;
        let h2c_client = defaults.h2c_client;
        let h2_tls_client = defaults.h2_tls_client;
        let request_duration = meter
            .f64_histogram("http.client.request.duration")
            .with_unit("s")
            .with_description("Duration of outbound HTTP client requests to upstream services.")
            .build();
        let upgrades_active = meter
            .i64_up_down_counter("gateway.upgrades.active")
            .with_description("Number of currently active upgraded L7 tunnels.")
            .build();
        let upgrade_duration = meter
            .f64_histogram("gateway.upgrade.duration")
            .with_unit("s")
            .with_description("Duration of upgraded L7 tunnel sessions.")
            .build();
        let streams_active = meter
            .i64_up_down_counter("gateway.streams.active")
            .with_description("Number of currently active streaming HTTP responses.")
            .build();
        let stream_duration = meter
            .f64_histogram("gateway.stream.duration")
            .with_unit("s")
            .with_description("Duration of streaming HTTP responses.")
            .build();
        Ok(Self {
            client,
            http1_client,
            h2c_client,
            h2_tls_client,
            default_connect_timeout: connect_timeout,
            pool_max_idle_per_host,
            client_cache: Arc::new(RwLock::new(HashMap::new())),
            upstream_timeout,
            upgrade_idle_timeout: DEFAULT_UPGRADE_IDLE_TIMEOUT,
            max_concurrent_upgrades: DEFAULT_MAX_CONCURRENT_UPGRADES,
            upgrade_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_UPGRADES)),
            max_concurrent_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
            stream_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_STREAMS)),
            shutdown: None,
            request_duration,
            upgrades_active,
            upgrade_duration,
            streams_active,
            stream_duration,
        })
    }

    /// Configures idle timeout, concurrency cap, and graceful shutdown signal for upgraded tunnels.
    #[must_use]
    pub fn with_upgrade_config(
        mut self,
        upgrade_idle_timeout: Duration,
        max_concurrent_upgrades: usize,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        self.upgrade_idle_timeout = upgrade_idle_timeout;
        self.max_concurrent_upgrades = max_concurrent_upgrades;
        self.upgrade_semaphore = Arc::new(Semaphore::new(max_concurrent_upgrades));
        self.shutdown = Some(shutdown);
        self
    }

    /// Configures concurrency cap and graceful shutdown signal for streaming HTTP responses.
    #[must_use]
    pub fn with_stream_config(
        mut self,
        max_concurrent_streams: usize,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        self.max_concurrent_streams = max_concurrent_streams;
        self.stream_semaphore = Arc::new(Semaphore::new(max_concurrent_streams));
        self.shutdown = Some(shutdown);
        self
    }

    /// Waits up to `timeout` for all active upgraded tunnels to finish closing.
    pub async fn drain_upgrades(&self, timeout: Duration) {
        drain_semaphore(
            &self.upgrade_semaphore,
            self.max_concurrent_upgrades,
            timeout,
        )
        .await;
    }

    /// Waits up to `timeout` for all active streaming HTTP responses to finish closing.
    pub async fn drain_streams(&self, timeout: Duration) {
        drain_semaphore(&self.stream_semaphore, self.max_concurrent_streams, timeout).await;
    }

    fn clients_for_connect(
        &self,
        connect_override_ms: Option<u64>,
        is_upgrade: bool,
        transport: UpstreamTransport,
    ) -> Result<Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>, GatewayError> {
        let pair = match connect_override_ms {
            Some(ms) if Duration::from_millis(ms) != self.default_connect_timeout => {
                if let Ok(guard) = self.client_cache.read()
                    && let Some(cached) = guard.get(&ms)
                {
                    cached.clone()
                } else {
                    let built = CachedClients::build(
                        Duration::from_millis(ms),
                        self.pool_max_idle_per_host,
                    )
                    .map_err(|err| GatewayError::BadGateway(err.to_string()))?;
                    if let Ok(mut guard) = self.client_cache.write() {
                        guard.entry(ms).or_insert(built).clone()
                    } else {
                        built
                    }
                }
            }
            _ => CachedClients {
                client: self.client.clone(),
                http1_client: self.http1_client.clone(),
                h2c_client: self.h2c_client.clone(),
                h2_tls_client: self.h2_tls_client.clone(),
            },
        };
        if is_upgrade {
            return Ok(pair.http1_client);
        }
        Ok(match transport {
            UpstreamTransport::HttpAuto => pair.client,
            UpstreamTransport::H2c => pair.h2c_client,
            UpstreamTransport::H2Tls => pair.h2_tls_client,
        })
    }

    fn acquire_stream_guard(&self, service: &str, rule: &str) -> Result<StreamGuard, GatewayError> {
        let permit = self
            .stream_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| GatewayError::ServiceUnavailable)?;
        let attrs = [
            KeyValue::new("service", service.to_owned()),
            KeyValue::new("rule", rule.to_owned()),
        ];
        self.streams_active.add(1, &attrs);
        Ok(StreamGuard {
            _permit: permit,
            started: Instant::now(),
            service: service.to_owned(),
            rule: rule.to_owned(),
            streams_active: self.streams_active.clone(),
            stream_duration: self.stream_duration.clone(),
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
impl UpstreamForwarder<ForwardBody> for HyperForwarder {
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
        request: UpstreamRequest<ForwardBody>,
    ) -> Result<UpstreamResponse<ForwardBody>, GatewayError> {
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

        let is_extended_connect = request.requested_upgrade.is_some();
        if let Some(proto) = request.requested_upgrade
            && (!request.allowed_upgrades.contains(&proto) || request.body.on_upgrade.is_none())
        {
            call_guard.finish(Outcome::Failed(Some("upgrade_forbidden")));
            let empty = Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed_unsync();
            return Ok(UpstreamResponse {
                status: StatusCode::UPGRADE_REQUIRED.as_u16(),
                headers: vec![],
                body: ForwardBody::new(empty),
            });
        }

        let is_authorized_upgrade = is_extended_connect
            || (request.body.on_upgrade.is_some()
                && is_authorized_upgrade_request(&request.headers, &request.allowed_upgrades));

        let upgrade_permit = if is_authorized_upgrade {
            match self.upgrade_semaphore.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    call_guard.finish(Outcome::Failed(Some("upgrade_shed")));
                    return Err(GatewayError::ServiceUnavailable);
                }
            }
        } else {
            None
        };

        let transport = request.upstream_base_url.transport();
        let header_policy = if is_authorized_upgrade {
            HopByHopPolicy::PreserveUpgrade
        } else if matches!(transport, UpstreamTransport::H2c | UpstreamTransport::H2Tls) {
            HopByHopPolicy::PreserveTeTrailers
        } else {
            HopByHopPolicy::StripAll
        };
        let grpc_web_spec = if request.grpc_web && !is_authorized_upgrade {
            request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .and_then(|(_, v)| crate::grpc_web::parse_grpc_web_content_type(v))
        } else {
            None
        };

        let mut headers = http::HeaderMap::new();
        copy_sanitized_request_headers(&request, &mut headers, header_policy);
        if let Some(proto) = request.requested_upgrade {
            apply_h1_upgrade_headers(&mut headers, proto);
        }

        let invalid_b64 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ForwardBody { body, on_upgrade } = request.body;
        let outbound_body = if let Some(spec) = &grpc_web_spec {
            crate::grpc_web::prepare_grpc_web_request(spec, &mut headers, body, &invalid_b64)
        } else {
            body
        };
        let mut outbound = match Request::builder()
            .method(method)
            .uri(uri)
            .body(outbound_body)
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

        let request_timeout = request
            .timeouts
            .request
            .map_or(self.upstream_timeout, Duration::from_millis);
        let idle_timeout = request
            .timeouts
            .idle
            .map_or(self.upgrade_idle_timeout, Duration::from_millis);

        let client = match self.clients_for_connect(
            request.timeouts.connect,
            is_authorized_upgrade,
            transport,
        ) {
            Ok(client) => client,
            Err(err) => {
                call_guard.finish(Outcome::Failed(Some("invalid_request")));
                return Err(err);
            }
        };

        let mut response =
            match tokio::time::timeout(request_timeout, client.request(outbound)).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => {
                    if invalid_b64.load(std::sync::atomic::Ordering::Acquire)
                        || crate::grpc_web::is_invalid_base64_error(&err)
                    {
                        call_guard.finish(Outcome::Failed(Some("invalid_request")));
                        return Err(GatewayError::BadRequest);
                    }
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

        let status = response.status();
        let is_101_upgrade = is_authorized_upgrade && status == StatusCode::SWITCHING_PROTOCOLS;
        if is_extended_connect && status.is_success() && !is_101_upgrade {
            call_guard.finish(Outcome::Failed(Some("upstream_io")));
            return Err(GatewayError::BadGateway(
                "upstream returned 2xx instead of 101 Switching Protocols for extended connect"
                    .into(),
            ));
        }
        if is_101_upgrade
            && !is_authorized_upgrade_response(response.headers(), &request.allowed_upgrades)
        {
            call_guard.finish(Outcome::Failed(Some("upgrade_forbidden")));
            return Err(GatewayError::BadGateway(
                "upstream 101 response negotiated disallowed upgrade protocol".into(),
            ));
        }

        let stream_guard = if !is_101_upgrade && is_streaming_response(&response) {
            match self.acquire_stream_guard(&request.service_name, &request.rule_name) {
                Ok(guard) => Some(guard),
                Err(err) => {
                    call_guard.finish(Outcome::Failed(Some("stream_shed")));
                    return Err(err);
                }
            }
        } else {
            None
        };
        call_guard.finish(Outcome::Succeeded);

        let resp_policy = if is_101_upgrade {
            HopByHopPolicy::PreserveUpgrade
        } else {
            HopByHopPolicy::StripAll
        };
        let mut resp_headers = sanitize_response_headers(response.headers(), resp_policy);

        if is_101_upgrade && let (Some(client_upgrade), Some(permit)) = (on_upgrade, upgrade_permit)
        {
            let upstream_upgrade = hyper::upgrade::on(&mut response);
            self.spawn_upgrade_tunnel(
                request.service_name,
                request.rule_name,
                client_upgrade,
                upstream_upgrade,
                permit,
                request_timeout,
                idle_timeout,
            );
            let empty = Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed_unsync();
            let client_status = if is_extended_connect {
                StatusCode::OK.as_u16()
            } else {
                status.as_u16()
            };
            let client_headers = if is_extended_connect {
                vec![]
            } else {
                resp_headers
            };
            return Ok(UpstreamResponse {
                status: client_status,
                headers: client_headers,
                body: ForwardBody::new(empty),
            });
        }

        let idle_body = IdleTimeoutBody::new(
            response.into_body(),
            idle_timeout,
            self.shutdown.clone(),
            stream_guard,
        );

        let resp_body = if let Some(spec) = &grpc_web_spec {
            crate::grpc_web::wrap_grpc_web_response(spec, &mut resp_headers, idle_body)
        } else {
            idle_body.boxed_unsync()
        };

        Ok(UpstreamResponse {
            status: status.as_u16(),
            headers: resp_headers,
            body: ForwardBody::new(resp_body),
        })
    }
}

#[async_trait]
impl UpstreamForwarder<ProxyBody> for HyperForwarder {
    async fn forward(
        &self,
        request: UpstreamRequest<ProxyBody>,
    ) -> Result<UpstreamResponse<ProxyBody>, GatewayError> {
        let forwarded = UpstreamRequest {
            rule_name: request.rule_name,
            service_name: request.service_name,
            method: request.method,
            upstream_base_url: request.upstream_base_url,
            upstream_path: request.upstream_path,
            raw_query: request.raw_query,
            headers: request.headers,
            client_ip: request.client_ip,
            original_host: request.original_host,
            original_proto: request.original_proto,
            allowed_upgrades: request.allowed_upgrades,
            body: ForwardBody::new(request.body),
            requested_upgrade: None,
            timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
            grpc_web: request.grpc_web,
        };
        let resp = <Self as UpstreamForwarder<ForwardBody>>::forward(self, forwarded).await?;
        Ok(UpstreamResponse {
            status: resp.status,
            headers: resp.headers,
            body: resp.body.body,
        })
    }
}

impl HyperForwarder {
    #[expect(
        clippy::too_many_arguments,
        reason = "tunnel spawner receives per-request timeout overrides and telemetry handles"
    )]
    fn spawn_upgrade_tunnel(
        &self,
        service: String,
        rule: String,
        client_upgrade: hyper::upgrade::OnUpgrade,
        upstream_upgrade: hyper::upgrade::OnUpgrade,
        permit: OwnedSemaphorePermit,
        handshake_timeout: Duration,
        idle_timeout: Duration,
    ) {
        let shutdown = self.shutdown.clone();
        let upgrades_active = self.upgrades_active.clone();
        let upgrade_duration = self.upgrade_duration.clone();

        tokio::spawn(async move {
            let _permit = permit;
            let mut handshake_shutdown = shutdown.clone();
            let joined = tokio::select! {
                res = tokio::time::timeout(handshake_timeout, async {
                    tokio::try_join!(client_upgrade, upstream_upgrade)
                }) => res,
                () = wait_for_shutdown(&mut handshake_shutdown) => {
                    tracing::debug!(%service, %rule, "upgrade handshake aborted by shutdown");
                    return;
                }
            };

            let (client_io, upstream_io) = match joined {
                Ok(Ok(streams)) => streams,
                Ok(Err(err)) => {
                    tracing::warn!(%service, %rule, error = %err, "upgrade handshake failed");
                    return;
                }
                Err(_) => {
                    tracing::warn!(%service, %rule, "upgrade handshake timed out");
                    return;
                }
            };

            let started = Instant::now();
            let attrs = [
                KeyValue::new("service", service.clone()),
                KeyValue::new("rule", rule.clone()),
            ];
            upgrades_active.add(1, &attrs);
            struct ActiveGuard {
                upgrades_active: UpDownCounter<i64>,
                upgrade_duration: Histogram<f64>,
                started: Instant,
                attrs: [KeyValue; 2],
            }
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    self.upgrades_active.add(-1, &self.attrs);
                    self.upgrade_duration
                        .record(self.started.elapsed().as_secs_f64(), &self.attrs);
                }
            }
            let _guard = ActiveGuard {
                upgrades_active,
                upgrade_duration,
                started,
                attrs,
            };

            if let Err(err) = copy_bidirectional_idle(
                TokioIo::new(client_io),
                TokioIo::new(upstream_io),
                idle_timeout,
                shutdown,
            )
            .await
            {
                tracing::debug!(%service, %rule, error = %err, "upgrade tunnel closed");
            }
        });
    }
}

async fn drain_semaphore(semaphore: &Semaphore, max_permits: usize, timeout: Duration) {
    let Ok(permits) = u32::try_from(max_permits) else {
        return;
    };
    let _ = tokio::time::timeout(timeout, semaphore.acquire_many(permits)).await;
}

async fn write_with_idle_and_shutdown<W>(
    writer: &mut W,
    buf: &[u8],
    deadline: &mut std::pin::Pin<&mut tokio::time::Sleep>,
    idle_timeout: Duration,
    shutdown: &mut Option<watch::Receiver<bool>>,
) -> std::io::Result<bool>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    deadline
        .as_mut()
        .reset(tokio::time::Instant::now() + idle_timeout);
    tokio::select! {
        res = writer.write_all(buf) => {
            res?;
            Ok(true)
        }
        () = deadline.as_mut() => Ok(false),
        () = wait_for_shutdown(shutdown) => Ok(false),
    }
}

async fn wait_for_shutdown(shutdown: &mut Option<watch::Receiver<bool>>) {
    match shutdown.as_mut() {
        Some(rx) => {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }
        None => std::future::pending::<()>().await,
    }
}

async fn copy_bidirectional_idle<A, B>(
    client: A,
    upstream: B,
    idle_timeout: Duration,
    mut shutdown: Option<watch::Receiver<bool>>,
) -> std::io::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut c_read, mut c_write) = tokio::io::split(client);
    let (mut u_read, mut u_write) = tokio::io::split(upstream);
    let mut c_buf = [0_u8; 8192];
    let mut u_buf = [0_u8; 8192];
    let mut c_eof = false;
    let mut u_eof = false;
    let deadline = tokio::time::sleep(idle_timeout);
    tokio::pin!(deadline);

    while !(c_eof && u_eof) {
        if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        tokio::select! {
            res = c_read.read(&mut c_buf), if !c_eof => {
                let n = res?;
                if n == 0 {
                    c_eof = true;
                    let _ = u_write.shutdown().await;
                } else if !write_with_idle_and_shutdown(
                    &mut u_write,
                    &c_buf[..n],
                    &mut deadline,
                    idle_timeout,
                    &mut shutdown,
                ).await? {
                    break;
                }
            }
            res = u_read.read(&mut u_buf), if !u_eof => {
                let n = res?;
                if n == 0 {
                    u_eof = true;
                    let _ = c_write.shutdown().await;
                } else if !write_with_idle_and_shutdown(
                    &mut c_write,
                    &u_buf[..n],
                    &mut deadline,
                    idle_timeout,
                    &mut shutdown,
                ).await? {
                    break;
                }
            }
            () = &mut deadline => {
                break;
            }
            () = wait_for_shutdown(&mut shutdown) => {
                break;
            }
        }
    }
    let _ = c_write.shutdown().await;
    let _ = u_write.shutdown().await;
    Ok(())
}

fn apply_h1_upgrade_headers(headers: &mut http::HeaderMap, proto: UpgradeProtocol) {
    headers.insert(
        http::header::CONNECTION,
        HeaderValue::from_static("Upgrade"),
    );
    headers.insert(
        http::header::UPGRADE,
        HeaderValue::from_static(proto.as_str()),
    );
    if !headers.contains_key("sec-websocket-version") {
        headers.insert(
            HeaderName::from_static("sec-websocket-version"),
            HeaderValue::from_static("13"),
        );
    }
    if !headers.contains_key("sec-websocket-key") {
        headers.insert(
            HeaderName::from_static("sec-websocket-key"),
            HeaderValue::from_static("AAAAAAAAAAAAAAAAAAAAAA=="),
        );
    }
}

fn is_authorized_upgrade_request(
    headers: &[(String, String)],
    allowed_upgrades: &[UpgradeProtocol],
) -> bool {
    if allowed_upgrades.is_empty() {
        return false;
    }
    let has_connection_upgrade = headers
        .iter()
        .any(|(name, val)| name.eq_ignore_ascii_case("connection") && has_upgrade_token(val));
    if !has_connection_upgrade {
        return false;
    }
    let mut saw_upgrade = false;
    for (name, val) in headers {
        if name.eq_ignore_ascii_case("upgrade") {
            for tok in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                saw_upgrade = true;
                if UpgradeProtocol::parse(tok).is_ok_and(|proto| allowed_upgrades.contains(&proto))
                {
                    continue;
                }
                return false;
            }
        }
    }
    saw_upgrade
}

fn is_authorized_upgrade_response(
    headers: &http::HeaderMap,
    allowed_upgrades: &[UpgradeProtocol],
) -> bool {
    let mut saw_upgrade = false;
    for val in headers.get_all(http::header::UPGRADE) {
        let Ok(s) = val.to_str() else {
            return false;
        };
        for tok in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            saw_upgrade = true;
            if !UpgradeProtocol::parse(tok).is_ok_and(|proto| allowed_upgrades.contains(&proto)) {
                return false;
            }
        }
    }
    saw_upgrade
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpVersionMode {
    Auto,
    Http1Only,
    Http2CleartextOnly,
    Http2TlsOnly,
}

fn build_http_client(
    connect_timeout: Duration,
    pool_max_idle_per_host: usize,
    mode: HttpVersionMode,
) -> Result<Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyBody>, AdapterError> {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(connect_timeout));
    http.set_nodelay(true);

    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let builder = HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(provider)
        .map_err(|err| AdapterError::Config(format!("failed to load native TLS roots: {err}")))?;
    let https = match mode {
        HttpVersionMode::Auto => builder
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http),
        HttpVersionMode::Http1Only => builder.https_or_http().enable_http1().wrap_connector(http),
        HttpVersionMode::Http2CleartextOnly => {
            builder.https_or_http().enable_http2().wrap_connector(http)
        }
        HttpVersionMode::Http2TlsOnly => builder.https_only().enable_http2().wrap_connector(http),
    };

    let mut client_builder = Client::builder(TokioExecutor::new());
    client_builder
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(pool_max_idle_per_host);
    if matches!(
        mode,
        HttpVersionMode::Http2CleartextOnly | HttpVersionMode::Http2TlsOnly
    ) {
        client_builder.http2_only(true);
    }
    Ok(client_builder.build(https))
}

fn build_upstream_uri<B>(request: &UpstreamRequest<B>) -> Result<Uri, GatewayError> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HopByHopPolicy {
    StripAll,
    PreserveUpgrade,
    PreserveTeTrailers,
}

fn is_hop_by_hop(name: &str, extra_tokens: Option<&[&str]>, policy: HopByHopPolicy) -> bool {
    let preserve_upgrade = policy == HopByHopPolicy::PreserveUpgrade;
    if preserve_upgrade
        && (name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("upgrade"))
    {
        return false;
    }
    if policy == HopByHopPolicy::PreserveTeTrailers && name.eq_ignore_ascii_case("te") {
        return false;
    }
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|h| h.eq_ignore_ascii_case(name))
        || extra_tokens.is_some_and(|tokens| {
            tokens.iter().any(|t| {
                !(preserve_upgrade && t.eq_ignore_ascii_case("upgrade"))
                    && t.eq_ignore_ascii_case(name)
            })
        })
}

fn copy_sanitized_request_headers<B>(
    request: &UpstreamRequest<B>,
    out: &mut http::HeaderMap,
    policy: HopByHopPolicy,
) {
    let extra_hop = connection_header_tokens(&request.headers);
    let mut existing_xff: Option<String> = None;
    out.reserve(request.headers.len());

    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("x-forwarded-host")
            || name.eq_ignore_ascii_case("x-forwarded-proto")
            || is_hop_by_hop(name, extra_hop.as_deref(), policy)
        {
            continue;
        }
        if policy == HopByHopPolicy::PreserveTeTrailers && name.eq_ignore_ascii_case("te") {
            if value.eq_ignore_ascii_case("trailers") {
                out.insert(http::header::TE, HeaderValue::from_static("trailers"));
            }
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

fn sanitize_response_headers(
    headers: &http::HeaderMap,
    policy: HopByHopPolicy,
) -> Vec<(String, String)> {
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
        if is_hop_by_hop(k.as_str(), extra_hop.as_deref(), policy) {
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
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

        let sanitized = sanitize_response_headers(&map, HopByHopPolicy::StripAll);
        assert_eq!(
            sanitized,
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-keep".to_owned(), "ok".to_owned()),
            ]
        );
    }

    #[test]
    fn rejects_mixed_or_unauthorized_upgrade_headers() {
        let allowed = [UpgradeProtocol::WebSocket];
        assert!(is_authorized_upgrade_request(
            &[
                ("Connection".into(), "keep-alive, Upgrade".into()),
                ("Upgrade".into(), "WebSocket".into()),
            ],
            &allowed
        ));
        assert!(!is_authorized_upgrade_request(
            &[
                ("Connection".into(), "Upgrade".into()),
                ("Upgrade".into(), "websocket".into()),
                ("Upgrade".into(), "h2c".into()),
            ],
            &allowed
        ));
        assert!(!is_authorized_upgrade_request(
            &[
                ("Connection".into(), "Upgrade".into()),
                ("Upgrade".into(), "websocket, h2c".into()),
            ],
            &allowed
        ));

        let mut resp_ok = http::HeaderMap::new();
        resp_ok.insert("connection", HeaderValue::from_static("Upgrade"));
        resp_ok.insert("upgrade", HeaderValue::from_static("websocket"));
        assert!(is_authorized_upgrade_response(&resp_ok, &allowed));
        assert_eq!(
            sanitize_response_headers(&resp_ok, HopByHopPolicy::PreserveUpgrade).len(),
            2
        );

        let mut resp_bad = http::HeaderMap::new();
        resp_bad.insert("upgrade", HeaderValue::from_static("h2c"));
        assert!(!is_authorized_upgrade_response(&resp_bad, &allowed));
    }

    #[tokio::test]
    async fn records_upgrade_shed_metric_when_semaphore_exhausted() {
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
        let meter = meter_provider.meter("portal-test");
        let (_tx, rx) = watch::channel(false);
        let forwarder =
            HyperForwarder::with_meter(&meter, Duration::from_secs(1), Duration::from_secs(2))
                .unwrap()
                .with_upgrade_config(Duration::from_secs(1), 0, rx);

        let mut req = http::Request::new(empty_body());
        req.headers_mut()
            .insert("connection", HeaderValue::from_static("Upgrade"));
        req.headers_mut()
            .insert("upgrade", HeaderValue::from_static("websocket"));
        let on_upgrade = extract_upgrade(&mut req);
        assert!(on_upgrade.is_some());

        let err = forwarder
            .forward(UpstreamRequest {
                rule_name: "ws-rule".into(),
                service_name: "ws-svc".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse("http://127.0.0.1:9").unwrap(),
                upstream_path: "/ws".into(),
                raw_query: None,
                headers: vec![
                    ("connection".into(), "Upgrade".into()),
                    ("upgrade".into(), "websocket".into()),
                ],
                client_ip: None,
                original_host: None,
                original_proto: None,
                allowed_upgrades: vec![UpgradeProtocol::WebSocket],
                body: ForwardBody::with_upgrade(req.into_body(), on_upgrade),
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
            })
            .await
            .unwrap_err();
        assert_eq!(err, GatewayError::ServiceUnavailable);

        let mut rm = ResourceMetrics {
            resource: opentelemetry_sdk::Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let has_shed = rm.scope_metrics.iter().any(|sm| {
            sm.metrics.iter().any(|m| {
                m.name == "http.client.request.duration"
                    && m.data
                        .as_any()
                        .downcast_ref::<Histogram<f64>>()
                        .is_some_and(|h| {
                            h.data_points.iter().any(|dp| {
                                dp.attributes.iter().any(|kv| {
                                    kv.key.as_str() == "error.type"
                                        && kv.value.as_str() == "upgrade_shed"
                                })
                            })
                        })
            })
        });
        assert!(has_shed, "expected error.type=upgrade_shed metric");
        drop(meter_provider);
    }

    #[tokio::test]
    async fn forward_upgrades_101_tunnel_records_metrics_and_drains_on_shutdown() {
        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::error::OTelSdkResult;
        use opentelemetry_sdk::metrics::MetricResult;
        use opentelemetry_sdk::metrics::data::{Histogram, ResourceMetrics, Sum};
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
        let meter = meter_provider.meter("portal-test");
        let (stop_tx, stop_rx) = watch::channel(false);
        let forwarder =
            HyperForwarder::with_meter(&meter, Duration::from_secs(1), Duration::from_secs(2))
                .unwrap()
                .with_upgrade_config(Duration::from_secs(5), 4, stop_rx);

        // Upstream that responds 101 and echoes bytes.
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = up_listener.accept().await.unwrap();
            let mut buf = [0_u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
                )
                .await;
            while let Ok(n) = s.read(&mut buf).await {
                if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });

        // Minimal HTTP/1.1 server using hyper so `hyper::upgrade::on` completes on client side.
        let fwd_clone = forwarder.clone();
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = gw_listener.accept().await.unwrap();
            let svc =
                hyper::service::service_fn(move |mut req: http::Request<hyper::body::Incoming>| {
                    let fwd = fwd_clone.clone();
                    async move {
                        let on_upgrade = extract_upgrade(&mut req);
                        let resp = fwd
                            .forward(UpstreamRequest {
                                rule_name: "ws-rule".into(),
                                service_name: "ws-svc".into(),
                                method: HttpMethod::Get,
                                upstream_base_url: UpstreamBaseUrl::parse(&format!(
                                    "http://{up_addr}"
                                ))
                                .unwrap(),
                                upstream_path: "/ws".into(),
                                raw_query: None,
                                headers: vec![
                                    ("connection".into(), "Upgrade".into()),
                                    ("upgrade".into(), "websocket".into()),
                                ],
                                client_ip: None,
                                original_host: None,
                                original_proto: None,
                                allowed_upgrades: vec![UpgradeProtocol::WebSocket],
                                body: ForwardBody::with_upgrade(
                                    req.into_body()
                                        .map_err(|e| Box::new(e) as BodyError)
                                        .boxed_unsync(),
                                    on_upgrade,
                                ),
                                requested_upgrade: None,
                                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                                grpc_web: false,
                            })
                            .await
                            .unwrap();
                        let mut http_resp = http::Response::new(resp.body.body);
                        *http_resp.status_mut() = StatusCode::from_u16(resp.status).unwrap();
                        for (k, v) in resp.headers {
                            http_resp.headers_mut().append(
                                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                                HeaderValue::from_str(&v).unwrap(),
                            );
                        }
                        Ok::<_, std::convert::Infallible>(http_resp)
                    }
                });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades()
                .await;
        });

        let mut client = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
        client
            .write_all(b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let mut hdr_buf = [0_u8; 1024];
        let n = client.read(&mut hdr_buf).await.unwrap();
        assert!(String::from_utf8_lossy(&hdr_buf[..n]).starts_with("HTTP/1.1 101"));

        client.write_all(b"hello-unit").await.unwrap();
        let mut echo = [0_u8; 32];
        let m = client.read(&mut echo).await.unwrap();
        assert_eq!(&echo[..m], b"hello-unit");

        let _ = stop_tx.send(true);
        forwarder.drain_upgrades(Duration::from_secs(2)).await;

        let mut rm = ResourceMetrics {
            resource: opentelemetry_sdk::Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let has_active_zero = rm.scope_metrics.iter().any(|sm| {
            sm.metrics.iter().any(|m| {
                m.name == "gateway.upgrades.active"
                    && m.data
                        .as_any()
                        .downcast_ref::<Sum<i64>>()
                        .is_some_and(|s| s.data_points.iter().any(|dp| dp.value == 0))
            })
        });
        let has_duration = rm.scope_metrics.iter().any(|sm| {
            sm.metrics.iter().any(|m| {
                m.name == "gateway.upgrade.duration"
                    && m.data
                        .as_any()
                        .downcast_ref::<Histogram<f64>>()
                        .is_some_and(|h| !h.data_points.is_empty())
            })
        });
        assert!(has_active_zero && has_duration);
        drop(meter_provider);
    }

    #[tokio::test]
    async fn forward_rejects_disallowed_101_and_passes_through_403() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for resp in [
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n",
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let (_tx, rx) = watch::channel(false);
        let forwarder = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2))
            .unwrap()
            .with_upgrade_config(Duration::from_secs(1), 4, rx);

        for expected_err in [true, false] {
            let mut req = http::Request::new(empty_body());
            req.headers_mut()
                .insert("connection", HeaderValue::from_static("Upgrade"));
            req.headers_mut()
                .insert("upgrade", HeaderValue::from_static("websocket"));
            let on_upgrade = extract_upgrade(&mut req);
            let res = forwarder
                .forward(UpstreamRequest {
                    rule_name: "ws".into(),
                    service_name: "svc".into(),
                    method: HttpMethod::Get,
                    upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{addr}")).unwrap(),
                    upstream_path: "/ws".into(),
                    raw_query: None,
                    headers: vec![
                        ("connection".into(), "Upgrade".into()),
                        ("upgrade".into(), "websocket".into()),
                    ],
                    client_ip: None,
                    original_host: None,
                    original_proto: None,
                    allowed_upgrades: vec![UpgradeProtocol::WebSocket],
                    body: ForwardBody::with_upgrade(req.into_body(), on_upgrade),
                    requested_upgrade: None,
                    timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                    grpc_web: false,
                })
                .await;
            if expected_err {
                assert!(matches!(res, Err(GatewayError::BadGateway(_))));
            } else {
                assert_eq!(res.unwrap().status, 403);
            }
        }
    }

    #[tokio::test]
    async fn copy_bidirectional_idle_closes_on_timeout_and_eof() {
        let (mut c_peer, c_tun) = tokio::io::duplex(64);
        let (u_tun, mut u_peer) = tokio::io::duplex(64);
        let handle = tokio::spawn(copy_bidirectional_idle(
            c_tun,
            u_tun,
            Duration::from_millis(50),
            None,
        ));
        c_peer.write_all(b"ab").await.unwrap();
        let mut buf = [0_u8; 8];
        let n = u_peer.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"ab");
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn forward_extended_connect_bridges_h2_to_h1_and_rejects_unauthorized() {
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = up_listener.accept().await.unwrap();
            let mut buf = [0_u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
                )
                .await;
            while let Ok(n) = s.read(&mut buf).await {
                if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });

        let (stop_tx, stop_rx) = watch::channel(false);
        let forwarder = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2))
            .unwrap()
            .with_upgrade_config(Duration::from_secs(5), 4, stop_rx);

        // 1. Disallowed rule returns 426 Upgrade Required without dialing upstream.
        let mut disallowed_req = http::Request::new(empty_body());
        disallowed_req
            .extensions_mut()
            .insert(hyper::ext::Protocol::from_static("websocket"));
        assert_eq!(
            extract_extended_connect_protocol(&disallowed_req),
            Some("websocket")
        );
        let on_upgrade = extract_extended_connect_upgrade(&mut disallowed_req);
        let resp_426 = forwarder
            .forward(UpstreamRequest {
                rule_name: "r".into(),
                service_name: "s".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{up_addr}")).unwrap(),
                upstream_path: "/ws".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                allowed_upgrades: vec![],
                requested_upgrade: Some(UpgradeProtocol::WebSocket),
                body: ForwardBody::with_upgrade(disallowed_req.into_body(), on_upgrade),
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
            })
            .await
            .unwrap();
        assert_eq!(resp_426.status, 426);

        // 1b. Upstream returning 200 OK instead of 101 to Extended CONNECT must fail with 502.
        let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = ok_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = ok_listener.accept().await.unwrap();
            let mut buf = [0_u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });
        let mut ok_req = http::Request::new(empty_body());
        ok_req
            .extensions_mut()
            .insert(hyper::ext::Protocol::from_static("websocket"));
        let ok_upgrade = extract_extended_connect_upgrade(&mut ok_req);
        let err_502 = forwarder
            .forward(UpstreamRequest {
                rule_name: "r".into(),
                service_name: "s".into(),
                method: HttpMethod::Get,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{ok_addr}")).unwrap(),
                upstream_path: "/ws".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                allowed_upgrades: vec![UpgradeProtocol::WebSocket],
                requested_upgrade: Some(UpgradeProtocol::WebSocket),
                body: ForwardBody::with_upgrade(ok_req.into_body(), ok_upgrade),
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(err_502, GatewayError::BadGateway(_)));

        // 2. Authorized H2 Extended CONNECT bridges to H1 101 and returns 200 OK.
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let fwd_clone = forwarder.clone();
        tokio::spawn(async move {
            let (stream, _) = gw_listener.accept().await.unwrap();
            let svc =
                hyper::service::service_fn(move |mut req: http::Request<hyper::body::Incoming>| {
                    let fwd = fwd_clone.clone();
                    async move {
                        let proto = extract_extended_connect_protocol(&req)
                            .and_then(|p| UpgradeProtocol::parse(p).ok());
                        let on_upgrade = extract_extended_connect_upgrade(&mut req);
                        let resp = fwd
                            .forward(UpstreamRequest {
                                rule_name: "r".into(),
                                service_name: "s".into(),
                                method: HttpMethod::Get,
                                upstream_base_url: UpstreamBaseUrl::parse(&format!(
                                    "http://{up_addr}"
                                ))
                                .unwrap(),
                                upstream_path: "/ws".into(),
                                raw_query: None,
                                headers: vec![],
                                client_ip: None,
                                original_host: None,
                                original_proto: None,
                                allowed_upgrades: vec![UpgradeProtocol::WebSocket],
                                requested_upgrade: proto,
                                body: ForwardBody::with_upgrade(
                                    req.into_body()
                                        .map_err(|e| Box::new(e) as BodyError)
                                        .boxed_unsync(),
                                    on_upgrade,
                                ),
                                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                                grpc_web: false,
                            })
                            .await
                            .unwrap();
                        let mut out = http::Response::new(resp.body.body);
                        *out.status_mut() = StatusCode::from_u16(resp.status).unwrap();
                        Ok::<_, std::convert::Infallible>(out)
                    }
                });
            let mut b = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
            b.enable_connect_protocol();
            let _ = b.serve_connection(TokioIo::new(stream), svc).await;
        });

        let stream = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = http::Request::builder()
            .method(Method::CONNECT)
            .uri("http://localhost/ws")
            .body(empty_body())
            .unwrap();
        req.extensions_mut()
            .insert(hyper::ext::Protocol::from_static("websocket"));
        let mut resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let upgraded = hyper::upgrade::on(&mut resp).await.unwrap();
        let mut io = TokioIo::new(upgraded);
        io.write_all(b"h2-unit").await.unwrap();
        let mut echo = [0_u8; 16];
        let n = io.read(&mut echo).await.unwrap();
        assert_eq!(&echo[..n], b"h2-unit");

        let _ = stop_tx.send(true);
        forwarder.drain_upgrades(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn idle_timeout_body_forwards_size_hint_and_resets_on_chunk() {
        use http_body::Body as _;

        struct TestChannelBody(tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>);
        impl http_body::Body for TestChannelBody {
            type Data = Bytes;
            type Error = std::io::Error;
            fn poll_frame(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
                match self.0.poll_recv(cx) {
                    Poll::Ready(Some(res)) => Poll::Ready(Some(res.map(http_body::Frame::data))),
                    Poll::Ready(None) => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            }
        }

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
        let inner = TestChannelBody(rx);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let mut body = IdleTimeoutBody::new(inner, Duration::from_millis(80), Some(stop_rx), None);
        assert_eq!(body.size_hint().lower(), 0);
        assert!(!body.is_end_stream());

        // Send chunks spaced 50ms apart (total 100ms > 80ms idle, each gap < 80ms).
        tokio::spawn(async move {
            let _ = tx.send(Ok(Bytes::from_static(b"one"))).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(Ok(Bytes::from_static(b"two"))).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx.send(Ok(Bytes::from_static(b"three"))).await;
        });

        let f1 = body.frame().await.unwrap().unwrap();
        assert_eq!(f1.into_data().unwrap(), Bytes::from_static(b"one"));
        let f2 = body.frame().await.unwrap().unwrap();
        assert_eq!(f2.into_data().unwrap(), Bytes::from_static(b"two"));

        // Third chunk arrives after 150ms > 80ms idle, so IdleTimeoutBody must error.
        let err = body.frame().await.unwrap().unwrap_err();
        assert!(err.to_string().contains("idle timeout"));
    }

    #[test]
    fn clients_for_connect_caches_per_service_connect_timeout() {
        let forwarder =
            HyperForwarder::new(Duration::from_millis(2000), Duration::from_millis(15000)).unwrap();
        // Default connect timeout does not allocate in cache.
        assert!(
            forwarder
                .clients_for_connect(None, false, UpstreamTransport::HttpAuto)
                .is_ok()
        );
        assert!(
            forwarder
                .clients_for_connect(Some(2000), false, UpstreamTransport::H2c)
                .is_ok()
        );
        assert_eq!(forwarder.client_cache.read().unwrap().len(), 0);

        // Distinct connect timeout populates cache and reuses it on subsequent calls.
        assert!(
            forwarder
                .clients_for_connect(Some(500), false, UpstreamTransport::HttpAuto)
                .is_ok()
        );
        assert!(
            forwarder
                .clients_for_connect(Some(500), true, UpstreamTransport::H2Tls)
                .is_ok()
        );
        assert_eq!(forwarder.client_cache.read().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn records_stream_metrics_and_stream_shed_on_exhaustion() {
        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::error::OTelSdkResult;
        use opentelemetry_sdk::metrics::MetricResult;
        use opentelemetry_sdk::metrics::data::{Histogram, ResourceMetrics, Sum};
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
        let meter = meter_provider.meter("portal-test");
        let (_tx, rx) = watch::channel(false);
        let forwarder =
            HyperForwarder::with_meter(&meter, Duration::from_secs(1), Duration::from_secs(2))
                .unwrap()
                .with_stream_config(1, rx);

        // Acquire one stream guard -> active = 1; second attempt sheds.
        let guard = forwarder
            .acquire_stream_guard("sse-svc", "sse-rule")
            .unwrap();
        assert!(matches!(
            forwarder.acquire_stream_guard("sse-svc", "sse-rule"),
            Err(GatewayError::ServiceUnavailable)
        ));
        // Also record a stream_shed outcome via ClientCallGuard.
        let shed_guard = ClientCallGuard {
            forwarder: &forwarder,
            started: Instant::now(),
            service: "sse-svc".into(),
            rule: "sse-rule".into(),
            method: "GET",
            span: tracing::Span::none(),
            finished: false,
        };
        shed_guard.finish(Outcome::Failed(Some("stream_shed")));

        drop(guard);

        let mut rm = ResourceMetrics {
            resource: opentelemetry_sdk::Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let mut active_val = None;
        let mut duration_count = 0_u64;
        let mut saw_stream_shed = false;

        for scope in &rm.scope_metrics {
            for metric in &scope.metrics {
                if metric.name == "gateway.streams.active"
                    && let Some(sum) = metric.data.as_any().downcast_ref::<Sum<i64>>()
                {
                    active_val = sum.data_points.first().map(|dp| dp.value);
                } else if metric.name == "gateway.stream.duration"
                    && let Some(hist) = metric.data.as_any().downcast_ref::<Histogram<f64>>()
                {
                    duration_count = hist.data_points.iter().map(|dp| dp.count).sum();
                } else if metric.name == "http.client.request.duration"
                    && let Some(hist) = metric.data.as_any().downcast_ref::<Histogram<f64>>()
                {
                    for dp in &hist.data_points {
                        if dp.attributes.iter().any(|kv| {
                            kv.key.as_str() == "error.type" && kv.value.as_str() == "stream_shed"
                        }) {
                            saw_stream_shed = true;
                        }
                    }
                }
            }
        }

        assert_eq!(active_val, Some(0));
        assert_eq!(duration_count, 1);
        assert!(saw_stream_shed);
    }

    #[tokio::test]
    async fn records_invalid_request_metric_on_malformed_grpc_web_text() {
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

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let svc = hyper::service::service_fn(
                    |req: http::Request<hyper::body::Incoming>| async move {
                        let _ = req.into_body().collect().await;
                        Ok::<_, std::convert::Infallible>(http::Response::new(empty_body()))
                    },
                );
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            }
        });

        let reader = SharedReader(Arc::new(ManualReader::builder().build()));
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        let meter = meter_provider.meter("portal-test");
        let forwarder =
            HyperForwarder::with_meter(&meter, Duration::from_secs(1), Duration::from_secs(2))
                .unwrap();

        let bad_body = http_body_util::Full::new(Bytes::from_static(b"not!valid!b64"))
            .map_err(|never| match never {})
            .boxed_unsync();
        let err = forwarder
            .forward(UpstreamRequest {
                rule_name: "web-rule".into(),
                service_name: "web-svc".into(),
                method: HttpMethod::Post,
                upstream_base_url: UpstreamBaseUrl::parse(&format!("h2c://{addr}")).unwrap(),
                upstream_path: "/pkg.Web/Unary".into(),
                raw_query: None,
                headers: vec![("content-type".into(), "application/grpc-web-text".into())],
                client_ip: None,
                original_host: None,
                original_proto: None,
                allowed_upgrades: vec![],
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: true,
                body: ForwardBody::new(bad_body),
            })
            .await
            .unwrap_err();
        assert_eq!(err, GatewayError::BadRequest);

        let mut rm = ResourceMetrics {
            resource: opentelemetry_sdk::Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let saw_invalid_req = rm.scope_metrics.iter().any(|sm| {
            sm.metrics.iter().any(|m| {
                m.name == "http.client.request.duration"
                    && m.data
                        .as_any()
                        .downcast_ref::<Histogram<f64>>()
                        .is_some_and(|h| {
                            h.data_points.iter().any(|dp| {
                                dp.attributes.iter().any(|kv| {
                                    kv.key.as_str() == "outcome" && kv.value.as_str() == "failed"
                                }) && dp.attributes.iter().any(|kv| {
                                    kv.key.as_str() == "error.type"
                                        && kv.value.as_str() == "invalid_request"
                                })
                            })
                        })
            })
        });
        assert!(saw_invalid_req);
    }
}
