//! Subscription quota probing and live quota tracking across registered harnesses.

pub use nmd_agent_core::harness::{QuotaProbeEnv, QuotaProbeOutcome};
pub use service::{
    ProviderQuotaService, QUOTA_AUTO_REFRESH_TTL_MS, QUOTA_LIVE_COALESCE_MS, QUOTA_PROBE_TIMEOUT,
    QuotaActorRunner, QuotaProbeBackend, QuotaServiceConfig, is_subscription_quota_provider,
    is_subscription_quota_provider_in_registry,
};

pub mod service;

#[cfg(test)]
mod tests;
