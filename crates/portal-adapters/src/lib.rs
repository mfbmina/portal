//! Driven adapters implementing `portal-core` ports.
//!
//! Depends only on `portal-core`. Builds and owns driver connection pools and
//! TLS configuration so binary crates never name a driver type.

pub mod clock;
pub mod instrument;
pub mod postgres;
pub mod valkey;

use std::time::Duration;

use thiserror::Error;

/// Shared checkout timeout applied to every connection pool so saturated pools
/// fail fast instead of queueing indefinitely.
pub const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(1);

/// Errors returned while constructing or pinging driven adapters.
#[derive(Debug, Error)]
pub enum AdapterError {
    /// Invalid connection string or pool configuration.
    #[error("invalid adapter configuration: {0}")]
    Config(String),

    /// Failed to establish a TLS configuration.
    #[error("tls configuration error: {0}")]
    Tls(String),

    /// Failed to acquire a connection from the pool.
    #[error("pool checkout error: {0}")]
    Pool(String),

    /// Database driver or migration failure.
    #[error("database error: {0}")]
    Database(String),

    /// Cache driver failure.
    #[error("cache error: {0}")]
    Cache(String),
}
