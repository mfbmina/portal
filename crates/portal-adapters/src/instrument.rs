//! Shared outbound-call verdict classification for driven adapters.
//!
//! Ensures normal misses (`NotFound`, `Conflict`, cache miss) record `expected`
//! rather than `failed`, keeping error-rate alerts accurate.

/// Classification of how an outbound adapter call finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The call succeeded and returned a normal result.
    Succeeded,
    /// The call returned an expected non-error condition (e.g. not-found, conflict, cache miss).
    Expected,
    /// The call failed with an infrastructure error and optional bounded driver code.
    Failed(Option<&'static str>),
}

impl Outcome {
    /// Returns the bounded string label for telemetry attributes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Expected => "expected",
            Self::Failed(_) => "failed",
        }
    }

    /// Classifies a `portal_core::Error` into an adapter call outcome.
    #[must_use]
    pub fn from_core_error(err: &portal_core::Error) -> Self {
        match err {
            portal_core::Error::NotFound
            | portal_core::Error::Conflict
            | portal_core::Error::Validation(_) => Self::Expected,
            portal_core::Error::Infrastructure(_) => Self::Failed(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_found_and_conflict_classify_as_expected_not_failed() {
        assert_eq!(
            Outcome::from_core_error(&portal_core::Error::NotFound),
            Outcome::Expected
        );
        assert_eq!(
            Outcome::from_core_error(&portal_core::Error::Conflict),
            Outcome::Expected
        );
        assert_eq!(Outcome::Expected.as_str(), "expected");
    }

    #[test]
    fn infrastructure_errors_classify_as_failed() {
        let outcome = Outcome::from_core_error(&portal_core::Error::Infrastructure("boom".into()));
        assert_eq!(outcome, Outcome::Failed(None));
        assert_eq!(outcome.as_str(), "failed");
    }
}
