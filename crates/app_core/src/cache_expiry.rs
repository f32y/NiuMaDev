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
