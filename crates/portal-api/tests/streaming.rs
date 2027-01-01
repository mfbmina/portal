//! End-to-end streaming and SSE integration tests for `portal-api`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use http_body_util::{BodyExt, Empty};
use hyper::body::{Body, Frame};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use portal_adapters::http_forwarder::{ForwardBody, HyperForwarder};
use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::gateway::ports::GatewayDeps;
use portal_core::gateway::{GatewayService, RoutingTable};
use portal_runtime::readiness::{Readiness, Verdict};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

struct TestDeps {
    forwarder: HyperForwarder,
}

impl GatewayDeps<ForwardBody> for TestDeps {
    type Forwarder = HyperForwarder;

    fn forwarder(&self) -> &Self::Forwarder {
        &self.forwarder
    }
}

struct ChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

async fn spawn_sse_upstream(chunk_delay: Duration) -> SocketAddr {
    let app = Router::new().route(
        "/events",
        get(move || async move {
            let (tx, rx) = mpsc::channel(4);
            tokio::spawn(async move {
                let _ = tx.send(Bytes::from_static(b"data: first\n\n")).await;
                tokio::time::sleep(chunk_delay).await;
                let _ = tx.send(Bytes::from_static(b"data: second\n\n")).await;
            });
            (
                StatusCode::OK,
                [("content-type", "text/event-stream")],
                axum::body::Body::new(ChannelBody { rx }),
            )
                .into_response()
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn spawn_gateway(yaml: &str, request_timeout: Duration) -> SocketAddr {
    portal_runtime::testing::keep_callsites_live();
    let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let forwarder = HyperForwarder::new(Duration::from_secs(1), request_timeout).unwrap();
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));
    let app = portal_api::routes::router(
        gateway,
        Readiness::pinned(Verdict::Ready),
        64,
        request_timeout,
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    addr
}

#[tokio::test]
async fn sse_stream_closes_on_idle_timeout() {
    let upstream = spawn_sse_upstream(Duration::from_millis(350)).await;
    let yaml = format!(
        r#"
services:
  - name: sse-svc
    url: http://{upstream}
rules:
  - name: sse
    service: sse-svc
    paths:
      - exact: /events
    timeouts:
      idle: 80
"#
    );
    let gw = spawn_gateway(&yaml, Duration::from_secs(2)).await;

    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let req = Request::builder()
        .uri(format!("http://{gw}/events"))
        .body(Empty::new())
        .unwrap();
    let mut resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Ensure the first chunk actually arrived before idle timeout aborts the second chunk.
    let first = resp
        .body_mut()
        .frame()
        .await
        .expect("expected first frame")
        .expect("expected ok first frame");
    let first_bytes = first.into_data().expect("expected data frame");
    assert_eq!(&first_bytes[..], b"data: first\n\n");

    let collected = resp.into_body().collect().await;
    match collected {
        Ok(body) => {
            let bytes = body.to_bytes();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains("data: second"),
                "expected stream to abort on 80ms idle timeout before 350ms second chunk, got: {text}"
            );
        }
        Err(_) => {
            // Stream reset / premature close is also expected when IdleTimeoutBody errors mid-stream.
        }
    }
}

async fn spawn_multi_chunk_sse_upstream(chunks: usize, interval: Duration) -> SocketAddr {
    let app = Router::new().route(
        "/events",
        get(move || async move {
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                for i in 0..chunks {
                    if i > 0 {
                        tokio::time::sleep(interval).await;
                    }
                    if tx
                        .send(Bytes::from(format!("data: chunk-{i}\n\n")))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            (
                StatusCode::OK,
                [("content-type", "text/event-stream")],
                axum::body::Body::new(ChannelBody { rx }),
            )
                .into_response()
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn spawn_gateway_with_streams(
    yaml: &str,
    request_timeout: Duration,
    max_concurrent_streams: usize,
) -> (SocketAddr, HyperForwarder, tokio::sync::watch::Sender<bool>) {
    portal_runtime::testing::keep_callsites_live();
    let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let forwarder = HyperForwarder::new(Duration::from_secs(1), request_timeout)
        .unwrap()
        .with_stream_config(max_concurrent_streams, stop_rx);
    let forwarder_handle = forwarder.clone();
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));
    let app = portal_api::routes::router(
        gateway,
        Readiness::pinned(Verdict::Ready),
        64,
        request_timeout,
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (addr, forwarder_handle, stop_tx)
}

#[tokio::test]
async fn sse_stream_survives_past_request_timeout_when_chunks_arrive_within_idle() {
    // 4 chunks spaced 60ms apart = 180ms total > 100ms request timeout, each gap < 250ms idle.
    let upstream = spawn_multi_chunk_sse_upstream(4, Duration::from_millis(60)).await;
    let yaml = format!(
        r#"
services:
  - name: sse-svc
    url: http://{upstream}
rules:
  - name: sse
    service: sse-svc
    paths:
      - exact: /events
    timeouts:
      request: 100
      idle: 250
"#
    );
    let (gw, _fwd, _stop_tx) =
        spawn_gateway_with_streams(&yaml, Duration::from_millis(100), 16).await;

    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let req = Request::builder()
        .uri(format!("http://{gw}/events"))
        .body(Empty::new())
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("data: chunk-0"));
    assert!(text.contains("data: chunk-3"));
}

#[tokio::test]
async fn streaming_response_sheds_at_max_concurrent_streams_and_drains() {
    let upstream = spawn_sse_upstream(Duration::from_millis(250)).await;
    let yaml = format!(
        r#"
services:
  - name: sse-svc
    url: http://{upstream}
rules:
  - name: sse
    service: sse-svc
    paths:
      - exact: /events
    timeouts:
      idle: 500
"#
    );
    let (gw, fwd, _stop_tx) = spawn_gateway_with_streams(&yaml, Duration::from_secs(2), 1).await;

    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let req1 = Request::builder()
        .uri(format!("http://{gw}/events"))
        .body(Empty::new())
        .unwrap();
    let resp1 = client.request(req1).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);

    // Second concurrent stream must be shed with 503 while first stream holds the single permit.
    let req2 = Request::builder()
        .uri(format!("http://{gw}/events"))
        .body(Empty::new())
        .unwrap();
    let resp2 = client.request(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Finish the first stream and verify drain_streams completes promptly.
    let _ = resp1.into_body().collect().await.unwrap();
    fwd.drain_streams(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn sse_stream_closes_cleanly_on_shutdown_signal() {
    let upstream = spawn_sse_upstream(Duration::from_secs(5)).await;
    let yaml = format!(
        r#"
services:
  - name: sse-svc
    url: http://{upstream}
rules:
  - name: sse
    service: sse-svc
    paths:
      - exact: /events
    timeouts:
      idle: 10000
"#
    );
    let (gw, fwd, stop_tx) = spawn_gateway_with_streams(&yaml, Duration::from_secs(2), 8).await;

    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
    let req = Request::builder()
        .uri(format!("http://{gw}/events"))
        .body(Empty::new())
        .unwrap();
    let mut resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Read the first chunk, then trigger graceful shutdown.
    let first = resp.body_mut().frame().await.unwrap().unwrap();
    assert!(first.into_data().is_ok());

    let _ = stop_tx.send(true);

    // Body must terminate cleanly (EOF) without waiting for the 5s upstream sleep or 10s idle.
    let rest = tokio::time::timeout(Duration::from_secs(1), resp.into_body().collect())
        .await
        .expect("stream did not close on shutdown signal")
        .expect("expected clean EOF on shutdown, got error");
    let rest_bytes = rest.to_bytes();
    let text = String::from_utf8_lossy(&rest_bytes);
    assert!(!text.contains("data: second"));

    fwd.drain_streams(Duration::from_secs(1)).await;
}
