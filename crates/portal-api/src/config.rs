//! Environment-only configuration for `portal-api`.

use std::time::Duration;

use config::ConfigError;
use portal_runtime::config::RuntimeConfig;
use serde::Deserialize;

/// Unified data-plane timeout defaults in milliseconds (`SERVICE_GATEWAY__TIMEOUTS__*`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TimeoutSettings {
    /// Upstream TCP/TLS connect timeout in milliseconds.
    pub connect: u64,
    /// Upstream response-header (TTFB) timeout in milliseconds.
    pub request: u64,
    /// Post-header stream/tunnel inactivity timeout in milliseconds (default: 30,000 ms = 30s).
    pub idle: u64,
}

impl TimeoutSettings {
    /// Returns the connect timeout as a [`Duration`].
    #[must_use]
    pub const fn connect(&self) -> Duration {
        Duration::from_millis(self.connect)
    }

    /// Returns the request (response-header) timeout as a [`Duration`].
    #[must_use]
    pub const fn request(&self) -> Duration {
        Duration::from_millis(self.request)
    }

    /// Returns the idle inactivity timeout as a [`Duration`].
    #[must_use]
    pub const fn idle(&self) -> Duration {
        Duration::from_millis(self.idle)
    }
}

/// Gateway process settings (`SERVICE_GATEWAY__*`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct GatewaySettings {
    /// Filesystem path to the declarative YAML routing manifest.
    pub config_path: String,
    /// Unified connect, request, and idle timeouts (in milliseconds).
    pub timeouts: TimeoutSettings,
    /// Maximum concurrent in-flight proxied requests before shedding load with 503.
    pub max_concurrent_requests: usize,
    /// Maximum idle HTTP connections retained per upstream host.
    pub upstream_pool_max_idle_per_host: usize,
    /// Maximum concurrent active upgraded L7 tunnels before shedding with 503.
    pub max_concurrent_upgrades: usize,
    /// Maximum concurrent active streaming HTTP responses before shedding with 503.
    pub max_concurrent_streams: usize,
    /// Enables per-request HTTP telemetry (spans, RED metrics, and access logs).
    pub http_telemetry_enabled: bool,
}

/// Complete configuration for `portal-api`, flattening [`RuntimeConfig`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ApiConfig {
    /// Shared runtime settings (`SERVICE_NAME`, `SERVICE_ENV`, `SERVICE_HTTP__*`).
    #[serde(flatten)]
    pub runtime: RuntimeConfig,
    /// Gateway manifest and data-plane settings (`SERVICE_GATEWAY__*`).
    pub gateway: GatewaySettings,
}

impl ApiConfig {
    /// Loads and validates configuration from `SERVICE_*` environment variables layered over defaults.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any value fails to parse, deserialize, or violates the timeout ladder.
    pub fn load() -> Result<Self, ConfigError> {
        let built = RuntimeConfig::builder_over("portal-api", Self::apply_defaults)?;
        let cfg: Self = built.try_deserialize()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads default configuration without reading ambient environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if defaults cannot be deserialized.
    pub fn defaults() -> Result<Self, ConfigError> {
        let builder = Self::apply_defaults(RuntimeConfig::defaults("portal-api")?)?;
        let cfg: Self = builder.build()?.try_deserialize()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates that timeout ladder (`connect < upstream < request`) and concurrency bounds hold.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Message`] when any bound or ordering invariant is violated.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let g = &self.gateway;
        if g.timeouts.connect == 0 || g.timeouts.connect >= g.timeouts.request {
            return Err(ConfigError::Message(format!(
                "invalid timeout ladder: require 0 < timeouts.connect ({}) < timeouts.request ({})",
                g.timeouts.connect, g.timeouts.request
            )));
        }
        if g.timeouts.idle == 0 {
            return Err(ConfigError::Message(
                "timeouts.idle must be greater than 0".into(),
            ));
        }
        if g.max_concurrent_requests == 0 {
            return Err(ConfigError::Message(
                "max_concurrent_requests must be greater than 0".into(),
            ));
        }
        if g.upstream_pool_max_idle_per_host == 0 {
            return Err(ConfigError::Message(
                "upstream_pool_max_idle_per_host must be greater than 0".into(),
            ));
        }
        if g.max_concurrent_upgrades == 0 {
            return Err(ConfigError::Message(
                "max_concurrent_upgrades must be greater than 0".into(),
            ));
        }
        if g.max_concurrent_streams == 0 {
            return Err(ConfigError::Message(
                "max_concurrent_streams must be greater than 0".into(),
            ));
        }
        Ok(())
    }

    fn apply_defaults(
        builder: config::ConfigBuilder<config::builder::DefaultState>,
    ) -> Result<config::ConfigBuilder<config::builder::DefaultState>, ConfigError> {
        builder
            .set_default("gateway.config_path", "portal.yaml")?
            .set_default("gateway.timeouts.connect", 2_000_i64)?
            .set_default("gateway.timeouts.request", 15_000_i64)?
            .set_default("gateway.timeouts.idle", 30_000_i64)?
            .set_default("gateway.max_concurrent_requests", 1_024_i64)?
            .set_default("gateway.upstream_pool_max_idle_per_host", 256_i64)?
            .set_default("gateway.max_concurrent_upgrades", 1_024_i64)?
            .set_default("gateway.max_concurrent_streams", 1_024_i64)?
            .set_default("gateway.http_telemetry_enabled", true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_load_cleanly_without_env() {
        let cfg = ApiConfig::defaults().unwrap();
        assert_eq!(cfg.runtime.name, "portal-api");
        assert_eq!(cfg.runtime.env, "local");
        assert_eq!(cfg.runtime.http.host, "0.0.0.0");
        assert_eq!(cfg.runtime.http.port, 8000);
        assert_eq!(cfg.gateway.config_path, "portal.yaml");
        assert_eq!(cfg.gateway.timeouts.connect, 2_000);
        assert_eq!(cfg.gateway.timeouts.request, 15_000);
        assert_eq!(cfg.gateway.timeouts.idle, 30_000);
        assert_eq!(cfg.gateway.max_concurrent_requests, 1_024);
        assert_eq!(cfg.gateway.upstream_pool_max_idle_per_host, 256);
        assert_eq!(cfg.gateway.max_concurrent_upgrades, 1_024);
        assert_eq!(cfg.gateway.max_concurrent_streams, 1_024);
        assert!(cfg.gateway.http_telemetry_enabled);
    }

    #[test]
    fn rejects_inverted_timeout_ladder_and_zero_concurrency() {
        let mut cfg = ApiConfig::defaults().unwrap();
        cfg.gateway.timeouts.connect = 20_000;
        assert!(cfg.validate().is_err());

        let mut cfg2 = ApiConfig::defaults().unwrap();
        cfg2.gateway.max_concurrent_requests = 0;
        assert!(cfg2.validate().is_err());

        let mut cfg3 = ApiConfig::defaults().unwrap();
        cfg3.gateway.upstream_pool_max_idle_per_host = 0;
        assert!(cfg3.validate().is_err());

        let mut cfg4 = ApiConfig::defaults().unwrap();
        cfg4.gateway.timeouts.idle = 0;
        assert!(cfg4.validate().is_err());

        let mut cfg5 = ApiConfig::defaults().unwrap();
        cfg5.gateway.max_concurrent_upgrades = 0;
        assert!(cfg5.validate().is_err());

        let mut cfg6 = ApiConfig::defaults().unwrap();
        cfg6.gateway.max_concurrent_streams = 0;
        assert!(cfg6.validate().is_err());
    }
}
