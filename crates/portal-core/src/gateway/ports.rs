//! Port traits for `portal-core::gateway`.

use async_trait::async_trait;

use crate::Error;
use crate::gateway::model::{GatewayConfig, GatewayError, UpstreamRequest, UpstreamResponse};

/// Loads declarative gateway routing configuration from an external source.
#[async_trait]
pub trait RouteConfigSource: Send + Sync {
    /// Reads and parses the gateway configuration into domain types.
    async fn load(&self) -> Result<GatewayConfig, Error>;
}

/// Forwards a matched, rewritten HTTP request to an upstream service.
#[async_trait]
pub trait UpstreamForwarder<B: Send + 'static>: Send + Sync {
    /// Streams `request` to the target upstream and returns its response.
    async fn forward(
        &self,
        request: UpstreamRequest<B>,
    ) -> Result<UpstreamResponse<B>, GatewayError>;
}

/// Compile-time dependency bundle for [`GatewayService`](super::GatewayService).
pub trait GatewayDeps<B: Send + 'static>: Send + Sync {
    /// Concrete upstream HTTP forwarder adapter.
    type Forwarder: UpstreamForwarder<B>;

    /// Returns a reference to the upstream forwarder.
    fn forwarder(&self) -> &Self::Forwarder;
}
