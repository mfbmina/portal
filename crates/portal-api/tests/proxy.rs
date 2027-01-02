//! End-to-end concurrent HTTP reverse-proxy integration tests for `portal-api`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::any;
use http_body_util::BodyExt;
use portal_adapters::http_forwarder::{ForwardBody, HyperForwarder};
use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::gateway::ports::{GatewayDeps, UpstreamForwarder};
use portal_core::gateway::{GatewayService, RoutingTable};
use portal_runtime::readiness::{Readiness, Verdict};
use tokio::net::TcpListener;

struct TestDeps {
    forwarder: HyperForwarder,
}

impl GatewayDeps<ForwardBody> for TestDeps {
    type Forwarder = HyperForwarder;

    fn forwarder(&self) -> &Self::Forwarder {
        &self.forwarder
    }
}

async fn spawn_upstream(
    name: &'static str,
    counter: Arc<AtomicUsize>,
    delay: Duration,
) -> SocketAddr {
    let app = Router::new().fallback(any(move |req: Request| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::Relaxed);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let method = req.method().as_str().to_owned();
            let uri = req.uri().to_string();
            let xff = req
                .headers()
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&body_bytes);
            (
                StatusCode::OK,
                [("x-backend", name)],
                format!("{name}:{method}:{uri}:xff={xff}:body={body}"),
            )
                .into_response()
        }
    }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn spawn_gateway(
    yaml: &str,
    upstream_timeout: Duration,
    max_concurrent: usize,
) -> SocketAddr {
    portal_runtime::testing::keep_callsites_live();
    let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
    let table = Arc::new(RoutingTable::compile(cfg).unwrap());
    let forwarder = HyperForwarder::new(Duration::from_secs(1), upstream_timeout).unwrap();
    let gateway = Arc::new(GatewayService::new(table, TestDeps { forwarder }));
    let app = portal_api::routes::router(
        gateway,
        Readiness::pinned(Verdict::Ready),
        max_concurrent,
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

#[tokio::test]
async fn proxies_concurrent_requests_across_upstreams_with_overrides_and_wildcards() {
    let foo_hits = Arc::new(AtomicUsize::new(0));
    let users_hits = Arc::new(AtomicUsize::new(0));
    let foo_addr = spawn_upstream("foo", foo_hits.clone(), Duration::ZERO).await;
    let users_addr = spawn_upstream("users", users_hits.clone(), Duration::ZERO).await;

    let yaml = format!(
        r#"
services:
  - name: foo
    url: http://{foo_addr}
  - name: users
    url: http://{users_addr}
rules:
  - name: legacy-redirect
    paths:
      - exact: "/legacy"
    methods: ["GET"]
    service: users
    target:
      method: "POST"
      path: "/v2/users"
  - name: catch-all
    service: foo
"#
    );

    let gw_addr = spawn_gateway(&yaml, Duration::from_secs(2), 64).await;
    let forwarder = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap();

    let mut handles = Vec::new();
    for i in 0..32_usize {
        let fwd = forwarder.clone();
        handles.push(tokio::spawn(async move {
            let (path, method) = if i % 2 == 0 {
                ("/legacy", portal_core::gateway::model::HttpMethod::Get)
            } else {
                ("/items", portal_core::gateway::model::HttpMethod::Put)
            };
            let resp = fwd
                .forward(portal_core::gateway::model::UpstreamRequest {
                    rule_name: "client".into(),
                    service_name: "gw".into(),
                    method,
                    upstream_base_url: portal_core::gateway::model::UpstreamBaseUrl::parse(
                        &format!("http://{gw_addr}"),
                    )
                    .unwrap(),
                    upstream_path: path.into(),
                    raw_query: Some(format!("id={i}")),
                    headers: vec![],
                    client_ip: None,
                    original_host: None,
                    original_proto: None,
                    body: http_body_util::Full::new(bytes::Bytes::from(format!("p{i}")))
                        .map_err(|never| match never {})
                        .boxed_unsync(),
                    allowed_upgrades: vec![],
                    requested_upgrade: None,
                    timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                    grpc_web: false,
                })
                .await
                .unwrap();
            let status = resp.status;
            let text =
                String::from_utf8(resp.body.collect().await.unwrap().to_bytes().to_vec()).unwrap();
            (i, status, text)
        }));
    }

    for h in handles {
        let (i, status, text) = h.await.unwrap();
        assert_eq!(status, 200);
        if i % 2 == 0 {
            assert!(
                text.starts_with(&format!(
                    "users:POST:/v2/users?id={i}:xff=127.0.0.1:body=p{i}"
                )),
                "unexpected response for {i}: {text}"
            );
        } else {
            assert!(
                text.starts_with(&format!("foo:PUT:/items?id={i}:xff=127.0.0.1:body=p{i}")),
                "unexpected response for {i}: {text}"
            );
        }
    }

    assert_eq!(users_hits.load(Ordering::Relaxed), 16);
    assert_eq!(foo_hits.load(Ordering::Relaxed), 16);
}

#[tokio::test]
async fn sheds_excess_concurrency_with_503_and_times_out_slow_upstream_with_504() {
    let slow_hits = Arc::new(AtomicUsize::new(0));
    let slow_addr = spawn_upstream("slow", slow_hits, Duration::from_millis(250)).await;

    let yaml = format!(
        r#"
services:
  - name: slow
    url: http://{slow_addr}
rules:
  - name: all
    service: slow
"#
    );

    // Concurrency limit = 1 so the 2nd concurrent request immediately gets 503.
    let gw_addr = spawn_gateway(&yaml, Duration::from_millis(80), 1).await;
    let fwd = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap();

    let send_one = |fwd: HyperForwarder| {
        tokio::spawn(async move {
            fwd.forward(portal_core::gateway::model::UpstreamRequest {
                rule_name: "c".into(),
                service_name: "gw".into(),
                method: portal_core::gateway::model::HttpMethod::Get,
                upstream_base_url: portal_core::gateway::model::UpstreamBaseUrl::parse(&format!(
                    "http://{gw_addr}"
                ))
                .unwrap(),
                upstream_path: "/slow".into(),
                raw_query: None,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: http_body_util::Full::new(bytes::Bytes::new())
                    .map_err(|never| match never {})
                    .boxed_unsync(),
                allowed_upgrades: vec![],
                requested_upgrade: None,
                timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
                grpc_web: false,
            })
            .await
            .unwrap()
            .status
        })
    };

    let h1 = send_one(fwd.clone());
    tokio::time::sleep(Duration::from_millis(15)).await;
    let h2 = send_one(fwd);

    let (s1, s2) = tokio::join!(h1, h2);
    let mut statuses = [s1.unwrap(), s2.unwrap()];
    statuses.sort_unstable();
    assert_eq!(statuses, [503, 504]);
}

#[tokio::test]
async fn routes_by_host_and_case_insensitive_headers_in_declaration_order() {
    let users_v2_hits = Arc::new(AtomicUsize::new(0));
    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let users_v2_addr = spawn_upstream("users-v2", users_v2_hits.clone(), Duration::ZERO).await;
    let fallback_addr = spawn_upstream("fallback", fallback_hits.clone(), Duration::ZERO).await;

    let yaml = format!(
        r#"
services:
  - name: users-v2
    url: http://{users_v2_addr}
  - name: fallback
    url: http://{fallback_addr}
rules:
  - name: legacy-users-search
    paths:
      - exact: /legacy/users
    hosts:
      - exact: google.com
    methods: [GET]
    headers:
      foo:
        exact: bar
    service: users-v2
    target:
      method: POST
      path: /v2/users/search
  - name: catch-all
    service: fallback
"#
    );

    let gw_addr = spawn_gateway(&yaml, Duration::from_secs(2), 64).await;

    let send = |host: &str, hdr_name: &str, hdr_val: &str| {
        let host = host.to_owned();
        let hdr_name = hdr_name.to_owned();
        let hdr_val = hdr_val.to_owned();
        async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
            let raw_req = format!(
                "GET /legacy/users HTTP/1.1\r\nHost: {host}\r\n{hdr_name}: {hdr_val}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(raw_req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).await.unwrap();
            resp
        }
    };

    // Matches host (port ignored) + path + method + case-insensitive header name.
    let matched_resp = send("GOOGLE.COM:8080", "FOO", "bar").await;
    assert!(
        matched_resp.starts_with("HTTP/1.1 200 OK\r\n")
            && matched_resp.contains("users-v2:POST:/v2/users/search:"),
        "unexpected response: {matched_resp}"
    );

    // Mismatched header falls through to catch-all rule.
    let missed_resp = send("google.com", "foo", "wrong").await;
    assert!(
        missed_resp.starts_with("HTTP/1.1 200 OK\r\n")
            && missed_resp.contains("fallback:GET:/legacy/users:"),
        "unexpected response: {missed_resp}"
    );

    assert_eq!(users_v2_hits.load(Ordering::Relaxed), 1);
    assert_eq!(fallback_hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn proxies_regex_hosts_paths_headers_with_capture_rewrite() {
    let api_hits = Arc::new(AtomicUsize::new(0));
    let api_addr = spawn_upstream("api", api_hits.clone(), Duration::ZERO).await;

    let yaml = format!(
        r#"
services:
  - name: api
    url: http://{api_addr}
rules:
  - name: users-v1-to-v2
    hosts:
      - regex: "api-[0-9]+\\.example\\.com"
    paths:
      - regex: "/v1/users/([0-9]+)"
    methods: [GET]
    headers:
      x-ver:
        regex: "202[5-7]-[0-9]{{2}}"
    service: api
    target:
      path: "/v2/users/$1"
"#
    );

    let gw_addr = spawn_gateway(&yaml, Duration::from_secs(2), 64).await;

    let send = |path: &str, host: &str, hdr_val: &str| {
        let path = path.to_owned();
        let host = host.to_owned();
        let hdr_val = hdr_val.to_owned();
        async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
            let raw_req = format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nx-ver: {hdr_val}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(raw_req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).await.unwrap();
            resp
        }
    };

    let ok_resp = send(
        "/v1/users/42?active=true",
        "api-9.example.com:8443",
        "2027-01",
    )
    .await;
    assert!(
        ok_resp.starts_with("HTTP/1.1 200 OK\r\n")
            && ok_resp.contains("api:GET:/v2/users/42?active=true:"),
        "unexpected response: {ok_resp}"
    );

    // Partial path match must be rejected by auto-anchoring.
    let miss_resp = send("/v1/users/42/extra", "api-9.example.com", "2027-01").await;
    assert!(
        miss_resp.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "expected 404, got: {miss_resp}"
    );
    assert_eq!(api_hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn distributes_weighted_round_robin_and_avoids_slow_least_requests_upstream() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Empty};
    use portal_core::gateway::model::{HttpMethod, UpstreamBaseUrl};
    use portal_core::gateway::ports::UpstreamForwarder;

    async fn send_get(fwd: &HyperForwarder, gw_addr: std::net::SocketAddr, path: &str) -> u16 {
        fwd.forward(portal_core::gateway::model::UpstreamRequest {
            rule_name: "test".into(),
            service_name: "gw".into(),
            method: HttpMethod::Get,
            upstream_base_url: UpstreamBaseUrl::parse(&format!("http://{gw_addr}")).unwrap(),
            upstream_path: path.into(),
            raw_query: None,
            headers: vec![],
            client_ip: None,
            original_host: None,
            original_proto: None,
            body: Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed_unsync(),
            allowed_upgrades: vec![],
            requested_upgrade: None,
            timeouts: portal_core::gateway::model::ResolvedTimeouts::default(),
            grpc_web: false,
        })
        .await
        .unwrap()
        .status
    }

    let rr_a_hits = Arc::new(AtomicUsize::new(0));
    let rr_b_hits = Arc::new(AtomicUsize::new(0));
    let rr_a_addr = spawn_upstream("rr-a", rr_a_hits.clone(), Duration::ZERO).await;
    let rr_b_addr = spawn_upstream("rr-b", rr_b_hits.clone(), Duration::ZERO).await;

    let lr_fast_hits = Arc::new(AtomicUsize::new(0));
    let lr_slow_hits = Arc::new(AtomicUsize::new(0));
    let lr_fast_addr = spawn_upstream("lr-fast", lr_fast_hits.clone(), Duration::ZERO).await;
    let lr_slow_addr =
        spawn_upstream("lr-slow", lr_slow_hits.clone(), Duration::from_millis(120)).await;

    let yaml = format!(
        r#"
services:
  - name: rr-svc
    balancer: round_robin
    targets:
      - url: http://{rr_a_addr}
        weight: 200
      - url: http://{rr_b_addr}
        weight: 100
  - name: lr-svc
    balancer: least_requests
    targets:
      - url: http://{lr_fast_addr}
        weight: 100
      - url: http://{lr_slow_addr}
        weight: 100
rules:
  - name: rr-route
    paths:
      - exact: /rr
    service: rr-svc
  - name: lr-route
    paths:
      - exact: /lr
    service: lr-svc
"#
    );

    let gw_addr = spawn_gateway(&yaml, Duration::from_secs(2), 64).await;
    let fwd = HyperForwarder::new(Duration::from_secs(1), Duration::from_secs(2)).unwrap();

    // 9 sequential requests to /rr with weights 200:100 -> 6 to rr-a, 3 to rr-b.
    for _ in 0..9 {
        assert_eq!(send_get(&fwd, gw_addr, "/rr").await, 200);
    }
    assert_eq!(rr_a_hits.load(Ordering::Relaxed), 6);
    assert_eq!(rr_b_hits.load(Ordering::Relaxed), 3);

    // Saturate the slow upstream with an initial pair of concurrent requests, then
    // send 6 more requests once the fast upstream has drained while the slow one is still busy.
    let mut initial = Vec::with_capacity(2);
    for _ in 0..2 {
        let fwd = fwd.clone();
        initial.push(tokio::spawn(
            async move { send_get(&fwd, gw_addr, "/lr").await },
        ));
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    for _ in 0..6 {
        assert_eq!(send_get(&fwd, gw_addr, "/lr").await, 200);
    }
    for h in initial {
        assert_eq!(h.await.unwrap(), 200);
    }
    assert_eq!(lr_slow_hits.load(Ordering::Relaxed), 1);
    assert_eq!(lr_fast_hits.load(Ordering::Relaxed), 7);
}
