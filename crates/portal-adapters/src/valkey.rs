//! Valkey read-through cache adapter implementing [`portal_core::ports::Cache`].

use async_trait::async_trait;
use deadpool_redis::redis::AsyncCommands;
use deadpool_redis::{Config, PoolConfig, Runtime, Timeouts};
use portal_core::Error;
use portal_core::ports::Cache;

use crate::instrument::Outcome;
use crate::{AdapterError, CHECKOUT_TIMEOUT};

/// Opaque Valkey connection pool handle exposed to binary crates.
#[derive(Clone)]
pub struct CachePool {
    inner: deadpool_redis::Pool,
}

/// Builds a Valkey connection pool with the shared explicit checkout timeout.
///
/// # Errors
///
/// Returns [`AdapterError`] if the URL or pool configuration is invalid.
pub fn cache_pool(url: &str, max_connections: usize) -> Result<CachePool, AdapterError> {
    let mut cfg = Config::from_url(url);
    cfg.pool = Some(PoolConfig {
        max_size: max_connections.max(1),
        timeouts: Timeouts {
            wait: Some(CHECKOUT_TIMEOUT),
            create: Some(CHECKOUT_TIMEOUT),
            recycle: Some(CHECKOUT_TIMEOUT),
        },
        ..PoolConfig::default()
    });

    let inner = cfg
        .create_pool(Some(Runtime::Tokio1))
        .map_err(|e| AdapterError::Cache(e.to_string()))?;

    Ok(CachePool { inner })
}

/// Valkey implementation of [`Cache`] with namespaced keys.
#[derive(Clone)]
pub struct ValkeyCache {
    pool: CachePool,
    key_prefix: String,
}

impl ValkeyCache {
    /// Creates a new Valkey cache adapter prefixing every key with `key_prefix`.
    #[must_use]
    pub fn new(pool: CachePool, key_prefix: impl Into<String>) -> Self {
        Self {
            pool,
            key_prefix: key_prefix.into(),
        }
    }

    fn prefixed_key(&self, key: &str) -> String {
        if self.key_prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{}:{key}", self.key_prefix)
        }
    }
}

#[async_trait]
impl Cache for ValkeyCache {
    #[tracing::instrument(name = "valkey.cache.get", skip_all)]
    async fn get(&self, key: &str) -> Result<Option<String>, Error> {
        let mut conn = self
            .pool
            .inner
            .get()
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let full_key = self.prefixed_key(key);
        let value: Option<String> = conn
            .get(&full_key)
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let outcome = if value.is_some() {
            Outcome::Succeeded
        } else {
            Outcome::Expected
        };
        tracing::debug!(outcome = outcome.as_str(), "valkey.cache.get finished");
        Ok(value)
    }

    #[tracing::instrument(name = "valkey.cache.set", skip_all, fields(ttl_secs))]
    async fn set(&self, key: &str, value: &str, ttl_secs: u64) -> Result<(), Error> {
        let mut conn = self
            .pool
            .inner
            .get()
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let full_key = self.prefixed_key(key);
        let _: () = conn
            .set_ex(&full_key, value, ttl_secs)
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        tracing::debug!(
            outcome = Outcome::Succeeded.as_str(),
            "valkey.cache.set finished"
        );
        Ok(())
    }

    #[tracing::instrument(name = "valkey.cache.delete", skip_all)]
    async fn delete(&self, key: &str) -> Result<(), Error> {
        let mut conn = self
            .pool
            .inner
            .get()
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let full_key = self.prefixed_key(key);
        let _: usize = conn
            .del(&full_key)
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        tracing::debug!(
            outcome = Outcome::Succeeded.as_str(),
            "valkey.cache.delete finished"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixed_key_applies_namespace_when_non_empty() {
        let pool = cache_pool("redis://127.0.0.1:6379", 4).unwrap();
        let prefixed = ValkeyCache::new(pool.clone(), "portal");
        assert_eq!(prefixed.prefixed_key("resource:1"), "portal:resource:1");

        let bare = ValkeyCache::new(pool, "");
        assert_eq!(bare.prefixed_key("resource:1"), "resource:1");
    }
}
