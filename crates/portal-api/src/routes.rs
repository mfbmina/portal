//! HTTP routes and wire types for `portal-api`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use portal_core::Error as CoreError;
use portal_core::resource::ResourceService;
use portal_core::resource::model::{Resource, ResourceId};
use portal_core::resource::ports::ResourceDeps;
use portal_runtime::readiness::Readiness;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

const OPENAPI_YAML: &str = include_str!("../openapi.yml");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Wire request body for `POST /resources`.
#[derive(Debug, Deserialize)]
pub struct CreateResourceRequest {
    /// Human-readable resource name.
    pub name: String,
}

/// Wire request body for `PATCH /resources/{id}`.
#[derive(Debug, Deserialize)]
pub struct RenameResourceRequest {
    /// Replacement resource name.
    pub name: String,
}

/// Wire response body for resource endpoints.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceResponse {
    /// Resource UUID.
    pub id: Uuid,
    /// Resource name.
    pub name: String,
    /// Optimistic-concurrency version.
    pub version: i64,
    /// Creation timestamp (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last modification timestamp (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl From<Resource> for ResourceResponse {
    fn from(r: Resource) -> Self {
        Self {
            id: r.id.as_uuid(),
            name: r.name,
            version: r.version,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

/// HTTP-layer error rendering bounded discriminators (never raw driver text).
#[derive(Debug)]
pub struct ApiError(CoreError);

impl From<CoreError> for ApiError {
    fn from(err: CoreError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = match self.0 {
            CoreError::Validation(_) => (StatusCode::BAD_REQUEST, "validation_error"),
            CoreError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            CoreError::Conflict => (StatusCode::CONFLICT, "conflict"),
            CoreError::Infrastructure(ref msg) => {
                tracing::error!(cause = %msg, "internal infrastructure error");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
            }
        };
        (status, Json(ErrorBody { error: code })).into_response()
    }
}

/// Builds the full HTTP router: traced API routes merged with unspanned probes.
pub fn router<D: ResourceDeps + 'static>(
    service: Arc<ResourceService<D>>,
    readiness: Readiness,
) -> Router {
    let api = Router::new()
        .route("/openapi.yml", get(openapi_spec))
        .route("/resources", post(create_resource::<D>))
        .route(
            "/resources/{id}",
            get(find_resource::<D>).patch(rename_resource::<D>),
        )
        .with_state(service)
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

async fn create_resource<D: ResourceDeps>(
    State(service): State<Arc<ResourceService<D>>>,
    Json(body): Json<CreateResourceRequest>,
) -> Result<(StatusCode, Json<ResourceResponse>), ApiError> {
    let created = service.create_resource(&body.name).await?;
    Ok((StatusCode::CREATED, Json(created.into())))
}

async fn find_resource<D: ResourceDeps>(
    State(service): State<Arc<ResourceService<D>>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ResourceResponse>, ApiError> {
    let found = service.find_resource(ResourceId::from_uuid(id)).await?;
    Ok(Json(found.into()))
}

async fn rename_resource<D: ResourceDeps>(
    State(service): State<Arc<ResourceService<D>>>,
    Path(id): Path<Uuid>,
    Json(body): Json<RenameResourceRequest>,
) -> Result<Json<ResourceResponse>, ApiError> {
    let updated = service
        .rename_resource(ResourceId::from_uuid(id), &body.name)
        .await?;
    Ok(Json(updated.into()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use axum::body::Body;
    use http::Request;
    use http_body_util::BodyExt;
    use portal_core::resource::ports::ResourceRepository;
    use portal_core::testing::{FixedClock, InMemoryCache};
    use portal_runtime::readiness::Verdict;
    use tower::ServiceExt;

    use super::*;

    #[derive(Default)]
    struct FakeRepo {
        rows: Mutex<HashMap<ResourceId, Resource>>,
        force_conflict: Mutex<bool>,
    }

    #[async_trait]
    impl ResourceRepository for FakeRepo {
        async fn create(&self, resource: &Resource) -> Result<(), CoreError> {
            self.rows
                .lock()
                .unwrap()
                .insert(resource.id, resource.clone());
            Ok(())
        }

        async fn find_by_id(&self, id: ResourceId) -> Result<Option<Resource>, CoreError> {
            Ok(self.rows.lock().unwrap().get(&id).cloned())
        }

        async fn update_name(
            &self,
            id: ResourceId,
            name: &str,
            expected_version: i64,
            updated_at: OffsetDateTime,
        ) -> Result<Resource, CoreError> {
            if *self.force_conflict.lock().unwrap() {
                return Err(CoreError::Conflict);
            }
            let mut rows = self.rows.lock().unwrap();
            let entry = rows.get_mut(&id).ok_or(CoreError::NotFound)?;
            if entry.version != expected_version {
                return Err(CoreError::Conflict);
            }
            entry.name = name.to_owned();
            entry.version += 1;
            entry.updated_at = updated_at;
            Ok(entry.clone())
        }
    }

    struct TestDeps {
        repo: FakeRepo,
        clock: FixedClock,
        cache: InMemoryCache,
    }

    impl ResourceDeps for TestDeps {
        type Repo = FakeRepo;
        type Clock = FixedClock;
        type Cache = InMemoryCache;

        fn repo(&self) -> &Self::Repo {
            &self.repo
        }

        fn clock(&self) -> &Self::Clock {
            &self.clock
        }

        fn cache(&self) -> &Self::Cache {
            &self.cache
        }
    }

    fn build_app(force_conflict: bool) -> Router {
        portal_runtime::testing::keep_callsites_live();
        let now = OffsetDateTime::from_unix_timestamp(1_768_478_400).unwrap();
        let repo = FakeRepo::default();
        *repo.force_conflict.lock().unwrap() = force_conflict;
        let service = Arc::new(ResourceService::new(TestDeps {
            repo,
            clock: FixedClock::new(now),
            cache: InMemoryCache::new(),
        }));
        router(service, Readiness::pinned(Verdict::Ready))
    }

    #[tokio::test]
    async fn serves_openapi_yaml_spec() {
        let app = build_app(false);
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
    async fn create_find_and_rename_resource_happy_path() {
        let app = build_app(false);

        let create_resp = app
            .clone()
            .oneshot(
                Request::post("/resources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"api-gateway"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let created: ResourceResponse =
            serde_json::from_slice(&create_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(created.name, "api-gateway");
        assert_eq!(created.version, 1);

        let get_resp = app
            .clone()
            .oneshot(
                Request::get(format!("/resources/{}", created.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let fetched: ResourceResponse =
            serde_json::from_slice(&get_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(fetched, created);

        let patch_resp = app
            .oneshot(
                Request::patch(format!("/resources/{}", created.id))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"mcp-gateway"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), StatusCode::OK);
        let renamed: ResourceResponse =
            serde_json::from_slice(&patch_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(renamed.name, "mcp-gateway");
        assert_eq!(renamed.version, 2);
    }

    #[tokio::test]
    async fn returns_400_on_blank_name_and_404_on_missing_id() {
        let app = build_app(false);

        let bad = app
            .clone()
            .oneshot(
                Request::post("/resources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        let missing = app
            .oneshot(
                Request::get(format!("/resources/{}", Uuid::new_v4()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn maps_optimistic_concurrency_conflict_to_409() {
        let app = build_app(true);

        let create_resp = app
            .clone()
            .oneshot(
                Request::post("/resources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"r1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let created: ResourceResponse =
            serde_json::from_slice(&create_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();

        let conflict = app
            .oneshot(
                Request::patch(format!("/resources/{}", created.id))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"r2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn maps_infrastructure_error_to_500_with_bounded_body() {
        let resp =
            ApiError::from(CoreError::Infrastructure("pg password leaked".into())).into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, serde_json::json!({ "error": "internal_error" }));
    }
}
