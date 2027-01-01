//! End-to-end OpenTelemetry verification using `portal_runtime::testing::Recorder`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::any;
use portal_adapters::http_forwarder::{ForwardBody, HyperForwarder};
use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::gateway::ports::GatewayDeps;
use portal_core::gateway::{GatewayService, RoutingTable};
use portal_runtime::config::{LogConfig, LogFormat};
use portal_runtime::http_telemetry::HttpTelemetryLayer;
use portal_runtime::readiness::Readiness;
use portal_runtime::testing::Recorder;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt as _;
use tracing::subscriber::DefaultGuard;

struct TestDeps {
    forwarder: HyperForwarder,
}

impl GatewayDeps<ForwardBody> for TestDeps {
    type Forwarder = HyperForwarder;

    fn forwarder(&self) -> &Self::Forwarder {
        &self.forwarder
    }
}

async fn spawn_echo_upstream() -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    let seen_traceparents = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_traceparents);
    let app = Router::new().fallback(any(move |req: Request| {
        let seen = Arc::clone(&seen_clone);
        async move {
            let tp = req
                .headers()
                .get("traceparent")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            seen.lock().unwrap().push(tp);
            (StatusCode::OK, "upstream-ok").into_response()
        }
    }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, seen_traceparents)
}

#[tokio::test(flavor = "current_thread")]
async fn end_to_end_otel_propagates_trace_records_rule_metrics_and_emits_single_log() {
    portal_runtime::testing::keep_callsites_live();

    let recorder = Recorder::new(&LogConfig {
        format: LogFormat::Json,
        level: "info".to_owned(),
        span_events: false,
    });
    let _sub_guard: DefaultGuard = tracing::subscriber::set_default(recorder.subscriber());

    let (upstream_addr, seen_traceparents) = spawn_echo_upstream().await;
    let yaml = format!(
        r#"
services:
  - name: orders-svc
    url: http://{upstream_addr}
rules:
  - name: orders-create
    service: orders-svc
    paths:
      - exact: /orders
    methods:
      - POST
"#
    );

    let cfg = YamlRouteConfigSource::parse_str(&yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let meter = recorder.meter();
    let forwarder =
        HyperForwarder::with_meter(&meter, Duration::from_secs(1), Duration::from_secs(2)).unwrap();
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));

    let readiness = Readiness::new();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let evaluator = readiness.spawn_evaluator(
        Readiness::probe("config", || async { Ok::<(), std::io::Error>(()) }),
        async move {
            let _ = stop_rx.wait_for(|&stopped| stopped).await;
        },
    );

    let app = portal_api::routes::router_with_telemetry(
        gateway,
        readiness,
        16,
        Duration::from_secs(5),
        HttpTelemetryLayer::with_meter(&meter),
    );

    // Wait briefly for evaluator to mark /readyz ready.
    let mut ready = false;
    for _ in 0..20 {
        let rz = app
            .clone()
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        if rz.status() == StatusCode::OK {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ready, "/readyz did not become 200 OK");

    // Probes must produce zero access logs and zero metrics.
    let hz = app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(hz.status(), StatusCode::OK);

    // Proxied request must propagate trace_id, record server+client metrics by rule, and emit 1 log.
    let incoming_trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let resp = app
        .oneshot(
            Request::post("/orders")
                .header(
                    "traceparent",
                    format!("00-{incoming_trace_id}-00f067aa0ba902b7-01"),
                )
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let _ = stop_tx.send(true);
    let _ = evaluator.await;

    // 1. Upstream received propagated traceparent with same trace_id.
    let upstream_tps = seen_traceparents.lock().unwrap();
    assert_eq!(upstream_tps.len(), 1);
    assert!(
        upstream_tps[0].starts_with(&format!("00-{incoming_trace_id}-")),
        "expected propagated traceparent, got {:?}",
        upstream_tps[0]
    );

    // 2. Spans include server + forwarder spans with incoming trace_id (probes excluded).
    let spans = recorder.spans();
    let server_spans: Vec<_> = spans
        .iter()
        .filter(|s| s.name == "http.server.request")
        .collect();
    assert_eq!(server_spans.len(), 1);
    assert_eq!(server_spans[0].trace_id, incoming_trace_id);
    assert!(
        spans
            .iter()
            .any(|s| s.name == "http_forwarder.forward" && s.trace_id == incoming_trace_id)
    );

    // 3. Metrics include both server and client histograms with rule="orders-create".
    let server_pts = recorder.histogram_points("http.server.request.duration");
    assert_eq!(server_pts.len(), 1);
    assert_eq!(server_pts[0].count, 1);
    assert!(
        server_pts[0]
            .attributes
            .contains(&("rule".to_owned(), "orders-create".to_owned()))
    );

    let client_pts = recorder.histogram_points("http.client.request.duration");
    assert_eq!(client_pts.len(), 1);
    assert_eq!(client_pts[0].count, 1);
    assert!(
        client_pts[0]
            .attributes
            .contains(&("rule".to_owned(), "orders-create".to_owned()))
    );

    // 4. Exactly 1 JSON access log with matching trace_id (probes excluded).
    let logs: Vec<_> = recorder
        .json_logs()
        .into_iter()
        .filter(|v| v["target"].as_str() == Some("portal_runtime::http_telemetry"))
        .collect();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["trace_id"].as_str(), Some(incoming_trace_id));
    assert_eq!(logs[0]["fields"]["rule"], "orders-create");

    // 5. OTLP log bridge also recorded the correlated trace_id.
    let otlp_tids = recorder.otlp_log_trace_ids();
    assert!(
        otlp_tids
            .iter()
            .any(|tid| tid.as_deref() == Some(incoming_trace_id)),
        "expected {incoming_trace_id} in otlp_tids={otlp_tids:?}"
    );
}
