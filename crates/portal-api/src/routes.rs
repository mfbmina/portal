//! HTTP routes, proxy dispatch, and bounded error responses for `portal-api`.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{ALLOW, CONTENT_TYPE, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{BoxError, Json, Router};
use http_body_util::BodyExt;
use portal_adapters::http_forwarder::{BodyError, ForwardBody};
use portal_core::gateway::GatewayService;
use portal_core::gateway::model::{GatewayError, HttpMethod, IncomingRequest, UpgradeProtocol};
use portal_core::gateway::ports::GatewayDeps;
use portal_runtime::http_telemetry::{ErrorCause, HttpTelemetryLayer, RuleLabel};
use portal_runtime::readiness::Readiness;
use serde::Serialize;
use tower::ServiceBuilder;
use tower::limit::ConcurrencyLimitLayer;
use tower::load_shed::LoadShedLayer;
use tower_http::timeout::TimeoutLayer;

const OPENAPI_YAML: &str = include_str!("../openapi.yml");

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

/// Builds the full HTTP router: traced proxy fallback + `/openapi.yml` merged with unspanned probes.
pub fn router<D: GatewayDeps<ForwardBody> + 'static>(
    gateway: Arc<GatewayService<D>>,
    readiness: Readiness,
    max_concurrent_requests: usize,
    request_timeout: Duration,
) -> Router {
    router_with_telemetry(
        gateway,
        readiness,
        max_concurrent_requests,
        request_timeout,
        HttpTelemetryLayer::new(),
    )
}

/// Builds the full HTTP router using a caller-provided [`HttpTelemetryLayer`].
pub fn router_with_telemetry<D: GatewayDeps<ForwardBody> + 'static>(
    gateway: Arc<GatewayService<D>>,
    readiness: Readiness,
    max_concurrent_requests: usize,
    request_timeout: Duration,
    telemetry: HttpTelemetryLayer,
) -> Router {
    let protection_layers = ServiceBuilder::new()
        .layer(HandleErrorLayer::new(|_err: BoxError| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorBody {
                    error: "service_unavailable",
                }),
            )
        }))
        .layer(LoadShedLayer::new())
        .layer(ConcurrencyLimitLayer::new(max_concurrent_requests));

    let api = Router::new()
        .route("/openapi.yml", get(openapi_spec))
        .fallback(proxy_request::<D>)
        .with_state(gateway)
        // Concurrency shed + request timeout sit on the API routes only (never probes)
        // and inside HttpTelemetryLayer so rejected and timed-out requests are captured.
        .layer(protection_layers)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            request_timeout,
        ))
        .layer(axum::middleware::from_fn(map_grpc_outer_errors));

    api.merge(portal_runtime::probes::router(readiness))
        .layer(telemetry)
}

async fn openapi_spec() -> Response {
    let mut resp = (
        StatusCode::OK,
        [(CONTENT_TYPE, "application/yaml; charset=utf-8")],
        OPENAPI_YAML,
    )
        .into_response();
    resp.extensions_mut()
        .insert(RuleLabel(Cow::Borrowed("openapi")));
    resp
}

async fn proxy_request<D: GatewayDeps<ForwardBody> + 'static>(
    State(gateway): State<Arc<GatewayService<D>>>,
    mut req: Request,
) -> Response {
    let (method, requested_upgrade, on_upgrade) = if *req.method() == Method::CONNECT {
        let Some(raw_proto) =
            portal_adapters::http_forwarder::extract_extended_connect_protocol(&req)
        else {
            return error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", None);
        };
        let Ok(proto) = UpgradeProtocol::parse(raw_proto) else {
            return error_response(StatusCode::BAD_REQUEST, "bad_request", None);
        };
        let upgrade = portal_adapters::http_forwarder::extract_extended_connect_upgrade(&mut req);
        (HttpMethod::Get, Some(proto), upgrade)
    } else {
        let Some(method) = parse_http_method(req.method()) else {
            return error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", None);
        };
        let upgrade = portal_adapters::http_forwarder::extract_upgrade(&mut req);
        (method, None, upgrade)
    };

    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string())
        .or_else(|| {
            req.extensions()
                .get::<ConnectInfo<portal_runtime::http::PeerAddr>>()
                .map(|ConnectInfo(portal_runtime::http::PeerAddr(addr))| addr.ip().to_string())
        });

    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_owned();
    let raw_query = parts.uri.query().map(str::to_owned);
    let original_host = parts
        .headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            parts
                .uri
                .authority()
                .map(axum::http::uri::Authority::as_str)
        })
        .map(str::to_owned);
    let is_grpc = is_grpc_request(&parts.headers);
    let mut headers = Vec::with_capacity(parts.headers.len());
    for (k, v) in &parts.headers {
        if let Ok(s) = v.to_str() {
            headers.push((k.as_str().to_owned(), s.to_owned()));
        }
    }

    let incoming = IncomingRequest {
        path,
        raw_query,
        method,
        headers,
        client_ip: peer_ip,
        original_host,
        original_proto: Some("http".to_owned()),
        body: ForwardBody::with_upgrade(
            body.map_err(|err| Box::new(err) as BodyError)
                .boxed_unsync(),
            on_upgrade,
        ),
        requested_upgrade,
    };

    let outcome = gateway.forward_request_with_rule(incoming).await;
    let mut resp = match outcome.result {
        Ok(upstream) => build_client_response(upstream),
        Err(err) if is_grpc => map_grpc_gateway_error(err),
        Err(err) => map_gateway_error(err),
    };
    if let Some(rule_name) = outcome.rule_name {
        resp.extensions_mut()
            .insert(RuleLabel(Cow::Owned(rule_name)));
    }
    resp
}

fn parse_http_method(method: &Method) -> Option<HttpMethod> {
    match *method {
        Method::GET => Some(HttpMethod::Get),
        Method::POST => Some(HttpMethod::Post),
        Method::PUT => Some(HttpMethod::Put),
        Method::PATCH => Some(HttpMethod::Patch),
        Method::DELETE => Some(HttpMethod::Delete),
        Method::HEAD => Some(HttpMethod::Head),
        Method::OPTIONS => Some(HttpMethod::Options),
        _ => None,
    }
}

fn build_client_response(
    upstream: portal_core::gateway::model::UpstreamResponse<ForwardBody>,
) -> Response {
    let status = StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = Response::new(Body::new(upstream.body.body));
    *response.status_mut() = status;
    let out_headers = response.headers_mut();
    out_headers.reserve(upstream.headers.len());
    for (name, value) in upstream.headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            out_headers.append(hn, hv);
        }
    }
    response
}

const GRPC_PLUS_PREFIX: &str = "application/grpc+";

fn is_grpc_request(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            let media_type = ct.split(';').next().unwrap_or("").trim();
            media_type.eq_ignore_ascii_case("application/grpc")
                || media_type
                    .get(..GRPC_PLUS_PREFIX.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(GRPC_PLUS_PREFIX))
        })
}

async fn map_grpc_outer_errors(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let is_grpc = is_grpc_request(req.headers());
    let resp = next.run(req).await;
    if !is_grpc {
        return resp;
    }
    match resp.status() {
        StatusCode::SERVICE_UNAVAILABLE if !resp.headers().contains_key("grpc-status") => {
            map_grpc_gateway_error(GatewayError::ServiceUnavailable)
        }
        StatusCode::GATEWAY_TIMEOUT if !resp.headers().contains_key("grpc-status") => {
            map_grpc_gateway_error(GatewayError::GatewayTimeout)
        }
        _ => resp,
    }
}

fn map_grpc_gateway_error(err: GatewayError) -> Response {
    let (grpc_status, grpc_message, error_cause) = match err {
        GatewayError::BadRequest => ("3", "bad request", None),
        GatewayError::NotFound => ("12", "route not found", None),
        GatewayError::MethodNotAllowed { .. } => ("12", "method not allowed", None),
        GatewayError::BadGateway(cause) => ("14", "bad gateway", Some(cause)),
        GatewayError::GatewayTimeout => {
            ("4", "gateway timeout", Some("upstream_timeout".to_owned()))
        }
        GatewayError::ServiceUnavailable => (
            "14",
            "service unavailable",
            Some("concurrency_limit".to_owned()),
        ),
    };
    let mut resp = (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "application/grpc"),
            (HeaderName::from_static("grpc-status"), grpc_status),
            (HeaderName::from_static("grpc-message"), grpc_message),
        ],
        Body::empty(),
    )
        .into_response();
    if let Some(cause) = error_cause {
        resp.extensions_mut().insert(ErrorCause(cause));
    }
    resp
}

fn map_gateway_error(err: GatewayError) -> Response {
    match err {
        GatewayError::BadRequest => error_response(StatusCode::BAD_REQUEST, "bad_request", None),
        GatewayError::NotFound => error_response(StatusCode::NOT_FOUND, "route_not_found", None),
        GatewayError::MethodNotAllowed { allow } => {
            let allow_str = allow
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                Some(allow_str),
            )
        }
        GatewayError::BadGateway(cause) => {
            let mut resp = error_response(StatusCode::BAD_GATEWAY, "bad_gateway", None);
            resp.extensions_mut().insert(ErrorCause(cause));
            resp
        }
        GatewayError::GatewayTimeout => {
            let mut resp = error_response(StatusCode::GATEWAY_TIMEOUT, "gateway_timeout", None);
            resp.extensions_mut()
                .insert(ErrorCause("upstream_timeout".to_owned()));
            resp
        }
        GatewayError::ServiceUnavailable => {
            let mut resp =
                error_response(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", None);
            resp.extensions_mut()
                .insert(ErrorCause("concurrency_limit".to_owned()));
            resp
        }
    }
}

fn error_response(status: StatusCode, code: &'static str, allow: Option<String>) -> Response {
    let mut resp = (status, Json(ErrorBody { error: code })).into_response();
    if let Some(allow_header) = allow
        && let Ok(hv) = HeaderValue::from_str(&allow_header)
    {
        resp.headers_mut().insert(ALLOW, hv);
    }
    resp
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use bytes::Bytes;
    use http::Request;
    use http_body_util::Full;
    use portal_core::gateway::RoutingTable;
    use portal_core::gateway::model::{
        GatewayConfig, MethodPattern, PathPattern, RoutingRule, ServiceTarget, TargetOverride,
        UpstreamBaseUrl, UpstreamRequest, UpstreamResponse,
    };
    use portal_core::gateway::ports::UpstreamForwarder;
    use portal_runtime::readiness::Verdict;
    use tower::ServiceExt;

    use super::*;

    struct FakeForwarder {
        mode: Mutex<Result<(), GatewayError>>,
    }

    #[async_trait]
    impl UpstreamForwarder<ForwardBody> for FakeForwarder {
        async fn forward(
            &self,
            request: UpstreamRequest<ForwardBody>,
        ) -> Result<UpstreamResponse<ForwardBody>, GatewayError> {
            let mode = self.mode.lock().unwrap().clone();
            mode?;
            let body_bytes = request.body.body.collect().await.unwrap().to_bytes();
            let full = Full::new(body_bytes)
                .map_err(|never| match never {})
                .boxed_unsync();
            Ok(UpstreamResponse {
                status: 200,
                headers: vec![("x-matched-rule".into(), request.rule_name)],
                body: ForwardBody::new(full),
            })
        }
    }

    struct TestDeps {
        forwarder: FakeForwarder,
    }

    impl GatewayDeps<ForwardBody> for TestDeps {
        type Forwarder = FakeForwarder;
        fn forwarder(&self) -> &Self::Forwarder {
            &self.forwarder
        }
    }

    fn build_app(mode: Result<(), GatewayError>) -> Router {
        portal_runtime::testing::keep_callsites_live();
        let table = Arc::new(
            RoutingTable::compile(GatewayConfig {
                services: vec![ServiceTarget::single(
                    "users",
                    UpstreamBaseUrl::parse("http://127.0.0.1:9001").unwrap(),
                )],
                rules: vec![RoutingRule {
                    name: "users-get".into(),
                    priority: None,
                    hosts: vec![],
                    paths: vec![PathPattern::Exact("/v1/users".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    headers: BTreeMap::new(),
                    service: "users".into(),
                    target: TargetOverride::default(),
                    upgrades: None,
                    timeouts: portal_core::gateway::model::RuleTimeouts::default(),
                    grpc_web: None,
                }],
            })
            .unwrap(),
        );
        let svc = Arc::new(GatewayService::new(
            table,
            TestDeps {
                forwarder: FakeForwarder {
                    mode: Mutex::new(mode),
                },
            },
        ));
        router(
            svc,
            Readiness::pinned(Verdict::Ready),
            64,
            Duration::from_secs(5),
        )
    }

    #[tokio::test]
    async fn serves_openapi_yaml_and_probes() {
        let app = build_app(Ok(()));
        let spec = app
            .clone()
            .oneshot(Request::get("/openapi.yml").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(spec.status(), StatusCode::OK);

        let health = app
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dispatches_matched_route_and_maps_bounded_gateway_errors() {
        let ok_app = build_app(Ok(()));
        let resp = ok_app
            .clone()
            .oneshot(Request::get("/v1/users").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("x-matched-rule").unwrap(), "users-get");

        let not_found = ok_app
            .clone()
            .oneshot(Request::get("/missing").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

        let not_allowed = ok_app
            .oneshot(Request::post("/v1/users").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(not_allowed.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(not_allowed.headers().get(ALLOW).unwrap(), "GET");

        let bad_gw_app = build_app(Err(GatewayError::BadGateway(
            "internal ip 10.0.0.99 refused".into(),
        )));
        let bad_gw = bad_gw_app
            .oneshot(Request::get("/v1/users").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(bad_gw.status(), StatusCode::BAD_GATEWAY);
        let bytes = bad_gw.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, serde_json::json!({ "error": "bad_gateway" }));

        let timeout_app = build_app(Err(GatewayError::GatewayTimeout));
        let timeout = timeout_app
            .oneshot(Request::get("/v1/users").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn rejects_non_standard_http_method_with_405() {
        let app = build_app(Ok(()));
        let req = Request::builder()
            .method("TRACE")
            .uri("/v1/users")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn build_client_response_preserves_headers_and_body() {
        let body = Full::new(Bytes::from_static(b"ok"))
            .map_err(|never| match never {})
            .boxed_unsync();
        let resp = build_client_response(UpstreamResponse {
            status: 202,
            headers: vec![("x-custom".into(), "val".into())],
            body: body.into(),
        });
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(resp.headers().get("x-custom").unwrap(), "val");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"ok");
    }

    #[tokio::test]
    async fn falls_back_to_uri_authority_when_host_header_is_absent() {
        use portal_core::gateway::model::{HeaderValuePattern, HostPattern};

        portal_runtime::testing::keep_callsites_live();
        let mut headers = BTreeMap::new();
        headers.insert("foo".into(), HeaderValuePattern::Exact("bar".into()));

        let table = Arc::new(
            RoutingTable::compile(GatewayConfig {
                services: vec![ServiceTarget::single(
                    "users",
                    UpstreamBaseUrl::parse("http://127.0.0.1:9001").unwrap(),
                )],
                rules: vec![RoutingRule {
                    name: "google-users".into(),
                    priority: None,
                    hosts: vec![HostPattern::Exact("google.com".into())],
                    paths: vec![PathPattern::Exact("/legacy/users".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    headers,
                    service: "users".into(),
                    target: TargetOverride::default(),
                    upgrades: None,
                    timeouts: portal_core::gateway::model::RuleTimeouts::default(),
                    grpc_web: None,
                }],
            })
            .unwrap(),
        );
        let svc = Arc::new(GatewayService::new(
            table,
            TestDeps {
                forwarder: FakeForwarder {
                    mode: Mutex::new(Ok(())),
                },
            },
        ));
        let app = router(
            svc,
            Readiness::pinned(Verdict::Ready),
            64,
            Duration::from_secs(5),
        );

        let req = Request::builder()
            .method("GET")
            .uri("http://google.com:8080/legacy/users")
            .header("Foo", "bar")
            .extension(ConnectInfo(portal_runtime::http::PeerAddr(
                "198.51.100.77:54321".parse().unwrap(),
            )))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-matched-rule").unwrap(),
            "google-users"
        );
    }

    #[tokio::test]
    async fn rejects_plain_connect_and_unknown_extended_connect_protocol() {
        let app = build_app(Ok(()));

        let plain_connect = Request::builder()
            .method(Method::CONNECT)
            .uri("http://localhost/v1/users")
            .body(Body::empty())
            .unwrap();
        let resp1 = app.clone().oneshot(plain_connect).await.unwrap();
        assert_eq!(resp1.status(), StatusCode::METHOD_NOT_ALLOWED);

        let mut bad_proto = Request::builder()
            .method(Method::CONNECT)
            .uri("http://localhost/v1/users")
            .body(Body::empty())
            .unwrap();
        bad_proto
            .extensions_mut()
            .insert(hyper::ext::Protocol::from_static("h2c"));
        let resp2 = app.clone().oneshot(bad_proto).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn maps_grpc_requests_and_outer_shed_timeout_to_trailers_only() {
        let mut h = axum::http::HeaderMap::new();
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/grpc"));
        assert!(is_grpc_request(&h));
        h.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/grpc+proto; charset=utf-8"),
        );
        assert!(is_grpc_request(&h));
        h.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/grpc-web"),
        );
        assert!(!is_grpc_request(&h));

        for (err, expected_status, expected_msg) in [
            (GatewayError::BadRequest, "3", "bad request"),
            (GatewayError::NotFound, "12", "route not found"),
            (
                GatewayError::MethodNotAllowed {
                    allow: vec![HttpMethod::Post],
                },
                "12",
                "method not allowed",
            ),
            (
                GatewayError::BadGateway("dial failed".into()),
                "14",
                "bad gateway",
            ),
            (GatewayError::GatewayTimeout, "4", "gateway timeout"),
            (
                GatewayError::ServiceUnavailable,
                "14",
                "service unavailable",
            ),
        ] {
            let resp = map_grpc_gateway_error(err);
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers().get("grpc-status").unwrap(), expected_status);
            assert_eq!(resp.headers().get("grpc-message").unwrap(), expected_msg);
        }

        // Exercise outer 503 LoadShed / 504 TimeoutLayer mapping via middleware.
        let app_503 = Router::new()
            .fallback(|| async { StatusCode::SERVICE_UNAVAILABLE })
            .layer(axum::middleware::from_fn(map_grpc_outer_errors));
        let resp_503 = app_503
            .oneshot(
                Request::post("/pkg.Svc/Call")
                    .header(CONTENT_TYPE, "application/grpc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_503.status(), StatusCode::OK);
        assert_eq!(resp_503.headers().get("grpc-status").unwrap(), "14");

        let app_504 = Router::new()
            .fallback(|| async { StatusCode::GATEWAY_TIMEOUT })
            .layer(axum::middleware::from_fn(map_grpc_outer_errors));
        let resp_504 = app_504
            .oneshot(
                Request::post("/pkg.Svc/Call")
                    .header(CONTENT_TYPE, "application/grpc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_504.status(), StatusCode::OK);
        assert_eq!(resp_504.headers().get("grpc-status").unwrap(), "4");
    }
}
