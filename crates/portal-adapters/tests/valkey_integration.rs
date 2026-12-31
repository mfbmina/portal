//! Integration tests for the Valkey read-through cache adapter.

use portal_adapters::valkey::{ValkeyCache, cache_pool};
use portal_core::ports::Cache;
use uuid::Uuid;

fn valkey_url() -> String {
    std::env::var("VALKEY_URL").expect("VALKEY_URL must be set for Valkey integration tests")
}

#[tokio::test]
async fn valkey_cache_set_get_delete_roundtrip() {
    let pool = cache_pool(&valkey_url(), 4).expect("build valkey pool");
    let cache = ValkeyCache::new(pool, "portal-test");
    let key = format!("resource:{}", Uuid::new_v4());

    assert_eq!(cache.get(&key).await.expect("initial miss"), None);

    cache
        .set(&key, r#"{"name":"cached"}"#, 30)
        .await
        .expect("set value");
    assert_eq!(
        cache.get(&key).await.expect("cache hit").as_deref(),
        Some(r#"{"name":"cached"}"#)
    );

    cache.delete(&key).await.expect("delete value");
    assert_eq!(cache.get(&key).await.expect("after delete"), None);
}
