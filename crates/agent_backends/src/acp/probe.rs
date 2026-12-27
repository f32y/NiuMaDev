//! CLI verification and onboarding preset scanning for ACP harnesses.

use std::collections::{BTreeMap, HashSet};

use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::harness::{HarnessProbe, OnboardingDetectState, OnboardingHarnessCandidate};
use nmd_agent_core::time::now_ms;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::{HarnessType, ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;

use super::config::AcpConfigOps;
use super::presets::{ALL_ACP_PRESETS, find_acp_preset};
use crate::shared::probe_helpers::{probe_resolved_cli_version, verify_standard_cli_provider};

pub(crate) struct AcpProbe;

impl HarnessProbe for AcpProbe {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        Box::pin(verify_standard_cli_provider(
            provider,
            &AcpConfigOps,
            true,
            false,
            base_env,
        ))
    }

    fn detect_onboarding_candidates<'a>(
        &'a self,
        existing: &'a [ProviderConfig],
        base_env: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>> {
        Box::pin(async move {
            let acp_existing: Vec<&ProviderConfig> = existing
                .iter()
                .filter(|provider| provider.ty() == HarnessType::Acp)
                .collect();

            let mut configured_presets: HashSet<String> = HashSet::new();
            let mut configured_commands: HashSet<String> = HashSet::new();

            for provider in &acp_existing {
                if let Some(preset) = provider.options.preset.as_deref()
                    && !preset.trim().is_empty()
                {
                    configured_presets.insert(preset.trim().to_ascii_lowercase());
                }

                let cmd = provider.options.command.trim();

                if !cmd.is_empty() {
                    configured_commands.insert(cmd.to_ascii_lowercase());
                }
            }

            let mut candidates = Vec::with_capacity(acp_existing.len());

            for provider in acp_existing {
                let acp_preset_id = provider
                    .options
                    .preset
                    .as_deref()
                    .and_then(find_acp_preset)
                    .map(|plugin| plugin.preset_id());

                let snap =
                    verify_standard_cli_provider(provider, &AcpConfigOps, true, true, base_env)
                        .await;

                let detect_state = if snap.installed && snap.status == ProviderStatus::Ready {
                    OnboardingDetectState::Installed
                } else {
                    OnboardingDetectState::NotFound
                };

                candidates.push(OnboardingHarnessCandidate {
                    existing_provider_id: Some(provider.id.clone()),
                    acp_preset_id,
                    name: provider.name.clone(),
                    icon: provider.icon.clone(),
                    ty: provider.ty(),
                    is_builtin: provider.is_builtin,
                    detect_state,
                    resolved_path: snap.resolved_path,
                    version: snap.version,
                    currently_enabled: Some(provider.enabled),
                });
            }

            for preset in ALL_ACP_PRESETS {
                let cmd = preset.default_command().trim();

                if cmd.is_empty() {
                    continue;
                }
                if configured_presets.contains(&preset.preset_id().to_ascii_lowercase())
                    || configured_commands.contains(&cmd.to_ascii_lowercase())
                {
                    continue;
                }
                let Some(resolved_path) = LoginShellEnv::resolve_executable(cmd, base_env) else {
                    continue;
                };

                let synthetic_id = ProviderId::from(preset.preset_id());

                let snap = probe_resolved_cli_version(
                    &synthetic_id,
                    resolved_path,
                    Vec::new(),
                    base_env,
                    true,
                    now_ms(),
                )
                .await;

                candidates.push(OnboardingHarnessCandidate {
                    existing_provider_id: None,
                    acp_preset_id: Some(preset.preset_id()),
                    name: preset.label().to_string(),
                    icon: preset.icon().to_string(),
                    ty: HarnessType::Acp,
                    is_builtin: false,
                    detect_state: OnboardingDetectState::Installed,
                    resolved_path: snap.resolved_path,
                    version: snap.version,
                    currently_enabled: None,
                });
            }

            candidates
        })
    }
}
