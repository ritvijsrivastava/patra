//! Rate-limit policy for the Gmail client: request pacing, rate-limit detection and retry backoff.
//! The quota is per user, so every call shares one [`Pacing`].

use std::time::Duration;
use tokio::time::Instant;

/// Starting time between request starts: 5 requests per second. On a real mailbox Gmail answered
/// 403 after about 340 `messages.get` calls in a minute (5.7 per second), far below the 20 per
/// second that 6,000 units per minute would allow. Start under that and slow down whenever Gmail
/// pushes back anyway (see [`Pacing::slow_down`]).
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// Slowest pace the client will fall back to: one request per second.
const MAX_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
/// The quota window is one minute, so the pace is adjusted at most once per minute.
const SLOW_DOWN_COOLDOWN: Duration = Duration::from_secs(60);
/// Retries after a rate-limit response before giving up. With the backoff below this waits about 5 minutes in total.
pub const MAX_RETRIES: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Request scheduling shared by every call, because the quota is per user, not per request.
pub struct Pacing {
    /// Earliest time the next request may start.
    next_start: Instant,
    /// Time between request starts. Only ever grows, up to [`MAX_REQUEST_INTERVAL`].
    interval: Duration,
    /// When the interval was last increased.
    last_slow_down: Option<Instant>,
    /// No request may start before this, after a rate-limit response.
    paused_until: Instant,
}

impl Pacing {
    pub fn new() -> Self {
        Self {
            next_start: Instant::now(),
            interval: MIN_REQUEST_INTERVAL,
            last_slow_down: None,
            paused_until: Instant::now(),
        }
    }

    /// Removes the delay between requests, so tests do not wait.
    #[cfg(test)]
    pub fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    /// Reserves the next start slot and returns when it is.
    pub fn reserve(&mut self) -> Instant {
        let at = self.next_start.max(Instant::now());
        self.next_start = at + self.interval;
        at
    }

    /// No request may start for `wait`. Returns true if this starts a new pause, false if one
    /// was already running (requests in flight fail together, so most calls are the latter).
    pub fn hold_off(&mut self, wait: Duration) -> bool {
        let now = Instant::now();
        let new_pause = self.paused_until <= now;
        self.paused_until = self.paused_until.max(now + wait);
        self.next_start = self.next_start.max(self.paused_until);
        new_pause
    }

    /// Increases the interval by 50%, at most once per [`SLOW_DOWN_COOLDOWN`]. The quota is
    /// counted per minute, so once a minute's budget is spent every request fails until the
    /// minute ends, whatever the pace. Slowing down again for those failures would only crawl.
    /// Returns the new interval if it changed.
    pub fn slow_down(&mut self) -> Option<Duration> {
        let cooling_down = self
            .last_slow_down
            .is_some_and(|t| t.elapsed() < SLOW_DOWN_COOLDOWN);
        if cooling_down || self.interval >= MAX_REQUEST_INTERVAL {
            return None;
        }
        self.interval = (self.interval * 3 / 2).min(MAX_REQUEST_INTERVAL);
        self.last_slow_down = Some(Instant::now());
        Some(self.interval)
    }
}

/// Gmail signals rate limiting with 429, or with 403 and a `rateLimitExceeded` reason.
/// `userRateLimitExceeded` is the per-user variant of the same error.
pub fn is_rate_limited(status: u16, body: &str) -> bool {
    status == 429
        || (status == 403
            && (body.contains("rateLimitExceeded") || body.contains("userRateLimitExceeded")))
}

/// How long to wait before retry number `retry` (0-based). `jitter` is in `[0, 1)`.
/// A server-provided `Retry-After` wins. Otherwise the wait doubles from 4 s up to
/// [`MAX_BACKOFF`] (quota windows last a minute, so shorter waits mostly fail again), randomised to between 50% and 100% so parallel clients do not retry in step.
pub fn backoff_delay(retry: u32, retry_after: Option<Duration>, jitter: f64) -> Duration {
    if let Some(wait) = retry_after {
        return wait;
    }
    let ceiling = Duration::from_secs(4 << retry.min(4)).min(MAX_BACKOFF);
    ceiling.mul_f64(0.5 + jitter / 2.0)
}

/// A uniform random number in `[0, 1)`.
pub fn jitter() -> f64 {
    let mut bytes = [0u8; 4];
    // If the OS cannot provide randomness the bytes stay zero: the shortest wait, which is harmless.
    let _ = getrandom::fill(&mut bytes);
    f64::from(u32::from_le_bytes(bytes)) / (f64::from(u32::MAX) + 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_detection() {
        assert!(is_rate_limited(429, ""));
        assert!(is_rate_limited(
            403,
            r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#
        ));
        assert!(is_rate_limited(
            403,
            r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#
        ));
        assert!(!is_rate_limited(
            403,
            r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#
        ));
        assert!(!is_rate_limited(500, ""));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let at = |retry| backoff_delay(retry, None, 0.999_999);
        assert!(at(0) <= Duration::from_secs(4));
        assert!(at(3) > Duration::from_secs(31) && at(3) <= Duration::from_secs(32));
        assert_eq!(
            backoff_delay(20, None, 0.0),
            Duration::from_secs(30),
            "capped at 60 s, then halved by jitter 0"
        );
        assert!(at(20) <= MAX_BACKOFF);
    }

    #[test]
    fn backoff_honors_retry_after() {
        assert_eq!(
            backoff_delay(0, Some(Duration::from_secs(90)), 0.5),
            Duration::from_secs(90)
        );
    }

    #[test]
    fn jitter_is_in_range() {
        for _ in 0..100 {
            assert!((0.0..1.0).contains(&jitter()));
        }
    }

    #[tokio::test]
    async fn only_the_first_rate_limit_of_a_pause_is_new() {
        let mut pacing = Pacing::new();
        assert!(pacing.hold_off(Duration::from_secs(5)));
        assert!(!pacing.hold_off(Duration::from_secs(2)));
        assert!(pacing.reserve() > Instant::now() + Duration::from_secs(4));
    }

    #[tokio::test]
    async fn slowing_down_happens_once_per_cooldown_and_is_capped() {
        let mut pacing = Pacing::new();
        pacing.set_interval(Duration::from_millis(100));
        assert_eq!(pacing.slow_down(), Some(Duration::from_millis(150)));
        // Failures right after the change come from the spent minute, not from the new pace.
        assert_eq!(pacing.slow_down(), None);
        // A minute later, failures do count.
        pacing.last_slow_down = Instant::now().checked_sub(SLOW_DOWN_COOLDOWN);
        assert_eq!(pacing.slow_down(), Some(Duration::from_millis(225)));
        pacing.last_slow_down = None;
        pacing.interval = MAX_REQUEST_INTERVAL;
        assert_eq!(pacing.slow_down(), None);
    }
}
