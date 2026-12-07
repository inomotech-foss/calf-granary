//! Pausing writes to a store that is full or keeps failing.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// How long writes to a store pause.
const WRITE_PAUSE: Duration = Duration::from_mins(5);

/// How many writes in a row may fail before writes pause.
const FAILURE_LIMIT: u32 = 3;

/// Why writes to a store are paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PauseReason {
    /// The bucket refused a write because it is full.
    Full,
    /// Several writes in a row failed.
    Failing,
}

/// A pause of the writes to a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pause {
    /// Why writes are paused.
    pub(crate) reason: PauseReason,
    /// How long until writes resume.
    pub(crate) retry_after: Duration,
}

/// Whether writes to a store work, and when paused writes resume.
#[derive(Debug, Default)]
pub(super) struct WriteHealth {
    /// When writes resume, and why they paused.
    paused: Mutex<Option<(Instant, PauseReason)>>,
    /// Writes that failed since the last one that worked.
    failures: AtomicU32,
}

impl WriteHealth {
    /// The current pause, if writes are paused.
    pub(super) fn paused(&self, now: Instant) -> Option<Pause> {
        let (until, reason) = (*self.paused.lock().unwrap_or_else(PoisonError::into_inner))?;
        let retry_after = until
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())?;
        Some(Pause {
            reason,
            retry_after,
        })
    }

    /// Pauses writes.
    pub(super) fn pause(&self, now: Instant, reason: PauseReason) -> Pause {
        *self.paused.lock().unwrap_or_else(PoisonError::into_inner) =
            now.checked_add(WRITE_PAUSE).map(|until| (until, reason));
        self.failures.store(0, Ordering::Relaxed);
        Pause {
            reason,
            retry_after: WRITE_PAUSE,
        }
    }

    /// Counts a failed write. Returns whether enough writes failed in a row
    /// that writes should pause.
    pub(super) fn failed(&self) -> bool {
        self.failures
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
            >= FAILURE_LIMIT
    }

    /// Counts a write that worked.
    pub(super) fn succeeded(&self) {
        self.failures.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_writes_for_a_while() {
        let health = WriteHealth::default();
        let now = Instant::now();
        assert_eq!(health.paused(now), None, "writes start unpaused");
        health.pause(now, PauseReason::Full);
        assert_eq!(
            health.paused(now + Duration::from_mins(1)),
            Some(Pause {
                reason: PauseReason::Full,
                retry_after: Duration::from_mins(4),
            }),
            "the rest of the pause is reported"
        );
        assert_eq!(
            health.paused(now + WRITE_PAUSE),
            None,
            "writes resume after the pause"
        );
    }

    #[test]
    fn trips_after_failures_in_a_row() {
        let health = WriteHealth::default();
        assert!(!health.failed(), "one failure is tolerated");
        health.succeeded();
        assert!(!health.failed(), "a success resets the count");
        assert!(!health.failed(), "two failures are tolerated");
        assert!(health.failed(), "the third failure in a row trips");
        health.pause(Instant::now(), PauseReason::Failing);
        assert!(!health.failed(), "a pause resets the count");
    }
}
