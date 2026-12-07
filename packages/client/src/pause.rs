//! Pausing uploads while the server is out of space.

use core::time::Duration;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use reqwest::Response;
use reqwest::header::{HeaderMap, RETRY_AFTER};

/// How long uploads pause when the server doesn't say.
const DEFAULT_PAUSE: Duration = Duration::from_mins(5);

/// When uploads resume after the server answered `507 Insufficient Storage`.
#[derive(Debug, Default)]
pub(crate) struct Pause(Mutex<Option<Instant>>);

impl Pause {
    /// How long uploads stay paused, if they are.
    pub(crate) fn remaining(&self) -> Option<Duration> {
        let until = (*self.0.lock().unwrap_or_else(PoisonError::into_inner))?;
        until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Pauses uploads for the `Retry-After` of a response.
    pub(crate) fn start(&self, response: &Response) {
        self.pause_for(Self::retry_after(response.headers()));
    }

    /// The seconds of a `Retry-After` header, or a default without one.
    fn retry_after(headers: &HeaderMap) -> Duration {
        headers
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|seconds| seconds.parse().ok())
            .map_or(DEFAULT_PAUSE, Duration::from_secs)
    }

    /// Pauses uploads, logging when a new pause starts.
    fn pause_for(&self, pause: Duration) {
        let mut until = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if until.is_none_or(|until| until <= now) {
            tracing::warn!(
                seconds = pause.as_secs(),
                "the server is out of space, pausing uploads"
            );
        }
        *until = now.checked_add(pause);
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn reads_retry_after() {
        let mut headers = HeaderMap::new();
        assert_eq!(Pause::retry_after(&headers), DEFAULT_PAUSE, "no header");
        headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(
            Pause::retry_after(&headers),
            Duration::from_secs(120),
            "seconds"
        );
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"),
        );
        assert_eq!(Pause::retry_after(&headers), DEFAULT_PAUSE, "a date");
    }

    #[test]
    fn pauses_until_the_time_passes() {
        let pause = Pause::default();
        assert_eq!(pause.remaining(), None, "uploads start unpaused");
        pause.pause_for(Duration::from_mins(1));
        assert!(pause.remaining().is_some(), "uploads are paused");
        pause.pause_for(Duration::ZERO);
        assert_eq!(pause.remaining(), None, "uploads resume");
    }
}
