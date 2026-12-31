//! Environment-only configuration for `portal-api`.

use config::ConfigError;
use portal_runtime::config::RuntimeConfig;
use serde::Deserialize;

/// Gateway process settings (`SERVICE_GATEWAY__*`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct GatewaySettings {
    /// Filesystem path to the declarative YAML routing manifest.
    pub config_path: String,
}

/// Complete configuration for `portal-api`, flattening [`RuntimeConfig`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ApiConfig {
    /// Shared runtime settings (`SERVICE_NAME`, `SERVICE_ENV`, `SERVICE_HTTP__*`).
    #[serde(flatten)]
    pub runtime: RuntimeConfig,
    /// Gateway manifest settings (`SERVICE_GATEWAY__*`).
    pub gateway: GatewaySettings,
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
        builder.set_default("gateway.config_path", "portal.yaml")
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
    }
}
