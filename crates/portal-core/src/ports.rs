//! Port traits shared across domain concepts.

use async_trait::async_trait;
use time::OffsetDateTime;

use crate::Error;

/// Supplies the current UTC timestamp to domain services.
pub trait Clock: Send + Sync {
    /// Returns the current instant in UTC.
    fn now(&self) -> OffsetDateTime;
}

/// Key-value read-through cache port.
///
/// Services degrade around cache failures by falling back to their primary
/// repository rather than failing the request.
#[async_trait]
pub trait Cache: Send + Sync {
    /// Fetches a cached value by key, returning `Ok(None)` on a miss.
    async fn get(&self, key: &str) -> Result<Option<String>, Error>;

    /// Stores a value under `key` with a time-to-live in seconds.
    async fn set(&self, key: &str, value: &str, ttl_secs: u64) -> Result<(), Error>;

    /// Removes a key from the cache if present.
    async fn delete(&self, key: &str) -> Result<(), Error>;
}
