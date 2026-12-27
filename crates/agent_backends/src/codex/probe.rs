//! CLI verification and onboarding discovery for Codex.

use std::collections::BTreeMap;

use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::harness::{HarnessProbe, OnboardingHarnessCandidate};
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{HarnessType, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;

use super::config::CodexConfigOps;
use crate::shared::probe_helpers::{
    detect_native_onboarding_candidates, verify_standard_cli_provider,
};

pub(crate) struct CodexProbe;

impl HarnessProbe for CodexProbe {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        Box::pin(verify_standard_cli_provider(
            provider,
            &CodexConfigOps,
            false,
            ignore_disabled,
            base_env,
        ))
    }

    fn detect_onboarding_candidates<'a>(
        &'a self,
        existing: &'a [ProviderConfig],
        base_env: &'a BTreeMap<String, String>,
        provider_envs: &'a BTreeMap<ProviderId, BTreeMap<String, String>>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>> {
        Box::pin(detect_native_onboarding_candidates(
            HarnessType::Codex,
            &CodexConfigOps,
            false,
            existing,
            base_env,
            provider_envs,
        ))
    }
}
