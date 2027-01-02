//! Driven adapters implementing `portal-core` ports.
//!
//! Depends only on `portal-core`.

pub mod clock;
pub mod grpc_web;
pub mod http_forwarder;
pub mod instrument;
pub mod yaml_routes;

use thiserror::Error;

/// Errors returned while constructing or invoking driven adapters.
#[derive(Debug, Error)]
pub enum AdapterError {
    /// Invalid adapter configuration.
    #[error("invalid adapter configuration: {0}")]
    Config(String),
}
