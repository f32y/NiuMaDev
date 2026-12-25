pub use nmd_platform::login_env::{
    apply_env_overrides_and_unsets, contains_env_key, env_key_eq, get_env_value, remove_env_key,
    set_env_key,
};

use std::collections::{BTreeMap, BTreeSet};

use nmd_protocol::provider::{ProviderApiProtocol, ProviderType};
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use nmd_storage::secret_cipher::{ResolvedEnvVar, ResolvedProviderSecrets};
use tracing::{debug, warn};
use url::Url;

use crate::drivers::driver_for_kind;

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

/// Returns the `(endpoint_env_var, api_key_env_var)` names mapped from a provider's dedicated
/// Custom API endpoint / Custom API key fields.
pub fn provider_custom_api_env_names(
    options: &ProviderOptions,
) -> (Option<&'static str>, Option<&'static str>) {
    driver_for_kind(options.ty()).custom_api_env_names(options)
}

/// Returns the effective HTTP API protocol for a provider's custom endpoint,
/// falling back to the driver's default protocol when no override is configured.
pub fn resolve_provider_api_protocol(options: &ProviderOptions) -> ProviderApiProtocol {
    options
        .custom_api_protocol()
        .unwrap_or_else(|| driver_for_kind(options.ty()).default_api_protocol(options))
}

/// Extracts the endpoint value passed via `--cloud_code_endpoint` / `--cloud-code-endpoint`.
pub fn antigravity_endpoint_from_args(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        if arg == "--cloud_code_endpoint" || arg == "--cloud-code-endpoint" {
            if let Some(next) = iter.next().map(String::as_str).map(str::trim)
                && !next.is_empty()
            {
                return Some(next);
            }
        } else if let Some(val) = arg
            .strip_prefix("--cloud_code_endpoint=")
            .or_else(|| arg.strip_prefix("--cloud-code-endpoint="))
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(val);
        }
    }

    None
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

fn provider_env_has_non_empty_var(provider: &ProviderConfig, env_name: &str) -> bool {
    let mut present = false;

    for entry in &provider.env {
        if !entry.enabled || !env_key_eq(entry.name.trim(), env_name) {
            continue;
        }

        if entry.unset == Some(true) {
            present = false;
        } else {
            present = !entry.value.trim().is_empty() || entry.redacted == Some(true);
        }
    }

    present
}

/// Resolves the custom API base URL configured for a provider from its dedicated Custom API
/// endpoint field, provider environment overrides, or Antigravity `--cloud_code_endpoint` args.
pub fn resolve_custom_endpoint_base_url(
    provider: &ProviderConfig,
    env_overrides: &BTreeMap<String, String>,
) -> Option<String> {
    let custom_endpoint = provider.options.custom_api_endpoint();

    if !custom_endpoint.is_empty() {
        return Some(custom_endpoint.to_string());
    }
    if let Some(endpoint_env_name) = provider_custom_api_env_names(&provider.options).0
        && let Some(val) = get_env_value(env_overrides, endpoint_env_name)
            .map(str::trim)
            .filter(|val| !val.is_empty())
    {
        return Some(val.to_string());
    }
    if provider.ty() == ProviderType::Dsh
        && let Some(val) = get_env_value(env_overrides, "DEEPSEEK_BASE_URL")
            .map(str::trim)
            .filter(|val| !val.is_empty())
    {
        return Some(val.to_string());
    }
    if let ProviderOptions::Antigravity(opts) = &provider.options
        && let Some(arg_endpoint) = antigravity_endpoint_from_args(&opts.extra_args)
    {
        return Some(arg_endpoint.to_string());
    }

    None
}

/// Returns whether a provider configures a custom API endpoint (via its dedicated Custom API
/// endpoint field, an enabled provider-level endpoint environment variable such as
/// `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL`, or Antigravity's `--cloud_code_endpoint` flag).
pub fn provider_has_custom_endpoint(provider: &ProviderConfig) -> bool {
    if !provider.options.custom_api_endpoint().is_empty() {
        return true;
    }
    if let Some(endpoint_env_name) = provider_custom_api_env_names(&provider.options).0
        && provider_env_has_non_empty_var(provider, endpoint_env_name)
    {
        return true;
    }
    if provider.ty() == ProviderType::Dsh
        && provider_env_has_non_empty_var(provider, "DEEPSEEK_BASE_URL")
    {
        return true;
    }

    matches!(
        &provider.options,
        ProviderOptions::Antigravity(opts) if antigravity_args_have_endpoint(&opts.extra_args)
    )
}

fn remove_unset_key(unset_set: &mut BTreeSet<String>, key: &str) {
    unset_set.retain(|existing| !env_key_eq(existing, key));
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
    provider_secrets: &ResolvedProviderSecrets,
    global_env: &[ResolvedEnvVar],
) -> EffectiveProviderEnv {
    let mut overrides = BTreeMap::new();
    let mut unset_set = BTreeSet::new();

    for entry in global_env {
        if entry.unreadable_secret || entry.name.trim().is_empty() {
            continue;
        }

        if entry.unset {
            remove_env_key(&mut overrides, &entry.name);
            insert_unset_key(&mut unset_set, entry.name.clone());
        } else {
            remove_unset_key(&mut unset_set, &entry.name);
            set_env_key(&mut overrides, entry.name.clone(), entry.value.clone());
        }
    }

    for entry in &provider_secrets.env_vars {
        if entry.unreadable_secret || entry.name.trim().is_empty() {
            continue;
        }

        if entry.unset {
            remove_env_key(&mut overrides, &entry.name);
            insert_unset_key(&mut unset_set, entry.name.clone());
        } else {
            remove_unset_key(&mut unset_set, &entry.name);
            set_env_key(&mut overrides, entry.name.clone(), entry.value.clone());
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
        if let Some(api_key) = provider_secrets.custom_api_key.as_deref() {
            custom_api_key_resolved_len = Some(api_key.len());
            remove_unset_key(&mut unset_set, var_name);
            set_env_key(&mut overrides, var_name, api_key);
        } else if custom_api.is_some_and(|cfg| cfg.is_redacted()) {
            warn!(
                provider_id = provider.id.as_str(),
                provider_kind = provider.ty().as_str(),
                secret_blob_present = provider_secrets.custom_api_secret_stored,
                "custom API key marked redacted on provider config but could not be resolved from stored secrets"
            );
        }
    }

    let override_keys: Vec<&str> = overrides.keys().map(String::as_str).collect();
    let unset_env: Vec<String> = unset_set.into_iter().collect();

    debug!(
        provider_id = provider.id.as_str(),
        provider_kind = provider.ty().as_str(),
        endpoint_env = endpoint_env_name.unwrap_or("<none>"),
        custom_endpoint = %sanitize_endpoint_for_log(custom_endpoint),
        key_env = key_env_name.unwrap_or("<none>"),
        custom_api_present = custom_api.is_some(),
        custom_api_key_redacted = custom_api.is_some_and(|cfg| cfg.is_redacted()),
        custom_api_secret_present = provider_secrets.custom_api_secret_stored,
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
    driver_for_kind(options.ty()).apply_dir_env(base, options);
}

/// Applies resolved overrides and unsets onto a base environment map.
pub fn apply_resolved_env(base: &mut BTreeMap<String, String>, resolved: &EffectiveProviderEnv) {
    apply_env_overrides_and_unsets(base, &resolved.overrides, &resolved.unset_env);
}

/// Returns true when two provider configurations have identical process-execution settings.
/// Presentation and client-side review changes (display name, icon, accent color, sort order,
/// model preferences, client-side MCP auto-allow) return true so running backend pools do not
/// restart needlessly. For DeepSeek Harness providers with a custom endpoint, model settings
/// also affect the generated Cordis `--patch` file and are included in equality.
pub fn is_provider_runtime_equal(left: &ProviderConfig, right: &ProviderConfig) -> bool {
    let models_affect_runtime = left.ty() == ProviderType::Dsh
        && (provider_has_custom_endpoint(left) || provider_has_custom_endpoint(right));

    left.id == right.id
        && left.enabled == right.enabled
        && is_provider_options_runtime_equal(&left.options, &right.options)
        && left.env == right.env
        && (!models_affect_runtime || left.models == right.models)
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

/// Normalizes a raw user-provided base URL string, stripping trailing slashes and verifying
/// that it uses `http` or `https`.
pub fn normalize_http_base_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim().trim_end_matches('/');

    if trimmed.is_empty() {
        return Err("Custom API endpoint URL is empty".to_string());
    }

    let parsed =
        Url::parse(trimmed).map_err(|err| format!("Invalid custom API endpoint URL: {err}"))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Unsupported custom API endpoint scheme '{}'; expected http or https",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err("Custom API endpoint URL is missing a host".to_string());
    }

    Ok(parsed)
}

/// Normalizes a raw custom base URL for external consumers such as DSH Cordis patches.
pub fn validate_custom_endpoint_url(raw: &str) -> Option<Url> {
    normalize_http_base_url(raw).ok()
}
