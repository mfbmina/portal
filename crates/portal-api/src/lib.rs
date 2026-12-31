//! Composition root for `portal-api`.

pub mod config;
pub mod routes;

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

    /// HTTP listener or server error.
    #[error("http server error: {0}")]
    Http(#[from] std::io::Error),
}

/// Starts `portal-api` and runs until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`Error`] if configuration loading or listener binding fails.
pub async fn run() -> Result<(), Error> {
    let cfg = ApiConfig::load()?;
    let service_name = cfg.runtime.name.clone();
    let env = cfg.runtime.env.clone();

    portal_runtime::run(&service_name, &env, || boot(cfg)).await
}

async fn boot(cfg: ApiConfig) -> Result<(), Error> {
    // DB-less gateway readiness (ADR-0004): upstream services are deliberately
    // excluded from `/readyz` so one unhealthy backend never removes the entire
    // gateway from rotation.
    let readiness = Readiness::new();
    let probe = gateway_readiness_probe();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let evaluator = readiness.spawn_evaluator(probe, async move {
        let _ = stop_rx.wait_for(|&stopped| stopped).await;
    });

    let listener = portal_runtime::http::bind(&cfg.runtime.http).await?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "portal-api listening");

    let app = routes::router(readiness);
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(portal_runtime::shutdown::signal())
        .await;

    let _ = stop_tx.send(true);
    let _ = evaluator.await;

    serve_result?;
    Ok(())
}

fn gateway_readiness_probe() -> portal_runtime::readiness::CheckFn {
    Readiness::probe("config", || async { Ok::<(), std::io::Error>(()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gateway_readiness_probe_reports_ready() {
        let probe = gateway_readiness_probe();
        assert!(probe().await.is_ok());
    }
}
