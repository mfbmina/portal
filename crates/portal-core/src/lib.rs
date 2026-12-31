//! Pure domain logic, shared ports, and error types for `portal`.
//!
//! This crate has no I/O dependencies. Every external capability arrives
//! through a port trait implemented in `portal-adapters`.

pub mod gateway;
pub mod ports;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

use thiserror::Error;

/// Domain-level errors returned by core services and ports.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    /// The requested route or target does not exist.
    #[error("resource not found")]
    NotFound,

    /// Domain validation rejected the caller's input.
    #[error("validation error: {0}")]
    Validation(String),

    /// A driven adapter failed with an unexpected infrastructure error.
    #[error("infrastructure error: {0}")]
    Infrastructure(String),
}
