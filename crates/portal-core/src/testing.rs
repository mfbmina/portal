//! Canonical hand-written port fakes shared across workspace tests.

use time::OffsetDateTime;

use crate::ports::Clock;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_clock_returns_configured_instant() {
        let now = OffsetDateTime::from_unix_timestamp(1_768_478_400).unwrap();
        let clock = FixedClock::new(now);
        assert_eq!(clock.now(), now);
    }
}
