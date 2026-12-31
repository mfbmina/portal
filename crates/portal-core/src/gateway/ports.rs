//! Port traits for `portal-core::gateway`.

use async_trait::async_trait;

use crate::Error;
use crate::gateway::model::GatewayConfig;

/// Loads declarative gateway routing configuration from an external source.
#[async_trait]
pub trait RouteConfigSource: Send + Sync {
    /// Reads and parses the gateway configuration into domain types.
    async fn load(&self) -> Result<GatewayConfig, Error>;
}
