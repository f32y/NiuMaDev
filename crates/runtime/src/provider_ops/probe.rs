use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{
    ACP_PRESETS, AcpProviderOptions, ProviderConfig, ProviderEnvVar, ProviderKind, ProviderOptions,
    ProviderStatusSnapshot, ProviderStatusState,
};
use nmd_storage::secret_cipher::{SecretCipher, SecretScope, resolve_stored_env_vars};
use tokio::process::Command;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use uuid::Uuid;

use super::env::{apply_driver_dir_env, apply_resolved_env, resolve_effective_provider_env};
use super::shell::{parse_shell_args, resolve_provider_command};
use crate::dsh::normalize::{
    DSH_DEFAULT_COMMAND, ensure_npx_yes_arg, extract_pinned_dsh_package_version,
    parse_dsh_command_line,
};
use crate::login_env::LoginShellEnv;
use crate::managed_process::configure_background_command;
use crate::time::now_ms;

const CLI_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
const VERSION_PROBE_MAX_BYTES: usize = 4_096;

/// Extracts a semver-like version string from CLI `--version` stdout/stderr output.
pub fn parse_cli_version(stdout: &str, stderr: &str) -> Option<String> {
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

/// Installation classification returned for each Harness candidate during onboarding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnboardingDetectState {
    /// Executable is directly installed on the host and ready to launch.
    Installed,
    /// DeepSeek Harness is only available via on-demand `npx` (not installed locally as `dsh`).
    AvailableViaNpx,
    /// Executable was not found in the effective environment `PATH`.
    NotFound,
}

/// Candidate Harness discovered during the first-launch onboarding scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnboardingHarnessCandidate {
    pub existing_provider_id: Option<ProviderId>,
    pub acp_preset_id: Option<&'static str>,
    pub name: String,
    pub icon: String,
    pub kind: ProviderKind,
    pub is_builtin: bool,
    pub detect_state: OnboardingDetectState,
    pub resolved_path: Option<String>,
    pub version: Option<String>,
    pub currently_enabled: Option<bool>,
}

/// Constructs a new persisted `ProviderConfig` from a named `ACP_PRESETS` entry.
/// Returns `None` for `"custom"` or unknown preset IDs.
pub fn build_acp_preset_provider_config(
    preset_id: &str,
    sort_order: u32,
) -> Option<ProviderConfig> {
    let preset = ACP_PRESETS
        .iter()
        .find(|entry| entry.id == preset_id && !entry.default_command.trim().is_empty())?;

    let short_uid = &Uuid::new_v4().to_string()[..8];

    Some(ProviderConfig {
        id: ProviderId::from(format!("{}-{short_uid}", preset.id)),
        name: preset.label.to_string(),
        icon: preset.id.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Acp(AcpProviderOptions {
            preset: Some(preset.id.to_string()),
            command: preset.default_command.to_string(),
            args: preset
                .default_args
                .iter()
                .map(|arg| (*arg).to_string())
                .collect(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order,
    })
}

/// Verifies a provider configuration (saved or unsaved draft) by resolving its executable
/// and probing `--version` with a short bounded timeout.
pub async fn verify_provider_draft(
    provider: &ProviderConfig,
    provider_secrets: &BTreeMap<String, Vec<u8>>,
    global_env: &[ProviderEnvVar],
    global_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
    ignore_disabled: bool,
) -> ProviderStatusSnapshot {
    let base_env = LoginShellEnv::resolve();

    verify_provider_draft_with_base_env(
        provider,
        provider_secrets,
        global_env,
        global_secrets,
        cipher,
        &base_env,
        ignore_disabled,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn verify_provider_draft_with_base_env(
    provider: &ProviderConfig,
    provider_secrets: &BTreeMap<String, Vec<u8>>,
    global_env: &[ProviderEnvVar],
    global_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
    base_env: &BTreeMap<String, String>,
    ignore_disabled: bool,
) -> ProviderStatusSnapshot {
    let checked_at_ms = now_ms();

    if !provider.enabled && !ignore_disabled {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatusState::Disabled,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: None,
            discovered_models: None,
        };
    }

    let resolved_env = resolve_effective_provider_env(
        provider,
        provider_secrets,
        global_env,
        global_secrets,
        cipher,
    );

    let mut full_env = base_env.clone();

    apply_resolved_env(&mut full_env, &resolved_env);
    apply_driver_dir_env(&mut full_env, &provider.options);

    if let ProviderOptions::Dsh(opts) = &provider.options {
        let raw = if opts.binary_path.trim().is_empty() {
            DSH_DEFAULT_COMMAND
        } else {
            opts.binary_path.trim()
        };

        let parsed = parse_dsh_command_line(raw);

        if parsed.executable.is_empty() {
            return ProviderStatusSnapshot {
                provider_id: provider.id.clone(),
                status: ProviderStatusState::Error,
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
                status: ProviderStatusState::NotFound,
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

        let resolved_display = resolved_path.to_string_lossy().into_owned();

        if parsed.is_npx {
            let prefix_args = ensure_npx_yes_arg(&parsed.prefix_args);

            if let Some(pinned) = extract_pinned_dsh_package_version(&prefix_args) {
                return ProviderStatusSnapshot {
                    provider_id: provider.id.clone(),
                    status: ProviderStatusState::Ready,
                    installed: true,
                    resolved_path: Some(resolved_display),
                    version: Some(pinned),
                    checked_at_ms,
                    error: None,
                    discovered_models: None,
                };
            }
        }
    }

    let (raw_command, _) = resolve_provider_command(&provider.options);

    if raw_command.trim().is_empty() {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatusState::Error,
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
            status: ProviderStatusState::NotFound,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: Some(format!("Executable '{probe_binary}' was not found in PATH")),
            discovered_models: None,
        };
    };

    let is_generic_acp = matches!(provider.kind(), ProviderKind::Acp);

    probe_resolved_cli_version(
        &provider.id,
        resolved_path,
        probe_prefix_args,
        &full_env,
        is_generic_acp,
        checked_at_ms,
    )
    .await
}

async fn probe_resolved_cli_version(
    provider_id: &ProviderId,
    resolved_path: PathBuf,
    probe_prefix_args: Vec<String>,
    full_env: &BTreeMap<String, String>,
    is_generic_acp: bool,
    checked_at_ms: u64,
) -> ProviderStatusSnapshot {
    let resolved_display = resolved_path.to_string_lossy().into_owned();

    let (program, mut args) = if let Some((node_bin, script_path)) =
        LoginShellEnv::unwrap_windows_npm_shim_with_env(&resolved_path, full_env)
    {
        let mut wrapped = vec![script_path.to_string_lossy().into_owned()];

        wrapped.extend(probe_prefix_args);

        (node_bin, wrapped)
    } else {
        (resolved_path, probe_prefix_args)
    };

    args.push("--version".to_string());

    let mut cmd = Command::new(&program);

    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();

    configure_background_command(&mut cmd);

    for (key, value) in full_env {
        cmd.env(key, value);
    }

    match timeout(CLI_VERIFY_TIMEOUT, cmd.output()).await {
        Ok(Ok(output)) => {
            let stdout_slice = &output.stdout[..output.stdout.len().min(VERSION_PROBE_MAX_BYTES)];
            let stderr_slice = &output.stderr[..output.stderr.len().min(VERSION_PROBE_MAX_BYTES)];
            let stdout = String::from_utf8_lossy(stdout_slice);
            let stderr = String::from_utf8_lossy(stderr_slice);
            let version = parse_cli_version(&stdout, &stderr);

            if output.status.success() || version.is_some() || is_generic_acp {
                ProviderStatusSnapshot {
                    provider_id: provider_id.clone(),
                    status: ProviderStatusState::Ready,
                    installed: true,
                    resolved_path: Some(resolved_display),
                    version,
                    checked_at_ms,
                    error: None,
                    discovered_models: None,
                }
            } else {
                let detail = first_non_empty_line(&stderr)
                    .or_else(|| first_non_empty_line(&stdout))
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Exited with status {}", output.status));

                ProviderStatusSnapshot {
                    provider_id: provider_id.clone(),
                    status: ProviderStatusState::Error,
                    installed: true,
                    resolved_path: Some(resolved_display),
                    version: None,
                    checked_at_ms,
                    error: Some(detail),
                    discovered_models: None,
                }
            }
        }
        Ok(Err(error)) => ProviderStatusSnapshot {
            provider_id: provider_id.clone(),
            status: ProviderStatusState::Error,
            installed: false,
            resolved_path: Some(resolved_display),
            version: None,
            checked_at_ms,
            error: Some(format!("Failed to execute CLI: {error}")),
            discovered_models: None,
        },
        Err(_) => {
            if is_generic_acp {
                ProviderStatusSnapshot {
                    provider_id: provider_id.clone(),
                    status: ProviderStatusState::Ready,
                    installed: true,
                    resolved_path: Some(resolved_display),
                    version: None,
                    checked_at_ms,
                    error: None,
                    discovered_models: None,
                }
            } else {
                ProviderStatusSnapshot {
                    provider_id: provider_id.clone(),
                    status: ProviderStatusState::Error,
                    installed: true,
                    resolved_path: Some(resolved_display),
                    version: None,
                    checked_at_ms,
                    error: Some("Timed out probing CLI version (2s)".to_string()),
                    discovered_models: None,
                }
            }
        }
    }
}

/// Concurrently detects all configured providers (ignoring `enabled = false`) plus any
/// unconfigured `ACP_PRESETS` whose default CLI executable exists on `PATH`.
pub async fn detect_onboarding_harnesses(
    providers: Vec<ProviderConfig>,
    secrets_by_provider: BTreeMap<ProviderId, BTreeMap<String, Vec<u8>>>,
    global_env: Vec<ProviderEnvVar>,
    global_secrets: BTreeMap<String, Vec<u8>>,
    cipher: Arc<SecretCipher>,
) -> Vec<OnboardingHarnessCandidate> {
    let base_env = spawn_blocking(LoginShellEnv::resolve)
        .await
        .unwrap_or_else(|_| LoginShellEnv::resolve());

    detect_onboarding_harnesses_with_env(
        providers,
        secrets_by_provider,
        global_env,
        global_secrets,
        cipher,
        base_env,
    )
    .await
}

/// Same as `detect_onboarding_harnesses` with an explicit caller-supplied base environment
/// (used by deterministic tests).
pub async fn detect_onboarding_harnesses_with_env(
    providers: Vec<ProviderConfig>,
    secrets_by_provider: BTreeMap<ProviderId, BTreeMap<String, Vec<u8>>>,
    global_env: Vec<ProviderEnvVar>,
    global_secrets: BTreeMap<String, Vec<u8>>,
    cipher: Arc<SecretCipher>,
    base_env: BTreeMap<String, String>,
) -> Vec<OnboardingHarnessCandidate> {
    let base_env = Arc::new(base_env);
    let global_env = Arc::new(global_env);
    let global_secrets = Arc::new(global_secrets);

    let mut configured_acp_presets: HashSet<String> = HashSet::new();
    let mut configured_acp_commands: HashSet<String> = HashSet::new();

    for provider in &providers {
        if let ProviderOptions::Acp(opts) = &provider.options {
            if let Some(preset) = opts.preset.as_deref()
                && !preset.trim().is_empty()
            {
                configured_acp_presets.insert(preset.trim().to_ascii_lowercase());
            }

            let cmd = opts.command.trim();

            if !cmd.is_empty() {
                configured_acp_commands.insert(cmd.to_ascii_lowercase());
            }
        }
    }

    let mut existing_handles = Vec::with_capacity(providers.len());

    for provider in providers {
        let provider_secrets = secrets_by_provider
            .get(&provider.id)
            .cloned()
            .unwrap_or_default();

        let base_env = Arc::clone(&base_env);
        let global_env = Arc::clone(&global_env);
        let global_secrets = Arc::clone(&global_secrets);
        let cipher = Arc::clone(&cipher);

        existing_handles.push(tokio::spawn(async move {
            detect_existing_provider_candidate(
                &provider,
                &provider_secrets,
                &global_env,
                &global_secrets,
                &cipher,
                &base_env,
            )
            .await
        }));
    }

    let mut global_only_env = (*base_env).clone();

    for entry in resolve_stored_env_vars(SecretScope::Global, &global_env, &global_secrets, &cipher)
    {
        if entry.unreadable_secret || entry.name.trim().is_empty() {
            continue;
        }

        if entry.unset {
            global_only_env.remove(&entry.name);
        } else {
            global_only_env.insert(entry.name, entry.value);
        }
    }

    let global_only_env = Arc::new(global_only_env);

    let mut acp_handles = Vec::new();

    for preset in ACP_PRESETS {
        let cmd = preset.default_command.trim();

        if cmd.is_empty() {
            continue;
        }

        if configured_acp_presets.contains(&preset.id.to_ascii_lowercase())
            || configured_acp_commands.contains(&cmd.to_ascii_lowercase())
        {
            continue;
        }

        let Some(resolved_path) = LoginShellEnv::resolve_executable(cmd, &global_only_env) else {
            continue;
        };

        let env_ref = Arc::clone(&global_only_env);

        acp_handles.push(tokio::spawn(async move {
            let synthetic_id = ProviderId::from(preset.id);

            let snap = probe_resolved_cli_version(
                &synthetic_id,
                resolved_path,
                Vec::new(),
                &env_ref,
                true,
                now_ms(),
            )
            .await;

            OnboardingHarnessCandidate {
                existing_provider_id: None,
                acp_preset_id: Some(preset.id),
                name: preset.label.to_string(),
                icon: preset.id.to_string(),
                kind: ProviderKind::Acp,
                is_builtin: false,
                detect_state: OnboardingDetectState::Installed,
                resolved_path: snap.resolved_path,
                version: snap.version,
                currently_enabled: None,
            }
        }));
    }

    let mut candidates = Vec::with_capacity(existing_handles.len() + acp_handles.len());

    for handle in existing_handles {
        if let Ok(candidate) = handle.await {
            candidates.push(candidate);
        }
    }

    for handle in acp_handles {
        if let Ok(candidate) = handle.await {
            candidates.push(candidate);
        }
    }

    candidates
}

async fn detect_existing_provider_candidate(
    provider: &ProviderConfig,
    provider_secrets: &BTreeMap<String, Vec<u8>>,
    global_env: &[ProviderEnvVar],
    global_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
    base_env: &BTreeMap<String, String>,
) -> OnboardingHarnessCandidate {
    let acp_preset_id = match &provider.options {
        ProviderOptions::Acp(opts) => opts.preset.as_deref().and_then(|id| {
            ACP_PRESETS
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.id)
        }),
        _ => None,
    };

    if let ProviderOptions::Dsh(opts) = &provider.options {
        let raw = if opts.binary_path.trim().is_empty() {
            DSH_DEFAULT_COMMAND
        } else {
            opts.binary_path.trim()
        };

        let parsed = parse_dsh_command_line(raw);

        if parsed.is_npx {
            let resolved_env = resolve_effective_provider_env(
                provider,
                provider_secrets,
                global_env,
                global_secrets,
                cipher,
            );

            let mut full_env = base_env.clone();

            apply_resolved_env(&mut full_env, &resolved_env);
            apply_driver_dir_env(&mut full_env, &provider.options);

            // Check whether a standalone local `dsh` binary is installed before falling back
            // to reporting on-demand `npx` availability.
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

                if snap.installed && snap.status == ProviderStatusState::Ready {
                    return OnboardingHarnessCandidate {
                        existing_provider_id: Some(provider.id.clone()),
                        acp_preset_id: None,
                        name: provider.name.clone(),
                        icon: provider.icon.clone(),
                        kind: provider.kind(),
                        is_builtin: provider.is_builtin,
                        detect_state: OnboardingDetectState::Installed,
                        resolved_path: snap.resolved_path,
                        version: snap.version,
                        currently_enabled: Some(provider.enabled),
                    };
                }
            }

            if let Some(npx_path) = LoginShellEnv::resolve_executable(&parsed.executable, &full_env)
            {
                let prefix_args = ensure_npx_yes_arg(&parsed.prefix_args);
                let version = extract_pinned_dsh_package_version(&prefix_args);

                return OnboardingHarnessCandidate {
                    existing_provider_id: Some(provider.id.clone()),
                    acp_preset_id: None,
                    name: provider.name.clone(),
                    icon: provider.icon.clone(),
                    kind: provider.kind(),
                    is_builtin: provider.is_builtin,
                    detect_state: OnboardingDetectState::AvailableViaNpx,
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
                kind: provider.kind(),
                is_builtin: provider.is_builtin,
                detect_state: OnboardingDetectState::NotFound,
                resolved_path: None,
                version: None,
                currently_enabled: Some(provider.enabled),
            };
        }
    }

    let snap = verify_provider_draft_with_base_env(
        provider,
        provider_secrets,
        global_env,
        global_secrets,
        cipher,
        base_env,
        true,
    )
    .await;

    let detect_state = if snap.installed && snap.status == ProviderStatusState::Ready {
        OnboardingDetectState::Installed
    } else {
        OnboardingDetectState::NotFound
    };

    OnboardingHarnessCandidate {
        existing_provider_id: Some(provider.id.clone()),
        acp_preset_id,
        name: provider.name.clone(),
        icon: provider.icon.clone(),
        kind: provider.kind(),
        is_builtin: provider.is_builtin,
        detect_state,
        resolved_path: snap.resolved_path,
        version: snap.version,
        currently_enabled: Some(provider.enabled),
    }
}

fn split_command_for_probe(raw_command: &str) -> (String, Vec<String>) {
    let trimmed = raw_command.trim();
    let direct_path = PathBuf::from(trimmed);

    if direct_path.exists() {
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
