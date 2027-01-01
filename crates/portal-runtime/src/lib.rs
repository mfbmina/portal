//! Shared binary runtime spine for `portal` binaries.
//!
//! Owns the outer half of `run()`, shared configuration sections, `/healthz`
//! and `/readyz`, the off-request-path readiness evaluator, `http::bind`,
//! OpenTelemetry initialization, and `shutdown::signal`. Depends on neither
//! `portal-core` nor `portal-adapters`.

pub mod config;
pub mod http;
pub mod http_telemetry;
pub mod probes;
pub mod readiness;
pub mod shutdown;
pub mod telemetry;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::future::Future;

use thiserror::Error;

/// Errors surfaced by the shared runtime spine.
#[derive(Debug, Error)]
pub enum Error {
    /// Failed to load or deserialize environment configuration.
    #[error("configuration error: {0}")]
    Config(#[from] ::config::ConfigError),

    /// Failed to initialize OpenTelemetry exporters or subscriber.
    #[error("telemetry initialization error: {0}")]
    Telemetry(String),

    /// Failed to bind or serve the HTTP listener.
    #[error("http listener error: {0}")]
    Http(#[from] std::io::Error),
}

/// Runs the outer half of a binary's composition root.
///
/// Initializes telemetry once, holds the guard in a named binding so it flushes
/// on drop, logs the startup line, awaits `boot`, and emits a `tracing::error!`
/// before returning any failure while the guard is still alive.
///
/// # Errors
///
/// Propagates any error returned by `boot` after logging it.
pub async fn run<F, Fut, E>(service_name: &str, env: &str, boot: F) -> Result<(), E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), E>>,
    E: std::fmt::Display + From<Error>,
{
    run_inner(service_name, env, &config::LogConfig::default(), boot).await
}

/// Runs the outer half of a binary's composition root using [`config::RuntimeConfig`].
///
/// # Errors
///
/// Propagates any telemetry initialization error or error returned by `boot`.
pub async fn run_with_config<F, Fut, E>(runtime: &config::RuntimeConfig, boot: F) -> Result<(), E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), E>>,
    E: std::fmt::Display + From<Error>,
{
    run_inner(&runtime.name, &runtime.env, &runtime.log, boot).await
}

async fn run_inner<F, Fut, E>(
    service_name: &str,
    env: &str,
    log_cfg: &config::LogConfig,
    boot: F,
) -> Result<(), E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), E>>,
    E: std::fmt::Display + From<Error>,
{
    let _telemetry_guard = telemetry::init(service_name, env, log_cfg)?;
    tracing::info!(service = service_name, env = env, "starting service");

    let result = boot().await;
    if let Err(ref err) = result {
        tracing::error!(service = service_name, error = %err, "service exited with error");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_propagates_ok_and_err_from_boot() {
        let ok: Result<(), Error> = run("portal-test", "test", || async { Ok(()) }).await;
        assert!(ok.is_ok());

        let err: Result<(), Error> = run("portal-test", "test", || async {
            Err(Error::Telemetry("boot boom".into()))
        })
        .await;
        assert!(matches!(err, Err(Error::Telemetry(_))));

        let cfg = config::RuntimeConfig::defaults("portal-test")
            .unwrap()
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        let ok_cfg: Result<(), Error> = run_with_config(&cfg, || async { Ok(()) }).await;
        assert!(ok_cfg.is_ok());
    }
}
