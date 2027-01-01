//! Shared environment-only configuration sections (`SERVICE_*`).

use config::{Config, ConfigBuilder, ConfigError, Environment, builder::DefaultState};
use serde::Deserialize;

/// HTTP listener configuration shared by every binary.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct HttpConfig {
    /// Bind host address (e.g. `0.0.0.0`).
    pub host: String,
    /// Bind TCP port (default `8000`).
    pub port: u16,
}

/// Output format for stdout structured logs.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Single-line JSON with `trace_id` and `span_id` correlation (default).
    #[default]
    Json,
    /// Multi-line human-readable format for local development.
    Pretty,
    /// Single-line compact human-readable format.
    Compact,
}

/// Logging configuration (`SERVICE_LOG__*`), with `RUST_LOG` overriding `level`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LogConfig {
    /// Log output format (`json`, `pretty`, `compact`).
    pub format: LogFormat,
    /// `tracing_subscriber` filter directive (overridden by `RUST_LOG` if set).
    pub level: String,
    /// Whether to emit span close events in stdout logs.
    pub span_events: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            format: LogFormat::Json,
            level: "info".to_owned(),
            span_events: false,
        }
    }
}

/// Shared runtime configuration flattened into every binary's config struct.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Logical service name emitted in telemetry.
    pub name: String,
    /// Deployment environment name (e.g. `local`, `staging`, `production`).
    pub env: String,
    /// HTTP listener settings.
    pub http: HttpConfig,
    /// Logging settings (`SERVICE_LOG__*`).
    pub log: LogConfig,
}

impl RuntimeConfig {
    /// Returns a builder pre-populated with shared defaults (no env vars read).
    ///
    /// Unit tests should use this instead of [`builder_over`] when they do not
    /// want ambient `SERVICE_*` CI environment variables to affect them.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if setting a default fails.
    pub fn defaults(service_name: &str) -> Result<ConfigBuilder<DefaultState>, ConfigError> {
        Config::builder()
            .set_default("name", service_name)?
            .set_default("env", "local")?
            .set_default("http.host", "0.0.0.0")?
            .set_default("http.port", 8000_i64)?
            .set_default("log.format", "json")?
            .set_default("log.level", "info")?
            .set_default("log.span_events", false)
    }

    /// Layers `SERVICE_`-prefixed environment variables (`__` nesting) over
    /// defaults produced by `configure`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if configuration assembly fails.
    pub fn builder_over<F>(service_name: &str, configure: F) -> Result<Config, ConfigError>
    where
        F: FnOnce(ConfigBuilder<DefaultState>) -> Result<ConfigBuilder<DefaultState>, ConfigError>,
    {
        let base = Self::defaults(service_name)?;
        let extended = configure(base)?;
        extended
            .add_source(
                Environment::with_prefix("SERVICE")
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_deserialize_without_reading_environment() {
        let cfg: RuntimeConfig = RuntimeConfig::defaults("portal-api")
            .unwrap()
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();

        assert_eq!(cfg.name, "portal-api");
        assert_eq!(cfg.env, "local");
        assert_eq!(cfg.http.host, "0.0.0.0");
        assert_eq!(cfg.http.port, 8000);
        assert_eq!(cfg.log.format, LogFormat::Json);
        assert_eq!(cfg.log.level, "info");
        assert!(!cfg.log.span_events);
    }

    #[test]
    fn builder_over_layers_custom_defaults() {
        let built =
            RuntimeConfig::builder_over("portal-api", |b| b.set_default("http.port", 9090_i64))
                .unwrap();
        let port: i64 = built.get("http.port").unwrap();
        assert_eq!(port, 9090);
    }
}
