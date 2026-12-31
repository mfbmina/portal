//! Canonical hand-written port fakes shared across workspace tests.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use time::OffsetDateTime;

use crate::Error;
use crate::ports::{Cache, Clock};

/// Deterministic clock returning a fixed UTC timestamp.
#[derive(Debug, Clone)]
pub struct FixedClock {
    now: OffsetDateTime,
}

impl FixedClock {
    /// Creates a clock fixed at `now`.
    #[must_use]
    pub fn new(now: OffsetDateTime) -> Self {
        Self { now }
    }
}

impl Clock for FixedClock {
    fn now(&self) -> OffsetDateTime {
        self.now
    }
}

/// In-memory fake for [`Cache`] with optional failure injection.
#[derive(Debug, Default)]
pub struct InMemoryCache {
    entries: Mutex<HashMap<String, String>>,
    fail_reads: Mutex<bool>,
    fail_writes: Mutex<bool>,
}

impl InMemoryCache {
    /// Creates an empty in-memory cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forces subsequent `get` calls to fail with an infrastructure error.
    pub fn set_fail_reads(&self, fail: bool) {
        *self.fail_reads.lock().expect("cache lock poisoned") = fail;
    }

    /// Forces subsequent `set` and `delete` calls to fail with an infrastructure error.
    pub fn set_fail_writes(&self, fail: bool) {
        *self.fail_writes.lock().expect("cache lock poisoned") = fail;
    }

    /// Returns the number of entries currently stored in the fake cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().expect("cache lock poisoned").len()
    }

    /// Returns whether the fake cache has no stored entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl Cache for InMemoryCache {
    async fn get(&self, key: &str) -> Result<Option<String>, Error> {
        if *self.fail_reads.lock().expect("cache lock poisoned") {
            return Err(Error::Infrastructure("injected cache read failure".into()));
        }
        Ok(self
            .entries
            .lock()
            .expect("cache lock poisoned")
            .get(key)
            .cloned())
    }

    async fn set(&self, key: &str, value: &str, _ttl_secs: u64) -> Result<(), Error> {
        if *self.fail_writes.lock().expect("cache lock poisoned") {
            return Err(Error::Infrastructure("injected cache write failure".into()));
        }
        self.entries
            .lock()
            .expect("cache lock poisoned")
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), Error> {
        if *self.fail_writes.lock().expect("cache lock poisoned") {
            return Err(Error::Infrastructure(
                "injected cache delete failure".into(),
            ));
        }
        self.entries
            .lock()
            .expect("cache lock poisoned")
            .remove(key);
        Ok(())
    }
}
