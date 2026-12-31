//! Integration tests for PostgreSQL pool, migrations, advisory lock, and repository.

use portal_adapters::postgres::{PostgresResourceRepository, connect, ping, run_migrations};
use portal_core::Error;
use portal_core::resource::model::{Resource, ResourceId};
use portal_core::resource::ports::ResourceRepository;
use time::OffsetDateTime;

fn database_url() -> String {
    std::env::var("SERVICE_DB__URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .expect("DATABASE_URL or SERVICE_DB__URL must be set for Postgres integration tests")
}

#[tokio::test]
async fn postgres_connect_migrations_and_resource_crud_roundtrip() {
    let pool = connect(&database_url(), 8)
        .await
        .expect("connect and migrate postgres");
    ping(&pool).await.expect("ping postgres");

    // Four concurrent migration runs serialize cleanly via pg_advisory_lock.
    let (r1, r2, r3, r4) = tokio::join!(
        run_migrations(&pool),
        run_migrations(&pool),
        run_migrations(&pool),
        run_migrations(&pool),
    );
    r1.expect("concurrent migration 1");
    r2.expect("concurrent migration 2");
    r3.expect("concurrent migration 3");
    r4.expect("concurrent migration 4");

    let repo = PostgresResourceRepository::new(pool);
    let resource = Resource::new(
        ResourceId::new(),
        "integration-item",
        OffsetDateTime::now_utc(),
    )
    .unwrap();
    repo.create(&resource).await.expect("insert resource");

    let loaded = repo
        .find_by_id(resource.id)
        .await
        .expect("find resource")
        .expect("resource must exist");
    assert_eq!(loaded.id, resource.id);
    assert_eq!(loaded.name, "integration-item");
    assert_eq!(loaded.version, 1);

    let updated = repo
        .update_name(resource.id, "renamed-item", 1, OffsetDateTime::now_utc())
        .await
        .expect("rename at version 1");
    assert_eq!(updated.name, "renamed-item");
    assert_eq!(updated.version, 2);

    // Stale version 1 must return Error::Conflict.
    let conflict = repo
        .update_name(resource.id, "stale-write", 1, OffsetDateTime::now_utc())
        .await
        .unwrap_err();
    assert_eq!(conflict, Error::Conflict);
}
