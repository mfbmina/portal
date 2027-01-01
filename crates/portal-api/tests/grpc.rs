//! End-to-end gRPC over HTTP/2 (`h2c://`) integration tests for `portal-api`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame};
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use portal_adapters::http_forwarder::{ForwardBody, HyperForwarder};
use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::gateway::ports::GatewayDeps;
use portal_core::gateway::{GatewayService, RoutingTable};
use portal_runtime::readiness::{Readiness, Verdict};
use tokio::net::{TcpListener, TcpStream};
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

fn grpc_frame(payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + payload.len());
    buf.put_u8(0); // compression flag = 0
    buf.put_u32(u32::try_from(payload.len()).unwrap());
    buf.put_slice(payload);
    buf.freeze()
}

struct GrpcStreamBody {
    rx: mpsc::Receiver<Frame<Bytes>>,
}

impl Body for GrpcStreamBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(frame)) => std::task::Poll::Ready(Some(Ok(frame))),
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

async fn spawn_h2c_grpc_upstream() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let te_ok = req
                        .headers()
                        .get(http::header::TE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.eq_ignore_ascii_case("trailers"));
                    let path = req.uri().path().to_owned();
                    let body_bytes = req.into_body().collect().await.unwrap().to_bytes();

                    let (tx, rx) = mpsc::channel(8);
                    tokio::spawn(async move {
                        if !te_ok {
                            let mut trailers = HeaderMap::new();
                            trailers.insert("grpc-status", HeaderValue::from_static("3"));
                            trailers.insert(
                                "grpc-message",
                                HeaderValue::from_static("missing te trailers"),
                            );
                            let _ = tx.send(Frame::trailers(trailers)).await;
                            return;
                        }
                        if path == "/pkg.Echo/Stream" {
                            let _ = tx.send(Frame::data(grpc_frame(b"one"))).await;
                            let _ = tx.send(Frame::data(grpc_frame(b"two"))).await;
                        } else {
                            let _ = tx.send(Frame::data(body_bytes)).await;
                        }
                        let mut trailers = HeaderMap::new();
                        trailers.insert("grpc-status", HeaderValue::from_static("0"));
                        trailers.insert("grpc-message", HeaderValue::from_static("ok"));
                        let _ = tx.send(Frame::trailers(trailers)).await;
                    });

                    let mut resp = Response::new(GrpcStreamBody { rx });
                    resp.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/grpc"),
                    );
                    Ok::<_, Infallible>(resp)
                });
                let _ = http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    addr
}

async fn spawn_h2_gateway(yaml: &str) -> SocketAddr {
    portal_runtime::testing::keep_callsites_live();
    let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let forwarder = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap();
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));
    let app = portal_api::routes::router(
        gateway,
        Readiness::pinned(Verdict::Ready),
        64,
        Duration::from_secs(2),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = portal_runtime::http::serve_with_connect_protocol(
            portal_runtime::http::NoDelayListener::new(listener),
            app,
            std::future::pending(),
        )
        .await;
    });
    addr
}

#[tokio::test]
async fn unary_and_streaming_grpc_over_h2c_preserve_te_and_trailers() {
    let upstream = spawn_h2c_grpc_upstream().await;
    let yaml = format!(
        r#"
services:
  - name: grpc-svc
    url: h2c://{upstream}
rules:
  - name: grpc
    service: grpc-svc
    paths:
      - regex: "^/pkg\\.Echo/.*"
"#
    );
    let gw = spawn_h2_gateway(&yaml).await;

    let stream = TcpStream::connect(gw).await.unwrap();
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // Unary call
    let payload = grpc_frame(b"hello-grpc");
    let req = Request::post(format!("http://{gw}/pkg.Echo/Unary"))
        .header(http::header::CONTENT_TYPE, "application/grpc")
        .header(http::header::TE, "trailers")
        .body(Full::new(payload.clone()))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let collected = resp.into_body().collect().await.unwrap();
    let trailers = collected.trailers().expect("expected gRPC trailers");
    assert_eq!(trailers.get("grpc-status").unwrap(), "0");
    assert_eq!(trailers.get("grpc-message").unwrap(), "ok");
    assert_eq!(collected.to_bytes(), payload);

    // Server-streaming call
    let req2 = Request::post(format!("http://{gw}/pkg.Echo/Stream"))
        .header(http::header::CONTENT_TYPE, "application/grpc+proto")
        .header(http::header::TE, "trailers")
        .body(Full::new(grpc_frame(b"stream")))
        .unwrap();
    let resp2 = sender.send_request(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let collected2 = resp2.into_body().collect().await.unwrap();
    let trailers2 = collected2
        .trailers()
        .expect("expected gRPC stream trailers");
    assert_eq!(trailers2.get("grpc-status").unwrap(), "0");
    let mut expected = BytesMut::new();
    expected.extend_from_slice(&grpc_frame(b"one"));
    expected.extend_from_slice(&grpc_frame(b"two"));
    assert_eq!(collected2.to_bytes(), expected.freeze());
}

#[tokio::test]
async fn grpc_gateway_errors_map_to_trailers_only_200() {
    // Point at a closed port so HyperForwarder returns BadGateway.
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let yaml = format!(
        r#"
services:
  - name: dead-grpc
    url: grpc://{closed_addr}
rules:
  - name: dead
    service: dead-grpc
    paths:
      - exact: /pkg.Dead/Call
"#
    );
    let gw = spawn_h2_gateway(&yaml).await;

    let stream = TcpStream::connect(gw).await.unwrap();
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // Matched route -> dead upstream => 200 OK, grpc-status: 14, bounded grpc-message
    let req = Request::post(format!("http://{gw}/pkg.Dead/Call"))
        .header(http::header::CONTENT_TYPE, "application/grpc")
        .header(http::header::TE, "trailers")
        .body(Full::new(grpc_frame(b"ping")))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(http::header::CONTENT_TYPE).unwrap(),
        "application/grpc"
    );
    assert_eq!(resp.headers().get("grpc-status").unwrap(), "14");
    assert_eq!(resp.headers().get("grpc-message").unwrap(), "bad gateway");

    // Unmatched route => 200 OK, grpc-status: 12 (UNIMPLEMENTED)
    let req2 = Request::post(format!("http://{gw}/pkg.Unknown/Call"))
        .header(http::header::CONTENT_TYPE, "application/grpc")
        .header(http::header::TE, "trailers")
        .body(Full::new(grpc_frame(b"ping")))
        .unwrap();
    let resp2 = sender.send_request(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(resp2.headers().get("grpc-status").unwrap(), "12");
    assert_eq!(
        resp2.headers().get("grpc-message").unwrap(),
        "route not found"
    );
}

#[tokio::test]
async fn grpc_outer_timeout_layer_maps_to_trailers_only_deadline_exceeded() {
    portal_runtime::testing::keep_callsites_live();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hanging_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut accepted = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            accepted.push(stream);
        }
    });

    let yaml = format!(
        r#"
services:
  - name: slow-grpc
    url: h2c://{hanging_addr}
rules:
  - name: slow
    service: slow-grpc
    paths:
      - exact: /pkg.Slow/Call
"#
    );
    let cfg = YamlRouteConfigSource::parse_str(&yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let forwarder = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(5)).unwrap();
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));
    // Outer TimeoutLayer (40ms) fires before inner forwarder timeout (5s).
    let app = portal_api::routes::router(
        gateway,
        Readiness::pinned(Verdict::Ready),
        64,
        Duration::from_millis(40),
    );
    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = gw_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = portal_runtime::http::serve_with_connect_protocol(
            portal_runtime::http::NoDelayListener::new(gw_listener),
            app,
            std::future::pending(),
        )
        .await;
    });

    let stream = TcpStream::connect(gw).await.unwrap();
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::post(format!("http://{gw}/pkg.Slow/Call"))
        .header(http::header::CONTENT_TYPE, "application/grpc")
        .header(http::header::TE, "trailers")
        .body(Full::new(grpc_frame(b"ping")))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(http::header::CONTENT_TYPE).unwrap(),
        "application/grpc"
    );
    assert_eq!(resp.headers().get("grpc-status").unwrap(), "4");
    assert_eq!(
        resp.headers().get("grpc-message").unwrap(),
        "gateway timeout"
    );
}
