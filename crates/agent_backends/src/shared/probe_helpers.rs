//! Shared CLI version probing, onboarding candidate detection, and spawned-client model discovery.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nmd_agent_core::agent_client::{ChatSessionStart, OpenSessionRequest, SharedAgentClient};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    HarnessConfigOps, OnboardingDetectState, OnboardingHarnessCandidate,
};
use nmd_agent_core::provider_env::{
    apply_resolved_env, extract_thought_descriptor_from_config_options, parse_shell_args,
    resolve_effective_provider_env,
};
use nmd_agent_core::time::now_ms;
use nmd_agent_core::utils::{BoundedCommandError, BoundedCommandSpec, run_bounded_command};
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::{
    DiscoveredProviderModel, HarnessType, ModelOptionDescriptor, ProviderStatus,
    ProviderStatusSnapshot,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::secret_cipher::ResolvedProviderSecrets;
use tokio::time::timeout;

pub(crate) const CLI_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
const VERSION_PROBE_MAX_BYTES: usize = 4_096;

pub(crate) const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const PER_MODEL_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(8);
const PER_MODEL_PROBE_STEP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PER_MODEL_PROBES: usize = 24;

/// Extracts a semver-like version string from CLI `--version` stdout or stderr output.
pub(crate) fn parse_cli_version(stdout: &str, stderr: &str) -> Option<String> {
    let combined = if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    };

    for line in combined.lines().take(6) {
        for raw_token in line.split_whitespace() {
            let cleaned = raw_token
                .trim_matches(|ch: char| {
                    matches!(ch, '(' | ')' | ',' | ';' | '[' | ']' | '"' | '\'')
                })
                .trim_start_matches(['v', 'V']);

            if looks_like_semver(cleaned) {
                return Some(cleaned.to_string());
            }
        }
    }

    None
}

fn looks_like_semver(token: &str) -> bool {
    let core = token.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');

    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor) = parts.next() else {
        return false;
    };
    if major.is_empty()
        || minor.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
        || !minor.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some(patch) = parts.next()
        && (patch.is_empty() || !patch.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }

    parts.next().is_none()
}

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

/// Builds the merged probe environment for `provider` by layering its non-secret env vars and
/// directory override onto `base_env`.
pub(crate) fn build_provider_probe_env(
    provider: &ProviderConfig,
    config_ops: &dyn HarnessConfigOps,
    base_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let resolved_env =
        resolve_effective_provider_env(provider, &ResolvedProviderSecrets::default(), &[]);
    let mut full_env = base_env.clone();
    apply_resolved_env(&mut full_env, &resolved_env);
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

    let full_env = build_provider_probe_env(provider, config_ops, base_env);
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

/// Detects onboarding candidates for a native CLI harness across all configured profiles of `ty`.
pub(crate) async fn detect_native_onboarding_candidates(
    ty: HarnessType,
    config_ops: &dyn HarnessConfigOps,
    tolerate_probe_failure: bool,
    existing: &[ProviderConfig],
    base_env: &BTreeMap<String, String>,
) -> Vec<OnboardingHarnessCandidate> {
    let mut candidates = Vec::new();
    let checked_at_ms = now_ms();

    for provider in existing.iter().filter(|p| p.ty() == ty) {
        let full_env = build_provider_probe_env(provider, config_ops, base_env);
        let launch = config_ops.build_launch_spec(&provider.options);
        let (probe_binary, probe_prefix_args) = split_command_for_probe(&launch.command);

        let (detect_state, resolved_path, version) = if probe_binary.is_empty() {
            (OnboardingDetectState::NotFound, None, None)
        } else if let Some(resolved) = LoginShellEnv::resolve_executable(&probe_binary, &full_env) {
            let snap = probe_resolved_cli_version(
                &provider.id,
                resolved,
                probe_prefix_args,
                &full_env,
                tolerate_probe_failure,
                checked_at_ms,
            )
            .await;

            let state = if snap.installed && snap.status == ProviderStatus::Ready {
                OnboardingDetectState::Installed
            } else {
                OnboardingDetectState::NotFound
            };

            (state, snap.resolved_path, snap.version)
        } else {
            (OnboardingDetectState::NotFound, None, None)
        };

        candidates.push(OnboardingHarnessCandidate {
            existing_provider_id: Some(provider.id.clone()),
            acp_preset_id: None,
            name: provider.name.clone(),
            icon: provider.icon.clone(),
            ty,
            is_builtin: provider.is_builtin,
            detect_state,
            resolved_path,
            version,
            currently_enabled: Some(provider.enabled),
        });
    }

    candidates
}

/// Discovers per-model thought-level choices from an initialized `AgentClient` session by
/// inspecting the initial config options and probing other model choices via `set_config_option`
/// within a bounded time budget.
pub(crate) async fn discover_per_model_options_via_client(
    client: &SharedAgentClient,
    started: &ChatSessionStart,
) -> Vec<DiscoveredProviderModel> {
    let Some(model_opt) = started.config_options.iter().find(|opt| opt.is_model()) else {
        return Vec::new();
    };
    if model_opt.options.is_empty() {
        return Vec::new();
    }

    let mut thought_by_slug: HashMap<String, Option<Vec<ModelOptionDescriptor>>> = HashMap::new();
    let initial_thought = extract_thought_descriptor_from_config_options(&started.config_options);

    if !model_opt.current_value.trim().is_empty() {
        thought_by_slug.insert(model_opt.current_value.clone(), initial_thought);
    }

    let deadline = Instant::now() + PER_MODEL_PROBE_TOTAL_BUDGET;
    let mut probed_count = 0usize;

    for choice in &model_opt.options {
        if choice.value == model_opt.current_value || probed_count >= MAX_PER_MODEL_PROBES {
            continue;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };

        let step_budget = remaining.min(PER_MODEL_PROBE_STEP_TIMEOUT);
        probed_count += 1;

        match timeout(
            step_budget,
            client.set_config_option(
                started.external_chat_id.clone(),
                model_opt.id.clone(),
                choice.value.clone(),
            ),
        )
        .await
        {
            Ok(Ok(updated_options)) => {
                let model_thought =
                    extract_thought_descriptor_from_config_options(&updated_options);
                thought_by_slug.insert(choice.value.clone(), model_thought);
            }
            Ok(Err(_)) | Err(_) => {
                break;
            }
        }
    }

    model_opt
        .options
        .iter()
        .map(|choice| DiscoveredProviderModel {
            slug: choice.value.clone(),
            name: choice.name.clone(),
            description: choice.description.clone(),
            is_default: (model_opt.current_value == choice.value).then_some(true),
            options: thought_by_slug.get(&choice.value).cloned().flatten(),
        })
        .collect()
}

/// Runs a bounded initialize + open_session + per-model option probe on a freshly spawned client
/// and always closes the client before returning.
pub(crate) async fn discover_models_via_spawned_client(
    client: SharedAgentClient,
    cwd: String,
) -> Result<Vec<DiscoveredProviderModel>, ChatError> {
    let started = timeout(MODEL_DISCOVERY_TIMEOUT, async {
        client.initialize().await?;
        client
            .open_session(OpenSessionRequest::start(cwd, Vec::new(), Vec::new()))
            .await
    })
    .await;

    let result = match started {
        Ok(Ok(session_start)) => {
            Ok(discover_per_model_options_via_client(&client, &session_start).await)
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(ChatError::internal("Timed out discovering provider models")),
    };

    client.close().await;

    result
}
