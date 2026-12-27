//! Synchronous, zero-I/O configuration, environment, launch, and option normalization operations.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use nmd_platform::login_env::{get_env_value, set_env_key};
use nmd_platform::path::{resolve_home_dir, resolve_home_dir_from_lookup};
use nmd_protocol::chat::{AsyncQuestionAnswer, ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{
    HarnessOptions, HarnessSettingKind, ProviderConfig, ProviderDirFieldSpec, ProviderEnvVar,
};

use crate::agent_client::ClientSessionPolicy;
use crate::harness::descriptor::{EffectiveHarnessMeta, HarnessDescriptor};
use crate::normalize_common::DEFAULT_FULL_ACCESS_MODE_ID;
use crate::provider_env::EffectiveProviderEnv;

/// Resolved command and prefix arguments for spawning or previewing a provider process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderLaunchSpec {
    pub command: String,
    pub args: Vec<String>,
}

/// Environment variable and protocol specification for a harness's custom API endpoint settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomApiEnvSpec {
    pub endpoint_env: Option<&'static str>,
    pub api_key_env: Option<&'static str>,
    pub extra_endpoint_envs: &'static [&'static str],
    pub extra_api_key_envs: &'static [&'static str],
    pub bearer_token_envs: &'static [&'static str],
    pub cloud_backend_envs: &'static [&'static str],
    pub endpoint_placeholder: &'static str,
    pub endpoint_target: Option<&'static str>,
    pub default_protocol: ProviderApiProtocol,
}

impl Default for CustomApiEnvSpec {
    fn default() -> Self {
        Self {
            endpoint_env: Some("OPENAI_BASE_URL"),
            api_key_env: Some("OPENAI_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &[],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://api.openai.com/v1",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::OpenAi,
        }
    }
}

impl CustomApiEnvSpec {
    /// Returns the display target for custom endpoint configuration (CLI flag or env variable).
    pub const fn effective_endpoint_target(&self) -> Option<&'static str> {
        match self.endpoint_target {
            Some(target) => Some(target),
            None => self.endpoint_env,
        }
    }
}

/// Pure synchronous configuration, preset resolution, and option normalization operations.
///
/// Implementations must not perform disk, network, or subprocess I/O so UI render paths
/// and state reducers can call these methods directly.
pub trait HarnessConfigOps: Send + Sync {
    /// Resolves preset-aware display metadata, icon, command hint, and auth guidance.
    fn effective_preset_meta(&self, options: &HarnessOptions) -> EffectiveHarnessMeta;

    /// Builds the process executable and prefix arguments for spawning or previewing a provider.
    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec;

    /// Resolves per-provider session behavior policy (static runtime capabilities for the session).
    fn resolve_session_policy(&self, options: &HarnessOptions) -> ClientSessionPolicy;

    /// Returns whether persisted provider options enable auto-allowing MCP tool calls while in Auto mode.
    fn auto_allow_mcp_in_auto_mode(&self, _options: &HarnessOptions) -> bool {
        false
    }

    /// Applies the harness's optional config/home directory override into an environment map.
    fn apply_dir_env(&self, env: &mut BTreeMap<String, String>, options: &HarnessOptions);

    /// Default dot-directory under the user's home folder when the harness stores state on disk.
    fn default_dot_dir(&self) -> Option<&'static str> {
        None
    }

    /// Resolves the harness's config/home directory from `env_map` and an optional home fallback.
    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf>;

    /// Returns environment variable names, endpoint placeholder, and default protocol for custom APIs.
    fn custom_api_spec(&self, options: &HarnessOptions) -> CustomApiEnvSpec;

    /// Extracts a custom API endpoint embedded inside harness-owned CLI options when present.
    fn custom_endpoint_from_options<'a>(&self, _options: &'a HarnessOptions) -> Option<&'a str> {
        None
    }

    /// Returns extra Unix directories that should be appended to fallback `PATH` lookups
    /// for the given login-shell `home` and `platform` tag (`"macos"`, `"linux"`, etc.).
    fn extra_path_search_dirs(&self, _home: &Path, _platform: &str) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Returns whether two saved provider configurations have identical process-runtime settings.
    fn is_runtime_config_equal(&self, a: &ProviderConfig, b: &ProviderConfig) -> bool;

    /// Default permission mode selector shown before a live backend session initializes.
    fn default_mode_option(&self) -> ChatConfigOption;

    /// Default permission mode applied when no user-configured default mode is saved.
    fn implicit_default_mode(&self) -> Option<&'static str> {
        None
    }

    /// Normalizes a raw or legacy mode identifier into the canonical mode value for this harness.
    fn normalize_mode_id(&self, raw_mode: &str) -> Option<String> {
        let trimmed = raw_mode.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// Elevated full-access mode choice synthesized when a backend does not advertise one natively.
    fn full_access_mode_choice(&self) -> ConfigSelectOption {
        ConfigSelectOption::new(DEFAULT_FULL_ACCESS_MODE_ID, "Full access")
            .with_description("Auto-approve all tool permission requests without asking.")
            .with_elevated_permission(true)
    }

    /// Matches a persisted model slug against live backend choices.
    fn match_saved_model_slug<'a>(
        &self,
        saved: &str,
        choices: &'a [ConfigSelectOption],
    ) -> Option<&'a str> {
        let trimmed = saved.trim();

        if trimmed.is_empty() {
            return None;
        }

        choices
            .iter()
            .find(|choice| choice.value == trimmed)
            .map(|choice| choice.value.as_str())
    }

    /// Normalizes a model slug reported by the backend before storing or comparing it.
    fn normalize_current_model_slug(&self, raw_slug: &str) -> String {
        raw_slug.to_string()
    }

    /// Encodes structured replies to asynchronous assistant questions into outbound prompt text.
    fn encode_async_question_reply(&self, replies: &[AsyncQuestionAnswer]) -> String {
        format_plain_async_question_replies(replies)
    }
}

/// Applies `options.config_dir` onto `env_map` using the harness's declared `dir_field`.
pub fn apply_dir_field_env(
    dir_field: Option<ProviderDirFieldSpec>,
    env_map: &mut BTreeMap<String, String>,
    options: &HarnessOptions,
) {
    let Some(spec) = dir_field else {
        return;
    };

    if let Some(dir) = options
        .config_dir()
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        set_env_key(env_map, spec.env_var, dir);
    }
}

/// Resolves a harness home directory from `env_map` or `fallback_home` joined with `dot_dir`.
pub fn resolve_dot_dir_in_env(
    dir_field: Option<ProviderDirFieldSpec>,
    dot_dir: Option<&'static str>,
    env_map: &BTreeMap<String, String>,
    fallback_home: Option<&Path>,
) -> Option<PathBuf> {
    let dot_dir = dot_dir?;

    if let Some(spec) = dir_field
        && let Some(dir) = get_env_value(env_map, spec.env_var)
            .map(str::trim)
            .filter(|val| !val.is_empty())
    {
        return Some(PathBuf::from(dir));
    }

    let base_home = fallback_home.map(PathBuf::from).or_else(|| {
        resolve_home_dir_from_lookup(|key| get_env_value(env_map, key).map(str::to_string))
    });

    base_home.map(|home| home.join(dot_dir))
}

/// Resolves the effective home/config directory for `provider` layered over `global_env`.
pub fn resolve_provider_home_dir_with_env(
    descriptor: &HarnessDescriptor,
    config_ops: &dyn HarnessConfigOps,
    provider: &ProviderConfig,
    global_env: &[ProviderEnvVar],
    fallback_default: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = provider
        .options
        .config_dir()
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(PathBuf::from(dir));
    }

    let layers: [&[ProviderEnvVar]; 2] = [global_env, &provider.env];

    if let Some(spec) = descriptor.ui.dir_field {
        if let Some(dir) = EffectiveProviderEnv::resolve_env_value_in_layers(&layers, spec.env_var)
        {
            return Some(PathBuf::from(dir));
        }

        if EffectiveProviderEnv::is_env_unset_in_layers(&layers, spec.env_var) {
            let dot_dir = config_ops.default_dot_dir()?;

            let home = resolve_home_dir_from_lookup(|key| {
                EffectiveProviderEnv::resolve_env_value_in_layers(&layers, key).map(str::to_string)
            })
            .or_else(resolve_home_dir)?;

            return Some(home.join(dot_dir));
        }
    }

    if let Some(fallback) = fallback_default {
        return Some(fallback.to_path_buf());
    }

    let dot_dir = config_ops.default_dot_dir()?;

    if let Some(spec) = descriptor.ui.dir_field
        && let Ok(dir) = env::var(spec.env_var)
    {
        let trimmed = dir.trim();

        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }

    resolve_home_dir().map(|home| home.join(dot_dir))
}

/// Compares two provider configs for process-runtime equality while ignoring custom extension
/// keys declared with `requires_restart == false` in `descriptor.ui.custom_settings`.
pub fn default_is_runtime_config_equal(
    descriptor: &HarnessDescriptor,
    left: &ProviderConfig,
    right: &ProviderConfig,
) -> bool {
    if left.id != right.id || left.enabled != right.enabled || left.env != right.env {
        return false;
    }

    let l = &left.options;
    let r = &right.options;

    if l.harness_type != r.harness_type
        || l.preset != r.preset
        || l.command != r.command
        || l.args != r.args
        || l.config_dir != r.config_dir
        || l.allow_bypass_permissions != r.allow_bypass_permissions
        || l.debug_log != r.debug_log
        || l.custom_api != r.custom_api
    {
        return false;
    }

    for spec in descriptor.ui.custom_settings {
        if !spec.requires_restart {
            continue;
        }

        let equal = match spec.kind {
            HarnessSettingKind::Toggle { default } => {
                l.ext_bool(spec.key, default) == r.ext_bool(spec.key, default)
            }
        };

        if !equal {
            return false;
        }
    }

    let is_undeclared = |key: &str| {
        !descriptor
            .ui
            .custom_settings
            .iter()
            .any(|spec| spec.key == key)
    };

    l.extensions
        .iter()
        .filter(|(key, _)| is_undeclared(key))
        .eq(r.extensions.iter().filter(|(key, _)| is_undeclared(key)))
}

/// Formats structured async question replies into readable plain text for backends without
/// a dedicated reply markup format.
pub fn format_plain_async_question_replies(replies: &[AsyncQuestionAnswer]) -> String {
    if replies.is_empty() {
        return String::new();
    }

    let mut sections = Vec::with_capacity(replies.len());

    for reply in replies {
        let q = reply.question.trim();
        let a = reply.answer.trim();

        if a.is_empty() {
            continue;
        }

        if q.is_empty() {
            sections.push(a.to_string());
        } else {
            sections.push(format!("{q}\n{a}"));
        }
    }

    sections.join("\n\n")
}
