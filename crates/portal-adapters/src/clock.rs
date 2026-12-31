//! System UTC clock adapter implementing [`portal_core::ports::Clock`].

use portal_core::ports::Clock;
use time::OffsetDateTime;

/// Production clock backed by [`OffsetDateTime::now_utc`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_returns_current_utc_timestamp() {
        let before = OffsetDateTime::now_utc();
        let now = SystemClock.now();
        let after = OffsetDateTime::now_utc();
        assert!(now >= before && now <= after);
    }
}
