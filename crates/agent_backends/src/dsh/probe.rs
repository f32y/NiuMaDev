//! CLI verification and onboarding discovery for DeepSeek Harness (DSH).

use std::collections::BTreeMap;

use futures::stream::{self, StreamExt};
use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::drivers::resolve_dsh_command;
use nmd_agent_core::harness::{HarnessProbe, OnboardingDetectState, OnboardingHarnessCandidate};
use nmd_agent_core::normalize_common::{ensure_npx_yes_arg, extract_pinned_dsh_package_version};
use nmd_agent_core::time::now_ms;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::{HarnessType, ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;

use super::config::DshConfigOps;
use crate::shared::probe_helpers::{
    MAX_CONCURRENT_ONBOARDING_PROBES, build_provider_probe_env, probe_resolved_cli_version,
};

pub(crate) struct DshProbe;

async fn verify_dsh_provider(
    provider: &ProviderConfig,
    base_env: &BTreeMap<String, String>,
    ignore_disabled: bool,
) -> ProviderStatusSnapshot {
    let checked_at_ms = now_ms();

    if !provider.enabled && !ignore_disabled {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::Disabled,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: None,
            discovered_models: None,
        };
    }

    let full_env = build_provider_probe_env(provider, &DshConfigOps, base_env, None);
    let parsed = resolve_dsh_command(&provider.options.command);

    if parsed.executable.is_empty() {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::Error,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: Some("Command path cannot be empty".to_string()),
            discovered_models: None,
        };
    }

    let Some(resolved_path) = LoginShellEnv::resolve_executable(&parsed.executable, &full_env)
    else {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::NotFound,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: Some(format!(
                "Executable '{}' was not found in PATH",
                parsed.executable
            )),
            discovered_models: None,
        };
    };

    if parsed.is_npx
        && let Some(pinned) = extract_pinned_dsh_package_version(&parsed.prefix_args)
    {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::Ready,
            installed: true,
            resolved_path: Some(resolved_path.to_string_lossy().into_owned()),
            version: Some(pinned),
            checked_at_ms,
            error: None,
            discovered_models: None,
        };
    }

    let probe_args = if parsed.is_npx {
        ensure_npx_yes_arg(&parsed.prefix_args)
    } else {
        parsed.prefix_args
    };

    probe_resolved_cli_version(
        &provider.id,
        resolved_path,
        probe_args,
        &full_env,
        false,
        checked_at_ms,
    )
    .await
}

async fn detect_dsh_onboarding_candidate(
    provider: &ProviderConfig,
    base_env: &BTreeMap<String, String>,
    provider_envs: &BTreeMap<ProviderId, BTreeMap<String, String>>,
) -> OnboardingHarnessCandidate {
    let parsed = resolve_dsh_command(&provider.options.command);
    let provider_env = provider_envs.get(&provider.id).unwrap_or(base_env);

    if parsed.is_npx {
        let full_env =
            build_provider_probe_env(provider, &DshConfigOps, base_env, Some(provider_envs));

        // Prefer a locally installed `dsh` binary over reporting on-demand `npx`.
        if let Some(local_dsh) = LoginShellEnv::resolve_executable("dsh", &full_env) {
            let snap = probe_resolved_cli_version(
                &provider.id,
                local_dsh,
                Vec::new(),
                &full_env,
                false,
                now_ms(),
            )
            .await;

            if snap.installed && snap.status == ProviderStatus::Ready {
                return OnboardingHarnessCandidate {
                    existing_provider_id: Some(provider.id.clone()),
                    acp_preset_id: None,
                    name: provider.name.clone(),
                    icon: provider.icon.clone(),
                    ty: provider.ty(),
                    is_builtin: provider.is_builtin,
                    detect_state: OnboardingDetectState::Installed,
                    resolved_path: snap.resolved_path,
                    version: snap.version,
                    currently_enabled: Some(provider.enabled),
                };
            }
        }

        if let Some(npx_path) = LoginShellEnv::resolve_executable(&parsed.executable, &full_env) {
            let version = extract_pinned_dsh_package_version(&parsed.prefix_args);

            return OnboardingHarnessCandidate {
                existing_provider_id: Some(provider.id.clone()),
                acp_preset_id: None,
                name: provider.name.clone(),
                icon: provider.icon.clone(),
                ty: provider.ty(),
                is_builtin: provider.is_builtin,
                detect_state: OnboardingDetectState::AvailableViaPackageRunner {
                    runner: parsed.executable,
                },
                resolved_path: Some(npx_path.to_string_lossy().into_owned()),
                version,
                currently_enabled: Some(provider.enabled),
            };
        }

        return OnboardingHarnessCandidate {
            existing_provider_id: Some(provider.id.clone()),
            acp_preset_id: None,
            name: provider.name.clone(),
            icon: provider.icon.clone(),
            ty: provider.ty(),
            is_builtin: provider.is_builtin,
            detect_state: OnboardingDetectState::NotFound,
            resolved_path: None,
            version: None,
            currently_enabled: Some(provider.enabled),
        };
    }

    let snap = verify_dsh_provider(provider, provider_env, true).await;

    let detect_state = if snap.installed && snap.status == ProviderStatus::Ready {
        OnboardingDetectState::Installed
    } else {
        OnboardingDetectState::NotFound
    };

    OnboardingHarnessCandidate {
        existing_provider_id: Some(provider.id.clone()),
        acp_preset_id: None,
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

impl HarnessProbe for DshProbe {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        Box::pin(verify_dsh_provider(provider, base_env, ignore_disabled))
    }

    fn detect_onboarding_candidates<'a>(
        &'a self,
        existing: &'a [ProviderConfig],
        base_env: &'a BTreeMap<String, String>,
        provider_envs: &'a BTreeMap<ProviderId, BTreeMap<String, String>>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>> {
        Box::pin(async move {
            let futs: Vec<BoxFuture<'_, OnboardingHarnessCandidate>> = existing
                .iter()
                .filter(|p| p.ty() == HarnessType::Dsh)
                .map(|provider| {
                    Box::pin(detect_dsh_onboarding_candidate(
                        provider,
                        base_env,
                        provider_envs,
                    )) as BoxFuture<'_, OnboardingHarnessCandidate>
                })
                .collect();

            stream::iter(futs)
                .buffered(MAX_CONCURRENT_ONBOARDING_PROBES)
                .collect()
                .await
        })
    }
}
