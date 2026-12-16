//! Bounded jitter helpers for Codex retries and periodic background refreshes.

use std::time::Duration;
use uuid::Uuid;

const RETRY_JITTER_MIN_MS: u64 = 50;
const RETRY_JITTER_SPAN_MS: u64 = 200; // [50ms, 250ms)

const QUOTA_FAILURE_REFRESH_MIN_MS: u64 = 1_000;
const QUOTA_FAILURE_REFRESH_SPAN_MS: u64 = 2_000; // [1s, 3s)

const PERIODIC_REFRESH_JITTER_PER_MILLE: u128 = 200; // +[0, 20%)

pub(crate) fn random_jitter_sample() -> u64 {
    Uuid::new_v4().as_u128() as u64
}

/// Same-key retry additive jitter for Codex: `[50ms, 250ms)`.
pub(crate) fn codex_same_key_retry_jitter(sample: u64) -> Duration {
    Duration::from_millis(RETRY_JITTER_MIN_MS + (sample % RETRY_JITTER_SPAN_MS))
}

/// Delayed quota re-check after Codex 429 rejection: `[1s, 3s)`.
#[allow(dead_code)]
pub(crate) fn codex_quota_failure_refresh_delay(sample: u64) -> Duration {
    Duration::from_millis(QUOTA_FAILURE_REFRESH_MIN_MS + (sample % QUOTA_FAILURE_REFRESH_SPAN_MS))
}

/// Additive periodic refresh jitter: `[0, 20% * interval)`. Never shortens the interval.
pub(crate) fn periodic_refresh_jitter(sample: u64, interval: Duration) -> Duration {
    let max_nanos = interval.as_nanos() * PERIODIC_REFRESH_JITTER_PER_MILLE / 1_000;
    if max_nanos == 0 {
        return Duration::ZERO;
    }
    let nanos = (u128::from(sample) % max_nanos).min(u64::MAX as u128);
    Duration::from_nanos(nanos as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_helpers_stay_within_documented_bounds() {
        for sample in [0_u64, 1, 7, 199, 200, 123_456_789, u64::MAX] {
            let retry = codex_same_key_retry_jitter(sample);
            assert!(retry >= Duration::from_millis(50));
            assert!(retry < Duration::from_millis(250));

            let quota = codex_quota_failure_refresh_delay(sample);
            assert!(quota >= Duration::from_secs(1));
            assert!(quota < Duration::from_secs(3));

            let periodic = periodic_refresh_jitter(sample, Duration::from_secs(60));
            assert!(periodic < Duration::from_secs(12));
        }
        assert_eq!(periodic_refresh_jitter(42, Duration::ZERO), Duration::ZERO);
    }
}
