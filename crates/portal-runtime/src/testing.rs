//! Test helpers for keeping `tracing` callsites live under parallel `cargo test`.

use std::sync::Once;

static INIT: Once = Once::new();

/// Installs a minimal global subscriber once so `tracing` does not permanently
/// cache callsites as disabled when a router test runs with no subscriber.
pub fn keep_callsites_live() {
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::TRACE)
            .try_init();
    });
}
