//! Domain model for the `resource` aggregate.

use std::fmt;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::Error;

const MAX_NAME_LEN: usize = 255;

/// Strongly typed identifier for a [`Resource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceId(Uuid);

impl ResourceId {
    /// Generates a new random v4 identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Wraps an existing UUID.
    #[must_use]
    pub fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    /// Returns the underlying UUID.
    #[must_use]
    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for ResourceId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ResourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Seed domain aggregate demonstrating optimistic-concurrency versioning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    /// Unique identifier for the resource.
    pub id: ResourceId,
    /// Human-readable resource name.
    pub name: String,
    /// Monotonically increasing optimistic-concurrency version (starts at 1).
    pub version: i64,
    /// Creation timestamp in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last modification timestamp in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl Resource {
    /// Constructs a new resource at version 1 after validating `name`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `name` is blank or exceeds 255 characters.
    pub fn new(id: ResourceId, name: &str, now: OffsetDateTime) -> Result<Self, Error> {
        let name = validate_name(name)?;
        Ok(Self {
            id,
            name,
            version: 1,
            created_at: now,
            updated_at: now,
        })
    }
}

/// Trims and validates a resource name.
///
/// # Errors
///
/// Returns [`Error::Validation`] if the trimmed name is empty or exceeds 255 characters.
pub fn validate_name(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Validation("name must not be empty".into()));
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        return Err(Error::Validation(format!(
            "name must not exceed {MAX_NAME_LEN} characters"
        )));
    }
    Ok(trimmed.to_owned())
}
