//! Unspanned `/healthz` and `/readyz` probe routes shared by every binary.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::readiness::{Readiness, Verdict};

#[derive(Serialize)]
struct HealthyBody {
    status: &'static str,
}

#[derive(Serialize)]
struct NotReadyBody {
    status: &'static str,
    error: &'static str,
}

/// Builds the unspanned probe router serving `/healthz` and `/readyz`.
pub fn router(readiness: Readiness) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .with_state(readiness)
}

async fn healthz() -> (StatusCode, Json<HealthyBody>) {
    (StatusCode::OK, Json(HealthyBody { status: "ok" }))
}

async fn readyz(State(readiness): State<Readiness>) -> axum::response::Response {
    use axum::response::IntoResponse;

    match readiness.verdict() {
        Verdict::Ready => (StatusCode::OK, Json(HealthyBody { status: "ready" })).into_response(),
        Verdict::NotReady(discriminator) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(NotReadyBody {
                status: "not_ready",
                error: discriminator,
            }),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use http::{Request, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn healthz_returns_200_json() {
        crate::testing::keep_callsites_live();
        let app = router(Readiness::pinned(Verdict::NotReady("database")));

        let resp = app
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, serde_json::json!({ "status": "ok" }));
    }

    #[tokio::test]
    async fn readyz_returns_200_json_when_ready() {
        crate::testing::keep_callsites_live();
        let app = router(Readiness::pinned(Verdict::Ready));

        let resp = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, serde_json::json!({ "status": "ready" }));
    }

    #[tokio::test]
    async fn readyz_returns_503_json_with_bounded_discriminator() {
        crate::testing::keep_callsites_live();
        let app = router(Readiness::pinned(Verdict::NotReady("database")));

        let resp = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "status": "not_ready", "error": "database" })
        );
    }
}
