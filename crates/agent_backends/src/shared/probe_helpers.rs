//! Shared CLI version probing, onboarding candidate detection, and spawned-client model discovery.

pub(crate) use nmd_agent_core::harness::MODEL_DISCOVERY_TIMEOUT;

use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::harness::{
    HarnessConfigOps, HarnessProbe, OnboardingDetectState, OnboardingHarnessCandidate,
};
use nmd_agent_core::provider_env::parse_shell_args;
use nmd_agent_core::time::now_ms;
use nmd_agent_core::utils::{
    BoundedCommandError, BoundedCommandSpec, parse_cli_version, run_bounded_command,
};
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::{HarnessType, ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;

pub(crate) const CLI_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const MAX_CONCURRENT_ONBOARDING_PROBES: usize = 8;
const VERSION_PROBE_MAX_BYTES: usize = 4_096;

pub(crate) fn split_command_for_probe(raw_command: &str) -> (String, Vec<String>) {
    let trimmed = raw_command.trim();

    if trimmed.is_empty() {
        return (String::new(), Vec::new());
    }

    if PathBuf::from(trimmed).is_file() {
        return (trimmed.to_string(), Vec::new());
    }

    let tokens = parse_shell_args(trimmed);

    if let Some((first, rest)) = tokens.split_first() {
        (first.clone(), rest.to_vec())
    } else {
        (trimmed.to_string(), Vec::new())
    }
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// Builds the effective probe environment for `provider` by starting from any pre-resolved
/// per-provider environment (or `base_env`) and applying the harness's directory override.
pub(crate) fn build_provider_probe_env(
    provider: &ProviderConfig,
    config_ops: &dyn HarnessConfigOps,
    base_env: &BTreeMap<String, String>,
    provider_envs: Option<&BTreeMap<ProviderId, BTreeMap<String, String>>>,
) -> BTreeMap<String, String> {
    let mut full_env = provider_envs
        .and_then(|map| map.get(&provider.id))
        .cloned()
        .unwrap_or_else(|| base_env.clone());
    config_ops.apply_dir_env(&mut full_env, &provider.options);
    full_env
}

/// Probes an already-resolved CLI binary with `--version` under a bounded timeout.
pub(crate) async fn probe_resolved_cli_version(
    provider_id: &ProviderId,
    resolved_path: PathBuf,
    mut probe_prefix_args: Vec<String>,
    full_env: &BTreeMap<String, String>,
    tolerate_probe_failure: bool,
    checked_at_ms: u64,
) -> ProviderStatusSnapshot {
    let resolved_display = resolved_path.to_string_lossy().into_owned();

    let make_snapshot = |status, installed, version, error| ProviderStatusSnapshot {
        provider_id: provider_id.clone(),
        status,
        installed,
        resolved_path: Some(resolved_display.clone()),
        version,
        checked_at_ms,
        error,
        discovered_models: None,
    };

    probe_prefix_args.push("--version".to_string());
    let cwd = env::current_dir().unwrap_or_else(|_| env::temp_dir());

    match run_bounded_command(BoundedCommandSpec {
        label: "CLI version probe",
        executable: resolved_path,
        args: probe_prefix_args,
        cwd: &cwd,
        env: full_env,
        timeout: CLI_VERIFY_TIMEOUT,
        max_stdout_bytes: VERSION_PROBE_MAX_BYTES * 16,
        max_stderr_bytes: VERSION_PROBE_MAX_BYTES,
    })
    .await
    {
        Ok(output) => {
            let version = parse_cli_version(&output.stdout, &output.stderr);
            let succeeded = output.exit_code == Some(0);

            if succeeded || version.is_some() || tolerate_probe_failure {
                make_snapshot(ProviderStatus::Ready, true, version, None)
            } else {
                let detail = first_non_empty_line(&output.stderr)
                    .or_else(|| first_non_empty_line(&output.stdout))
                    .map(str::to_string)
                    .unwrap_or_else(|| match output.exit_code {
                        Some(code) => format!("Exited with status {code}"),
                        None => "Exited abnormally".to_string(),
                    });

                make_snapshot(ProviderStatus::Error, true, None, Some(detail))
            }
        }
        Err(BoundedCommandError::NotFound) => make_snapshot(
            ProviderStatus::Error,
            false,
            None,
            Some("Failed to execute CLI: executable not found".to_string()),
        ),
        Err(BoundedCommandError::SpawnFailed(err)) => make_snapshot(
            ProviderStatus::Error,
            false,
            None,
            Some(format!("Failed to execute CLI: {err}")),
        ),
        Err(BoundedCommandError::TimedOut(_)) => {
            if tolerate_probe_failure {
                make_snapshot(ProviderStatus::Ready, true, None, None)
            } else {
                make_snapshot(
                    ProviderStatus::Error,
                    true,
                    None,
                    Some("Timed out probing CLI version (2s)".to_string()),
                )
            }
        }
        Err(BoundedCommandError::Failed(err)) => {
            if tolerate_probe_failure {
                make_snapshot(ProviderStatus::Ready, true, None, None)
            } else {
                make_snapshot(ProviderStatus::Error, true, None, Some(err.to_string()))
            }
        }
    }
}

/// Standard CLI verification shared by native and ACP harnesses.
pub(crate) async fn verify_standard_cli_provider(
    provider: &ProviderConfig,
    config_ops: &dyn HarnessConfigOps,
    tolerate_probe_failure: bool,
    ignore_disabled: bool,
    base_env: &BTreeMap<String, String>,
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

    let full_env = build_provider_probe_env(provider, config_ops, base_env, None);
    let launch = config_ops.build_launch_spec(&provider.options);
    let raw_command = launch.command;

    if raw_command.trim().is_empty() {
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

    let (probe_binary, probe_prefix_args) = split_command_for_probe(&raw_command);

    let Some(resolved_path) = LoginShellEnv::resolve_executable(&probe_binary, &full_env) else {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::NotFound,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: Some(format!("Executable '{probe_binary}' was not found in PATH")),
            discovered_models: None,
        };
    };

    probe_resolved_cli_version(
        &provider.id,
        resolved_path,
        probe_prefix_args,
        &full_env,
        tolerate_probe_failure,
        checked_at_ms,
    )
    .await
}

/// Unified [`HarnessProbe`] for native CLI harnesses that use standard command verification.
pub(crate) struct NativeCliProbe {
    pub(crate) ty: HarnessType,
    pub(crate) config_ops: &'static dyn HarnessConfigOps,
    pub(crate) tolerate_probe_failure: bool,
}

impl HarnessProbe for NativeCliProbe {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        Box::pin(verify_standard_cli_provider(
            provider,
            self.config_ops,
            self.tolerate_probe_failure,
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
            let futs: Vec<BoxFuture<'_, OnboardingHarnessCandidate>> = existing
                .iter()
                .filter(|p| p.ty() == self.ty)
                .map(|provider| {
                    Box::pin(async move {
                        let provider_env = provider_envs.get(&provider.id).unwrap_or(base_env);

                        let snap = verify_standard_cli_provider(
                            provider,
                            self.config_ops,
                            self.tolerate_probe_failure,
                            true,
                            provider_env,
                        )
                        .await;

                        let detect_state = if snap.installed && snap.status == ProviderStatus::Ready
                        {
                            OnboardingDetectState::Installed
                        } else {
                            OnboardingDetectState::NotFound
                        };

                        OnboardingHarnessCandidate {
                            existing_provider_id: Some(provider.id.clone()),
                            acp_preset_id: None,
                            name: provider.name.clone(),
                            icon: provider.icon.clone(),
                            ty: self.ty,
                            is_builtin: provider.is_builtin,
                            detect_state,
                            resolved_path: snap.resolved_path,
                            version: snap.version,
                            currently_enabled: Some(provider.enabled),
                        }
                    }) as BoxFuture<'_, OnboardingHarnessCandidate>
                })
                .collect();

            stream::iter(futs)
                .buffered(MAX_CONCURRENT_ONBOARDING_PROBES)
                .collect()
                .await
        })
    }
}
