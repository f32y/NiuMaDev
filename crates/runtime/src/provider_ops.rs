use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ChatPhase, ConfigSelectOption};
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{
    ACP_PRESETS, AcpProviderOptions, DiscoveredProviderModel, ModelOptionChoice,
    ModelOptionDescriptor, ModelThoughtLevelsPolicy, ProviderConfig, ProviderEnvVar, ProviderKind,
    ProviderModelSettings, ProviderOptions, ProviderStatusSnapshot, ProviderStatusState,
    format_thought_level_label, is_valid_provider_env_name,
};
use nmd_storage::secret_cipher::{
    PROVIDER_CUSTOM_API_KEY_SECRET_NAME, SecretCipher, SecretScope, resolve_stored_custom_api_key,
    resolve_stored_env_vars,
};
use tokio::process::Command;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::active_chat::now_ms;
use crate::claude::normalize::CLAUDE_FULL_ACCESS_UI_MODE;
use crate::codex::normalize::{
    CODEX_BYPASS_PERMISSIONS_FLAG, CODEX_FULL_ACCESS_UI_MODE, CODEX_MODE_PRESETS,
    CodexModelDescriptor,
};
use crate::dsh::normalize::{
    DSH_BYPASS_MODE_ID, DSH_DEFAULT_COMMAND, DSH_DEFAULT_MODE_ID, DSH_PLAN_MODE_ID,
    DshModelCatalog, build_dsh_web_cli_args, ensure_npx_yes_arg,
    extract_pinned_dsh_package_version, parse_dsh_command_line,
};
use crate::login_env::LoginShellEnv;
use crate::managed_process::configure_background_command;
use crate::thought_level_memory::{
    ModelThoughtLevelMemory, is_thought_level_option, is_thought_level_option_id,
};

const CLI_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
const VERSION_PROBE_MAX_BYTES: usize = 4_096;

/// Sanitizes an endpoint URL for diagnostic logs by removing userinfo, query string, and fragment
/// so embedded tokens or credentials are never emitted to log files.
pub fn sanitize_endpoint_for_log(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return String::new();
    }

    let without_query_or_frag = trimmed.split(['?', '#']).next().unwrap_or(trimmed);

    if let Some((scheme, rest)) = without_query_or_frag.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);

        if let Some((_, host)) = authority.rsplit_once('@') {
            return format!("{scheme}://***@{host}{path}");
        }
    }

    without_query_or_frag.to_string()
}

/// Returns whether two environment variable names refer to the same variable on this platform
/// (case-insensitive on Windows, case-sensitive on Unix).
#[inline]
pub fn env_key_eq(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(right)
    }

    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Removes an environment variable from a map, matching case-insensitively on Windows so
/// mixed-case host entries cannot shadow an override or survive an unset.
pub fn remove_env_key(map: &mut BTreeMap<String, String>, key: &str) {
    #[cfg(windows)]
    {
        map.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
    }

    #[cfg(not(windows))]
    {
        map.remove(key);
    }
}

/// Sets an environment variable in a map, first removing any case-variant on Windows so
/// iteration order cannot let a stale lowercase host variable overwrite an uppercase override.
pub fn set_env_key(
    map: &mut BTreeMap<String, String>,
    key: impl Into<String>,
    value: impl Into<String>,
) {
    let key = key.into();

    remove_env_key(map, &key);

    map.insert(key, value.into());
}

/// Looks up an environment variable value from a map (case-insensitively on Windows).
pub fn get_env_value<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(exact) = map.get(key) {
        return Some(exact.as_str());
    }

    #[cfg(windows)]
    {
        map.iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }

    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns whether a map contains an environment variable (case-insensitively on Windows).
pub fn contains_env_key(map: &BTreeMap<String, String>, key: &str) -> bool {
    get_env_value(map, key).is_some()
}

/// Applies unset names followed by overrides onto a child process environment map.
pub fn apply_env_overrides_and_unsets(
    base: &mut BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
    unset_env: &[String],
) {
    for name in unset_env {
        remove_env_key(base, name);
    }

    for (name, value) in overrides {
        set_env_key(base, name.clone(), value.clone());
    }
}

/// Returns the `(endpoint_env_var, api_key_env_var)` names mapped from a provider's dedicated
/// Custom API endpoint / Custom API key fields.
pub fn provider_custom_api_env_names(
    options: &ProviderOptions,
) -> (Option<&'static str>, Option<&'static str>) {
    match options {
        ProviderOptions::Codex(_) => (Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY")),
        ProviderOptions::Claude(_) => (Some("ANTHROPIC_BASE_URL"), Some("ANTHROPIC_API_KEY")),
        ProviderOptions::Dsh(_) => (Some("DSH_BASE_URL"), Some("DEEPSEEK_API_KEY")),
        ProviderOptions::Antigravity(_) => (None, Some("GEMINI_API_KEY")),
        ProviderOptions::Acp(opts) if opts.preset.as_deref() == Some("gemini-cli") => {
            (Some("GOOGLE_GEMINI_BASE_URL"), Some("GEMINI_API_KEY"))
        }
        ProviderOptions::Acp(_) => (Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY")),
    }
}

/// Returns whether `args` already passes `--cloud_code_endpoint` (or `--cloud-code-endpoint`).
pub fn antigravity_args_have_endpoint(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--cloud_code_endpoint"
            || arg.starts_with("--cloud_code_endpoint=")
            || arg == "--cloud-code-endpoint"
            || arg.starts_with("--cloud-code-endpoint=")
    })
}

fn remove_unset_key(unset_set: &mut BTreeSet<String>, key: &str) {
    #[cfg(windows)]
    {
        unset_set.retain(|existing| !existing.eq_ignore_ascii_case(key));
    }

    #[cfg(not(windows))]
    {
        unset_set.remove(key);
    }
}

fn insert_unset_key(unset_set: &mut BTreeSet<String>, key: String) {
    remove_unset_key(unset_set, &key);

    unset_set.insert(key);
}

/// Resolved process environment overrides and unset variable names for spawning a provider CLI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectiveProviderEnv {
    pub overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
}

/// Resolves effective environment overrides and unsets in precedence order:
/// global environment -> provider environment -> dedicated Custom API endpoint & key fields.
/// Driver home/config directories are applied separately by each driver connector (or
/// `apply_driver_dir_env` during CLI verification) so backend pool keys stay normalized.
pub fn resolve_effective_provider_env(
    provider: &ProviderConfig,
    provider_secrets: &BTreeMap<String, Vec<u8>>,
    global_env: &[ProviderEnvVar],
    global_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
) -> EffectiveProviderEnv {
    let mut overrides = BTreeMap::new();
    let mut unset_set = BTreeSet::new();

    for entry in resolve_stored_env_vars(SecretScope::Global, global_env, global_secrets, cipher) {
        if entry.unreadable_secret || entry.name.trim().is_empty() {
            continue;
        }

        if entry.unset {
            remove_env_key(&mut overrides, &entry.name);
            insert_unset_key(&mut unset_set, entry.name);
        } else {
            remove_unset_key(&mut unset_set, &entry.name);
            set_env_key(&mut overrides, entry.name, entry.value);
        }
    }

    let provider_scope = SecretScope::Provider(provider.id.as_str());

    for entry in resolve_stored_env_vars(provider_scope, &provider.env, provider_secrets, cipher) {
        if entry.unreadable_secret || entry.name.trim().is_empty() {
            continue;
        }

        if entry.unset {
            remove_env_key(&mut overrides, &entry.name);
            insert_unset_key(&mut unset_set, entry.name);
        } else {
            remove_unset_key(&mut unset_set, &entry.name);
            set_env_key(&mut overrides, entry.name, entry.value);
        }
    }

    let (endpoint_env_name, key_env_name) = provider_custom_api_env_names(&provider.options);
    let custom_api = provider.options.custom_api();
    let custom_endpoint = provider.options.custom_api_endpoint();

    if !custom_endpoint.is_empty()
        && let Some(var_name) = endpoint_env_name
    {
        remove_unset_key(&mut unset_set, var_name);
        set_env_key(&mut overrides, var_name, custom_endpoint);
    }

    let mut custom_api_key_resolved_len: Option<usize> = None;

    if let Some(var_name) = key_env_name {
        if let Some(api_key) =
            resolve_stored_custom_api_key(provider_scope, custom_api, provider_secrets, cipher)
        {
            custom_api_key_resolved_len = Some(api_key.len());

            remove_unset_key(&mut unset_set, var_name);
            set_env_key(&mut overrides, var_name, api_key);
        } else if custom_api.is_some_and(|cfg| cfg.api_key_redacted == Some(true)) {
            warn!(
                provider_id = provider.id.as_str(),
                provider_kind = provider.kind().as_str(),
                secret_blob_present =
                    provider_secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME),
                "custom API key marked redacted on provider config but could not be resolved from stored secrets"
            );
        }
    }

    let override_keys: Vec<&str> = overrides.keys().map(String::as_str).collect();
    let unset_env: Vec<String> = unset_set.into_iter().collect();

    debug!(
        provider_id = provider.id.as_str(),
        provider_kind = provider.kind().as_str(),
        endpoint_env = endpoint_env_name.unwrap_or("<none>"),
        custom_endpoint = %sanitize_endpoint_for_log(custom_endpoint),
        key_env = key_env_name.unwrap_or("<none>"),
        custom_api_present = custom_api.is_some(),
        custom_api_key_redacted = custom_api.and_then(|cfg| cfg.api_key_redacted).unwrap_or(false),
        custom_api_secret_present = provider_secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME),
        custom_api_key_resolved_len = ?custom_api_key_resolved_len,
        override_keys = ?override_keys,
        unset_env = ?unset_env,
        "resolved effective provider environment"
    );

    EffectiveProviderEnv {
        overrides,
        unset_env,
    }
}

/// Applies driver-specific config/home directory variables (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
/// `DSH_HOME`) onto a child process environment map.
pub fn apply_driver_dir_env(base: &mut BTreeMap<String, String>, options: &ProviderOptions) {
    match options {
        ProviderOptions::Claude(opts) => {
            let trimmed = opts.config_dir.trim();

            if !trimmed.is_empty() {
                set_env_key(base, "CLAUDE_CONFIG_DIR", trimmed);
            }
        }
        ProviderOptions::Codex(opts) => {
            let trimmed = opts.home_path.trim();

            if !trimmed.is_empty() {
                set_env_key(base, "CODEX_HOME", trimmed);
            }
        }
        ProviderOptions::Dsh(opts) => {
            let trimmed = opts.home_path.trim();

            if !trimmed.is_empty() {
                set_env_key(base, "DSH_HOME", trimmed);
            }
        }
        ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => {}
    }
}

/// Applies resolved overrides and unsets onto a base environment map.
pub fn apply_resolved_env(base: &mut BTreeMap<String, String>, resolved: &EffectiveProviderEnv) {
    apply_env_overrides_and_unsets(base, &resolved.overrides, &resolved.unset_env);
}

/// Returns true when two provider configurations have identical process-execution settings.
/// Presentation and client-side review changes (display name, icon, accent color, sort order,
/// model preferences, client-side MCP auto-allow) return true so running backend pools do not
/// restart needlessly.
pub fn is_provider_runtime_equal(left: &ProviderConfig, right: &ProviderConfig) -> bool {
    left.id == right.id
        && left.enabled == right.enabled
        && is_provider_options_runtime_equal(&left.options, &right.options)
        && left.env == right.env
        && left.prompt_cache_ttl == right.prompt_cache_ttl
}

fn is_provider_options_runtime_equal(left: &ProviderOptions, right: &ProviderOptions) -> bool {
    match (left, right) {
        (ProviderOptions::Antigravity(a), ProviderOptions::Antigravity(b)) => {
            a.binary_path == b.binary_path
                && a.allow_bypass_permissions == b.allow_bypass_permissions
                && a.extra_args == b.extra_args
                && a.debug_log == b.debug_log
                && a.custom_api == b.custom_api
        }
        _ => left == right,
    }
}

/// Returns `(command, driver_prefix_args)` resolved with driver and ACP preset defaults.
pub fn resolve_provider_command(options: &ProviderOptions) -> (String, Vec<String>) {
    match options {
        ProviderOptions::Antigravity(opts) => {
            let cmd = if opts.binary_path.trim().is_empty() {
                "agy".to_string()
            } else {
                opts.binary_path.trim().to_string()
            };

            let mut args = vec!["acp".to_string()];

            let endpoint = options.custom_api_endpoint();

            if !endpoint.is_empty() && !antigravity_args_have_endpoint(&opts.extra_args) {
                args.push("--cloud_code_endpoint".to_string());
                args.push(endpoint.to_string());
            }

            args.extend(opts.extra_args.iter().cloned());

            (cmd, args)
        }
        ProviderOptions::Claude(opts) => {
            let cmd = if opts.binary_path.trim().is_empty() {
                "claude".to_string()
            } else {
                opts.binary_path.trim().to_string()
            };

            let mut args = vec!["--allow-dangerously-skip-permissions".to_string()];

            args.extend(opts.extra_args.iter().cloned());

            (cmd, args)
        }
        ProviderOptions::Codex(opts) => {
            let cmd = if opts.binary_path.trim().is_empty() {
                "codex".to_string()
            } else {
                opts.binary_path.trim().to_string()
            };

            let mut args = vec![
                CODEX_BYPASS_PERMISSIONS_FLAG.to_string(),
                "app-server".to_string(),
                "--stdio".to_string(),
            ];

            args.extend(opts.extra_args.iter().cloned());

            (cmd, args)
        }
        ProviderOptions::Dsh(opts) => {
            let raw = if opts.binary_path.trim().is_empty() {
                DSH_DEFAULT_COMMAND
            } else {
                opts.binary_path.trim()
            };

            let parsed = parse_dsh_command_line(raw);

            let mut args = if parsed.is_npx {
                ensure_npx_yes_arg(&parsed.prefix_args)
            } else {
                parsed.prefix_args
            };

            args.extend(build_dsh_web_cli_args(None, &opts.extra_args));

            (parsed.executable, args)
        }
        ProviderOptions::Acp(opts) => {
            let preset = opts
                .preset
                .as_deref()
                .and_then(|id| ACP_PRESETS.iter().find(|entry| entry.id == id));

            let cmd = if opts.command.trim().is_empty() {
                preset
                    .map(|entry| entry.default_command.to_string())
                    .unwrap_or_default()
            } else {
                opts.command.trim().to_string()
            };

            let args = if opts.args.is_empty() {
                preset
                    .map(|entry| {
                        entry
                            .default_args
                            .iter()
                            .map(|arg| (*arg).to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                opts.args.clone()
            };

            (cmd, args)
        }
    }
}

/// Builds a human-readable shell launch preview with sensitive values masked.
pub fn build_command_preview(provider: &ProviderConfig, global_env: &[ProviderEnvVar]) -> String {
    let mut env_entries: BTreeMap<String, PreviewEnvValue> = BTreeMap::new();

    for entry in global_env {
        let name = entry.name.trim();

        if !entry.enabled || name.is_empty() {
            continue;
        }

        if entry.unset == Some(true) {
            env_entries.insert(name.to_string(), PreviewEnvValue::Unset);
        } else if entry.sensitive {
            env_entries.insert(name.to_string(), PreviewEnvValue::Masked);
        } else {
            env_entries.insert(
                name.to_string(),
                PreviewEnvValue::Plain(entry.value.clone()),
            );
        }
    }

    for entry in &provider.env {
        let name = entry.name.trim();

        if !entry.enabled || name.is_empty() {
            continue;
        }

        if entry.unset == Some(true) {
            env_entries.insert(name.to_string(), PreviewEnvValue::Unset);
        } else if entry.sensitive {
            env_entries.insert(name.to_string(), PreviewEnvValue::Masked);
        } else {
            env_entries.insert(
                name.to_string(),
                PreviewEnvValue::Plain(entry.value.clone()),
            );
        }
    }

    match &provider.options {
        ProviderOptions::Claude(opts) if !opts.config_dir.trim().is_empty() => {
            env_entries.insert(
                "CLAUDE_CONFIG_DIR".to_string(),
                PreviewEnvValue::Plain(opts.config_dir.trim().to_string()),
            );
        }
        ProviderOptions::Codex(opts) if !opts.home_path.trim().is_empty() => {
            env_entries.insert(
                "CODEX_HOME".to_string(),
                PreviewEnvValue::Plain(opts.home_path.trim().to_string()),
            );
        }
        ProviderOptions::Dsh(opts) if !opts.home_path.trim().is_empty() => {
            env_entries.insert(
                "DSH_HOME".to_string(),
                PreviewEnvValue::Plain(opts.home_path.trim().to_string()),
            );
        }
        _ => {}
    }

    let mut parts: Vec<String> = Vec::new();
    let mut unset_names: Vec<String> = Vec::new();
    let mut set_pairs: Vec<String> = Vec::new();

    for (name, value) in env_entries {
        match value {
            PreviewEnvValue::Unset => unset_names.push(name),
            PreviewEnvValue::Masked => set_pairs.push(format!("{name}=***")),
            PreviewEnvValue::Plain(val) => {
                set_pairs.push(format!("{name}={}", quote_shell_token(&val)));
            }
        }
    }

    if !unset_names.is_empty() {
        parts.push("env".to_string());

        for name in unset_names {
            parts.push("-u".to_string());
            parts.push(name);
        }
    }

    parts.extend(set_pairs);

    let (command, args) = resolve_provider_command(&provider.options);

    if command.is_empty() {
        parts.push("<command>".to_string());
    } else {
        parts.push(quote_shell_token(&command));
    }

    for arg in args {
        let trimmed = arg.trim();

        if !trimmed.is_empty() {
            parts.push(quote_shell_token(trimmed));
        }
    }

    parts.join(" ")
}

enum PreviewEnvValue {
    Plain(String),
    Masked,
    Unset,
}

/// Splits a shell-style argument string supporting single quotes, double quotes, and backslash escapes.
pub fn parse_shell_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }

            continue;
        }

        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        current.push(chars.next().unwrap_or(ch));
                    } else {
                        current.push(ch);
                    }
                }
                _ => current.push(ch),
            }

            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => {
                in_token = true;

                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    args.push(mem::take(&mut current));

                    in_token = false;
                }
            }
            _ => {
                in_token = true;

                current.push(ch);
            }
        }
    }

    if in_token {
        args.push(current);
    }

    args
}

/// Formats CLI arguments back into a single shell-escaped string.
pub fn format_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_shell_token(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_shell_token(token: &str) -> String {
    if token.is_empty() {
        return "\"\"".to_string();
    }

    let needs_quotes = token
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '$' | '`'));

    if !needs_quotes {
        return token.to_string();
    }

    let escaped = token.replace('\\', "\\\\").replace('"', "\\\"");

    format!("\"{escaped}\"")
}

/// Parses `.env` text lines into `(name, value)` pairs, ignoring comments and invalid keys.
pub fn parse_dotenv(raw: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let stripped = trimmed
            .strip_prefix("export ")
            .or_else(|| trimmed.strip_prefix("export\t"))
            .map(str::trim_start)
            .unwrap_or(trimmed);

        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            continue;
        };

        let key = raw_key.trim();

        if !is_valid_provider_env_name(key) {
            continue;
        }

        let val_trimmed = raw_val.trim();

        let value =
            if val_trimmed.len() >= 2 && val_trimmed.starts_with('"') && val_trimmed.ends_with('"')
            {
                unescape_double_quoted(&val_trimmed[1..val_trimmed.len() - 1])
            } else if val_trimmed.len() >= 2
                && val_trimmed.starts_with('\'')
                && val_trimmed.ends_with('\'')
            {
                val_trimmed[1..val_trimmed.len() - 1].to_string()
            } else {
                strip_inline_comment(val_trimmed).to_string()
            };

        entries.push((key.to_string(), value));
    }

    entries
}

fn unescape_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }

    out
}

fn strip_inline_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();

    for idx in 0..bytes.len() {
        if bytes[idx] == b'#' && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) {
            return raw[..idx].trim_end();
        }
    }

    raw
}

/// Heuristic detecting environment variable names that typically hold credentials or secrets.
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();

    if upper.is_empty() {
        return false;
    }

    const KEYWORDS: &[&str] = &[
        "API_KEY",
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "AUTH",
        "COOKIE",
    ];

    KEYWORDS.iter().any(|needle| upper.contains(needle)) || upper.ends_with("_KEY")
}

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

/// Converts Codex model descriptors into normalized `DiscoveredProviderModel` entries.
pub fn codex_models_to_discovered(models: &[CodexModelDescriptor]) -> Vec<DiscoveredProviderModel> {
    models
        .iter()
        .map(|entry| {
            let options = if entry.supported_efforts.is_empty() {
                None
            } else {
                let choices = entry
                    .supported_efforts
                    .iter()
                    .map(|effort| ModelOptionChoice {
                        value: effort.clone(),
                        label: format_thought_level_label(effort),
                        description: None,
                        is_default: Some(entry.default_effort.as_deref() == Some(effort.as_str())),
                    })
                    .collect();

                Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Reasoning effort".to_string(),
                    description: None,
                    choices,
                }])
            };

            DiscoveredProviderModel {
                slug: entry.slug.clone(),
                name: entry.display_name.clone(),
                description: entry.description.clone(),
                is_default: entry.is_default.then_some(true),
                options,
            }
        })
        .collect()
}

/// Converts a DeepSeek Harness model catalog into normalized `DiscoveredProviderModel` entries.
pub fn dsh_catalog_to_discovered(catalog: &DshModelCatalog) -> Vec<DiscoveredProviderModel> {
    let mut models = Vec::new();

    let multi_group = catalog.groups.len() > 1;

    for group in &catalog.groups {
        for entry in &group.models {
            let slug = if multi_group && !group.id.is_empty() {
                format!("{}/{}", group.id, entry.id)
            } else {
                entry.id.clone()
            };

            let is_default =
                catalog.default.provider == group.id && catalog.default.model == entry.id;

            let options = if entry.efforts.is_empty() {
                None
            } else {
                let choices = entry
                    .efforts
                    .iter()
                    .map(|effort| ModelOptionChoice {
                        value: effort.id.clone(),
                        label: effort.name.clone(),
                        description: effort.description.clone(),
                        is_default: Some(
                            entry.default_effort.as_deref() == Some(effort.id.as_str()),
                        ),
                    })
                    .collect();

                Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Reasoning effort".to_string(),
                    description: None,
                    choices,
                }])
            };

            models.push(DiscoveredProviderModel {
                slug,
                name: entry.name.clone(),
                description: entry.description.clone(),
                is_default: is_default.then_some(true),
                options,
            });
        }
    }

    models
}

/// Extracts `DiscoveredProviderModel` entries from live `ChatConfigOption` slots
/// (`id == "model"` and optional `id == "thought_level"`).
pub fn extract_discovered_models_from_config_options(
    config_options: &[ChatConfigOption],
) -> Vec<DiscoveredProviderModel> {
    let Some(model_opt) = config_options.iter().find(|opt| opt.id == "model") else {
        return Vec::new();
    };

    let thought_opt = config_options
        .iter()
        .find(|opt| opt.id == "thought_level")
        .and_then(|opt| {
            if opt.options.is_empty() {
                return None;
            }

            let choices = opt
                .options
                .iter()
                .map(|choice| ModelOptionChoice {
                    value: choice.value.clone(),
                    label: choice.name.clone(),
                    description: choice.description.clone(),
                    is_default: Some(opt.current_value == choice.value),
                })
                .collect();

            Some(vec![ModelOptionDescriptor::Select {
                id: "thought_level".to_string(),
                label: opt.name.clone(),
                description: opt.description.clone(),
                choices,
            }])
        });

    model_opt
        .options
        .iter()
        .map(|choice| DiscoveredProviderModel {
            slug: choice.value.clone(),
            name: choice.name.clone(),
            description: choice.description.clone(),
            is_default: (model_opt.current_value == choice.value).then_some(true),
            options: thought_opt.clone(),
        })
        .collect()
}

/// Returns `true` when the chat is actively running or starting a turn, during which
/// permission mode changes are blocked.
pub fn is_chat_phase_working(phase: ChatPhase) -> bool {
    matches!(
        phase,
        ChatPhase::Starting
            | ChatPhase::Replaying
            | ChatPhase::Prompting
            | ChatPhase::AwaitingPermission
            | ChatPhase::Cancelling
    )
}

/// Option mutations queued before a provider process starts and flushed right after startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingChatOptions {
    pub mode: Option<String>,
    pub config_options: Vec<(String, String)>,
}

impl PendingChatOptions {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.config_options.is_empty()
    }

    pub fn set_mode(&mut self, mode_id: String) {
        self.mode = Some(mode_id);
    }

    pub fn set_config_option(&mut self, config_id: String, value: String) {
        if config_id.eq_ignore_ascii_case("mode") {
            self.set_mode(value);

            return;
        }

        if config_id.eq_ignore_ascii_case("model") {
            // Switching models invalidates any previously queued effort selection for the old model.
            self.config_options
                .retain(|(id, _)| !is_thought_level_option_id(id));
        }

        if let Some((_, existing)) = self
            .config_options
            .iter_mut()
            .find(|(id, _)| id.eq_ignore_ascii_case(&config_id))
        {
            *existing = value;
        } else {
            self.config_options.push((config_id, value));
        }
    }

    /// Returns queued config options ordered so `model` applies before `thought_level` and extras.
    pub fn ordered_config_options(&self) -> Vec<(String, String)> {
        let mut ordered = Vec::with_capacity(self.config_options.len());

        for (id, value) in &self.config_options {
            if id.eq_ignore_ascii_case("model") {
                ordered.push((id.clone(), value.clone()));
            }
        }

        for (id, value) in &self.config_options {
            if !id.eq_ignore_ascii_case("model") {
                ordered.push((id.clone(), value.clone()));
            }
        }

        ordered
    }
}

fn is_bypass_mode_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();

    lower == CLAUDE_FULL_ACCESS_UI_MODE
        || lower == CODEX_FULL_ACCESS_UI_MODE
        || lower == DSH_BYPASS_MODE_ID
        || lower == "bypasspermissions"
        || lower == "yolo"
}

fn ensure_full_access_mode_choice(opt: &mut ChatConfigOption, provider_kind: ProviderKind) {
    if opt
        .options
        .iter()
        .any(|choice| is_bypass_mode_value(&choice.value))
    {
        return;
    }

    let (value, name, description) = if provider_kind == ProviderKind::Dsh {
        (
            DSH_BYPASS_MODE_ID.to_string(),
            "Full Access".to_string(),
            "Allow full filesystem and shell execution without approval prompts.".to_string(),
        )
    } else {
        (
            CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
            "Full access".to_string(),
            "Auto-approve all tool permission requests without asking.".to_string(),
        )
    };

    opt.options.push(ConfigSelectOption {
        value,
        name,
        description: Some(description),
        is_custom: None,
        is_favorite: None,
    });
}

pub fn default_mode_option_for_provider(provider: &ProviderConfig) -> ChatConfigOption {
    match provider.kind() {
        ProviderKind::Claude => {
            let choices = vec![
                ConfigSelectOption {
                    value: "auto".to_string(),
                    name: "Auto".to_string(),
                    description: Some(
                        "Classifier approves safe actions and prompts when uncertain.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Ask".to_string(),
                    description: Some(
                        "Prompt for confirmation before sensitive tool actions.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "acceptEdits".to_string(),
                    name: "Accept edits".to_string(),
                    description: Some(
                        "Auto-approve file edits and prompt for other actions.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: Some(
                        "Read-only planning mode without editing files or running shell commands."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "dontAsk".to_string(),
                    name: "Don't ask".to_string(),
                    description: Some(
                        "Only execute pre-approved tools and deny everything else.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
                    name: "Full access".to_string(),
                    description: Some("Bypass all permission checks.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: choices,
            }
        }
        ProviderKind::Codex => {
            let choices: Vec<ConfigSelectOption> = CODEX_MODE_PRESETS
                .iter()
                .map(|preset| ConfigSelectOption {
                    value: preset.id.to_string(),
                    name: preset.name.to_string(),
                    description: Some(preset.description.to_string()),
                    is_custom: None,
                    is_favorite: None,
                })
                .collect();

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: choices,
            }
        }
        ProviderKind::Dsh => {
            let choices = vec![
                ConfigSelectOption {
                    value: DSH_DEFAULT_MODE_ID.to_string(),
                    name: "Workspace Write".to_string(),
                    description: Some(
                        "Read anywhere in workspace, write within workspace, ask before escalation."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "read-only".to_string(),
                    name: "Read Only".to_string(),
                    description: Some(
                        "Read files and inspect workspace without writing or running mutating commands."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: DSH_BYPASS_MODE_ID.to_string(),
                    name: "Full Access".to_string(),
                    description: Some(
                        "Allow full filesystem and shell execution without approval prompts."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: DSH_PLAN_MODE_ID.to_string(),
                    name: "Plan".to_string(),
                    description: Some(
                        "Research and draft an implementation plan before making changes."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: DSH_DEFAULT_MODE_ID.to_string(),
                options: choices,
            }
        }
        ProviderKind::Antigravity => {
            let choices = vec![
                ConfigSelectOption {
                    value: "auto".to_string(),
                    name: "Auto".to_string(),
                    description: Some(
                        "Approve edits and safe commands; ask before irreversible actions."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Default".to_string(),
                    description: Some(
                        "Ask before edits and commands, per your permission settings.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "accept-edits".to_string(),
                    name: "Accept edits".to_string(),
                    description: Some(
                        "Approve file edits in the workspace without asking.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: Some("Plan carefully before executing a task.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
                    name: "Full access".to_string(),
                    description: Some(
                        "Auto-approve all tool permission requests without asking.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: choices,
            }
        }
        ProviderKind::Acp => {
            let choices = vec![
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Default".to_string(),
                    description: Some("Standard agent permission mode.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: Some("Plan changes before modifying files.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
                    name: "Full access".to_string(),
                    description: Some(
                        "Auto-approve all tool permission requests without asking.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "default".to_string(),
                options: choices,
            }
        }
    }
}

/// Normalizes legacy provider-specific mode identifiers (for example Antigravity's old `"ask"`
/// placeholder into its real `"default"` ACP mode).
pub fn normalize_provider_mode_id(provider_kind: ProviderKind, raw_mode: &str) -> Option<String> {
    let trimmed = raw_mode.trim();

    if trimmed.is_empty() {
        return None;
    }

    if provider_kind == ProviderKind::Antigravity && trimmed.eq_ignore_ascii_case("ask") {
        return Some("default".to_string());
    }

    Some(trimmed.to_string())
}

/// Resolves the effective default permission mode for a provider.
/// Uses the configured `default_mode` when set; otherwise returns `"auto"` for
/// providers whose built-in default permission mode is `"auto"` (Claude, Codex, Antigravity),
/// and `None` for providers whose unset state defers to the harness default (DeepSeek, ACP).
pub fn resolve_provider_default_mode(provider: &ProviderConfig) -> Option<String> {
    let provider_kind = provider.kind();

    if let Some(configured) = provider
        .models
        .as_ref()
        .and_then(|s| s.default_mode.as_deref())
        .and_then(|raw| normalize_provider_mode_id(provider_kind, raw))
    {
        return Some(configured);
    }

    match provider_kind {
        ProviderKind::Claude | ProviderKind::Codex | ProviderKind::Antigravity => {
            Some("auto".to_string())
        }
        ProviderKind::Dsh | ProviderKind::Acp => None,
    }
}

/// Resolves a persisted `last_model_id` against a list of available model choices.
/// Handles Antigravity imported slugs that include a trailing effort suffix (such as
/// `"gemini-4-neon-xhigh"` matching `"gemini-4-neon"`).
pub fn resolve_saved_model_choice<'a>(
    provider_kind: ProviderKind,
    saved_model: &str,
    choices: &'a [ConfigSelectOption],
) -> Option<&'a str> {
    let trimmed = saved_model.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Some(exact) = choices.iter().find(|choice| choice.value == trimmed) {
        return Some(exact.value.as_str());
    }

    if provider_kind == ProviderKind::Antigravity {
        for suffix in ["-xhigh", "-high", "-medium", "-low", "-max", "-minimal"] {
            if let Some(base) = trimmed.strip_suffix(suffix)
                && let Some(matched) = choices.iter().find(|choice| choice.value == base)
            {
                return Some(matched.value.as_str());
            }
        }
    }

    None
}

fn is_mode_opt(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("mode")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
}

fn is_model_opt(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("model")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
}

fn is_thought_opt(opt: &ChatConfigOption) -> bool {
    is_thought_level_option(opt)
}

/// Unified resolver for a model's thinking intensity selector across pre-start, pending overlay,
/// and live session curation. Honors per-model `ModelThoughtLevelsPolicy` (`Inherit`, `Disabled`,
/// or `Custom`) while preserving the native option ID (e.g. `"reasoning_effort"` on ACP backends).
pub fn resolve_effective_thought_option(
    model_slug: &str,
    native_option: Option<&ChatConfigOption>,
    discovered_models: &[DiscoveredProviderModel],
    provider_settings: Option<&ProviderModelSettings>,
    preferred_value: Option<&str>,
) -> Option<ChatConfigOption> {
    let clean_slug = model_slug.trim();

    if clean_slug.is_empty() {
        return None;
    }

    let spec = provider_settings.and_then(|s| s.thought_level_spec(clean_slug));

    let discovered_thought = discovered_models
        .iter()
        .find(|entry| entry.slug == clean_slug)
        .and_then(|entry| entry.options.as_deref())
        .and_then(|opts| {
            opts.iter().find_map(|desc| match desc {
                ModelOptionDescriptor::Select {
                    id,
                    label,
                    description,
                    choices,
                } if is_thought_level_option_id(id) && !choices.is_empty() => {
                    Some((id, label, description, choices))
                }
                _ => None,
            })
        });

    let option_id = native_option
        .map(|opt| opt.id.clone())
        .or_else(|| discovered_thought.map(|(id, _, _, _)| id.clone()))
        .unwrap_or_else(|| "thought_level".to_string());

    let option_name = native_option
        .map(|opt| opt.name.clone())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            discovered_thought
                .map(|(_, label, _, _)| label.clone())
                .filter(|label| !label.trim().is_empty())
        })
        .unwrap_or_else(|| "Effort".to_string());

    let option_description = native_option
        .and_then(|opt| opt.description.clone())
        .or_else(|| discovered_thought.and_then(|(_, _, desc, _)| desc.clone()));

    let (select_choices, fallback_model_default): (Vec<ConfigSelectOption>, Option<String>) =
        match spec.map(|s| &s.supported) {
            Some(ModelThoughtLevelsPolicy::Disabled) => return None,
            Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
                let mut seen = HashSet::new();
                let mut built = Vec::new();

                for level in levels {
                    let trimmed = level.value.trim();

                    if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
                        continue;
                    }

                    built.push(ConfigSelectOption {
                        value: trimmed.to_string(),
                        name: level.display_label(),
                        description: level.display_description(),
                        is_custom: None,
                        is_favorite: None,
                    });
                }

                if built.is_empty() {
                    return None;
                }

                (built, None)
            }
            Some(ModelThoughtLevelsPolicy::Inherit) | None => {
                if let Some(native) = native_option
                    && !native.options.is_empty()
                {
                    let native_current = (!native.current_value.trim().is_empty())
                        .then(|| native.current_value.clone());

                    (native.options.clone(), native_current)
                } else if let Some((_, _, _, choices)) = discovered_thought {
                    let mapped: Vec<ConfigSelectOption> = choices
                        .iter()
                        .map(|choice| ConfigSelectOption {
                            value: choice.value.clone(),
                            name: choice.label.clone(),
                            description: choice.description.clone(),
                            is_custom: None,
                            is_favorite: None,
                        })
                        .collect();

                    let model_default = choices
                        .iter()
                        .find(|choice| choice.is_default == Some(true))
                        .map(|choice| choice.value.clone());

                    (mapped, model_default)
                } else {
                    return None;
                }
            }
        };

    let per_model_default = spec.and_then(|s| s.default_level.as_deref());
    let provider_default = provider_settings.and_then(|s| s.default_thought_level.as_deref());

    let native_current = native_option
        .map(|opt| opt.current_value.as_str())
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let current_value = [
        preferred_value,
        per_model_default,
        provider_default,
        native_current,
        fallback_model_default.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|candidate| !candidate.is_empty())
    .find(|candidate| {
        select_choices
            .iter()
            .any(|choice| choice.value == *candidate)
    })
    .map(str::to_string)
    .or_else(|| select_choices.first().map(|choice| choice.value.clone()))
    .unwrap_or_default();

    Some(ChatConfigOption {
        id: option_id,
        name: option_name,
        category: Some("thought_level".to_string()),
        description: option_description,
        option_type: ChatConfigOptionType::Select,
        current_value,
        options: select_choices,
    })
}

fn curate_model_choices(
    base_choices: &[ConfigSelectOption],
    current_value: &str,
    settings: Option<&ProviderModelSettings>,
) -> Vec<ConfigSelectOption> {
    let favorites: HashSet<&str> = settings
        .map(|s| s.favorite_models.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let hidden: HashSet<&str> = settings
        .map(|s| s.hidden_models.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut by_slug: HashMap<String, ConfigSelectOption> = HashMap::new();
    let mut natural_order: Vec<String> = Vec::new();

    for entry in base_choices {
        if !by_slug.contains_key(&entry.value) {
            natural_order.push(entry.value.clone());
        }

        by_slug.insert(
            entry.value.clone(),
            ConfigSelectOption {
                value: entry.value.clone(),
                name: entry.name.clone(),
                description: entry.description.clone(),
                is_custom: entry.is_custom,
                is_favorite: favorites.contains(entry.value.as_str()).then_some(true),
            },
        );
    }

    if let Some(s) = settings {
        for custom in &s.custom_models {
            let trimmed_slug = custom.slug.trim();

            if trimmed_slug.is_empty() {
                continue;
            }

            let existed = by_slug.contains_key(trimmed_slug);

            if !existed {
                natural_order.push(trimmed_slug.to_string());
            }

            let fallback_desc = by_slug
                .get(trimmed_slug)
                .and_then(|existing| existing.description.clone());

            let display_name = custom
                .name
                .as_deref()
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| trimmed_slug.to_string());

            by_slug.insert(
                trimmed_slug.to_string(),
                ConfigSelectOption {
                    value: trimmed_slug.to_string(),
                    name: display_name,
                    description: fallback_desc,
                    is_custom: (!existed).then_some(true),
                    is_favorite: favorites.contains(trimmed_slug).then_some(true),
                },
            );
        }
    }

    let mut ordered_slugs: Vec<String> = Vec::with_capacity(by_slug.len());
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(s) = settings {
        for slug in &s.model_order {
            if by_slug.contains_key(slug) && seen.insert(slug.clone()) {
                ordered_slugs.push(slug.clone());
            }
        }
    }

    for slug in natural_order {
        if by_slug.contains_key(&slug) && seen.insert(slug.clone()) {
            ordered_slugs.push(slug);
        }
    }

    let mut fav_rows = Vec::new();
    let mut regular_rows = Vec::new();

    for slug in ordered_slugs {
        if hidden.contains(slug.as_str()) && slug != current_value {
            continue;
        }

        if let Some(choice) = by_slug.remove(&slug) {
            if choice.is_favorite == Some(true) {
                fav_rows.push(choice);
            } else {
                regular_rows.push(choice);
            }
        }
    }

    fav_rows.extend(regular_rows);

    fav_rows
}

/// Applies provider settings curation (ensuring Full access mode availability, custom models,
/// model order, favorites, hidden models, and per-model thinking intensity policy) onto a set
/// of composer `ChatConfigOption` slots.
pub fn apply_provider_model_curation(
    options: Vec<ChatConfigOption>,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
) -> Vec<ChatConfigOption> {
    let provider_kind = provider.kind();
    let settings = provider.models.as_ref();

    let mut active_model_slug: Option<String> = None;

    let mut curated_options: Vec<ChatConfigOption> = options
        .into_iter()
        .map(|mut opt| {
            if is_mode_opt(&opt) {
                ensure_full_access_mode_choice(&mut opt, provider_kind);
            } else if is_model_opt(&opt) {
                let curated = curate_model_choices(&opt.options, &opt.current_value, settings);

                if !curated.is_empty()
                    && !curated
                        .iter()
                        .any(|choice| choice.value == opt.current_value)
                {
                    opt.current_value = curated[0].value.clone();
                }

                active_model_slug = Some(opt.current_value.clone());
                opt.options = curated;
            }

            opt
        })
        .collect();

    if let Some(model_slug) = active_model_slug.as_deref()
        && !model_slug.trim().is_empty()
    {
        let existing_idx = curated_options.iter().position(is_thought_opt);
        let native_thought = existing_idx.map(|idx| curated_options[idx].clone());

        let native_current = native_thought
            .as_ref()
            .map(|opt| opt.current_value.as_str())
            .filter(|val| !val.trim().is_empty());

        let resolved = resolve_effective_thought_option(
            model_slug,
            native_thought.as_ref(),
            discovered_models,
            settings,
            native_current,
        );

        match (existing_idx, resolved) {
            (Some(idx), Some(opt)) => {
                curated_options[idx] = opt;
            }
            (Some(idx), None) => {
                curated_options.remove(idx);
            }
            (None, Some(opt)) => {
                let insert_at = curated_options
                    .iter()
                    .position(is_model_opt)
                    .map_or(curated_options.len(), |idx| idx + 1);

                curated_options.insert(insert_at, opt);
            }
            (None, None) => {}
        }
    }

    curated_options
}

/// Builds immediate pre-start `ChatConfigOption` slots (permission mode, curated models,
/// and model effort options) for a new or dormant chat before its provider CLI launches.
pub fn build_prestart_config_options(
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    template_options: Option<&[ChatConfigOption]>,
    saved_mode: Option<&str>,
    saved_model: Option<&str>,
    saved_thought_level: Option<&str>,
) -> Vec<ChatConfigOption> {
    let provider_kind = provider.kind();
    let settings = provider.models.as_ref();

    let mut mode_opt = template_options
        .and_then(|opts| {
            opts.iter()
                .find(|opt| is_mode_opt(opt) && !opt.options.is_empty())
                .cloned()
        })
        .unwrap_or_else(|| default_mode_option_for_provider(provider));

    ensure_full_access_mode_choice(&mut mode_opt, provider_kind);

    let configured_default_mode = resolve_provider_default_mode(provider);

    let normalized_saved_mode =
        saved_mode.and_then(|raw| normalize_provider_mode_id(provider_kind, raw));

    let preferred_mode = normalized_saved_mode
        .as_deref()
        .or(configured_default_mode.as_deref());

    if let Some(target_mode) = preferred_mode
        && mode_opt
            .options
            .iter()
            .any(|choice| choice.value == target_mode)
    {
        mode_opt.current_value = target_mode.to_string();
    } else if !mode_opt
        .options
        .iter()
        .any(|choice| choice.value == mode_opt.current_value)
        && let Some(first) = mode_opt.options.first()
    {
        mode_opt.current_value = first.value.clone();
    }

    let base_model_choices: Vec<ConfigSelectOption> = if !discovered_models.is_empty() {
        discovered_models
            .iter()
            .map(|entry| ConfigSelectOption {
                value: entry.slug.clone(),
                name: if entry.name.trim().is_empty() {
                    entry.slug.clone()
                } else {
                    entry.name.clone()
                },
                description: entry.description.clone(),
                is_custom: None,
                is_favorite: None,
            })
            .collect()
    } else {
        template_options
            .and_then(|opts| opts.iter().find(|opt| is_model_opt(opt)))
            .map(|opt| opt.options.clone())
            .unwrap_or_default()
    };

    let configured_default_model = settings
        .and_then(|s| s.default_model.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let discovered_default_model = discovered_models
        .iter()
        .find(|entry| entry.is_default == Some(true))
        .map(|entry| entry.slug.as_str());

    let matched_saved_base = saved_model.and_then(|raw| {
        resolve_saved_model_choice(provider_kind, raw, &base_model_choices).or_else(|| {
            let trimmed = raw.trim();

            (!trimmed.is_empty()).then_some(trimmed)
        })
    });

    let curation_current = matched_saved_base
        .or(configured_default_model)
        .or(discovered_default_model)
        .unwrap_or("");

    let curated_models = curate_model_choices(&base_model_choices, curation_current, settings);

    let matched_saved_curated =
        saved_model.and_then(|raw| resolve_saved_model_choice(provider_kind, raw, &curated_models));

    let resolved_model_slug = [
        matched_saved_curated,
        configured_default_model,
        discovered_default_model,
    ]
    .into_iter()
    .flatten()
    .find(|candidate| {
        curated_models
            .iter()
            .any(|choice| choice.value == *candidate)
    })
    .map(str::to_string)
    .or_else(|| curated_models.first().map(|choice| choice.value.clone()))
    .unwrap_or_else(|| configured_default_model.unwrap_or("").to_string());

    let mut options = vec![
        mode_opt,
        ChatConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            category: Some("model".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: resolved_model_slug.clone(),
            options: curated_models,
        },
    ];

    if !resolved_model_slug.is_empty() {
        let template_thought =
            template_options.and_then(|opts| opts.iter().find(|opt| is_thought_opt(opt)));

        if let Some(thought_opt) = resolve_effective_thought_option(
            &resolved_model_slug,
            template_thought,
            discovered_models,
            settings,
            saved_thought_level,
        ) {
            options.push(thought_opt);
        }
    }

    if let Some(template) = template_options {
        for extra in template {
            if !is_mode_opt(extra) && !is_model_opt(extra) && !is_thought_opt(extra) {
                options.push(extra.clone());
            }
        }
    }

    options
}

/// Overlays queued pre-start user selections (`PendingChatOptions`) onto composer `ChatConfigOption`
/// slots so UI feedback is immediate while actual driver dispatch waits until provider startup.
/// When a pre-start model switch occurs without an explicit queued effort, `sticky_memory` supplies
/// the last manually selected effort for `(provider.id, next_model)`.
pub fn apply_pending_option_overlay(
    options: &[ChatConfigOption],
    pending: &PendingChatOptions,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    sticky_memory: Option<&ModelThoughtLevelMemory>,
) -> Vec<ChatConfigOption> {
    if pending.is_empty() {
        return options.to_vec();
    }

    let mut working = options.to_vec();

    if let Some(mode_id) = &pending.mode
        && let Some(mode_opt) = working.iter_mut().find(|opt| is_mode_opt(opt))
        && mode_opt
            .options
            .iter()
            .any(|choice| choice.value == *mode_id)
    {
        mode_opt.current_value = mode_id.clone();
    }

    let mut model_changed_to: Option<String> = None;

    for (config_id, value) in pending.ordered_config_options() {
        if config_id.eq_ignore_ascii_case("model") {
            if let Some(model_opt) = working.iter_mut().find(|opt| is_model_opt(opt))
                && (model_opt.options.is_empty()
                    || model_opt.options.iter().any(|choice| choice.value == value))
            {
                if model_opt.current_value != value {
                    model_changed_to = Some(value.clone());
                }

                model_opt.current_value = value;
            }
        } else if is_thought_level_option_id(&config_id) {
            if let Some(ref next_model) = model_changed_to.take() {
                refresh_thought_option_for_model(
                    &mut working,
                    next_model,
                    provider,
                    discovered_models,
                    Some(value.as_str()),
                );
            } else if let Some(thought_opt) = working.iter_mut().find(|opt| is_thought_opt(opt))
                && thought_opt
                    .options
                    .iter()
                    .any(|choice| choice.value == value)
            {
                thought_opt.current_value = value;
            }
        } else if let Some(opt) = working
            .iter_mut()
            .find(|opt| opt.id.eq_ignore_ascii_case(&config_id))
        {
            opt.current_value = value;
        }
    }

    if let Some(next_model) = model_changed_to {
        let sticky = sticky_memory.and_then(|mem| mem.peek(&provider.id, &next_model));

        refresh_thought_option_for_model(
            &mut working,
            &next_model,
            provider,
            discovered_models,
            sticky.as_deref(),
        );
    }

    working
}

fn refresh_thought_option_for_model(
    options: &mut Vec<ChatConfigOption>,
    model_slug: &str,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    preferred_effort: Option<&str>,
) {
    let existing_idx = options.iter().position(is_thought_opt);

    let next_thought = resolve_effective_thought_option(
        model_slug,
        None,
        discovered_models,
        provider.models.as_ref(),
        preferred_effort,
    );

    match (existing_idx, next_thought) {
        (Some(idx), Some(opt)) => {
            options[idx] = opt;
        }
        (Some(idx), None) => {
            options.remove(idx);
        }
        (None, Some(opt)) => {
            let insert_at = options
                .iter()
                .position(is_model_opt)
                .map_or(options.len(), |idx| idx + 1);

            options.insert(insert_at, opt);
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    #[cfg(windows)]
    use std::env;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ConfigSelectOption};
    use nmd_protocol::id::ProviderId;
    use nmd_protocol::provider::{
        ClaudeProviderOptions, CodexProviderOptions, CustomModelEntry, DiscoveredProviderModel,
        DshProviderOptions, ModelOptionChoice, ModelOptionDescriptor, ProviderConfig,
        ProviderEnvVar, ProviderModelSettings, ProviderOptions, ProviderStatusState,
    };
    use nmd_storage::secret_cipher::{SecretCipher, SecretScope, prepare_env_vars_for_storage};

    use super::{
        OnboardingDetectState, PendingChatOptions, apply_driver_dir_env,
        apply_env_overrides_and_unsets, apply_pending_option_overlay, apply_resolved_env,
        build_acp_preset_provider_config, build_command_preview, build_prestart_config_options,
        detect_onboarding_harnesses_with_env, extract_discovered_models_from_config_options,
        is_provider_runtime_equal, is_sensitive_env_name, parse_cli_version, parse_dotenv,
        parse_shell_args, provider_custom_api_env_names, resolve_effective_provider_env,
        resolve_provider_command, verify_provider_draft,
    };
    use crate::app_runtime::default_builtin_providers;

    fn sample_claude_provider() -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::from("claude"),
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            accent_color: Some("#d97706".to_string()),
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Claude(ClaudeProviderOptions {
                binary_path: String::new(),
                config_dir: "/tmp/claude-cfg".to_string(),
                allow_bypass_permissions: true,
                extra_args: vec!["--verbose".to_string()],
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 1,
        }
    }

    #[test]
    fn shell_args_and_dotenv_parsing_handle_quotes_comments_and_exports() {
        assert_eq!(
            parse_shell_args("--flag \"hello world\" 'single quoted' --dir=/a\\ b"),
            vec!["--flag", "hello world", "single quoted", "--dir=/a b"]
        );

        let dotenv = r#"
            # comment
            export OPENAI_API_KEY="sk-test-123"
            HTTP_PROXY=http://127.0.0.1:7890 # trailing comment
            SINGLE='a # not comment'
            123BAD=skip
            EMPTY_VAL=
        "#;

        assert_eq!(
            parse_dotenv(dotenv),
            vec![
                ("OPENAI_API_KEY".to_string(), "sk-test-123".to_string()),
                (
                    "HTTP_PROXY".to_string(),
                    "http://127.0.0.1:7890".to_string()
                ),
                ("SINGLE".to_string(), "a # not comment".to_string()),
                ("EMPTY_VAL".to_string(), String::new()),
            ]
        );

        assert!(is_sensitive_env_name("ANTHROPIC_AUTH_TOKEN"));
        assert!(is_sensitive_env_name("OPENAI_API_KEY"));
        assert!(is_sensitive_env_name("MY_CUSTOM_KEY"));
        assert!(!is_sensitive_env_name("HTTP_PROXY"));
        assert!(!is_sensitive_env_name("ANTHROPIC_BASE_URL"));
    }

    #[test]
    fn cli_version_parser_extracts_semver_tokens() {
        assert_eq!(
            parse_cli_version("2.1.42 (Claude Code)\n", ""),
            Some("2.1.42".to_string())
        );
        assert_eq!(
            parse_cli_version("codex-cli v0.45.0-alpha.1", ""),
            Some("0.45.0-alpha.1".to_string())
        );
        assert_eq!(
            parse_cli_version("", "agy 1.8.2"),
            Some("1.8.2".to_string())
        );
        assert_eq!(parse_cli_version("usage: tool [flags]", ""), None);
    }

    #[test]
    fn effective_env_merges_global_provider_secrets_unset_and_driver_dir() {
        let cipher = SecretCipher::ephemeral();

        let global_raw = vec![
            ProviderEnvVar {
                id: "g1".to_string(),
                name: "HTTP_PROXY".to_string(),
                value: "http://global:8080".to_string(),
                enabled: true,
                sensitive: false,
                unset: None,
                redacted: None,
            },
            ProviderEnvVar {
                id: "g2".to_string(),
                name: "SHARED_TOKEN".to_string(),
                value: "global-secret".to_string(),
                enabled: true,
                sensitive: true,
                unset: None,
                redacted: None,
            },
            ProviderEnvVar {
                id: "g3".to_string(),
                name: "DROP_ME".to_string(),
                value: "global-val".to_string(),
                enabled: true,
                sensitive: false,
                unset: None,
                redacted: None,
            },
        ];

        let global_sanitized = prepare_env_vars_for_storage(
            SecretScope::Global,
            &global_raw,
            &BTreeMap::new(),
            &cipher,
        )
        .expect("prepare global");

        let provider_raw = vec![
            ProviderEnvVar {
                id: "p1".to_string(),
                name: "HTTP_PROXY".to_string(),
                value: "http://provider:9090".to_string(),
                enabled: true,
                sensitive: false,
                unset: None,
                redacted: None,
            },
            ProviderEnvVar {
                id: "p2".to_string(),
                name: "DROP_ME".to_string(),
                value: String::new(),
                enabled: true,
                sensitive: false,
                unset: Some(true),
                redacted: None,
            },
            ProviderEnvVar {
                id: "p3".to_string(),
                name: "ANTHROPIC_API_KEY".to_string(),
                value: "sk-ant-999".to_string(),
                enabled: true,
                sensitive: true,
                unset: None,
                redacted: None,
            },
        ];

        let provider_sanitized = prepare_env_vars_for_storage(
            SecretScope::Provider("claude"),
            &provider_raw,
            &BTreeMap::new(),
            &cipher,
        )
        .expect("prepare provider");

        let mut provider = sample_claude_provider();

        provider.env = provider_sanitized.sanitized_env.clone();

        let effective = resolve_effective_provider_env(
            &provider,
            &provider_sanitized.encrypted_secrets,
            &global_sanitized.sanitized_env,
            &global_sanitized.encrypted_secrets,
            &cipher,
        );

        assert_eq!(
            effective.overrides.get("HTTP_PROXY").map(String::as_str),
            Some("http://provider:9090")
        );
        assert_eq!(
            effective.overrides.get("SHARED_TOKEN").map(String::as_str),
            Some("global-secret")
        );
        assert_eq!(
            effective
                .overrides
                .get("ANTHROPIC_API_KEY")
                .map(String::as_str),
            Some("sk-ant-999")
        );
        assert!(!effective.overrides.contains_key("CLAUDE_CONFIG_DIR"));
        assert!(!effective.overrides.contains_key("DROP_ME"));
        assert_eq!(effective.unset_env, vec!["DROP_ME".to_string()]);

        let mut merged_env = BTreeMap::new();

        merged_env.insert("DROP_ME".to_string(), "from-shell".to_string());

        apply_resolved_env(&mut merged_env, &effective);
        apply_driver_dir_env(&mut merged_env, &provider.options);

        assert!(!merged_env.contains_key("DROP_ME"));
        assert_eq!(
            merged_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/tmp/claude-cfg")
        );

        let preview = build_command_preview(&provider, &global_sanitized.sanitized_env);

        assert!(preview.contains("env -u DROP_ME"));
        assert!(preview.contains("ANTHROPIC_API_KEY=***"));
        assert!(preview.contains("SHARED_TOKEN=***"));
        assert!(!preview.contains("sk-ant-999"));
        assert!(preview.contains("--allow-dangerously-skip-permissions"));
        assert!(preview.contains("--verbose"));
    }

    #[test]
    fn runtime_equality_ignores_presentation_fields() {
        let base = sample_claude_provider();

        let mut renamed = base.clone();

        renamed.name = "Work Claude".to_string();
        renamed.accent_color = Some("#10b981".to_string());
        renamed.sort_order = 9;

        assert!(is_provider_runtime_equal(&base, &renamed));

        renamed.enabled = false;

        assert!(!is_provider_runtime_equal(&base, &renamed));
    }

    #[test]
    fn extract_discovered_models_attaches_thought_levels() {
        let options = vec![
            ChatConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                description: None,
                category: Some("model".to_string()),
                option_type: ChatConfigOptionType::Select,
                current_value: "claude-sonnet-4".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "claude-sonnet-4".to_string(),
                        name: "Claude Sonnet 4".to_string(),
                        description: Some("Balanced".to_string()),
                        is_favorite: None,
                        is_custom: None,
                    },
                    ConfigSelectOption {
                        value: "claude-opus-4".to_string(),
                        name: "Claude Opus 4".to_string(),
                        description: None,
                        is_favorite: None,
                        is_custom: None,
                    },
                ],
            },
            ChatConfigOption {
                id: "thought_level".to_string(),
                name: "Effort".to_string(),
                description: None,
                category: Some("thought_level".to_string()),
                option_type: ChatConfigOptionType::Select,
                current_value: "high".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "low".to_string(),
                        name: "Low".to_string(),
                        description: None,
                        is_favorite: None,
                        is_custom: None,
                    },
                    ConfigSelectOption {
                        value: "high".to_string(),
                        name: "High".to_string(),
                        description: None,
                        is_favorite: None,
                        is_custom: None,
                    },
                ],
            },
        ];

        let discovered = extract_discovered_models_from_config_options(&options);

        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].slug, "claude-sonnet-4");
        assert_eq!(discovered[0].is_default, Some(true));
        assert!(discovered[0].options.is_some());
        assert_eq!(discovered[1].is_default, None);
    }

    #[tokio::test]
    async fn verify_provider_draft_handles_disabled_missing_and_real_script() {
        let cipher = SecretCipher::ephemeral();

        let mut disabled = sample_claude_provider();

        disabled.enabled = false;

        let snap = verify_provider_draft(
            &disabled,
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
            &cipher,
            false,
        )
        .await;

        assert_eq!(snap.status, ProviderStatusState::Disabled);

        let mut missing = sample_claude_provider();

        if let ProviderOptions::Claude(ref mut opts) = missing.options {
            opts.binary_path = "/nonexistent/path/nmt-missing-cli-binary".to_string();
        }

        let snap = verify_provider_draft(
            &missing,
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
            &cipher,
            true,
        )
        .await;

        assert_eq!(snap.status, ProviderStatusState::NotFound);
        assert!(!snap.installed);

        #[cfg(unix)]
        {
            use std::fs;
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("fake-claude");

            fs::write(&script, "#!/bin/sh\necho '2.4.1 (Fake Claude)'\n").expect("write script");
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

            let mut ready = sample_claude_provider();

            if let ProviderOptions::Claude(ref mut opts) = ready.options {
                opts.binary_path = script.to_string_lossy().into_owned();
            }

            let snap = verify_provider_draft(
                &ready,
                &BTreeMap::new(),
                &[],
                &BTreeMap::new(),
                &cipher,
                true,
            )
            .await;

            assert_eq!(snap.status, ProviderStatusState::Ready);
            assert!(snap.installed);
            assert_eq!(snap.version.as_deref(), Some("2.4.1"));
        }
    }

    #[test]
    fn prestart_config_options_apply_mode_bypass_model_curation_and_pending_overlay() {
        let mut claude = sample_claude_provider();

        if let ProviderOptions::Claude(ref mut opts) = claude.options {
            opts.allow_bypass_permissions = false;
        }

        claude.models = Some(ProviderModelSettings {
            default_mode: None,
            default_model: Some("claude-opus-4".to_string()),
            default_thought_level: Some("max".to_string()),
            custom_models: vec![CustomModelEntry {
                slug: "custom-model".to_string(),
                name: Some("My Custom".to_string()),
                options: None,
            }],
            hidden_models: vec!["claude-haiku-4".to_string()],
            favorite_models: vec!["claude-opus-4".to_string()],
            model_order: vec![
                "claude-sonnet-4".to_string(),
                "claude-opus-4".to_string(),
                "custom-model".to_string(),
            ],
            model_thought_specs: BTreeMap::new(),
        });

        let discovered = vec![
            DiscoveredProviderModel {
                slug: "claude-sonnet-4".to_string(),
                name: "Claude Sonnet 4".to_string(),
                description: None,
                is_default: Some(true),
                options: Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Effort".to_string(),
                    description: None,
                    choices: vec![
                        ModelOptionChoice {
                            value: "low".to_string(),
                            label: "Low".to_string(),
                            description: None,
                            is_default: None,
                        },
                        ModelOptionChoice {
                            value: "high".to_string(),
                            label: "High".to_string(),
                            description: None,
                            is_default: Some(true),
                        },
                    ],
                }]),
            },
            DiscoveredProviderModel {
                slug: "claude-opus-4".to_string(),
                name: "Claude Opus 4".to_string(),
                description: None,
                is_default: None,
                options: Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Effort".to_string(),
                    description: None,
                    choices: vec![
                        ModelOptionChoice {
                            value: "high".to_string(),
                            label: "High".to_string(),
                            description: None,
                            is_default: Some(true),
                        },
                        ModelOptionChoice {
                            value: "max".to_string(),
                            label: "Max".to_string(),
                            description: None,
                            is_default: None,
                        },
                    ],
                }]),
            },
            DiscoveredProviderModel {
                slug: "claude-haiku-4".to_string(),
                name: "Claude Haiku 4".to_string(),
                description: None,
                is_default: None,
                options: None,
            },
        ];

        let opts = build_prestart_config_options(&claude, &discovered, None, None, None, None);

        let mode_opt = opts.iter().find(|opt| opt.id == "mode").expect("mode");

        assert!(
            mode_opt
                .options
                .iter()
                .any(|choice| choice.value == "full-access"),
            "full-access must always be available in the permission selector"
        );
        assert_eq!(mode_opt.current_value, "auto");

        // Configured provider default_mode applies to fresh pre-start chats while saved_mode still wins.
        if let Some(ref mut settings) = claude.models {
            settings.default_mode = Some("full-access".to_string());
        }

        let opts_with_default_mode =
            build_prestart_config_options(&claude, &discovered, None, None, None, None);

        assert_eq!(
            opts_with_default_mode
                .iter()
                .find(|opt| opt.id == "mode")
                .map(|opt| opt.current_value.as_str()),
            Some("full-access")
        );

        let opts_with_saved_mode =
            build_prestart_config_options(&claude, &discovered, None, Some("plan"), None, None);

        assert_eq!(
            opts_with_saved_mode
                .iter()
                .find(|opt| opt.id == "mode")
                .map(|opt| opt.current_value.as_str()),
            Some("plan")
        );

        let model_opt = opts.iter().find(|opt| opt.id == "model").expect("model");

        assert_eq!(model_opt.current_value, "claude-opus-4");
        assert_eq!(
            model_opt
                .options
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            vec!["claude-opus-4", "claude-sonnet-4", "custom-model"]
        );

        let effort_opt = opts
            .iter()
            .find(|opt| opt.id == "thought_level")
            .expect("thought_level");

        assert_eq!(effort_opt.current_value, "max");

        // Queue mode + effort, then switch model: stale effort must clear and choices refresh.
        let mut pending = PendingChatOptions::default();

        pending.set_mode("plan".to_string());
        pending.set_config_option("thought_level".to_string(), "max".to_string());
        pending.set_config_option("model".to_string(), "claude-sonnet-4".to_string());

        assert_eq!(
            pending.ordered_config_options(),
            vec![("model".to_string(), "claude-sonnet-4".to_string())]
        );

        pending.set_config_option("thought_level".to_string(), "low".to_string());

        assert_eq!(
            pending.ordered_config_options(),
            vec![
                ("model".to_string(), "claude-sonnet-4".to_string()),
                ("thought_level".to_string(), "low".to_string()),
            ]
        );

        let overlaid = apply_pending_option_overlay(&opts, &pending, &claude, &discovered, None);

        assert_eq!(
            overlaid
                .iter()
                .find(|opt| opt.id == "mode")
                .unwrap()
                .current_value,
            "plan"
        );
        assert_eq!(
            overlaid
                .iter()
                .find(|opt| opt.id == "model")
                .unwrap()
                .current_value,
            "claude-sonnet-4"
        );
        assert_eq!(
            overlaid
                .iter()
                .find(|opt| opt.id == "thought_level")
                .unwrap()
                .current_value,
            "low"
        );

        // Switching models pre-start without an explicit thought_level consults sticky memory.
        let mut sticky_memory = super::ModelThoughtLevelMemory::new();

        sticky_memory.set(&claude.id, "claude-sonnet-4", "low");

        let mut model_only_pending = PendingChatOptions::default();

        model_only_pending.set_config_option("model".to_string(), "claude-sonnet-4".to_string());

        let sticky_overlaid = apply_pending_option_overlay(
            &opts,
            &model_only_pending,
            &claude,
            &discovered,
            Some(&sticky_memory),
        );

        assert_eq!(
            sticky_overlaid
                .iter()
                .find(|opt| opt.id == "thought_level")
                .unwrap()
                .current_value,
            "low"
        );

        // Verify Codex & DSH pre-start mode options include driver-accurate defaults.
        let codex = ProviderConfig {
            id: ProviderId::from("codex"),
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Codex(CodexProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 2,
        };

        let codex_opts = build_prestart_config_options(&codex, &[], None, None, None, None);

        assert!(
            codex_opts
                .iter()
                .find(|opt| opt.id == "mode")
                .unwrap()
                .options
                .iter()
                .any(|c| c.value == "full-access")
        );

        let dsh = ProviderConfig {
            id: ProviderId::from("dsh"),
            name: "DeepSeek".to_string(),
            icon: "deepseek".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Dsh(DshProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: false,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 3,
        };

        let dsh_opts = build_prestart_config_options(&dsh, &[], None, None, None, None);

        assert_eq!(
            dsh_opts
                .iter()
                .find(|opt| opt.id == "mode")
                .unwrap()
                .current_value,
            "workspace-write"
        );
    }

    #[test]
    fn resolve_effective_thought_option_supports_inherit_disabled_custom_and_native_id() {
        use nmd_protocol::provider::{
            ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ThoughtLevelOption,
        };

        use super::{apply_provider_model_curation, resolve_effective_thought_option};

        let native_acp_opt = ChatConfigOption {
            id: "reasoning_effort".to_string(),
            name: "Reasoning".to_string(),
            category: Some("thought_level".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: "medium".to_string(),
            options: vec![
                ConfigSelectOption {
                    value: "low".to_string(),
                    name: "Low".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "medium".to_string(),
                    name: "Medium".to_string(),
                    description: None,
                    is_custom: None,
                    is_favorite: None,
                },
            ],
        };

        let mut specs = BTreeMap::new();

        specs.insert(
            "model-custom".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Custom {
                    levels: vec![
                        ThoughtLevelOption {
                            value: "minimal".to_string(),
                            label: None,
                            description: None,
                        },
                        ThoughtLevelOption {
                            value: "turbo_budget".to_string(),
                            label: Some("Turbo".to_string()),
                            description: None,
                        },
                    ],
                },
                default_level: Some("turbo_budget".to_string()),
            },
        );

        specs.insert(
            "model-disabled".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Disabled,
                default_level: None,
            },
        );

        specs.insert(
            "model-inherit".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("low".to_string()),
            },
        );

        let settings = ProviderModelSettings {
            default_thought_level: Some("medium".to_string()),
            model_thought_specs: specs,
            ..ProviderModelSettings::default()
        };

        // Custom preserves native ACP option ID (`reasoning_effort`) and applies custom levels + default.
        let custom = resolve_effective_thought_option(
            "model-custom",
            Some(&native_acp_opt),
            &[],
            Some(&settings),
            None,
        )
        .expect("custom option");

        assert_eq!(custom.id, "reasoning_effort");
        assert_eq!(custom.current_value, "turbo_budget");
        assert_eq!(custom.options.len(), 2);
        assert_eq!(custom.options[0].name, "Minimal");
        assert_eq!(custom.options[1].name, "Turbo");

        // Disabled removes the selector completely.
        assert!(
            resolve_effective_thought_option(
                "model-disabled",
                Some(&native_acp_opt),
                &[],
                Some(&settings),
                Some("low"),
            )
            .is_none()
        );

        // Inherit keeps native options and respects per-model default_level.
        let inherited = resolve_effective_thought_option(
            "model-inherit",
            Some(&native_acp_opt),
            &[],
            Some(&settings),
            None,
        )
        .expect("inherited option");

        assert_eq!(inherited.current_value, "low");
        assert_eq!(inherited.options.len(), 2);

        // Live curation removes thought option when active model is Disabled.
        let mut provider = sample_claude_provider();

        provider.models = Some(settings);

        let curated = apply_provider_model_curation(
            vec![
                ChatConfigOption {
                    id: "model".to_string(),
                    name: "Model".to_string(),
                    category: Some("model".to_string()),
                    description: None,
                    option_type: ChatConfigOptionType::Select,
                    current_value: "model-disabled".to_string(),
                    options: vec![ConfigSelectOption {
                        value: "model-disabled".to_string(),
                        name: "Disabled Model".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    }],
                },
                native_acp_opt,
            ],
            &provider,
            &[],
        );

        assert!(
            !curated.iter().any(|opt| opt.id == "reasoning_effort"),
            "live curation must hide thought option for Disabled models"
        );
    }

    #[test]
    fn antigravity_mode_defaults_template_override_and_saved_model_suffix_resolution() {
        use nmd_protocol::provider::{
            AcpProviderOptions, AntigravityProviderOptions, ModelThoughtLevelSpec,
            ModelThoughtLevelsPolicy, ProviderKind,
        };

        use super::{
            default_mode_option_for_provider, resolve_provider_default_mode,
            resolve_saved_model_choice,
        };

        let mut specs = BTreeMap::new();

        specs.insert(
            "gemini-4-neon".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("xhigh".to_string()),
            },
        );

        let antigravity = ProviderConfig {
            id: ProviderId::from("antigravity"),
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Antigravity(AntigravityProviderOptions {
                binary_path: String::new(),
                allow_bypass_permissions: true,
                auto_allow_mcp_in_auto_mode: false,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: Some(ProviderModelSettings {
                default_mode: None,
                model_thought_specs: specs,
                ..ProviderModelSettings::default()
            }),
            prompt_cache_ttl: None,
            sort_order: 0,
        };

        let mode_opt = default_mode_option_for_provider(&antigravity);

        assert_eq!(mode_opt.current_value, "auto");
        assert_eq!(
            mode_opt
                .options
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            vec!["auto", "default", "accept-edits", "plan", "full-access"]
        );

        assert_eq!(
            resolve_provider_default_mode(&antigravity).as_deref(),
            Some("auto")
        );

        // Legacy saved "ask" on Antigravity normalizes to its real "default" mode.
        let mut agy_legacy_ask = antigravity.clone();

        if let Some(ref mut settings) = agy_legacy_ask.models {
            settings.default_mode = Some("ask".to_string());
        }

        assert_eq!(
            resolve_provider_default_mode(&agy_legacy_ask).as_deref(),
            Some("default")
        );

        // Generic ACP with unset default_mode still defers to the harness default.
        let generic_acp = ProviderConfig {
            id: ProviderId::from("custom-acp"),
            name: "Custom ACP".to_string(),
            icon: "acp".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: ProviderOptions::Acp(AcpProviderOptions {
                preset: None,
                command: "agent".to_string(),
                args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 5,
        };

        assert_eq!(resolve_provider_default_mode(&generic_acp), None);

        // A cached live template whose current mode was "default" must not override Antigravity's
        // configured "auto" default or per-model "xhigh" default thought level.
        let live_template = vec![
            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "default".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "default".to_string(),
                        name: "Default".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "accept-edits".to_string(),
                        name: "Accept edits".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "auto".to_string(),
                        name: "Auto".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "plan".to_string(),
                        name: "Plan".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                ],
            },
            ChatConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                category: Some("model".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "gemini-4-neon".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "gemini-4-carbon".to_string(),
                        name: "Gemini 4 Carbon".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "gemini-4-neon".to_string(),
                        name: "Gemini 4 Neon".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                ],
            },
            ChatConfigOption {
                id: "thought_level".to_string(),
                name: "Thinking Level".to_string(),
                category: Some("thought_level".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "high".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "high".to_string(),
                        name: "High".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "xhigh".to_string(),
                        name: "Extra".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                ],
            },
        ];

        assert_eq!(
            resolve_saved_model_choice(
                ProviderKind::Antigravity,
                "gemini-4-neon-xhigh",
                &live_template[1].options
            ),
            Some("gemini-4-neon")
        );

        let prestart = build_prestart_config_options(
            &antigravity,
            &[],
            Some(&live_template),
            None,
            Some("gemini-4-neon-xhigh"),
            None,
        );

        assert_eq!(
            prestart
                .iter()
                .find(|opt| opt.id == "mode")
                .map(|opt| opt.current_value.as_str()),
            Some("auto")
        );
        assert_eq!(
            prestart
                .iter()
                .find(|opt| opt.id == "model")
                .map(|opt| opt.current_value.as_str()),
            Some("gemini-4-neon")
        );
        assert_eq!(
            prestart
                .iter()
                .find(|opt| opt.id == "thought_level")
                .map(|opt| opt.current_value.as_str()),
            Some("xhigh")
        );
    }

    #[test]
    fn build_acp_preset_provider_config_validates_presets() {
        let gemini = build_acp_preset_provider_config("gemini-cli", 4).expect("gemini preset");

        assert_eq!(gemini.name, "Gemini CLI");
        assert_eq!(gemini.icon, "gemini-cli");
        assert!(gemini.enabled);
        assert!(!gemini.is_builtin);
        assert_eq!(gemini.sort_order, 4);

        match &gemini.options {
            ProviderOptions::Acp(opts) => {
                assert_eq!(opts.preset.as_deref(), Some("gemini-cli"));
                assert_eq!(opts.command, "gemini");
                assert_eq!(opts.args, vec!["--acp".to_string()]);
            }
            other => panic!("expected ACP options, got {other:?}"),
        }

        assert!(build_acp_preset_provider_config("custom", 5).is_none());
        assert!(build_acp_preset_provider_config("nonexistent", 5).is_none());
    }

    fn write_stub_cli(dir: &Path, name: &str, version_output: &str) {
        #[cfg(windows)]
        {
            let path = dir.join(format!("{name}.cmd"));
            let body = format!("@echo off\r\necho {version_output}\r\n");

            fs::write(&path, body).expect("write windows stub cli");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let path = dir.join(name);
            let body = format!("#!/bin/sh\necho \"{version_output}\"\n");

            fs::write(&path, body).expect("write unix stub cli");

            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("chmod unix stub cli");
        }
    }

    fn controlled_path_env(bin_dir: &Path) -> BTreeMap<String, String> {
        let mut env_map = BTreeMap::new();

        env_map.insert("PATH".to_string(), bin_dir.to_string_lossy().into_owned());

        #[cfg(windows)]
        {
            for key in ["SystemRoot", "COMSPEC", "PATHEXT"] {
                if let Ok(value) = env::var(key) {
                    env_map.insert(key.to_string(), value);
                }
            }
        }

        env_map
    }

    #[tokio::test]
    async fn detect_onboarding_harnesses_distinguishes_installed_npx_and_acp_presets() {
        let temp_dir = tempfile::tempdir().expect("temp dir");

        write_stub_cli(temp_dir.path(), "claude", "claude 1.4.2");
        write_stub_cli(temp_dir.path(), "npx", "10.9.0");
        write_stub_cli(temp_dir.path(), "gemini", "gemini 0.3.1");
        write_stub_cli(temp_dir.path(), "opencode", "opencode 0.8.0");

        let mut providers = default_builtin_providers();

        // Mark claude disabled to confirm onboarding detection ignores enabled = false.
        if let Some(claude) = providers.iter_mut().find(|p| p.id.as_str() == "claude") {
            claude.enabled = false;
        }

        // Pre-configure opencode so the scanner deduplicates it from unconfigured ACP presets.
        let existing_opencode =
            build_acp_preset_provider_config("opencode", 4).expect("opencode preset");

        providers.push(existing_opencode.clone());

        let candidates = detect_onboarding_harnesses_with_env(
            providers,
            BTreeMap::new(),
            Vec::new(),
            BTreeMap::new(),
            Arc::new(SecretCipher::ephemeral()),
            controlled_path_env(temp_dir.path()),
        )
        .await;

        let claude = candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("claude"))
            .expect("claude candidate");

        assert_eq!(claude.detect_state, OnboardingDetectState::Installed);
        assert_eq!(claude.version.as_deref(), Some("1.4.2"));
        assert_eq!(claude.currently_enabled, Some(false));

        let agy = candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("antigravity"))
            .expect("antigravity candidate");

        assert_eq!(agy.detect_state, OnboardingDetectState::NotFound);

        let dsh = candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("dsh"))
            .expect("dsh candidate");

        assert_eq!(dsh.detect_state, OnboardingDetectState::AvailableViaNpx);

        let gemini_candidates: Vec<_> = candidates
            .iter()
            .filter(|c| c.acp_preset_id == Some("gemini-cli"))
            .collect();

        assert_eq!(gemini_candidates.len(), 1);
        assert!(gemini_candidates[0].existing_provider_id.is_none());
        assert_eq!(
            gemini_candidates[0].detect_state,
            OnboardingDetectState::Installed
        );
        assert_eq!(gemini_candidates[0].version.as_deref(), Some("0.3.1"));

        // opencode appears once (existing provider) and is not duplicated as an unconfigured preset.
        let opencode_candidates: Vec<_> = candidates
            .iter()
            .filter(|c| c.acp_preset_id == Some("opencode"))
            .collect();

        assert_eq!(opencode_candidates.len(), 1);
        assert_eq!(
            opencode_candidates[0].existing_provider_id.as_ref(),
            Some(&existing_opencode.id)
        );
        assert_eq!(
            opencode_candidates[0].detect_state,
            OnboardingDetectState::Installed
        );

        // Adding a standalone `dsh` binary promotes DeepSeek from AvailableViaNpx to Installed.
        write_stub_cli(temp_dir.path(), "dsh", "dsh 0.2.5");

        let candidates_with_dsh = detect_onboarding_harnesses_with_env(
            default_builtin_providers(),
            BTreeMap::new(),
            Vec::new(),
            BTreeMap::new(),
            Arc::new(SecretCipher::ephemeral()),
            controlled_path_env(temp_dir.path()),
        )
        .await;

        let local_dsh = candidates_with_dsh
            .iter()
            .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("dsh"))
            .expect("local dsh candidate");

        assert_eq!(local_dsh.detect_state, OnboardingDetectState::Installed);
        assert_eq!(local_dsh.version.as_deref(), Some("0.2.5"));
    }

    #[test]
    fn custom_api_endpoint_and_key_map_per_harness_and_precedence() {
        use nmd_protocol::provider::{
            AcpProviderOptions, AntigravityProviderOptions, CodexProviderOptions,
            DshProviderOptions, ProviderApiConfig,
        };
        use nmd_storage::secret_cipher::prepare_custom_api_for_storage;

        let cipher = SecretCipher::ephemeral();

        // Codex maps to OPENAI_BASE_URL / OPENAI_API_KEY and overrides stale provider.env / unset.
        let mut codex = ProviderConfig {
            id: ProviderId::from("codex-custom"),
            name: "Custom Codex".to_string(),
            icon: "codex".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: ProviderOptions::Codex(CodexProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: Some(ProviderApiConfig {
                    endpoint: "https://codex-gw.example/v1".to_string(),
                    api_key: "sk-codex-gw".to_string(),
                    api_key_redacted: None,
                }),
            }),
            env: vec![
                ProviderEnvVar {
                    id: "old-url".to_string(),
                    name: "OPENAI_BASE_URL".to_string(),
                    value: "https://stale.example/v1".to_string(),
                    enabled: true,
                    sensitive: false,
                    unset: None,
                    redacted: None,
                },
                ProviderEnvVar {
                    id: "unset-key".to_string(),
                    name: "OPENAI_API_KEY".to_string(),
                    value: String::new(),
                    enabled: true,
                    sensitive: false,
                    unset: Some(true),
                    redacted: None,
                },
            ],
            models: None,
            prompt_cache_ttl: None,
            sort_order: 2,
        };

        let mut codex_secrets = BTreeMap::new();

        let sanitized_api = prepare_custom_api_for_storage(
            SecretScope::Provider(codex.id.as_str()),
            codex.options.custom_api(),
            &BTreeMap::new(),
            &mut codex_secrets,
            &cipher,
        )
        .expect("encrypt codex custom api");

        codex.options.set_custom_api(sanitized_api);

        let resolved_codex =
            resolve_effective_provider_env(&codex, &codex_secrets, &[], &BTreeMap::new(), &cipher);

        assert_eq!(
            resolved_codex
                .overrides
                .get("OPENAI_BASE_URL")
                .map(String::as_str),
            Some("https://codex-gw.example/v1")
        );
        assert_eq!(
            resolved_codex
                .overrides
                .get("OPENAI_API_KEY")
                .map(String::as_str),
            Some("sk-codex-gw")
        );
        assert!(
            !resolved_codex
                .unset_env
                .iter()
                .any(|k| k == "OPENAI_API_KEY")
        );

        // Claude maps to ANTHROPIC_BASE_URL / ANTHROPIC_API_KEY.
        let mut claude = sample_claude_provider();

        claude.options.set_custom_api(Some(ProviderApiConfig {
            endpoint: "https://claude-gw.example".to_string(),
            api_key: "sk-ant-gw".to_string(),
            api_key_redacted: None,
        }));

        let resolved_claude = resolve_effective_provider_env(
            &claude,
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
            &cipher,
        );

        assert_eq!(
            resolved_claude
                .overrides
                .get("ANTHROPIC_BASE_URL")
                .map(String::as_str),
            Some("https://claude-gw.example")
        );
        assert_eq!(
            resolved_claude
                .overrides
                .get("ANTHROPIC_API_KEY")
                .map(String::as_str),
            Some("sk-ant-gw")
        );

        // DeepSeek maps to DSH_BASE_URL / DEEPSEEK_API_KEY.
        let dsh = ProviderConfig {
            id: ProviderId::from("dsh-custom"),
            name: "DeepSeek".to_string(),
            icon: "deepseek".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: ProviderOptions::Dsh(DshProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: Some(ProviderApiConfig {
                    endpoint: "https://ds-gw.example".to_string(),
                    api_key: "sk-ds-gw".to_string(),
                    api_key_redacted: None,
                }),
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 3,
        };

        let resolved_dsh =
            resolve_effective_provider_env(&dsh, &BTreeMap::new(), &[], &BTreeMap::new(), &cipher);

        assert_eq!(
            resolved_dsh
                .overrides
                .get("DSH_BASE_URL")
                .map(String::as_str),
            Some("https://ds-gw.example")
        );
        assert_eq!(
            resolved_dsh
                .overrides
                .get("DEEPSEEK_API_KEY")
                .map(String::as_str),
            Some("sk-ds-gw")
        );

        // Antigravity passes --cloud_code_endpoint CLI flag + GEMINI_API_KEY env var.
        let agy_opts = ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: String::new(),
            allow_bypass_permissions: true,
            auto_allow_mcp_in_auto_mode: false,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: Some(ProviderApiConfig {
                endpoint: "https://agy-gw.example".to_string(),
                api_key: "sk-agy".to_string(),
                api_key_redacted: None,
            }),
        });

        let (_, agy_args) = resolve_provider_command(&agy_opts);

        assert_eq!(
            agy_args,
            vec!["acp", "--cloud_code_endpoint", "https://agy-gw.example"]
        );

        // ACP gemini-cli maps to GOOGLE_GEMINI_BASE_URL / GEMINI_API_KEY.
        let gemini_acp = ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("gemini-cli".to_string()),
            command: "gemini".to_string(),
            args: vec!["--acp".to_string()],
            debug_log: false,
            custom_api: None,
        });

        assert_eq!(
            provider_custom_api_env_names(&gemini_acp),
            (Some("GOOGLE_GEMINI_BASE_URL"), Some("GEMINI_API_KEY"))
        );

        // Windows case-insensitive env override removes mixed-case host duplicates.
        #[cfg(windows)]
        {
            let mut base = BTreeMap::new();

            base.insert(
                "openai_base_url".to_string(),
                "http://old.local".to_string(),
            );

            base.insert(
                "http_proxy".to_string(),
                "http://127.0.0.1:7890".to_string(),
            );

            let mut overrides = BTreeMap::new();

            overrides.insert(
                "OPENAI_BASE_URL".to_string(),
                "https://new.example/v1".to_string(),
            );

            let unset = vec!["HTTP_PROXY".to_string()];

            apply_env_overrides_and_unsets(&mut base, &overrides, &unset);

            assert!(!base.contains_key("openai_base_url"));
            assert!(!base.contains_key("http_proxy"));
            assert_eq!(
                base.get("OPENAI_BASE_URL").map(String::as_str),
                Some("https://new.example/v1")
            );
        }
    }
}
