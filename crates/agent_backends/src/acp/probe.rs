//! CLI verification and onboarding preset scanning for ACP harnesses.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use futures::stream::{self, StreamExt};
use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::harness::{
    HarnessProbe, HarnessTemplate, OnboardingDetectState, OnboardingHarnessCandidate,
};
use nmd_agent_core::time::now_ms;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::{HarnessType, ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;

use crate::acp::config::AcpConfigOps;
use crate::acp::descriptor::acp_capabilities;
use crate::acp::presets::{ACP_TEMPLATES, find_acp_template};
use crate::shared::probe_helpers::{
    MAX_CONCURRENT_ONBOARDING_PROBES, probe_resolved_cli_version, verify_standard_cli_provider,
};

async fn probe_existing_acp_candidate(
    provider: &ProviderConfig,
    base_env: &BTreeMap<String, String>,
    provider_envs: &BTreeMap<ProviderId, BTreeMap<String, String>>,
) -> OnboardingHarnessCandidate {
    let acp_preset_id = provider
        .options
        .preset
        .as_deref()
        .and_then(find_acp_template)
        .and_then(|template| template.preset_id);

    let provider_env = provider_envs.get(&provider.id).unwrap_or(base_env);

    let snap = verify_standard_cli_provider(
        provider,
        &AcpConfigOps,
        acp_capabilities().tolerates_version_probe_failure,
        true,
        provider_env,
    )
    .await;

    let detect_state = if snap.installed && snap.status == ProviderStatus::Ready {
        OnboardingDetectState::Installed
    } else {
        OnboardingDetectState::NotFound
    };

    OnboardingHarnessCandidate {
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
    }
}

async fn probe_acp_preset_candidate(
    template: &'static HarnessTemplate,
    preset_id: &'static str,
    resolved_path: PathBuf,
    base_env: &BTreeMap<String, String>,
) -> OnboardingHarnessCandidate {
    let synthetic_id = ProviderId::from(preset_id);

    let snap = probe_resolved_cli_version(
        &synthetic_id,
        resolved_path,
        Vec::new(),
        base_env,
        acp_capabilities().tolerates_version_probe_failure,
        now_ms(),
    )
    .await;

    OnboardingHarnessCandidate {
        existing_provider_id: None,
        acp_preset_id: Some(preset_id),
        name: template.label.to_string(),
        icon: template.icon.to_string(),
        ty: HarnessType::Acp,
        is_builtin: false,
        detect_state: OnboardingDetectState::Installed,
        resolved_path: snap.resolved_path,
        version: snap.version,
        currently_enabled: None,
    }
}

pub(crate) struct AcpProbe;

impl HarnessProbe for AcpProbe {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        Box::pin(verify_standard_cli_provider(
            provider,
            &AcpConfigOps,
            acp_capabilities().tolerates_version_probe_failure,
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

            let existing_futs: Vec<BoxFuture<'_, OnboardingHarnessCandidate>> = acp_existing
                .into_iter()
                .map(|provider| {
                    Box::pin(probe_existing_acp_candidate(
                        provider,
                        base_env,
                        provider_envs,
                    )) as BoxFuture<'_, OnboardingHarnessCandidate>
                })
                .collect();

            let preset_futs: Vec<BoxFuture<'_, OnboardingHarnessCandidate>> = ACP_TEMPLATES
                .iter()
                .filter_map(|template| {
                    let preset_id = template.preset_id?;
                    let cmd = template.default_command.trim();

                    if cmd.is_empty()
                        || configured_presets.contains(&preset_id.to_ascii_lowercase())
                        || configured_commands.contains(&cmd.to_ascii_lowercase())
                    {
                        return None;
                    }

                    let resolved_path = LoginShellEnv::resolve_executable(cmd, base_env)?;

                    Some(Box::pin(probe_acp_preset_candidate(
                        template,
                        preset_id,
                        resolved_path,
                        base_env,
                    ))
                        as BoxFuture<'_, OnboardingHarnessCandidate>)
                })
                .collect();

            let existing_fut = stream::iter(existing_futs)
                .buffered(MAX_CONCURRENT_ONBOARDING_PROBES)
                .collect::<Vec<_>>();
            let presets_fut = stream::iter(preset_futs)
                .buffered(MAX_CONCURRENT_ONBOARDING_PROBES)
                .collect::<Vec<_>>();

            let (mut candidates, preset_candidates) = tokio::join!(existing_fut, presets_fut);
            candidates.extend(preset_candidates);

            candidates
        })
    }
}
