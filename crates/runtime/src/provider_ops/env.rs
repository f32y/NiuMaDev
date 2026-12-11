use std::collections::{BTreeMap, BTreeSet};

use nmd_protocol::provider::{ProviderConfig, ProviderEnvVar, ProviderOptions};
use nmd_storage::secret_cipher::{
    PROVIDER_CUSTOM_API_KEY_SECRET_NAME, SecretCipher, SecretScope, resolve_stored_custom_api_key,
    resolve_stored_env_vars,
};
use tracing::{debug, warn};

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
