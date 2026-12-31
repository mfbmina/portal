//! Environment-only configuration for `portal-api`.

use config::ConfigError;
use portal_runtime::config::RuntimeConfig;
use serde::Deserialize;

/// Complete configuration for `portal-api`, flattening [`RuntimeConfig`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ApiConfig {
    /// Shared runtime settings (`SERVICE_NAME`, `SERVICE_ENV`, `SERVICE_HTTP__*`).
    #[serde(flatten)]
    pub runtime: RuntimeConfig,
}

impl ApiConfig {
    /// Loads configuration from `SERVICE_*` environment variables layered over defaults.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any value fails to parse or deserialize.
    pub fn load() -> Result<Self, ConfigError> {
        let built = RuntimeConfig::builder_over("portal-api", Ok)?;
        built.try_deserialize()
    }

    /// Loads default configuration without reading ambient environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if defaults cannot be deserialized.
    pub fn defaults() -> Result<Self, ConfigError> {
        let builder = RuntimeConfig::defaults("portal-api")?;
        builder.build()?.try_deserialize()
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
    }
}
