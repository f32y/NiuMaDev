//! Pure prompt cache TTL expiration evaluation and wakeup delay math.

pub const EXPIRED_REFRESH_INTERVAL_MS: u64 = 30_000;
pub const MAX_CACHE_TIMER_DELAY_MS: u64 = 2_147_483_647;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheExpiryEvaluation {
    pub expired: bool,
    pub elapsed_ms: u64,
    pub ttl_ms: u64,
    pub ttl_minutes: u32,
    pub remaining_ms: u64,
}

/// Evaluates whether the prompt cache has exceeded its configured TTL since the last model
/// activity timestamp.
pub fn evaluate_cache_expiry(
    last_model_activity_at_ms: Option<u64>,
    ttl_minutes: Option<u32>,
    now_ms: u64,
) -> Option<CacheExpiryEvaluation> {
    let last_activity = last_model_activity_at_ms?;
    let ttl_min = ttl_minutes.filter(|&minutes| minutes > 0)?;

    let ttl_ms = u64::from(ttl_min).saturating_mul(60_000);
    let elapsed_ms = now_ms.saturating_sub(last_activity);
    let remaining_ms = ttl_ms.saturating_sub(elapsed_ms);

    Some(CacheExpiryEvaluation {
        expired: elapsed_ms >= ttl_ms,
        elapsed_ms,
        ttl_ms,
        ttl_minutes: ttl_min,
        remaining_ms,
    })
}

/// Computes the next wakeup delay in milliseconds for the cache expiry timer.
///
/// - Before expiry: wakes once right after the TTL boundary (`remaining_ms + 50ms`), so idle
///   sessions incur zero periodic wakeups.
/// - After expiry: refreshes the displayed elapsed duration every 30 seconds.
pub fn next_cache_timer_delay_ms(eval: CacheExpiryEvaluation) -> u64 {
    if eval.expired {
        EXPIRED_REFRESH_INTERVAL_MS
    } else {
        eval.remaining_ms
            .saturating_add(50)
            .min(MAX_CACHE_TIMER_DELAY_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_cache_expiry_handles_missing_and_boundary_inputs() {
        assert_eq!(evaluate_cache_expiry(None, Some(5), 1_000_000), None);
        assert_eq!(evaluate_cache_expiry(Some(100_000), None, 1_000_000), None);
        assert_eq!(
            evaluate_cache_expiry(Some(100_000), Some(0), 1_000_000),
            None
        );

        let before =
            evaluate_cache_expiry(Some(1_000), Some(5), 1_000 + 299_999).expect("valid evaluation");
        assert!(!before.expired);
        assert_eq!(before.elapsed_ms, 299_999);
        assert_eq!(before.remaining_ms, 1);
        assert_eq!(next_cache_timer_delay_ms(before), 51);

        let exact =
            evaluate_cache_expiry(Some(1_000), Some(5), 1_000 + 300_000).expect("valid evaluation");
        assert!(exact.expired);
        assert_eq!(exact.elapsed_ms, 300_000);
        assert_eq!(exact.remaining_ms, 0);
        assert_eq!(
            next_cache_timer_delay_ms(exact),
            EXPIRED_REFRESH_INTERVAL_MS
        );

        // Clock moving backwards must clamp elapsed to 0 instead of underflowing.
        let skewed = evaluate_cache_expiry(Some(500_000), Some(5), 400_000).expect("clamped");
        assert!(!skewed.expired);
        assert_eq!(skewed.elapsed_ms, 0);
        assert_eq!(skewed.remaining_ms, 300_000);
    }
}
