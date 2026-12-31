//! Port traits shared across domain concepts.

use time::OffsetDateTime;

/// Supplies the current UTC timestamp to domain services.
pub trait Clock: Send + Sync {
    /// Returns the current instant in UTC.
    fn now(&self) -> OffsetDateTime;
}
