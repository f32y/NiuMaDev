//! Subscription quota probing context, outcomes, and normalized live telemetry updates.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use nmd_base::FieldUpdate;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::quota::{ProviderQuotaSnapshot, QuotaExtraUsage, QuotaWindow};
use nmd_storage::provider::ProviderConfig;

use crate::agent_client::{BoxFuture, SharedAgentClient};
use crate::error::ChatError;

/// Resolved environment and working directory inputs prepared for a single quota probe.
#[derive(Clone, Debug, Default)]
pub struct QuotaProbeEnv {
    pub env: BTreeMap<String, String>,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub cwd: PathBuf,
    pub debug_log_path: Option<PathBuf>,
}

/// Inputs passed to [`HarnessQuota::probe`] by the quota polling actor.
pub struct QuotaProbeContext<'a> {
    pub provider: &'a ProviderConfig,
    pub env: &'a QuotaProbeEnv,
    pub active_client: Option<SharedAgentClient>,
    pub checked_at_ms: u64,
    pub timeout: Duration,
}

/// Standardized result returned by a quota probe or live control-channel read.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaProbeOutcome {
    pub snapshot: ProviderQuotaSnapshot,
}

/// Harness-normalized live rate-limit update forwarded through `ProviderTelemetrySink`.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedQuotaUpdate {
    pub harness_type: HarnessType,
    pub windows: Vec<QuotaWindow>,
    pub extra_usage: FieldUpdate<QuotaExtraUsage>,
    pub plan_type: Option<String>,
    pub email: Option<String>,
    pub require_display_data: bool,
}

/// Optional subscription quota probing capability implemented by harnesses with plan limits.
pub trait HarnessQuota: Send + Sync {
    /// Minimum timeout floor honored by the quota actor when scheduling this harness's probe.
    fn min_probe_timeout(&self) -> Duration {
        Duration::from_secs(15)
    }

    /// Executes a quota probe and returns a normalized [`ProviderQuotaSnapshot`].
    fn probe<'a>(
        &'a self,
        ctx: QuotaProbeContext<'a>,
    ) -> BoxFuture<'a, Result<QuotaProbeOutcome, ChatError>>;

    /// Clears cached quota metadata (such as provider-scoped window names) when provider
    /// settings or credentials change.
    fn invalidate_cache(&self, _provider_id: Option<&ProviderId>) {}
}
