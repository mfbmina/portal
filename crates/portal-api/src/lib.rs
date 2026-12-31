//! Composition root for `portal-api`.

pub mod config;
pub mod routes;

use std::sync::Arc;

use portal_adapters::AdapterError;
use portal_adapters::clock::SystemClock;
use portal_adapters::postgres::{self, PostgresResourceRepository};
use portal_adapters::valkey::{self, ValkeyCache};
use portal_core::resource::ResourceService;
use portal_core::resource::ports::ResourceDeps;
use portal_runtime::readiness::Readiness;
use thiserror::Error;
use tokio::sync::watch;

use crate::config::ApiConfig;

/// Top-level error enum for `portal-api` startup and serving.
#[derive(Debug, Error)]
pub enum Error {
    /// Configuration loading failed.
    #[error("configuration error: {0}")]
    Config(#[from] ::config::ConfigError),

    /// Driven adapter initialization or migration failed.
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),

    /// HTTP listener or server error.
    #[error("http server error: {0}")]
    Http(#[from] std::io::Error),
}

struct ApiDeps {
    repo: PostgresResourceRepository,
    clock: SystemClock,
    cache: ValkeyCache,
}

impl ResourceDeps for ApiDeps {
    type Repo = PostgresResourceRepository;
    type Clock = SystemClock;
    type Cache = ValkeyCache;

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

/// Starts `portal-api` and runs until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`Error`] if configuration, database connection/migrations, cache
/// pool creation, or listener binding fails.
pub async fn run() -> Result<(), Error> {
    let cfg = ApiConfig::load()?;
    let service_name = cfg.runtime.name.clone();
    let env = cfg.runtime.env.clone();

    portal_runtime::run(&service_name, &env, || boot(cfg)).await
}

async fn boot(cfg: ApiConfig) -> Result<(), Error> {
    let db_pool = postgres::connect(&cfg.runtime.db.url, cfg.runtime.db.max_connections).await?;
    let cache_pool = valkey::cache_pool(&cfg.cache.url, cfg.cache.max_connections)?;

    let deps = ApiDeps {
        repo: PostgresResourceRepository::new(db_pool.clone()),
        clock: SystemClock,
        cache: ValkeyCache::new(cache_pool, cfg.cache.key_prefix.clone()),
    };
    let service = Arc::new(ResourceService::with_cache_ttl(deps, cfg.cache.ttl_seconds));

    // Valkey is deliberately excluded from `/readyz`: `ResourceService::find_resource`
    // degrades around cache failures by falling back to Postgres (ARCHITECTURE.md § Health Checks).
    let readiness = Readiness::new();
    let probe_pool = db_pool.clone();
    let probe = Readiness::probe("database", move || {
        let pool = probe_pool.clone();
        async move { postgres::ping(&pool).await }
    });

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let evaluator = readiness.spawn_evaluator(probe, async move {
        let _ = stop_rx.wait_for(|&stopped| stopped).await;
    });

    let listener = portal_runtime::http::bind(&cfg.runtime.http).await?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "portal-api listening");

    let app = routes::router(service, readiness);
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(portal_runtime::shutdown::signal())
        .await;

    let _ = stop_tx.send(true);
    let _ = evaluator.await;

    serve_result?;
    Ok(())
}
