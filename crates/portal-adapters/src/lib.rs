//! Driven adapters implementing `portal-core` ports.
//!
//! Depends only on `portal-core`.

pub mod clock;
pub mod instrument;

use thiserror::Error;

/// Errors returned while constructing or invoking driven adapters.
#[derive(Debug, Error)]
pub enum AdapterError {
    /// Invalid adapter configuration.
    #[error("invalid adapter configuration: {0}")]
    Config(String),
}
