//! End-to-end gRPC-Web and gRPC-Web-Text integration tests for `portal-api`.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame};
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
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

fn grpc_frame(payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + payload.len());
    buf.put_u8(0);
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
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(frame)) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct ChunkReqBody(VecDeque<Bytes>);

impl Body for ChunkReqBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(self.0.pop_front().map(|b| Ok(Frame::data(b))))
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
                    let path = req.uri().path().to_owned();
                    let ct = req
                        .headers()
                        .get(http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let te_trailers = req
                        .headers()
                        .get(http::header::TE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.eq_ignore_ascii_case("trailers"));
                    let body_bytes = match req.into_body().collect().await {
                        Ok(collected) => collected.to_bytes(),
                        Err(_) => {
                            let mut resp = Response::new(GrpcStreamBody {
                                rx: mpsc::channel(1).1,
                            });
                            *resp.status_mut() = StatusCode::BAD_REQUEST;
                            return Ok::<_, Infallible>(resp);
                        }
                    };

                    if path == "/pkg.Web/TrailersOnly" {
                        let mut resp = Response::new(GrpcStreamBody {
                            rx: mpsc::channel(1).1,
                        });
                        resp.headers_mut().insert(
                            http::header::CONTENT_TYPE,
                            HeaderValue::from_static("application/grpc"),
                        );
                        resp.headers_mut()
                            .insert("grpc-status", HeaderValue::from_static("7"));
                        resp.headers_mut()
                            .insert("grpc-message", HeaderValue::from_static("denied"));
                        return Ok::<_, Infallible>(resp);
                    }

                    let (tx, rx) = mpsc::channel(8);
                    tokio::spawn(async move {
                        if path == "/pkg.Web/Passthrough" {
                            let _ = tx.send(Frame::data(Bytes::from(ct))).await;
                            return;
                        }
                        if !te_trailers || !ct.starts_with("application/grpc") {
                            let mut trailers = HeaderMap::new();
                            trailers.insert("grpc-status", HeaderValue::from_static("3"));
                            trailers
                                .insert("grpc-message", HeaderValue::from_static("not translated"));
                            let _ = tx.send(Frame::trailers(trailers)).await;
                            return;
                        }
                        if path == "/pkg.Web/Stream" {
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

async fn spawn_gateway(yaml: &str) -> SocketAddr {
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
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    addr
}

fn decode_b64(input: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let val = |b: u8| -> u8 { TABLE.iter().position(|&c| c == b).unwrap() as u8 };
    let clean: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let mut out = Vec::new();
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0]);
        let b = val(chunk[1]);
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]);
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]);
                out.push((c << 6) | d);
            }
        }
    }
    out
}

fn encode_b64(input: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize]);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize]
        } else {
            b'='
        });
    }
    out
}

#[tokio::test]
async fn grpc_web_unary_and_streaming_translate_over_h2c_and_pack_0x80_trailers() {
    let upstream = spawn_h2c_grpc_upstream().await;
    let yaml = format!(
        r#"
services:
  - name: web-svc
    url: h2c://{upstream}
    grpc_web: true
rules:
  - name: web-stream
    service: web-svc
    paths:
      - exact: /pkg.Web/Stream
  - name: web-unary
    service: web-svc
    paths:
      - exact: /pkg.Web/Unary
"#
    );
    let gw = spawn_gateway(&yaml).await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();

    // Unary application/grpc-web+proto
    let payload = grpc_frame(b"web-hi");
    let req = Request::post(format!("http://{gw}/pkg.Web/Unary"))
        .header(http::header::CONTENT_TYPE, "application/grpc-web+proto")
        .body(Full::new(payload.clone()))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(http::header::CONTENT_TYPE).unwrap(),
        "application/grpc-web+proto"
    );
    assert!(resp.headers().get(http::header::CONTENT_LENGTH).is_none());
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..payload.len()], &payload[..]);
    assert_eq!(body[payload.len()], 0x80);
    let trailer_str = std::str::from_utf8(&body[payload.len() + 5..]).unwrap();
    assert!(trailer_str.contains("grpc-status:0\r\n"));

    // Server-streaming application/grpc-web
    let req2 = Request::post(format!("http://{gw}/pkg.Web/Stream"))
        .header(http::header::CONTENT_TYPE, "application/grpc-web")
        .body(Full::new(grpc_frame(b"go")))
        .unwrap();
    let resp2 = client.request(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let body2 = resp2.into_body().collect().await.unwrap().to_bytes();
    let f1 = grpc_frame(b"one");
    let f2 = grpc_frame(b"two");
    let mut expected = BytesMut::new();
    expected.extend_from_slice(&f1);
    expected.extend_from_slice(&f2);
    assert_eq!(&body2[..expected.len()], &expected[..]);
    assert_eq!(body2[expected.len()], 0x80);
}

#[tokio::test]
async fn grpc_web_text_streams_base64_and_rejects_malformed_with_400() {
    let upstream = spawn_h2c_grpc_upstream().await;
    let yaml = format!(
        r#"
services:
  - name: web-svc
    url: h2c://{upstream}
    grpc_web: true
rules:
  - name: web-unary
    service: web-svc
    paths:
      - exact: /pkg.Web/Unary
"#
    );
    let gw = spawn_gateway(&yaml).await;

    // Split base64 across arbitrary 3-byte and 5-byte chunks.
    let bin = grpc_frame(b"text-mode-payload");
    let b64 = encode_b64(&bin);
    let chunks: VecDeque<Bytes> = b64.chunks(3).map(Bytes::copy_from_slice).collect();
    let client = Client::builder(TokioExecutor::new()).build_http::<ChunkReqBody>();
    let req = Request::post(format!("http://{gw}/pkg.Web/Unary"))
        .header(
            http::header::CONTENT_TYPE,
            "application/grpc-web-text+proto",
        )
        .body(ChunkReqBody(chunks))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(http::header::CONTENT_TYPE).unwrap(),
        "application/grpc-web-text+proto"
    );
    let encoded_resp = resp.into_body().collect().await.unwrap().to_bytes();
    let decoded_resp = decode_b64(&encoded_resp);
    assert_eq!(&decoded_resp[..bin.len()], &bin[..]);
    assert_eq!(decoded_resp[bin.len()], 0x80);
    assert!(
        std::str::from_utf8(&decoded_resp[bin.len() + 5..])
            .unwrap()
            .contains("grpc-status:0\r\n")
    );

    // Malformed base64 -> 400 Bad Request
    let client2 = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let bad_req = Request::post(format!("http://{gw}/pkg.Web/Unary"))
        .header(http::header::CONTENT_TYPE, "application/grpc-web-text")
        .body(Full::new(Bytes::from_static(b"not!valid!b64")))
        .unwrap();
    let bad_resp = client2.request(bad_req).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn grpc_web_trailers_only_packs_into_0x80_frame_and_disabled_passes_through() {
    let upstream = spawn_h2c_grpc_upstream().await;
    let yaml = format!(
        r#"
services:
  - name: web-svc
    url: h2c://{upstream}
    grpc_web: true
rules:
  - name: trailers-only
    service: web-svc
    paths:
      - exact: /pkg.Web/TrailersOnly
  - name: disabled
    service: web-svc
    paths:
      - exact: /pkg.Web/Passthrough
    grpc_web: false
"#
    );
    let gw = spawn_gateway(&yaml).await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();

    // Trailers-Only -> 0x80 frame
    let req = Request::post(format!("http://{gw}/pkg.Web/TrailersOnly"))
        .header(http::header::CONTENT_TYPE, "application/grpc-web")
        .body(Full::new(grpc_frame(b"x")))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("grpc-status").is_none());
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body[0], 0x80);
    let trailer_str = std::str::from_utf8(&body[5..]).unwrap();
    assert!(trailer_str.contains("grpc-status:7\r\n"));
    assert!(trailer_str.contains("grpc-message:denied\r\n"));

    // Disabled rule (grpc_web: false) -> content-type NOT rewritten
    let req2 = Request::post(format!("http://{gw}/pkg.Web/Passthrough"))
        .header(http::header::CONTENT_TYPE, "application/grpc-web")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp2 = client.request(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let ct_seen = resp2.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&ct_seen[..], b"application/grpc-web");
}
