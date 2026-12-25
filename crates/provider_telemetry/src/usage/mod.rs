//! Local token usage collection via headless `npx ccusage@latest` polling.

pub use ccusage::{
    CCUSAGE_OFFLINE_PACKAGE_SPEC, CCUSAGE_PACKAGE_SPEC, CCUSAGE_PROBE_TIMEOUT, apply_ccusage_env,
    build_ccusage_args, compute_since_date, format_ccusage_date_arg, format_iso_date,
    local_date_from_ms, normalize_ccusage_response, parse_ccusage_json, probe_ccusage_token_usage,
};
pub use service::{
    RefreshTokenUsageOptions, ResolvedTokenUsageContext, TOKEN_USAGE_AUTO_REFRESH_TTL_MS,
    TokenUsageActorRunner, TokenUsageProbeBackend, TokenUsageService, TokenUsageServiceConfig,
};

pub mod ccusage;
pub mod service;

#[cfg(test)]
mod tests;
