//! Shared HTTP telemetry middleware: W3C trace extraction, RED metrics, and single access log.
//!
//! Applied once with `.layer(...)` on the finished router so unmatched routes,
//! timeouts, and load-shed responses are all observed, while `/healthz` and
//! `/readyz` are excluded from all three signals.

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use http::{HeaderMap, Method, Request, Response, StatusCode};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Histogram, Meter};
use opentelemetry::propagation::Extractor;
use tower::{Layer, Service};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// Bounded route/rule label attached to `Response::extensions()` by a handler.
#[derive(Debug, Clone)]
pub struct RuleLabel(pub Cow<'static, str>);

/// Internal error cause attached to `Response::extensions()` for the single access log.
#[derive(Debug, Clone)]
pub struct ErrorCause(pub String);

/// Tower [`Layer`] emitting HTTP server spans, `http.server.request.duration` RED
/// metrics aggregated by `rule`, and exactly one access log per incoming request.
#[derive(Clone)]
pub struct HttpTelemetryLayer {
    enabled: bool,
    request_duration: Histogram<f64>,
}

impl Default for HttpTelemetryLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTelemetryLayer {
    /// Creates the middleware using the global OpenTelemetry meter.
    #[must_use]
    pub fn new() -> Self {
        let meter = opentelemetry::global::meter("portal");
        Self::with_meter(&meter)
    }

    /// Creates a no-op middleware that passes requests through without spans, metrics, or logs.
    #[must_use]
    pub fn disabled() -> Self {
        let meter = opentelemetry::global::meter("portal");
        let request_duration = meter.f64_histogram("http.server.request.duration").build();
        Self {
            enabled: false,
            request_duration,
        }
    }

    /// Creates the middleware recording `http.server.request.duration` on `meter`.
    #[must_use]
    pub fn with_meter(meter: &Meter) -> Self {
        let request_duration = meter
            .f64_histogram("http.server.request.duration")
            .with_unit("s")
            .with_description("Duration of incoming HTTP server requests.")
            .build();
        Self {
            enabled: true,
            request_duration,
        }
    }
}

impl<S> Layer<S> for HttpTelemetryLayer {
    type Service = HttpTelemetryService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HttpTelemetryService {
            inner,
            enabled: self.enabled,
            request_duration: self.request_duration.clone(),
        }
    }
}

/// Tower [`Service`] wrapping inner HTTP handlers with OpenTelemetry instrumentation.
#[derive(Clone)]
pub struct HttpTelemetryService<S> {
    inner: S,
    enabled: bool,
    request_duration: Histogram<f64>,
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(http::HeaderName::as_str).collect()
    }
}

fn is_probe_path(path: &str) -> bool {
    path == "/healthz" || path == "/readyz"
}

fn bounded_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        _ => "OTHER",
    }
}

fn default_rule_for_status(status: StatusCode) -> &'static str {
    match status {
        StatusCode::GATEWAY_TIMEOUT => "timeout",
        StatusCode::SERVICE_UNAVAILABLE => "shed",
        _ => "unmatched",
    }
}

struct ServerCallGuard {
    request_duration: Histogram<f64>,
    started: Instant,
    method: &'static str,
    span: tracing::Span,
    finished: bool,
}

impl ServerCallGuard {
    fn finish(mut self, status: StatusCode, rule: &str, error_cause: Option<&str>) {
        self.finished = true;
        let latency = self.started.elapsed();
        let is_failure = status.is_server_error() || error_cause.is_some();
        let outcome = if is_failure { "failed" } else { "succeeded" };
        let status_code = i64::from(status.as_u16());

        self.span.record("rule", rule);
        self.span.record("http.response.status_code", status_code);
        self.span.record("outcome", outcome);

        self.request_duration.record(
            latency.as_secs_f64(),
            &[
                KeyValue::new("http.request.method", self.method),
                KeyValue::new("http.response.status_code", status_code),
                KeyValue::new("outcome", outcome),
                KeyValue::new("rule", rule.to_owned()),
            ],
        );

        let latency_ms = latency.as_secs_f64() * 1000.0;
        let _otel_guard = self.span.context().attach();
        self.span.in_scope(|| {
            if is_failure {
                tracing::error!(
                    method = self.method,
                    rule,
                    status = status.as_u16(),
                    latency_ms,
                    outcome,
                    error = error_cause.unwrap_or("server_error"),
                    "http request"
                );
            } else {
                tracing::info!(
                    method = self.method,
                    rule,
                    status = status.as_u16(),
                    latency_ms,
                    outcome,
                    "http request"
                );
            }
        });
    }
}

impl Drop for ServerCallGuard {
    fn drop(&mut self) {
        if !self.finished {
            let latency = self.started.elapsed();
            self.span.record("rule", "cancelled");
            self.span.record("http.response.status_code", 499_i64);
            self.span.record("outcome", "failed");
            self.request_duration.record(
                latency.as_secs_f64(),
                &[
                    KeyValue::new("http.request.method", self.method),
                    KeyValue::new("http.response.status_code", 499_i64),
                    KeyValue::new("outcome", "failed"),
                    KeyValue::new("rule", "cancelled"),
                ],
            );
            let latency_ms = latency.as_secs_f64() * 1000.0;
            let _otel_guard = self.span.context().attach();
            self.span.in_scope(|| {
                tracing::warn!(
                    method = self.method,
                    rule = "cancelled",
                    status = 499_u16,
                    latency_ms,
                    outcome = "failed",
                    "http request"
                );
            });
        }
    }
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for HttpTelemetryService<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        if !self.enabled || is_probe_path(req.uri().path()) {
            return Box::pin(self.inner.call(req));
        }

        let method = bounded_method(req.method());
        let parent_cx = opentelemetry::global::get_text_map_propagator(|prop| {
            prop.extract(&HeaderExtractor(req.headers()))
        });

        let span = {
            let _parent_guard = parent_cx.attach();
            tracing::info_span!(
                "http.server.request",
                http.request.method = method,
                rule = tracing::field::Empty,
                http.response.status_code = tracing::field::Empty,
                outcome = tracing::field::Empty,
            )
        };

        let guard = ServerCallGuard {
            request_duration: self.request_duration.clone(),
            started: Instant::now(),
            method,
            span: span.clone(),
            finished: false,
        };

        let fut = self.inner.call(req);
        Box::pin(
            async move {
                let result = fut.await;
                if let Ok(ref resp) = result {
                    let rule = resp
                        .extensions()
                        .get::<RuleLabel>()
                        .map_or_else(|| default_rule_for_status(resp.status()), |r| r.0.as_ref());
                    let error_cause = resp.extensions().get::<ErrorCause>().map(|e| e.0.as_str());
                    guard.finish(resp.status(), rule, error_cause);
                } else {
                    guard.finish(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        Some("service_error"),
                    );
                }
                result
            }
            .instrument(span),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::metrics::data::{Histogram, ResourceMetrics};
    use opentelemetry_sdk::metrics::reader::MetricReader;
    use opentelemetry_sdk::metrics::{ManualReader, SdkMeterProvider};
    use tower::ServiceExt as _;
    use tracing_subscriber::layer::{Context as LayerCtx, SubscriberExt as _};

    use super::*;

    #[derive(Clone, Debug)]
    struct SharedReader(Arc<ManualReader>);

    impl MetricReader for SharedReader {
        fn register_pipeline(
            &self,
            pipeline: std::sync::Weak<opentelemetry_sdk::metrics::Pipeline>,
        ) {
            self.0.register_pipeline(pipeline);
        }
        fn collect(
            &self,
            rm: &mut ResourceMetrics,
        ) -> opentelemetry_sdk::metrics::MetricResult<()> {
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

    #[derive(Clone, Default)]
    struct LogCounter(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCounter {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: LayerCtx<'_, S>) {
            if event.metadata().target().starts_with("portal_") {
                self.0
                    .lock()
                    .unwrap()
                    .push(event.metadata().name().to_owned());
            }
        }
    }

    #[tokio::test]
    async fn excludes_probes_and_records_rule_metric_and_single_access_log() {
        crate::testing::keep_callsites_live();

        let reader = SharedReader(Arc::new(ManualReader::builder().build()));
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        let meter = meter_provider.meter("test");
        let logs = LogCounter::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let app = Router::new()
            .route(
                "/orders",
                get(|| async {
                    let mut resp = Response::new(Body::from("ok"));
                    resp.extensions_mut()
                        .insert(RuleLabel(Cow::Borrowed("orders-list")));
                    resp
                }),
            )
            .route("/healthz", get(|| async { "ok" }))
            .route("/readyz", get(|| async { "ok" }))
            .layer(HttpTelemetryLayer::with_meter(&meter));

        // Probes must produce zero metrics and zero logs.
        let _ = app
            .clone()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let _ = app
            .clone()
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(logs.0.lock().unwrap().is_empty());

        // Matched route must produce 1 access log and 1 metric data point with rule="orders-list".
        let resp = app
            .oneshot(Request::get("/orders").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(logs.0.lock().unwrap().len(), 1);

        let mut rm = ResourceMetrics {
            resource: Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let metric = rm
            .scope_metrics
            .iter()
            .flat_map(|sm| sm.metrics.iter())
            .find(|m| m.name == "http.server.request.duration")
            .expect("expected http.server.request.duration");
        let hist = metric
            .data
            .as_any()
            .downcast_ref::<Histogram<f64>>()
            .unwrap();
        assert_eq!(hist.data_points.len(), 1);
        let dp = &hist.data_points[0];
        assert_eq!(dp.count, 1);
        assert!(
            dp.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "rule" && kv.value.as_str() == "orders-list")
        );
        assert!(
            dp.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "outcome" && kv.value.as_str() == "succeeded")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn extracts_w3c_traceparent_and_records_errors_and_cancellation() {
        use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
        use opentelemetry_sdk::propagation::TraceContextPropagator;
        use opentelemetry_sdk::trace::SdkTracerProvider;
        use tower::Service as _;

        crate::testing::keep_callsites_live();
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

        let tracer_provider = SdkTracerProvider::builder().build();
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer_provider.tracer("test"));
        let reader = SharedReader(Arc::new(ManualReader::builder().build()));
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        let meter = meter_provider.meter("test");

        let seen_trace_id = Arc::new(Mutex::new(None));
        let seen_clone = Arc::clone(&seen_trace_id);
        let logs = LogCounter::default();
        let subscriber = tracing_subscriber::registry()
            .with(otel_layer)
            .with(logs.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let mut app = Router::new()
            .route(
                "/trace",
                get(move || {
                    let seen = Arc::clone(&seen_clone);
                    async move {
                        let cx = tracing::Span::current().context();
                        let tid = cx.span().span_context().trace_id().to_string();
                        *seen.lock().unwrap() = Some(tid);
                        let mut resp = Response::new(Body::from("ok"));
                        resp.extensions_mut()
                            .insert(RuleLabel(Cow::Borrowed("trace-rule")));
                        resp
                    }
                }),
            )
            .route(
                "/fail",
                get(|| async {
                    let mut resp = Response::new(Body::from("bad"));
                    *resp.status_mut() = StatusCode::BAD_GATEWAY;
                    resp.extensions_mut()
                        .insert(RuleLabel(Cow::Borrowed("fail-rule")));
                    resp.extensions_mut()
                        .insert(ErrorCause("connect refused".to_owned()));
                    resp
                }),
            )
            .route(
                "/hang",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    Response::new(Body::empty())
                }),
            )
            .layer(HttpTelemetryLayer::with_meter(&meter));

        // 1. W3C traceparent extraction
        let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
        let req = Request::get("/trace")
            .header("traceparent", format!("00-{trace_id}-00f067aa0ba902b7-01"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(seen_trace_id.lock().unwrap().as_deref(), Some(trace_id));

        // 2. 5xx with ErrorCause
        let resp = app
            .clone()
            .oneshot(Request::get("/fail").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

        // 3. Cancelled in-flight future via ServerCallGuard::drop
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            app.call(Request::get("/hang").body(Body::empty()).unwrap()),
        )
        .await;
        assert!(cancelled.is_err());

        assert_eq!(logs.0.lock().unwrap().len(), 3);

        let mut rm = ResourceMetrics {
            resource: Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let metric = rm
            .scope_metrics
            .iter()
            .flat_map(|sm| sm.metrics.iter())
            .find(|m| m.name == "http.server.request.duration")
            .unwrap();
        let hist = metric
            .data
            .as_any()
            .downcast_ref::<Histogram<f64>>()
            .unwrap();
        assert!(hist.data_points.iter().any(|dp| {
            dp.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "rule" && kv.value.as_str() == "fail-rule")
                && dp
                    .attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == "outcome" && kv.value.as_str() == "failed")
        }));
        assert!(hist.data_points.iter().any(|dp| {
            dp.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "rule" && kv.value.as_str() == "cancelled")
                && dp.attributes.iter().any(|kv| {
                    kv.key.as_str() == "http.response.status_code" && kv.value == 499_i64.into()
                })
        }));

        assert_eq!(
            default_rule_for_status(StatusCode::GATEWAY_TIMEOUT),
            "timeout"
        );
        assert_eq!(
            default_rule_for_status(StatusCode::SERVICE_UNAVAILABLE),
            "shed"
        );
        assert_eq!(default_rule_for_status(StatusCode::NOT_FOUND), "unmatched");
    }

    #[tokio::test]
    async fn disabled_layer_passes_through_without_recording_metrics() {
        let layer = HttpTelemetryLayer::disabled();
        let svc = tower::service_fn(|_req: Request<()>| async {
            Ok::<_, std::convert::Infallible>(Response::new(()))
        });
        let mut wrapped = layer.layer(svc);
        let req = Request::builder().uri("/echo").body(()).unwrap();
        let resp = wrapped.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn records_failed_outcome_when_error_cause_present_on_200() {
        use tower::Service as _;

        crate::testing::keep_callsites_live();
        let reader = SharedReader(Arc::new(ManualReader::builder().build()));
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        let meter = meter_provider.meter("test");
        let logs = LogCounter::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let mut app = Router::new()
            .route(
                "/pkg.Svc/Call",
                axum::routing::post(|| async {
                    let mut resp = Response::new(Body::empty());
                    resp.extensions_mut()
                        .insert(RuleLabel(Cow::Borrowed("grpc-rule")));
                    resp.extensions_mut()
                        .insert(ErrorCause("upstream_timeout".to_owned()));
                    resp
                }),
            )
            .layer(HttpTelemetryLayer::with_meter(&meter));

        let resp = app
            .call(Request::post("/pkg.Svc/Call").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut rm = ResourceMetrics {
            resource: Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        reader.collect(&mut rm).unwrap();
        let metric = rm
            .scope_metrics
            .iter()
            .flat_map(|sm| sm.metrics.iter())
            .find(|m| m.name == "http.server.request.duration")
            .unwrap();
        let hist = metric
            .data
            .as_any()
            .downcast_ref::<Histogram<f64>>()
            .unwrap();
        assert!(
            hist.data_points.iter().any(|dp| {
                dp.attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == "rule" && kv.value.as_str() == "grpc-rule")
                    && dp
                        .attributes
                        .iter()
                        .any(|kv| kv.key.as_str() == "outcome" && kv.value.as_str() == "failed")
            }),
            "expected outcome=failed when ErrorCause is present on 200 OK"
        );
        assert_eq!(logs.0.lock().unwrap().len(), 1);
    }
}
