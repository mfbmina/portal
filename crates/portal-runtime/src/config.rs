//! Shared environment-only configuration sections (`SERVICE_*`).

use std::fmt;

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

/// Database connection configuration shared by every binary.
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct DbConfig {
    /// PostgreSQL connection URL (redacted in `Debug`).
    pub url: String,
    /// Maximum connections in the pool.
    pub max_connections: usize,
}

impl fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbConfig")
            .field("url", &"<redacted>")
            .field("max_connections", &self.max_connections)
            .finish()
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
    /// Primary Postgres settings.
    pub db: DbConfig,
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
            .set_default(
                "db.url",
                "postgres://portal:portal@127.0.0.1:5432/portal?sslmode=disable",
            )?
            .set_default("db.max_connections", 16_i64)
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
        assert_eq!(cfg.db.max_connections, 16);
    }

    #[test]
    fn builder_over_layers_custom_defaults() {
        let built =
            RuntimeConfig::builder_over("portal-api", |b| b.set_default("http.port", 9090_i64))
                .unwrap();
        let port: i64 = built.get("http.port").unwrap();
        assert_eq!(port, 9090);
    }

    #[test]
    fn db_config_debug_redacts_connection_url() {
        let db = DbConfig {
            url: "postgres://user:super_secret_pw@db.internal:5432/portal".into(),
            max_connections: 8,
        };
        let rendered = format!("{db:?}");
        assert!(!rendered.contains("super_secret_pw"));
        assert!(rendered.contains("<redacted>"));
    }
}
