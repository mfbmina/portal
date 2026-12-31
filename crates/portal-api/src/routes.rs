//! HTTP routes and bounded error responses for `portal-api`.

use std::time::Duration;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use portal_runtime::readiness::Readiness;
use serde::Serialize;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

const OPENAPI_YAML: &str = include_str!("../openapi.yml");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

/// Builds the full HTTP router: traced gateway routes merged with unspanned probes.
pub fn router(readiness: Readiness) -> Router {
    let api = Router::new()
        .route("/openapi.yml", get(openapi_spec))
        .fallback(route_not_found)
        // Timeout sits inside the observability layer so timed-out requests
        // are still recorded in traces and logs (ARCHITECTURE.md § Telemetry).
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .layer(TraceLayer::new_for_http());

    api.merge(portal_runtime::probes::router(readiness))
}

async fn openapi_spec() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/yaml; charset=utf-8")],
        OPENAPI_YAML,
    )
}

async fn route_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorBody {
            error: "route_not_found",
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use http::Request;
    use http_body_util::BodyExt;
    use portal_runtime::readiness::Verdict;
    use tower::ServiceExt;

    use super::*;

    fn build_app() -> Router {
        portal_runtime::testing::keep_callsites_live();
        router(Readiness::pinned(Verdict::Ready))
    }

    #[tokio::test]
    async fn serves_openapi_yaml_spec() {
        let app = build_app();
        let resp = app
            .oneshot(Request::get("/openapi.yml").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("openapi: 3.1.0"));
    }

    #[tokio::test]
    async fn returns_404_with_bounded_body_for_unmatched_routes() {
        let app = build_app();
        let resp = app
            .oneshot(Request::get("/resources").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, serde_json::json!({ "error": "route_not_found" }));
    }

    #[tokio::test]
    async fn serves_healthz_and_readyz_probes() {
        let app = build_app();

        let health = app
            .clone()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let ready = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::OK);
    }
}
