//! Composition root for `portal-api`.

pub mod config;
pub mod routes;

use std::sync::Arc;

use portal_adapters::AdapterError;
use portal_adapters::http_forwarder::{ForwardBody, HyperForwarder};
use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::Error as CoreError;
use portal_core::gateway::ports::{GatewayDeps, RouteConfigSource};
use portal_core::gateway::{GatewayService, RoutingTable};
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

    /// Declarative routing manifest failed to load or validate.
    #[error("gateway manifest error: {0}")]
    Gateway(#[from] CoreError),

    /// Driven adapter initialization failed.
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),

    /// Runtime initialization or telemetry error.
    #[error("runtime error: {0}")]
    Runtime(#[from] portal_runtime::Error),

    /// HTTP listener or server error.
    #[error("http server error: {0}")]
    Http(#[from] std::io::Error),
}

struct ApiDeps {
    forwarder: HyperForwarder,
}

impl GatewayDeps<ForwardBody> for ApiDeps {
    type Forwarder = HyperForwarder;

    fn forwarder(&self) -> &Self::Forwarder {
        &self.forwarder
    }
}

/// Starts `portal-api` and runs until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`Error`] if configuration loading, manifest validation, or listener binding fails.
pub async fn run() -> Result<(), Error> {
    let cfg = ApiConfig::load()?;
    let runtime_cfg = cfg.runtime.clone();

    portal_runtime::run_with_config(&runtime_cfg, || boot(cfg)).await
}

async fn load_routing_table(path: &str) -> Result<Arc<RoutingTable>, Error> {
    let source = YamlRouteConfigSource::new(path);
    let gateway_cfg = source.load().await?;
    let table = RoutingTable::compile(gateway_cfg)?;
    Ok(Arc::new(table))
}

async fn boot(cfg: ApiConfig) -> Result<(), Error> {
    let routing_table = load_routing_table(&cfg.gateway.config_path).await?;
    routing_table
        .validate_timeouts_against(cfg.gateway.timeouts.connect, cfg.gateway.timeouts.request)?;
    tracing::info!(
        routes = routing_table.route_count(),
        path = %cfg.gateway.config_path,
        "loaded gateway routing table"
    );

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let forwarder = HyperForwarder::with_pool_max_idle_per_host(
        cfg.gateway.timeouts.connect(),
        cfg.gateway.timeouts.request(),
        cfg.gateway.upstream_pool_max_idle_per_host,
    )?
    .with_upgrade_config(
        cfg.gateway.timeouts.idle(),
        cfg.gateway.max_concurrent_upgrades,
        stop_rx.clone(),
    )
    .with_stream_config(cfg.gateway.max_concurrent_streams, stop_rx.clone());
    let tunnel_forwarder = forwarder.clone();
    let gateway = Arc::new(GatewayService::new(
        Arc::clone(&routing_table),
        ApiDeps { forwarder },
    ));

    // DB-less gateway readiness (ADR-0004): upstream services are deliberately
    // excluded from `/readyz` so one unhealthy backend never removes the entire
    // gateway from rotation.
    let readiness = Readiness::new();
    let probe = gateway_readiness_probe();

    let evaluator = readiness.spawn_evaluator(probe, async move {
        let _ = stop_rx.wait_for(|&stopped| stopped).await;
    });

    let listener = portal_runtime::http::bind(&cfg.runtime.http).await?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "portal-api listening");

    let telemetry = if cfg.gateway.http_telemetry_enabled {
        portal_runtime::http_telemetry::HttpTelemetryLayer::new()
    } else {
        portal_runtime::http_telemetry::HttpTelemetryLayer::disabled()
    };
    let outer_request_timeout = routing_table.max_rule_request_timeout_ms().map_or_else(
        || cfg.gateway.timeouts.request(),
        |ms| std::time::Duration::from_millis(ms.max(cfg.gateway.timeouts.request)),
    ) + std::time::Duration::from_millis(250);
    let app = routes::router_with_telemetry(
        gateway,
        readiness,
        cfg.gateway.max_concurrent_requests,
        outer_request_timeout,
        telemetry,
    );
    let shutdown_tx = stop_tx.clone();
    let serve_result = portal_runtime::http::serve_with_connect_protocol(
        portal_runtime::http::NoDelayListener::new(listener),
        app,
        async move {
            portal_runtime::shutdown::signal().await;
            let _ = shutdown_tx.send(true);
        },
    )
    .await;

    let _ = stop_tx.send(true);
    tunnel_forwarder
        .drain_upgrades(std::time::Duration::from_secs(2))
        .await;
    tunnel_forwarder
        .drain_streams(std::time::Duration::from_secs(2))
        .await;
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

    #[tokio::test]
    async fn load_routing_table_validates_yaml_and_rejects_missing_file() {
        let missing = std::env::temp_dir().join("portal-api-missing-manifest.yaml");
        let err = load_routing_table(missing.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Gateway(CoreError::Infrastructure(_))));

        let valid = std::env::temp_dir().join(format!(
            "portal-api-boot-manifest-{}.yaml",
            std::process::id()
        ));
        std::fs::write(
            &valid,
            "services:\n  - name: foo\n    url: http://127.0.0.1:9002\nrules:\n  - name: all\n    service: foo\n",
        )
        .unwrap();

        let table = load_routing_table(valid.to_str().unwrap()).await.unwrap();
        let _ = std::fs::remove_file(&valid);
        assert_eq!(table.route_count(), 1);
    }
}
