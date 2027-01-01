//! End-to-end HTTP/1.1 WebSocket (`101 Switching Protocols`) integration tests for `portal-api`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use portal_adapters::http_forwarder::{ForwardBody, HyperForwarder};
use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::gateway::ports::GatewayDeps;
use portal_core::gateway::{GatewayService, RoutingTable};
use portal_runtime::readiness::{Readiness, Verdict};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct TestDeps {
    forwarder: HyperForwarder,
}

impl GatewayDeps<ForwardBody> for TestDeps {
    type Forwarder = HyperForwarder;

    fn forwarder(&self) -> &Self::Forwarder {
        &self.forwarder
    }
}

async fn spawn_ws_upstream(accept_upgrade: bool, reject_status: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let mut req_bytes = Vec::new();
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req_bytes.extend_from_slice(&buf[..n]);
                    if req_bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&req_bytes).to_ascii_lowercase();
                let has_ws_upgrade = req_str.contains("connection: upgrade")
                    && req_str.contains("upgrade: websocket");

                if accept_upgrade && has_ws_upgrade {
                    let resp = "HTTP/1.1 101 Switching Protocols\r\n\
                                Connection: Upgrade\r\n\
                                Upgrade: websocket\r\n\
                                Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut echo_buf = [0_u8; 1024];
                    while let Ok(n) = stream.read(&mut echo_buf).await {
                        if n == 0 || stream.write_all(&echo_buf[..n]).await.is_err() {
                            break;
                        }
                    }
                } else {
                    let resp = format!(
                        "HTTP/1.1 {reject_status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    addr
}

async fn spawn_gateway(yaml: &str) -> SocketAddr {
    spawn_gateway_with_upgrade_cfg(yaml, Duration::from_secs(60), 64)
        .await
        .0
}

async fn send_upgrade_handshake(addr: SocketAddr, path: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "connection closed before HTTP response headers");
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let headers = String::from_utf8_lossy(&raw).into_owned();
    (stream, headers)
}

#[tokio::test]
async fn upgrades_websocket_and_proxies_bidirectional_messages() {
    let upstream = spawn_ws_upstream(true, "400 Bad Request").await;
    let yaml = format!(
        r#"
services:
  - name: ws-svc
    url: http://{upstream}
    upgrades: [websocket]
rules:
  - name: ws-rule
    paths:
      - exact: /ws
    service: ws-svc
"#
    );
    let gw = spawn_gateway(&yaml).await;
    let (mut stream, headers) = send_upgrade_handshake(gw, "/ws").await;
    assert!(
        headers.starts_with("HTTP/1.1 101 Switching Protocols"),
        "expected 101 response, got: {headers}"
    );

    stream.write_all(b"ping-from-client").await.unwrap();
    let mut reply = [0_u8; 32];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply[..n], b"ping-from-client");
}

#[tokio::test]
async fn upstream_rejection_returns_exact_status_without_101() {
    let upstream = spawn_ws_upstream(false, "403 Forbidden").await;
    let yaml = format!(
        r#"
services:
  - name: ws-svc
    url: http://{upstream}
    upgrades: [websocket]
rules:
  - name: ws-rule
    paths:
      - exact: /ws
    service: ws-svc
"#
    );
    let gw = spawn_gateway(&yaml).await;
    let (_stream, headers) = send_upgrade_handshake(gw, "/ws").await;
    assert!(
        headers.starts_with("HTTP/1.1 403 Forbidden"),
        "expected 403 Forbidden, got: {headers}"
    );
}

#[tokio::test]
async fn unauthorized_rule_does_not_forward_upgrade() {
    let upstream = spawn_ws_upstream(true, "426 Upgrade Required").await;
    let yaml = format!(
        r#"
services:
  - name: ws-svc
    url: http://{upstream}
    upgrades: [websocket]
rules:
  - name: no-ws
    paths:
      - exact: /rest
    upgrades: []
    service: ws-svc
"#
    );
    let gw = spawn_gateway(&yaml).await;
    let (_stream, headers) = send_upgrade_handshake(gw, "/rest").await;
    assert!(
        headers.starts_with("HTTP/1.1 426 Upgrade Required"),
        "expected 426 Upgrade Required, got: {headers}"
    );
}

async fn spawn_gateway_with_upgrade_cfg(
    yaml: &str,
    idle_timeout: Duration,
    max_upgrades: usize,
) -> (SocketAddr, tokio::sync::watch::Sender<bool>) {
    portal_runtime::testing::keep_callsites_live();
    let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let forwarder = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2))
        .unwrap()
        .with_upgrade_config(idle_timeout, max_upgrades, stop_rx);
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));
    let app = portal_api::routes::router(
        gateway,
        Readiness::pinned(Verdict::Ready),
        64,
        Duration::from_secs(5),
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
    (addr, stop_tx)
}

#[tokio::test]
async fn sheds_excess_upgrades_with_503() {
    let upstream = spawn_ws_upstream(true, "400 Bad Request").await;
    let yaml = format!(
        "services:\n  - name: ws\n    url: http://{upstream}\n    upgrades: [websocket]\nrules:\n  - name: r\n    paths: [{{ exact: /ws }}]\n    service: ws\n"
    );
    let (gw, _stop_tx) = spawn_gateway_with_upgrade_cfg(&yaml, Duration::from_secs(10), 1).await;

    let (mut first, headers1) = send_upgrade_handshake(gw, "/ws").await;
    assert!(headers1.starts_with("HTTP/1.1 101 Switching Protocols"));
    first.write_all(b"keep-open").await.unwrap();

    let (_second, headers2) = send_upgrade_handshake(gw, "/ws").await;
    assert!(
        headers2.starts_with("HTTP/1.1 503 Service Unavailable"),
        "expected 503 when max_concurrent_upgrades=1, got: {headers2}"
    );
}

#[tokio::test]
async fn closes_idle_tunnel_after_upgrade_idle_timeout() {
    let upstream = spawn_ws_upstream(true, "400 Bad Request").await;
    let yaml = format!(
        "services:\n  - name: ws\n    url: http://{upstream}\n    upgrades: [websocket]\nrules:\n  - name: r\n    paths: [{{ exact: /ws }}]\n    service: ws\n"
    );
    let (gw, _stop_tx) = spawn_gateway_with_upgrade_cfg(&yaml, Duration::from_millis(80), 8).await;

    let (mut stream, headers) = send_upgrade_handshake(gw, "/ws").await;
    assert!(headers.starts_with("HTTP/1.1 101 Switching Protocols"));

    let mut buf = [0_u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("idle tunnel should close promptly")
        .unwrap();
    assert_eq!(n, 0, "expected EOF after idle timeout");
}

#[tokio::test]
async fn shutdown_signal_closes_active_tunnels() {
    let upstream = spawn_ws_upstream(true, "400 Bad Request").await;
    let yaml = format!(
        "services:\n  - name: ws\n    url: http://{upstream}\n    upgrades: [websocket]\nrules:\n  - name: r\n    paths: [{{ exact: /ws }}]\n    service: ws\n"
    );
    let (gw, stop_tx) = spawn_gateway_with_upgrade_cfg(&yaml, Duration::from_secs(30), 8).await;

    let (mut stream, headers) = send_upgrade_handshake(gw, "/ws").await;
    assert!(headers.starts_with("HTTP/1.1 101 Switching Protocols"));

    let _ = stop_tx.send(true);
    let mut buf = [0_u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("tunnel should close on shutdown signal")
        .unwrap();
    assert_eq!(n, 0, "expected EOF on shutdown");
}

#[tokio::test]
async fn rejects_mixed_upgrade_headers_without_tunneling() {
    let upstream = spawn_ws_upstream(true, "426 Upgrade Required").await;
    let yaml = format!(
        "services:\n  - name: ws\n    url: http://{upstream}\n    upgrades: [websocket]\nrules:\n  - name: r\n    paths: [{{ exact: /ws }}]\n    service: ws\n"
    );
    let gw = spawn_gateway(&yaml).await;

    let mut stream = TcpStream::connect(gw).await.unwrap();
    let req = "GET /ws HTTP/1.1\r\n\
               Host: localhost\r\n\
               Connection: Upgrade\r\n\
               Upgrade: websocket\r\n\
               Upgrade: h2c\r\n\
               Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\
               Sec-WebSocket-Version: 13\r\n\r\n";
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut buf = [0_u8; 4096];
    let n = stream.read(&mut buf).await.unwrap();
    let headers = String::from_utf8_lossy(&buf[..n]);
    assert!(
        headers.starts_with("HTTP/1.1 426 Upgrade Required"),
        "mixed upgrade headers must not pass through as upgrade, got: {headers}"
    );
}

#[tokio::test]
async fn h2_extended_connect_upgrades_websocket_to_http1_upstream() {
    use http_body_util::BodyExt as _;

    let upstream = spawn_ws_upstream(true, "400 Bad Request").await;
    let yaml = format!(
        "services:\n  - name: ws\n    url: http://{upstream}\n    upgrades: [websocket]\nrules:\n  - name: r\n    paths: [{{ exact: /ws }}]\n    methods: [GET]\n    service: ws\n"
    );
    let gw = spawn_gateway(&yaml).await;

    let stream = TcpStream::connect(gw).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(stream),
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri("http://localhost/ws")
        .body(
            http_body_util::Empty::<bytes::Bytes>::new()
                .map_err(|n| match n {})
                .boxed_unsync(),
        )
        .unwrap();
    req.extensions_mut()
        .insert(hyper::ext::Protocol::from_static("websocket"));

    let mut resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), http::StatusCode::OK);

    let upgraded = hyper::upgrade::on(&mut resp).await.unwrap();
    let mut io = hyper_util::rt::TokioIo::new(upgraded);
    io.write_all(b"ping-from-h2").await.unwrap();

    let mut buf = [0_u8; 32];
    let n = tokio::time::timeout(Duration::from_secs(2), io.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"ping-from-h2");
}

#[tokio::test]
async fn h2_plain_connect_and_unauthorized_extended_connect_are_rejected() {
    use http_body_util::BodyExt as _;

    let upstream = spawn_ws_upstream(true, "400 Bad Request").await;
    let yaml = format!(
        "services:\n  - name: ws\n    url: http://{upstream}\nrules:\n  - name: no-ws\n    paths: [{{ exact: /rest }}]\n    service: ws\n"
    );
    let gw = spawn_gateway(&yaml).await;

    let stream = TcpStream::connect(gw).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(stream),
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // 1. Plain CONNECT without :protocol must be rejected with 405 Method Not Allowed.
    let plain_req = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri("http://localhost/rest")
        .body(
            http_body_util::Empty::<bytes::Bytes>::new()
                .map_err(|n| match n {})
                .boxed_unsync(),
        )
        .unwrap();
    let plain_resp = sender.send_request(plain_req).await.unwrap();
    assert_eq!(plain_resp.status(), http::StatusCode::METHOD_NOT_ALLOWED);

    // 2. Extended CONNECT on a rule without upgrades must be rejected with 426 Upgrade Required.
    let mut ext_req = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri("http://localhost/rest")
        .body(
            http_body_util::Empty::<bytes::Bytes>::new()
                .map_err(|n| match n {})
                .boxed_unsync(),
        )
        .unwrap();
    ext_req
        .extensions_mut()
        .insert(hyper::ext::Protocol::from_static("websocket"));
    let ext_resp = sender.send_request(ext_req).await.unwrap();
    assert_eq!(ext_resp.status(), http::StatusCode::UPGRADE_REQUIRED);
}
