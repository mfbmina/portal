//! Domain service and unit tests for the `resource` aggregate.

pub mod model;
pub mod ports;

use crate::Error;
use crate::ports::{Cache, Clock};
use crate::resource::model::{Resource, ResourceId, validate_name};
use crate::resource::ports::{ResourceDeps, ResourceRepository};

const DEFAULT_CACHE_TTL_SECS: u64 = 60;

/// Orchestrates lifecycle operations on [`Resource`] aggregates.
pub struct ResourceService<D: ResourceDeps> {
    deps: D,
    cache_ttl_secs: u64,
}

impl<D: ResourceDeps> ResourceService<D> {
    /// Creates a new service with the default cache TTL.
    #[must_use]
    pub fn new(deps: D) -> Self {
        Self {
            deps,
            cache_ttl_secs: DEFAULT_CACHE_TTL_SECS,
        }
    }

    /// Creates a new service with an explicit cache TTL in seconds.
    #[must_use]
    pub fn with_cache_ttl(deps: D, cache_ttl_secs: u64) -> Self {
        Self {
            deps,
            cache_ttl_secs,
        }
    }

    /// Validates and persists a new resource.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] for an invalid name or [`Error::Infrastructure`]
    /// if persistence fails.
    pub async fn create_resource(&self, name: &str) -> Result<Resource, Error> {
        let now = self.deps.clock().now();
        let resource = Resource::new(ResourceId::new(), name, now)?;
        self.deps.repo().create(&resource).await?;
        Ok(resource)
    }

    /// Looks up a resource by id, reading through the cache and falling back to
    /// the repository on any miss or cache failure.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] when the resource does not exist, or
    /// [`Error::Infrastructure`] when the repository fails.
    pub async fn find_resource(&self, id: ResourceId) -> Result<Resource, Error> {
        let key = cache_key(id);
        if let Ok(Some(raw)) = self.deps.cache().get(&key).await
            && let Ok(cached) = serde_json::from_str::<Resource>(&raw)
        {
            return Ok(cached);
        }

        let resource = self
            .deps
            .repo()
            .find_by_id(id)
            .await?
            .ok_or(Error::NotFound)?;

        if let Ok(serialized) = serde_json::to_string(&resource) {
            let _ = self
                .deps
                .cache()
                .set(&key, &serialized, self.cache_ttl_secs)
                .await;
        }

        Ok(resource)
    }

    /// Renames an existing resource using optimistic concurrency on its `version`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] for an invalid name, [`Error::NotFound`] when
    /// the resource does not exist, [`Error::Conflict`] when a concurrent write
    /// incremented the version, or [`Error::Infrastructure`] on persistence failure.
    pub async fn rename_resource(&self, id: ResourceId, new_name: &str) -> Result<Resource, Error> {
        let validated = validate_name(new_name)?;
        let current = self
            .deps
            .repo()
            .find_by_id(id)
            .await?
            .ok_or(Error::NotFound)?;

        // Pass the version we read (not the incremented one); the repository
        // checks `WHERE version = expected_version` and bumps it atomically.
        let now = self.deps.clock().now();
        let updated = self
            .deps
            .repo()
            .update_name(id, &validated, current.version, now)
            .await?;

        let _ = self.deps.cache().delete(&cache_key(id)).await;
        Ok(updated)
    }
}

fn cache_key(id: ResourceId) -> String {
    format!("resource:{id}")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use time::OffsetDateTime;

    use super::*;
    use crate::testing::{FixedClock, InMemoryCache};

    #[derive(Default)]
    struct FakeResourceRepo {
        rows: Mutex<HashMap<ResourceId, Resource>>,
        force_conflict: Mutex<bool>,
    }

    impl FakeResourceRepo {
        fn with_resource(resource: Resource) -> Self {
            let repo = Self::default();
            repo.rows
                .lock()
                .expect("repo lock poisoned")
                .insert(resource.id, resource);
            repo
        }

        fn set_force_conflict(&self, conflict: bool) {
            *self.force_conflict.lock().expect("repo lock poisoned") = conflict;
        }
    }

    #[async_trait]
    impl ResourceRepository for FakeResourceRepo {
        async fn create(&self, resource: &Resource) -> Result<(), Error> {
            self.rows
                .lock()
                .expect("repo lock poisoned")
                .insert(resource.id, resource.clone());
            Ok(())
        }

        async fn find_by_id(&self, id: ResourceId) -> Result<Option<Resource>, Error> {
            Ok(self
                .rows
                .lock()
                .expect("repo lock poisoned")
                .get(&id)
                .cloned())
        }

        async fn update_name(
            &self,
            id: ResourceId,
            name: &str,
            expected_version: i64,
            updated_at: OffsetDateTime,
        ) -> Result<Resource, Error> {
            if *self.force_conflict.lock().expect("repo lock poisoned") {
                return Err(Error::Conflict);
            }
            let mut rows = self.rows.lock().expect("repo lock poisoned");
            let entry = rows.get_mut(&id).ok_or(Error::NotFound)?;
            if entry.version != expected_version {
                return Err(Error::Conflict);
            }
            entry.name = name.to_owned();
            entry.version += 1;
            entry.updated_at = updated_at;
            Ok(entry.clone())
        }
    }

    struct FakeDeps {
        repo: FakeResourceRepo,
        clock: FixedClock,
        cache: InMemoryCache,
    }

    impl ResourceDeps for FakeDeps {
        type Repo = FakeResourceRepo;
        type Clock = FixedClock;
        type Cache = InMemoryCache;

        fn repo(&self) -> &Self::Repo {
            &self.repo
        }

        fn clock(&self) -> &Self::Clock {
            &self.clock
        }

        fn cache(&self) -> &Self::Cache {
            &self.cache
        }
    }

    fn fixed_now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_768_478_400).unwrap()
    }

    fn make_service(repo: FakeResourceRepo) -> ResourceService<FakeDeps> {
        ResourceService::with_cache_ttl(
            FakeDeps {
                repo,
                clock: FixedClock::new(fixed_now()),
                cache: InMemoryCache::new(),
            },
            30,
        )
    }

    #[tokio::test]
    async fn creates_resource_with_trimmed_name_and_version_one() {
        let svc = make_service(FakeResourceRepo::default());
        let created = svc.create_resource("  gateway-route  ").await.unwrap();

        assert_eq!(created.name, "gateway-route");
        assert_eq!(created.version, 1);
        assert_eq!(created.created_at, fixed_now());
        assert_eq!(created.updated_at, fixed_now());
    }

    #[tokio::test]
    async fn rejects_blank_or_overlong_resource_name() {
        let svc = make_service(FakeResourceRepo::default());
        assert!(matches!(
            svc.create_resource("   ").await,
            Err(Error::Validation(_))
        ));

        let too_long = "a".repeat(256);
        assert!(matches!(
            svc.create_resource(&too_long).await,
            Err(Error::Validation(_))
        ));
    }

    #[tokio::test]
    async fn find_returns_not_found_when_resource_is_absent() {
        let svc = make_service(FakeResourceRepo::default());
        let err = svc.find_resource(ResourceId::new()).await.unwrap_err();
        assert_eq!(err, Error::NotFound);
    }

    #[tokio::test]
    async fn find_populates_cache_and_serves_subsequent_reads_from_cache() {
        let svc = make_service(FakeResourceRepo::default());
        let created = svc.create_resource("alpha").await.unwrap();

        assert!(svc.deps.cache().is_empty());
        let first = svc.find_resource(created.id).await.unwrap();
        assert_eq!(first, created);
        assert_eq!(svc.deps.cache().len(), 1);

        // Remove from repo to prove the second read comes from cache.
        svc.deps.repo().rows.lock().unwrap().remove(&created.id);
        let second = svc.find_resource(created.id).await.unwrap();
        assert_eq!(second, created);
    }

    #[tokio::test]
    async fn find_degrades_around_cache_failures_by_falling_back_to_repo() {
        let resource = Resource::new(ResourceId::new(), "beta", fixed_now()).unwrap();
        let svc = make_service(FakeResourceRepo::with_resource(resource.clone()));
        svc.deps.cache().set_fail_reads(true);
        svc.deps.cache().set_fail_writes(true);

        let found = svc.find_resource(resource.id).await.unwrap();
        assert_eq!(found, resource);
    }

    #[tokio::test]
    async fn rename_increments_version_and_invalidates_cache() {
        let resource = Resource::new(ResourceId::new(), "old-name", fixed_now()).unwrap();
        let svc = make_service(FakeResourceRepo::with_resource(resource.clone()));

        // Prime cache
        svc.find_resource(resource.id).await.unwrap();
        assert_eq!(svc.deps.cache().len(), 1);

        let renamed = svc.rename_resource(resource.id, "new-name").await.unwrap();
        assert_eq!(renamed.name, "new-name");
        assert_eq!(renamed.version, 2);
        assert!(svc.deps.cache().is_empty());
    }

    #[tokio::test]
    async fn rename_surfaces_conflict_on_stale_version() {
        let resource = Resource::new(ResourceId::new(), "old-name", fixed_now()).unwrap();
        let svc = make_service(FakeResourceRepo::with_resource(resource.clone()));
        svc.deps.repo().set_force_conflict(true);

        let err = svc
            .rename_resource(resource.id, "new-name")
            .await
            .unwrap_err();
        assert_eq!(err, Error::Conflict);
    }
}
