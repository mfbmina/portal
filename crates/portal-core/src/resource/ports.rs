//! Port traits specific to the `resource` domain concept.

use async_trait::async_trait;
use time::OffsetDateTime;

use crate::Error;
use crate::ports::{Cache, Clock};
use crate::resource::model::{Resource, ResourceId};

/// Persistence port for [`Resource`] aggregates.
///
/// Every method executes as one atomic transaction.
#[async_trait]
pub trait ResourceRepository: Send + Sync {
    /// Inserts a newly created resource.
    async fn create(&self, resource: &Resource) -> Result<(), Error>;

    /// Loads a resource by id, returning `Ok(None)` when absent.
    async fn find_by_id(&self, id: ResourceId) -> Result<Option<Resource>, Error>;

    /// Updates a resource's name conditioned on `expected_version`.
    ///
    /// Returns [`Error::Conflict`] when 0 rows match `(id, expected_version)`.
    async fn update_name(
        &self,
        id: ResourceId,
        name: &str,
        expected_version: i64,
        updated_at: OffsetDateTime,
    ) -> Result<Resource, Error>;
}

/// Compile-time dependency bundle for [`super::ResourceService`].
pub trait ResourceDeps: Send + Sync {
    /// Repository adapter type.
    type Repo: ResourceRepository;
    /// Clock adapter type.
    type Clock: Clock;
    /// Read-through cache adapter type.
    type Cache: Cache;

    /// Returns the repository port implementation.
    fn repo(&self) -> &Self::Repo;
    /// Returns the clock port implementation.
    fn clock(&self) -> &Self::Clock;
    /// Returns the cache port implementation.
    fn cache(&self) -> &Self::Cache;
}
