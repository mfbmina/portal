//! Pure domain logic, shared ports, and error types for `portal`.
//!
//! This crate has no I/O dependencies. Every external capability arrives
//! through a port trait implemented in `portal-adapters`.

pub mod ports;
pub mod resource;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

use thiserror::Error;

/// Domain-level errors returned by core services and repository ports.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    /// The requested aggregate does not exist.
    #[error("resource not found")]
    NotFound,

    /// An optimistic-concurrency write failed because the stored version changed.
    #[error("version conflict")]
    Conflict,

    /// Domain validation rejected the caller's input.
    #[error("validation error: {0}")]
    Validation(String),

    /// A driven adapter failed with an unexpected infrastructure error.
    #[error("infrastructure error: {0}")]
    Infrastructure(String),
}
