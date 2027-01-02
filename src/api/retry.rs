use std::time::Duration;

use crate::agent::overflow;
use crate::api::error::Entry;
use crate::config::limits;
use crate::conversation::error::ErrorInfo;

/// How long to wait before retrying after `attempt` failed with `error`, `spent` after the first
/// began, or `None` to give up.
pub fn delay(
    error: &ErrorInfo,
    retry_after: Option<Duration>,
    attempt: u32,
    spent: Duration,
) -> Option<Duration> {
    let policy = &limits::get().retry;
    let over = attempt >= policy.max_attempts.value || spent >= policy.give_up_after_secs.secs();
    if over || !retryable(error) {
        return None;
    }
    if let Some(wait) = retry_after {
        return (wait <= policy.max_retry_after_secs.secs()).then_some(wait);
    }
    let base = policy
        .initial_delay_ms
        .value
        .saturating_mul(u64::from(policy.factor.value).saturating_pow(attempt - 1))
        .min(policy.max_delay_ms.value);
    let spread = base * policy.jitter_pct.value / 100;
    let jittered = base - spread + fastrand::u64(0..=spread * 2);
    Some(Duration::from_millis(jittered))
}

/// crowbot's word, else the catalog's; otherwise rate limits and server errors are worth another
/// try, and client errors would fail the same way again. So would a conversation that is too long.
pub fn retryable(error: &ErrorInfo) -> bool {
    let entry = Entry::of(error);
    let by_status = match error.status {
        Some(status) => matches!(status, 429 | 500..=599),
        None => entry.retry_inside,
    };
    !overflow::refused(error) && error.retry.or(entry.retry).unwrap_or(by_status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delay(error: &ErrorInfo, after: Option<Duration>, attempt: u32) -> Option<Duration> {
        super::delay(error, after, attempt, Duration::ZERO)
    }

    fn error(kind: &str, status: Option<u16>) -> ErrorInfo {
        ErrorInfo {
            status,
            ..ErrorInfo::local(kind, "x")
        }
    }

    #[test]
    fn backs_off_with_jitter_inside_bounds() {
        let err = error("upstream_unavailable", Some(503));
        for attempt in 1..4 {
            let d = delay(&err, None, attempt).unwrap().as_millis() as u64;
            let base = 2000 * 2u64.pow(attempt - 1);
            assert!(
                d >= base * 3 / 4 && d <= base * 5 / 4,
                "attempt {attempt}: {d}ms"
            );
        }
    }

    #[test]
    fn gives_up_after_max_attempts() {
        let max = limits::get().retry.max_attempts.value;
        assert!(delay(&error("network", None), None, max).is_none());
    }

    #[test]
    fn gives_up_once_the_tries_together_took_too_long() {
        let err = error("upstream_unavailable", Some(503));
        let limit = limits::get().retry.give_up_after_secs.secs();
        let just_under = limit - Duration::from_secs(1);
        assert!(super::delay(&err, None, 2, just_under).is_some());
        assert!(super::delay(&err, None, 2, limit).is_none());
    }

    #[test]
    fn honours_retry_after_up_to_the_cap() {
        let err = error("rate_limited", Some(429));
        assert_eq!(
            delay(&err, Some(Duration::from_secs(4)), 1),
            Some(Duration::from_secs(4))
        );
        assert_eq!(delay(&err, Some(Duration::from_secs(3600)), 1), None);
    }

    #[test]
    fn does_not_retry_what_will_fail_again() {
        assert!(delay(&error("insufficient_balance", Some(402)), None, 1).is_none());
        assert!(delay(&error("http_error", Some(404)), None, 1).is_none());
        assert!(delay(&error("http_error", Some(502)), None, 1).is_some());
        // A vendor's own status passes through: its 400 is final, its 429 is not.
        assert!(delay(&error("upstream_error", Some(400)), None, 1).is_none());
        assert!(delay(&error("upstream_error", Some(429)), None, 1).is_some());
    }

    #[test]
    fn the_catalog_flag_decides_and_the_status_only_fills_in() {
        assert!(!retryable(&error("pow_required", Some(428))));
        assert!(!retryable(&error("price_fault", Some(503))));
        assert!(retryable(&error("upstream_unavailable", Some(503))));
        assert!(retryable(&error("network", None)));
        assert!(retryable(&error("a_kind_from_a_newer_crowbot", Some(503))));
        assert!(!retryable(&error("a_kind_from_a_newer_crowbot", Some(409))));
        assert!(!retryable(&error("bad_stream", None)));
    }

    #[test]
    fn crowbots_word_beats_the_catalog() {
        let told = |kind: &str, retry| ErrorInfo {
            retry: Some(retry),
            ..error(kind, Some(503))
        };
        assert!(retryable(&told("price_fault", true)));
        assert!(!retryable(&told("upstream_unavailable", false)));
    }

    #[test]
    fn a_vendor_that_fails_inside_a_reply_is_asked_again_unless_it_was_too_much_to_read() {
        assert!(retryable(&error("upstream_error", None)));
        let long = ErrorInfo::local("upstream_error", "Prompt is too long: 210000 tokens");
        assert!(!retryable(&long));
    }
}
