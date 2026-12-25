//! Subscription quota probing and live rate-limit tracking for Claude Code, Codex, and Antigravity.

pub use antigravity::{
    ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY, ANTIGRAVITY_PRINT_TIMEOUT_SECONDS,
    ANTIGRAVITY_QUOTA_PROBE_TIMEOUT, apply_antigravity_usage_env, build_antigravity_usage_args,
    normalize_antigravity_usage_response, parse_antigravity_usage_json, probe_antigravity_quota,
};
pub use claude::{
    ClaudeScopedLimitNames, normalize_claude_rate_limit_event, normalize_claude_usage_response,
    probe_claude_usage_standalone,
};
pub use codex::{
    codex_rate_limit_snapshot_to_windows, normalize_codex_rate_limit_update,
    normalize_codex_rate_limits,
};
pub use service::{
    ProviderQuotaService, QUOTA_AUTO_REFRESH_TTL_MS, QUOTA_LIVE_COALESCE_MS, QUOTA_PROBE_TIMEOUT,
    QuotaActorRunner, QuotaProbeBackend, QuotaProbeOutcome, QuotaServiceConfig,
    ResolvedQuotaProbeEnv, is_subscription_quota_provider,
};

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod service;

#[cfg(test)]
mod tests;
