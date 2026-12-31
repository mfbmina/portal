//! PostgreSQL connection pool, forward-only embedded migrations, and repositories.

use std::str::FromStr;

use async_trait::async_trait;
use deadpool_postgres::{Manager, ManagerConfig, PoolConfig, RecyclingMethod, Timeouts};
use portal_core::Error;
use portal_core::resource::model::{Resource, ResourceId};
use portal_core::resource::ports::ResourceRepository;
use time::OffsetDateTime;
use tokio_postgres::{Config, NoTls, Row};
use tokio_postgres_rustls::MakeRustlsConnect;
use uuid::Uuid;

use crate::instrument::Outcome;
use crate::{AdapterError, CHECKOUT_TIMEOUT};

mod embedded {
    use refinery::embed_migrations;
    embed_migrations!("migrations");
}

/// Fixed session-level advisory lock key serializing boot-time migrations across replicas.
const MIGRATION_ADVISORY_LOCK_ID: i64 = 0x504F_5254_414C_0001;

/// Opaque PostgreSQL connection pool handle exposed to binary crates.
#[derive(Clone)]
pub struct Pool {
    inner: deadpool_postgres::Pool,
}

/// Builds a PostgreSQL pool with explicit checkout timeout and TLS, then applies
/// embedded forward-only migrations under a session advisory lock.
///
/// # Errors
///
/// Returns [`AdapterError`] if the URL is invalid, TLS setup fails, or
/// migrations cannot be applied.
pub async fn connect(url: &str, max_connections: usize) -> Result<Pool, AdapterError> {
    let pool = build_pool(url, max_connections)?;
    run_migrations(&pool).await?;
    Ok(pool)
}

/// Builds the connection pool without running migrations.
///
/// # Errors
///
/// Returns [`AdapterError`] if the connection string or TLS roots are invalid.
pub fn build_pool(url: &str, max_connections: usize) -> Result<Pool, AdapterError> {
    let pg_config = Config::from_str(url).map_err(|e| AdapterError::Config(e.to_string()))?;
    let manager_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };

    let manager = if url_disables_tls(url) {
        Manager::from_config(pg_config, NoTls, manager_config)
    } else {
        let tls = build_tls_connector()?;
        Manager::from_config(pg_config, tls, manager_config)
    };

    let mut pool_cfg = PoolConfig::new(max_connections.max(1));
    pool_cfg.timeouts = Timeouts {
        wait: Some(CHECKOUT_TIMEOUT),
        create: Some(CHECKOUT_TIMEOUT),
        recycle: Some(CHECKOUT_TIMEOUT),
    };

    let inner = deadpool_postgres::Pool::builder(manager)
        .config(pool_cfg)
        .runtime(deadpool_postgres::Runtime::Tokio1)
        .build()
        .map_err(|e| AdapterError::Pool(e.to_string()))?;

    Ok(Pool { inner })
}

/// Runs embedded `refinery` migrations serialized across replicas with `pg_advisory_lock`.
///
/// # Errors
///
/// Returns [`AdapterError`] if acquiring the connection/lock or running migrations fails.
pub async fn run_migrations(pool: &Pool) -> Result<(), AdapterError> {
    let mut client = pool
        .inner
        .get()
        .await
        .map_err(|e| AdapterError::Pool(e.to_string()))?;

    client
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&MIGRATION_ADVISORY_LOCK_ID],
        )
        .await
        .map_err(|e| AdapterError::Database(format!("acquire migration advisory lock: {e}")))?;

    let migration_result = embedded::migrations::runner()
        .run_async(&mut **client)
        .await;

    // Always release the session lock so pooled connections return clean.
    let _ = client
        .execute(
            "SELECT pg_advisory_unlock($1)",
            &[&MIGRATION_ADVISORY_LOCK_ID],
        )
        .await;

    migration_result.map_err(|e| AdapterError::Database(format!("run migrations: {e}")))?;
    Ok(())
}

/// Lightweight unspanned readiness probe (`SELECT 1`).
///
/// # Errors
///
/// Returns [`AdapterError`] if pool checkout or `SELECT 1` fails.
pub async fn ping(pool: &Pool) -> Result<(), AdapterError> {
    let client = pool
        .inner
        .get()
        .await
        .map_err(|e| AdapterError::Pool(e.to_string()))?;
    client
        .simple_query("SELECT 1")
        .await
        .map_err(|e| AdapterError::Database(e.to_string()))?;
    Ok(())
}

/// PostgreSQL implementation of [`ResourceRepository`].
#[derive(Clone)]
pub struct PostgresResourceRepository {
    pool: Pool,
}

impl PostgresResourceRepository {
    /// Creates a new repository backed by `pool`.
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ResourceRepository for PostgresResourceRepository {
    #[tracing::instrument(name = "postgres.resource.create", skip_all, fields(resource_id = %resource.id))]
    async fn create(&self, resource: &Resource) -> Result<(), Error> {
        let client = self
            .pool
            .inner
            .get()
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let result = client
            .execute(
                "INSERT INTO resources (id, name, version, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &resource.id.as_uuid(),
                    &resource.name,
                    &resource.version,
                    &resource.created_at,
                    &resource.updated_at,
                ],
            )
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()));

        let outcome = match &result {
            Ok(_) => Outcome::Succeeded,
            Err(err) => Outcome::from_core_error(err),
        };
        tracing::debug!(
            outcome = outcome.as_str(),
            "postgres.resource.create finished"
        );
        result.map(|_| ())
    }

    #[tracing::instrument(name = "postgres.resource.find_by_id", skip_all, fields(resource_id = %id))]
    async fn find_by_id(&self, id: ResourceId) -> Result<Option<Resource>, Error> {
        let client = self
            .pool
            .inner
            .get()
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let row = client
            .query_opt(
                "SELECT id, name, version, created_at, updated_at \
                 FROM resources WHERE id = $1",
                &[&id.as_uuid()],
            )
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let outcome = if row.is_some() {
            Outcome::Succeeded
        } else {
            Outcome::Expected
        };
        tracing::debug!(
            outcome = outcome.as_str(),
            "postgres.resource.find_by_id finished"
        );
        Ok(row.as_ref().map(row_to_resource))
    }

    #[tracing::instrument(name = "postgres.resource.update_name", skip_all, fields(resource_id = %id, expected_version))]
    async fn update_name(
        &self,
        id: ResourceId,
        name: &str,
        expected_version: i64,
        updated_at: OffsetDateTime,
    ) -> Result<Resource, Error> {
        let client = self
            .pool
            .inner
            .get()
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let row = client
            .query_opt(
                "UPDATE resources \
                 SET name = $2, version = version + 1, updated_at = $3 \
                 WHERE id = $1 AND version = $4 \
                 RETURNING id, name, version, created_at, updated_at",
                &[&id.as_uuid(), &name, &updated_at, &expected_version],
            )
            .await
            .map_err(|e| Error::Infrastructure(e.to_string()))?;

        let Some(row) = row else {
            tracing::debug!(
                outcome = Outcome::Expected.as_str(),
                "optimistic concurrency conflict"
            );
            return Err(Error::Conflict);
        };

        tracing::debug!(
            outcome = Outcome::Succeeded.as_str(),
            "postgres.resource.update_name finished"
        );
        Ok(row_to_resource(&row))
    }
}

fn row_to_resource(row: &Row) -> Resource {
    let id: Uuid = row.get("id");
    Resource {
        id: ResourceId::from_uuid(id),
        name: row.get("name"),
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn url_disables_tls(url: &str) -> bool {
    url.split(['?', '&'])
        .any(|param| param.eq_ignore_ascii_case("sslmode=disable"))
}

fn build_tls_connector() -> Result<MakeRustlsConnect, AdapterError> {
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| AdapterError::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_disables_tls_only_when_explicitly_requested() {
        assert!(url_disables_tls(
            "postgres://u:p@127.0.0.1:5432/db?sslmode=disable"
        ));
        assert!(url_disables_tls(
            "postgres://u:p@127.0.0.1:5432/db?connect_timeout=5&sslmode=disable"
        ));
        assert!(!url_disables_tls("postgres://u:p@127.0.0.1:5432/db"));
        assert!(!url_disables_tls(
            "postgres://u:p@127.0.0.1:5432/db?sslmode=require"
        ));
    }

    #[test]
    fn build_pool_rejects_invalid_connection_url() {
        let err = build_pool("not-a-valid-url", 4).err();
        assert!(matches!(err, Some(AdapterError::Config(_))));
    }

    #[test]
    fn build_pool_succeeds_for_both_tls_and_plaintext_urls() {
        assert!(
            build_pool(
                "postgres://portal:pw@127.0.0.1:5432/portal?sslmode=disable",
                4
            )
            .is_ok()
        );
        assert!(build_pool("postgres://portal:pw@127.0.0.1:5432/portal", 4).is_ok());
    }
}
