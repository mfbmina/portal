//! Environment-only configuration for `portal-api`.

use std::fmt;

use config::ConfigError;
use portal_runtime::config::RuntimeConfig;
use serde::Deserialize;

/// Valkey cache configuration for `portal-api`.
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct CacheConfig {
    /// Valkey connection URL (redacted in `Debug`).
    pub url: String,
    /// Maximum connections in the cache pool.
    pub max_connections: usize,
    /// Key namespace prefix.
    pub key_prefix: String,
    /// Entry TTL in seconds.
    pub ttl_seconds: u64,
}

impl fmt::Debug for CacheConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheConfig")
            .field("url", &"<redacted>")
            .field("max_connections", &self.max_connections)
            .field("key_prefix", &self.key_prefix)
            .field("ttl_seconds", &self.ttl_seconds)
            .finish()
    }
}

/// Complete configuration for `portal-api`, flattening [`RuntimeConfig`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ApiConfig {
    /// Shared runtime settings (`SERVICE_NAME`, `SERVICE_ENV`, `SERVICE_HTTP__*`, `SERVICE_DB__*`).
    #[serde(flatten)]
    pub runtime: RuntimeConfig,
    /// Read-through cache settings (`SERVICE_CACHE__*`).
    pub cache: CacheConfig,
}

impl ApiConfig {
    /// Loads configuration from `SERVICE_*` environment variables layered over defaults.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any value fails to parse or deserialize.
    pub fn load() -> Result<Self, ConfigError> {
        let built = RuntimeConfig::builder_over("portal-api", Self::apply_defaults)?;
        built.try_deserialize()
    }

    /// Loads default configuration without reading ambient environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if defaults cannot be deserialized.
    pub fn defaults() -> Result<Self, ConfigError> {
        let builder = Self::apply_defaults(RuntimeConfig::defaults("portal-api")?)?;
        builder.build()?.try_deserialize()
    }

    fn apply_defaults(
        builder: config::ConfigBuilder<config::builder::DefaultState>,
    ) -> Result<config::ConfigBuilder<config::builder::DefaultState>, ConfigError> {
        builder
            .set_default("cache.url", "redis://127.0.0.1:6379")?
            .set_default("cache.max_connections", 16_i64)?
            .set_default("cache.key_prefix", "portal")?
            .set_default("cache.ttl_seconds", 60_i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_load_cleanly_without_env() {
        let cfg = ApiConfig::defaults().unwrap();
        assert_eq!(cfg.runtime.name, "portal-api");
        assert_eq!(cfg.runtime.http.port, 8000);
        assert_eq!(cfg.cache.key_prefix, "portal");
        assert_eq!(cfg.cache.ttl_seconds, 60);
    }

    #[test]
    fn cache_config_debug_redacts_url() {
        let cache = CacheConfig {
            url: "redis://:secret_token@valkey.internal:6379".into(),
            max_connections: 8,
            key_prefix: "portal".into(),
            ttl_seconds: 60,
        };
        let rendered = format!("{cache:?}");
        assert!(!rendered.contains("secret_token"));
        assert!(rendered.contains("<redacted>"));
    }
}
