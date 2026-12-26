//! Declarative provider driver registry unifying metadata, capabilities, launch specs,
//! mode presets, rewind support, trust presets, and auth recovery guidance.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use nmd_base::id::ProviderId;
use nmd_platform::login_env::get_env_value;
use nmd_platform::path::{resolve_home_dir, resolve_home_dir_from_lookup};
use nmd_protocol::chat::{
    BackgroundTask, ChatConfigOption, ConfigSelectOption, RewindCapabilities,
};
use nmd_protocol::provider::{ProviderApiProtocol, ProviderType};
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, BUILTIN_ANTIGRAVITY_PROVIDER_ID,
    BUILTIN_CLAUDE_CODE_PROVIDER_ID, BUILTIN_CODEX_PROVIDER_ID, BUILTIN_DSH_PROVIDER_ID,
    ClaudeProviderOptions, CodexProviderOptions, DshProviderOptions, ProviderAuthGuidanceTemplate,
    ProviderCapabilities, ProviderConfig, ProviderDirFieldSpec, ProviderEnvVar, ProviderMetadata,
    ProviderOptions,
};

use crate::agent_client::ClientSessionPolicy;
use crate::background_task_output::resolve_antigravity_task_log_path;
use crate::normalize_common::{
    CLAUDE_FULL_ACCESS_UI_MODE, CLAUDE_MODE_PRESETS, CODEX_BYPASS_PERMISSIONS_FLAG,
    CODEX_FULL_ACCESS_UI_MODE, CODEX_MODE_PRESETS, DSH_BYPASS_MODE_ID, DSH_DEFAULT_MODE_ID,
    DSH_PLAN_MODE_ID, build_dsh_web_cli_args, ensure_npx_yes_arg, options_from_presets,
    parse_dsh_command_line,
};
use crate::provider_env::{
    EffectiveProviderEnv, antigravity_args_have_endpoint, antigravity_endpoint_from_args,
    set_env_key,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentTrustPreset {
    Antigravity,
    Claude,
    Codex,
}

pub const DSH_DEFAULT_COMMAND: &str = "npx @deepseek-ai/dsh@0.2.2-rc.5";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub default_command: &'static str,
    pub default_args: &'static [&'static str],
}

pub const ACP_PRESETS: &[AcpPreset] = &[
    AcpPreset {
        id: "gemini-cli",
        label: "Gemini CLI",
        default_command: "gemini",
        default_args: &["--acp"],
    },
    AcpPreset {
        id: "opencode",
        label: "OpenCode",
        default_command: "opencode",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "cursor",
        label: "Cursor",
        default_command: "cursor-agent",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "github-copilot",
        label: "GitHub Copilot",
        default_command: "copilot",
        default_args: &["--acp"],
    },
    AcpPreset {
        id: "kiro",
        label: "Kiro",
        default_command: "kiro-cli",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "goose",
        label: "Goose",
        default_command: "goose",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "amp",
        label: "Amp",
        default_command: "amp",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "cline",
        label: "Cline",
        default_command: "cline",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "roo-code",
        label: "Roo Code",
        default_command: "roo",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "windsurf",
        label: "Windsurf",
        default_command: "windsurf",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "custom",
        label: "Custom",
        default_command: "",
        default_args: &[],
    },
];

pub fn resolve_acp_preset(id: &str) -> Option<&'static AcpPreset> {
    ACP_PRESETS.iter().find(|entry| entry.id == id)
}

/// Parsed DSH launcher executable and normalized prefix arguments (including `-y` for `npx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedDshCommand {
    pub executable: String,
    pub prefix_args: Vec<String>,
    pub is_npx: bool,
}

/// Resolves and parses a DSH command line from `binary_path` (defaulting to `DSH_DEFAULT_COMMAND`)
/// and ensures `-y` is present for non-interactive `npx` launches.
pub fn resolve_dsh_command(binary_path: &str) -> ResolvedDshCommand {
    let raw = if binary_path.trim().is_empty() {
        DSH_DEFAULT_COMMAND
    } else {
        binary_path.trim()
    };

    let parsed = parse_dsh_command_line(raw);

    let prefix_args = if parsed.is_npx {
        ensure_npx_yes_arg(&parsed.prefix_args)
    } else {
        parsed.prefix_args
    };

    ResolvedDshCommand {
        executable: parsed.executable,
        prefix_args,
        is_npx: parsed.is_npx,
    }
}

/// Resolved command and prefix arguments for spawning or previewing a provider process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderLaunchSpec {
    pub command: String,
    pub args: Vec<String>,
}

/// Driver-resolved authentication recovery metadata ready to format into a UI card model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAuthGuidance {
    pub provider_name: String,
    pub login_command: Option<String>,
    pub env_var_hint: Option<&'static str>,
    pub custom_hint_i18n_key: Option<&'static str>,
}

/// Returns whether a raw mode value or display label represents an elevated/bypass permission mode.
pub fn is_elevated_permission_mode(value: &str, name: Option<&str>) -> bool {
    let lower = value.trim().to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "full-access" | "full_access" | "danger-full-access" | "bypasspermissions" | "yolo"
    ) {
        return true;
    }

    name.is_some_and(|label| label.trim().eq_ignore_ascii_case("full access"))
}

/// Single-source-of-truth contract implemented by each provider driver.
pub trait ProviderDriver: Sync {
    fn ty(&self) -> ProviderType;

    fn metadata(&self) -> &'static ProviderMetadata;

    fn capabilities(&self) -> ProviderCapabilities;

    fn rewind_capabilities(&self) -> RewindCapabilities;

    fn default_session_policy(&self) -> ClientSessionPolicy;

    fn default_options(&self) -> ProviderOptions;

    fn build_launch_spec(&self, options: &ProviderOptions) -> ProviderLaunchSpec;

    fn apply_dir_env(&self, base: &mut BTreeMap<String, String>, options: &ProviderOptions) {
        let Some(spec) = self.metadata().dir_field else {
            return;
        };

        if let Some(dir) = options
            .config_dir()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            set_env_key(base, spec.env_var, dir);
        }
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        None
    }

    /// Resolves this driver's config/home directory from `env_map`, falling back to
    /// `fallback_home` (or the home directory inferred from `env_map`) joined with `default_dot_dir`.
    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        let dot_dir = self.default_dot_dir()?;

        if let Some(spec) = self.metadata().dir_field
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

    /// Resolves the process-default config/home directory from the current process environment
    /// or the system home directory.
    fn resolve_default_home_dir(&self) -> Option<PathBuf> {
        let dot_dir = self.default_dot_dir()?;

        if let Some(spec) = self.metadata().dir_field
            && let Ok(dir) = env::var(spec.env_var)
        {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }

        resolve_home_dir().map(|home| home.join(dot_dir))
    }

    /// Resolves the effective config/home directory for a specific `ProviderConfig`, honoring
    /// `config_dir` options, enabled provider env vars (including `unset` and last-match-wins),
    /// and `fallback_default`.
    fn resolve_provider_home_dir(
        &self,
        provider: &ProviderConfig,
        fallback_default: Option<&Path>,
    ) -> Option<PathBuf> {
        self.resolve_provider_home_dir_with_global_env(provider, &[], fallback_default)
    }

    /// Resolves the effective config/home directory for a `ProviderConfig` layered over
    /// `global_env`, honoring `config_dir`, `unset`, last-match-wins, and `fallback_default`.
    fn resolve_provider_home_dir_with_global_env(
        &self,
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

        if let Some(spec) = self.metadata().dir_field {
            if let Some(dir) =
                EffectiveProviderEnv::resolve_env_value_in_layers(&layers, spec.env_var)
            {
                return Some(PathBuf::from(dir));
            }

            if EffectiveProviderEnv::is_env_unset_in_layers(&layers, spec.env_var) {
                let dot_dir = self.default_dot_dir()?;

                let home = resolve_home_dir_from_lookup(|key| {
                    EffectiveProviderEnv::resolve_env_value_in_layers(&layers, key)
                        .map(str::to_string)
                })
                .or_else(resolve_home_dir)?;

                return Some(home.join(dot_dir));
            }
        }

        fallback_default
            .map(PathBuf::from)
            .or_else(|| self.resolve_default_home_dir())
    }

    fn custom_api_env_names(
        &self,
        _options: &ProviderOptions,
    ) -> (Option<&'static str>, Option<&'static str>) {
        let meta = self.metadata();
        (meta.custom_api_endpoint_env, meta.custom_api_key_env)
    }

    /// Additional provider-specific environment variable names recognized as custom endpoints.
    fn extra_custom_endpoint_env_names(&self) -> &'static [&'static str] {
        &[]
    }

    /// Additional provider-specific API key environment variable names checked during model discovery.
    fn extra_custom_api_key_env_names(
        &self,
        _options: &ProviderOptions,
    ) -> &'static [&'static str] {
        &[]
    }

    /// Bearer token environment variable names accepted for direct HTTP model discovery.
    fn bearer_token_env_names(&self) -> &'static [&'static str] {
        &[]
    }

    /// Environment variable flags indicating a cloud-routed backend where direct HTTP model
    /// discovery is skipped unless an API protocol override is configured.
    fn cloud_backend_env_names(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether startup thought-level reconciliation must push configured defaults even when the
    /// initial placeholder value reported before init already matches.
    fn requires_startup_thought_level_sync(&self) -> bool {
        false
    }

    /// Extracts a custom API endpoint encoded inside driver-specific CLI options (e.g. extra args).
    fn custom_endpoint_from_options<'a>(&self, _options: &'a ProviderOptions) -> Option<&'a str> {
        None
    }

    /// Whether a non-zero exit or timeout from `--version` still counts as Ready when the binary exists.
    fn tolerates_version_probe_failure(&self) -> bool {
        false
    }

    fn custom_api_endpoint_placeholder(&self, _options: &ProviderOptions) -> &'static str {
        self.metadata().custom_api_endpoint_placeholder
    }

    fn custom_api_endpoint_target(&self, options: &ProviderOptions) -> Option<&'static str> {
        self.metadata()
            .custom_api_endpoint_target
            .or_else(|| self.custom_api_env_names(options).0)
    }

    fn default_api_protocol(&self, _options: &ProviderOptions) -> ProviderApiProtocol {
        ProviderApiProtocol::OpenAi
    }

    fn default_command_hint(&self, _options: &ProviderOptions) -> &'static str {
        self.metadata().default_command_hint
    }

    fn default_mode_option(&self) -> ChatConfigOption;

    /// Default permission mode applied when the provider has no explicit configured default mode.
    fn implicit_default_mode(&self) -> Option<&'static str> {
        None
    }

    fn normalize_mode_id(&self, raw_mode: &str) -> Option<String> {
        let trimmed = raw_mode.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn full_access_mode_choice(&self) -> ConfigSelectOption {
        ConfigSelectOption::new(CLAUDE_FULL_ACCESS_UI_MODE, "Full access")
            .with_description("Auto-approve all tool permission requests without asking.")
            .with_elevated_permission(true)
    }

    fn trust_preset(&self) -> Option<AgentTrustPreset> {
        None
    }

    fn resolve_background_task_log(
        &self,
        _task: &BackgroundTask,
        _external_chat_id: Option<&str>,
    ) -> Option<PathBuf> {
        None
    }
}

const ANTIGRAVITY_MODE_PRESETS: &[(&str, &str, &str)] = &[
    (
        "auto",
        "Auto",
        "Approve edits and safe commands; ask before irreversible actions.",
    ),
    (
        "default",
        "Default",
        "Ask before edits and commands, per your permission settings.",
    ),
    (
        "accept-edits",
        "Accept edits",
        "Approve file edits in the workspace without asking.",
    ),
    ("plan", "Plan", "Plan carefully before executing a task."),
    (
        CLAUDE_FULL_ACCESS_UI_MODE,
        "Full access",
        "Auto-approve all tool permission requests without asking.",
    ),
];

const DSH_MODE_PRESETS: &[(&str, &str, &str)] = &[
    (
        DSH_DEFAULT_MODE_ID,
        "Workspace Write",
        "Read anywhere in workspace, write within workspace, ask before escalation.",
    ),
    (
        "read-only",
        "Read Only",
        "Read files and inspect workspace without writing or running mutating commands.",
    ),
    (
        DSH_BYPASS_MODE_ID,
        "Full Access",
        "Allow full filesystem and shell execution without approval prompts.",
    ),
    (
        DSH_PLAN_MODE_ID,
        "Plan",
        "Research and draft an implementation plan before making changes.",
    ),
];

const ACP_MODE_PRESETS: &[(&str, &str, &str)] = &[
    ("default", "Default", "Standard agent permission mode."),
    ("plan", "Plan", "Plan changes before modifying files."),
    (
        CLAUDE_FULL_ACCESS_UI_MODE,
        "Full access",
        "Auto-approve all tool permission requests without asking.",
    ),
];

const ANTIGRAVITY_META: ProviderMetadata = ProviderMetadata {
    ty: ProviderType::Antigravity,
    id_prefix: "antigravity",
    display_name: "Antigravity",
    profile_default_name: "Antigravity Profile",
    default_icon: "antigravity",
    default_accent_color: "#2f75c3",
    default_command_hint: "agy",
    dir_field: None,
    custom_api_endpoint_placeholder: "https://daily-cloudcode-pa.googleapis.com",
    custom_api_endpoint_target: Some("--cloud_code_endpoint"),
    custom_api_endpoint_env: None,
    custom_api_key_env: Some("GEMINI_API_KEY"),
    quick_env_presets: &["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"],
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: None,
        login_subcommand: None,
        api_key_env_var: None,
        custom_hint_i18n_key: Some("auth_required.hint_antigravity"),
    },
};

const CLAUDE_META: ProviderMetadata = ProviderMetadata {
    ty: ProviderType::Claude,
    id_prefix: "claude",
    display_name: "Claude Code",
    profile_default_name: "Claude Profile",
    default_icon: "claudecode",
    default_accent_color: "#d97706",
    default_command_hint: "claude",
    dir_field: Some(ProviderDirFieldSpec {
        env_var: "CLAUDE_CONFIG_DIR",
        i18n_label_key: "providers_page.config_dir_claude",
    }),
    custom_api_endpoint_placeholder: "https://api.anthropic.com",
    custom_api_endpoint_target: None,
    custom_api_endpoint_env: Some("ANTHROPIC_BASE_URL"),
    custom_api_key_env: Some("ANTHROPIC_API_KEY"),
    quick_env_presets: &[
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ],
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: Some("claude"),
        login_subcommand: Some("auth login"),
        api_key_env_var: Some("ANTHROPIC_API_KEY"),
        custom_hint_i18n_key: None,
    },
};

const CODEX_META: ProviderMetadata = ProviderMetadata {
    ty: ProviderType::Codex,
    id_prefix: "codex",
    display_name: "Codex",
    profile_default_name: "Codex Profile",
    default_icon: "codex",
    default_accent_color: "#10a37f",
    default_command_hint: "codex",
    dir_field: Some(ProviderDirFieldSpec {
        env_var: "CODEX_HOME",
        i18n_label_key: "providers_page.config_dir_codex",
    }),
    custom_api_endpoint_placeholder: "https://api.openai.com/v1",
    custom_api_endpoint_target: None,
    custom_api_endpoint_env: Some("OPENAI_BASE_URL"),
    custom_api_key_env: Some("OPENAI_API_KEY"),
    quick_env_presets: &[
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "HTTP_PROXY",
        "HTTPS_PROXY",
    ],
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: Some("codex"),
        login_subcommand: Some("login"),
        api_key_env_var: Some("OPENAI_API_KEY"),
        custom_hint_i18n_key: None,
    },
};

const DSH_META: ProviderMetadata = ProviderMetadata {
    ty: ProviderType::Dsh,
    id_prefix: "dsh",
    display_name: "DeepSeek",
    profile_default_name: "DeepSeek Profile",
    default_icon: "deepseek",
    default_accent_color: "#4d6bfe",
    default_command_hint: DSH_DEFAULT_COMMAND,
    dir_field: Some(ProviderDirFieldSpec {
        env_var: "DSH_HOME",
        i18n_label_key: "providers_page.config_dir_dsh",
    }),
    custom_api_endpoint_placeholder: "https://api.deepseek.com",
    custom_api_endpoint_target: None,
    custom_api_endpoint_env: Some("DSH_BASE_URL"),
    custom_api_key_env: Some("DEEPSEEK_API_KEY"),
    quick_env_presets: &[
        "DEEPSEEK_API_KEY",
        "DSH_BASE_URL",
        "HTTP_PROXY",
        "HTTPS_PROXY",
    ],
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: None,
        login_subcommand: None,
        api_key_env_var: Some("DEEPSEEK_API_KEY"),
        custom_hint_i18n_key: None,
    },
};

const ACP_META: ProviderMetadata = ProviderMetadata {
    ty: ProviderType::Acp,
    id_prefix: "acp",
    display_name: "ACP",
    profile_default_name: "Custom ACP",
    default_icon: "acp",
    default_accent_color: "#6366f1",
    default_command_hint: "",
    dir_field: None,
    custom_api_endpoint_placeholder: "https://api.openai.com/v1",
    custom_api_endpoint_target: None,
    custom_api_endpoint_env: Some("OPENAI_BASE_URL"),
    custom_api_key_env: Some("OPENAI_API_KEY"),
    quick_env_presets: &["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"],
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: None,
        login_subcommand: None,
        api_key_env_var: None,
        custom_hint_i18n_key: None,
    },
};

struct AntigravityDriver;

struct ClaudeDriver;

struct CodexDriver;

struct DshDriver;

struct AcpDriver;

impl ProviderDriver for AntigravityDriver {
    fn ty(&self) -> ProviderType {
        ProviderType::Antigravity
    }

    fn metadata(&self) -> &'static ProviderMetadata {
        &ANTIGRAVITY_META
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_rewind: false,
            supports_external_sync: true,
            requires_cwd_match: true,
            skill_trigger_prefix: '/',
            supports_slash_skill_merge: false,
            uses_shared_mcp_grant: false,
            supports_mcp_auto_allow_in_auto_mode: true,
        }
    }

    fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities::default()
    }

    fn default_session_policy(&self) -> ClientSessionPolicy {
        ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: true,
            supports_reactive_background_activity: true,
            supports_client_side_full_access_overlay: true,
            force_refresh_unsettled_subagents_on_open: true,
            awaits_background_work_after_turn: true,
            cancel_turn_stops_only_non_background_work: false,
        }
    }

    fn default_options(&self) -> ProviderOptions {
        ProviderOptions::Antigravity(AntigravityProviderOptions::default())
    }

    fn default_api_protocol(&self, _options: &ProviderOptions) -> ProviderApiProtocol {
        ProviderApiProtocol::CloudCode
    }

    fn extra_custom_api_key_env_names(
        &self,
        _options: &ProviderOptions,
    ) -> &'static [&'static str] {
        &["GOOGLE_API_KEY"]
    }

    fn custom_endpoint_from_options<'a>(&self, options: &'a ProviderOptions) -> Option<&'a str> {
        match options {
            ProviderOptions::Antigravity(opts) => antigravity_endpoint_from_args(&opts.extra_args),
            _ => None,
        }
    }

    fn build_launch_spec(&self, options: &ProviderOptions) -> ProviderLaunchSpec {
        let ProviderOptions::Antigravity(opts) = options else {
            return ProviderLaunchSpec {
                command: "agy".to_string(),
                args: vec!["acp".to_string()],
            };
        };

        let command = if opts.binary_path.trim().is_empty() {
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

        ProviderLaunchSpec { command, args }
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            options_from_presets(ANTIGRAVITY_MODE_PRESETS),
        )
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some("auto")
    }

    fn normalize_mode_id(&self, raw_mode: &str) -> Option<String> {
        let trimmed = raw_mode.trim();

        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("ask") {
            return Some("default".to_string());
        }

        Some(trimmed.to_string())
    }

    fn trust_preset(&self) -> Option<AgentTrustPreset> {
        Some(AgentTrustPreset::Antigravity)
    }

    fn resolve_background_task_log(
        &self,
        task: &BackgroundTask,
        external_chat_id: Option<&str>,
    ) -> Option<PathBuf> {
        resolve_antigravity_task_log_path(task, external_chat_id)
    }
}

impl ProviderDriver for ClaudeDriver {
    fn ty(&self) -> ProviderType {
        ProviderType::Claude
    }

    fn metadata(&self) -> &'static ProviderMetadata {
        &CLAUDE_META
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".claude")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_rewind: true,
            supports_external_sync: true,
            requires_cwd_match: true,
            skill_trigger_prefix: '/',
            supports_slash_skill_merge: false,
            uses_shared_mcp_grant: true,
            supports_mcp_auto_allow_in_auto_mode: false,
        }
    }

    fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities {
            conversation: true,
            files: true,
        }
    }

    fn default_session_policy(&self) -> ClientSessionPolicy {
        ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: false,
            supports_reactive_background_activity: false,
            supports_client_side_full_access_overlay: false,
            force_refresh_unsettled_subagents_on_open: false,
            awaits_background_work_after_turn: false,
            cancel_turn_stops_only_non_background_work: true,
        }
    }

    fn default_options(&self) -> ProviderOptions {
        ProviderOptions::Claude(ClaudeProviderOptions::default())
    }

    fn default_api_protocol(&self, _options: &ProviderOptions) -> ProviderApiProtocol {
        ProviderApiProtocol::Anthropic
    }

    fn bearer_token_env_names(&self) -> &'static [&'static str] {
        &["ANTHROPIC_AUTH_TOKEN"]
    }

    fn cloud_backend_env_names(&self) -> &'static [&'static str] {
        &[
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
        ]
    }

    fn requires_startup_thought_level_sync(&self) -> bool {
        true
    }

    fn build_launch_spec(&self, options: &ProviderOptions) -> ProviderLaunchSpec {
        let ProviderOptions::Claude(opts) = options else {
            return ProviderLaunchSpec {
                command: "claude".to_string(),
                args: vec!["--allow-dangerously-skip-permissions".to_string()],
            };
        };

        let command = if opts.binary_path.trim().is_empty() {
            "claude".to_string()
        } else {
            opts.binary_path.trim().to_string()
        };

        let mut args = vec!["--allow-dangerously-skip-permissions".to_string()];
        args.extend(opts.extra_args.iter().cloned());

        ProviderLaunchSpec { command, args }
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            options_from_presets(CLAUDE_MODE_PRESETS),
        )
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some("auto")
    }

    fn trust_preset(&self) -> Option<AgentTrustPreset> {
        Some(AgentTrustPreset::Claude)
    }
}

impl ProviderDriver for CodexDriver {
    fn ty(&self) -> ProviderType {
        ProviderType::Codex
    }

    fn metadata(&self) -> &'static ProviderMetadata {
        &CODEX_META
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".codex")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_rewind: true,
            supports_external_sync: true,
            requires_cwd_match: false,
            skill_trigger_prefix: '$',
            supports_slash_skill_merge: true,
            uses_shared_mcp_grant: false,
            supports_mcp_auto_allow_in_auto_mode: false,
        }
    }

    fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities {
            conversation: true,
            files: false,
        }
    }

    fn default_session_policy(&self) -> ClientSessionPolicy {
        ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: false,
            supports_reactive_background_activity: false,
            supports_client_side_full_access_overlay: false,
            force_refresh_unsettled_subagents_on_open: false,
            awaits_background_work_after_turn: false,
            cancel_turn_stops_only_non_background_work: true,
        }
    }

    fn default_options(&self) -> ProviderOptions {
        ProviderOptions::Codex(CodexProviderOptions::default())
    }

    fn extra_custom_api_key_env_names(
        &self,
        _options: &ProviderOptions,
    ) -> &'static [&'static str] {
        &["CODEX_API_KEY"]
    }

    fn build_launch_spec(&self, options: &ProviderOptions) -> ProviderLaunchSpec {
        let ProviderOptions::Codex(opts) = options else {
            return ProviderLaunchSpec {
                command: "codex".to_string(),
                args: vec![
                    CODEX_BYPASS_PERMISSIONS_FLAG.to_string(),
                    "app-server".to_string(),
                    "--stdio".to_string(),
                ],
            };
        };

        let command = if opts.binary_path.trim().is_empty() {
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

        ProviderLaunchSpec { command, args }
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        let choices = CODEX_MODE_PRESETS
            .iter()
            .map(|p| {
                ConfigSelectOption::new(p.id, p.name)
                    .with_description(p.description)
                    .with_elevated_permission(p.id == CODEX_FULL_ACCESS_UI_MODE)
            })
            .collect();

        ChatConfigOption::select("mode", "Mode", "auto", choices)
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some("auto")
    }

    fn trust_preset(&self) -> Option<AgentTrustPreset> {
        Some(AgentTrustPreset::Codex)
    }
}

impl ProviderDriver for DshDriver {
    fn ty(&self) -> ProviderType {
        ProviderType::Dsh
    }

    fn metadata(&self) -> &'static ProviderMetadata {
        &DSH_META
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".dsh")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_rewind: false,
            supports_external_sync: false,
            requires_cwd_match: false,
            skill_trigger_prefix: '/',
            supports_slash_skill_merge: false,
            uses_shared_mcp_grant: true,
            supports_mcp_auto_allow_in_auto_mode: false,
        }
    }

    fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities::default()
    }

    fn default_session_policy(&self) -> ClientSessionPolicy {
        ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: false,
            supports_reactive_background_activity: false,
            supports_client_side_full_access_overlay: false,
            force_refresh_unsettled_subagents_on_open: false,
            awaits_background_work_after_turn: false,
            cancel_turn_stops_only_non_background_work: true,
        }
    }

    fn default_options(&self) -> ProviderOptions {
        ProviderOptions::Dsh(DshProviderOptions::default())
    }

    fn extra_custom_endpoint_env_names(&self) -> &'static [&'static str] {
        &["DEEPSEEK_BASE_URL"]
    }

    fn extra_custom_api_key_env_names(
        &self,
        _options: &ProviderOptions,
    ) -> &'static [&'static str] {
        &["OPENAI_API_KEY"]
    }

    fn build_launch_spec(&self, options: &ProviderOptions) -> ProviderLaunchSpec {
        let (binary_path, extra_args) = match options {
            ProviderOptions::Dsh(opts) => (opts.binary_path.as_str(), opts.extra_args.as_slice()),
            _ => ("", &[][..]),
        };

        let mut resolved = resolve_dsh_command(binary_path);
        resolved
            .prefix_args
            .extend(build_dsh_web_cli_args(None, extra_args));

        ProviderLaunchSpec {
            command: resolved.executable,
            args: resolved.prefix_args,
        }
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            DSH_DEFAULT_MODE_ID,
            options_from_presets(DSH_MODE_PRESETS),
        )
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some(DSH_DEFAULT_MODE_ID)
    }

    fn full_access_mode_choice(&self) -> ConfigSelectOption {
        ConfigSelectOption::new(DSH_BYPASS_MODE_ID, "Full Access")
            .with_description("Allow full filesystem and shell execution without approval prompts.")
            .with_elevated_permission(true)
    }
}

impl ProviderDriver for AcpDriver {
    fn ty(&self) -> ProviderType {
        ProviderType::Acp
    }

    fn metadata(&self) -> &'static ProviderMetadata {
        &ACP_META
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities::default()
    }

    fn default_session_policy(&self) -> ClientSessionPolicy {
        ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: false,
            supports_reactive_background_activity: false,
            supports_client_side_full_access_overlay: true,
            force_refresh_unsettled_subagents_on_open: false,
            awaits_background_work_after_turn: false,
            cancel_turn_stops_only_non_background_work: true,
        }
    }

    fn default_options(&self) -> ProviderOptions {
        ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("custom".to_string()),
            ..AcpProviderOptions::default()
        })
    }

    fn tolerates_version_probe_failure(&self) -> bool {
        true
    }

    fn build_launch_spec(&self, options: &ProviderOptions) -> ProviderLaunchSpec {
        let ProviderOptions::Acp(opts) = options else {
            return ProviderLaunchSpec {
                command: String::new(),
                args: Vec::new(),
            };
        };

        let preset = opts.preset.as_deref().and_then(resolve_acp_preset);

        let command = if opts.command.trim().is_empty() {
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

        ProviderLaunchSpec { command, args }
    }

    fn custom_api_env_names(
        &self,
        options: &ProviderOptions,
    ) -> (Option<&'static str>, Option<&'static str>) {
        if let ProviderOptions::Acp(opts) = options
            && opts.preset.as_deref() == Some("gemini-cli")
        {
            return (Some("GOOGLE_GEMINI_BASE_URL"), Some("GEMINI_API_KEY"));
        }

        (
            self.metadata().custom_api_endpoint_env,
            self.metadata().custom_api_key_env,
        )
    }

    fn extra_custom_api_key_env_names(&self, options: &ProviderOptions) -> &'static [&'static str] {
        if let ProviderOptions::Acp(opts) = options
            && opts.preset.as_deref() == Some("gemini-cli")
        {
            return &["GOOGLE_API_KEY"];
        }

        &[]
    }

    fn custom_api_endpoint_placeholder(&self, options: &ProviderOptions) -> &'static str {
        if let ProviderOptions::Acp(opts) = options
            && opts.preset.as_deref() == Some("gemini-cli")
        {
            return "https://generativelanguage.googleapis.com";
        }

        self.metadata().custom_api_endpoint_placeholder
    }

    fn default_api_protocol(&self, options: &ProviderOptions) -> ProviderApiProtocol {
        if let ProviderOptions::Acp(opts) = options
            && opts.preset.as_deref() == Some("gemini-cli")
        {
            return ProviderApiProtocol::Gemini;
        }

        ProviderApiProtocol::OpenAi
    }

    fn default_command_hint(&self, options: &ProviderOptions) -> &'static str {
        if let ProviderOptions::Acp(opts) = options {
            return opts
                .preset
                .as_deref()
                .and_then(resolve_acp_preset)
                .map(|entry| entry.default_command)
                .filter(|cmd| !cmd.is_empty())
                .unwrap_or("command");
        }

        "command"
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            options_from_presets(ACP_MODE_PRESETS),
        )
    }
}

static ANTIGRAVITY_DRIVER: AntigravityDriver = AntigravityDriver;
static CLAUDE_DRIVER: ClaudeDriver = ClaudeDriver;
static CODEX_DRIVER: CodexDriver = CodexDriver;
static DSH_DRIVER: DshDriver = DshDriver;
static ACP_DRIVER: AcpDriver = AcpDriver;

static ALL_DRIVERS: &[&dyn ProviderDriver] = &[
    &ANTIGRAVITY_DRIVER,
    &CLAUDE_DRIVER,
    &CODEX_DRIVER,
    &DSH_DRIVER,
    &ACP_DRIVER,
];

/// Returns the static driver descriptor for a `ProviderType`.
pub fn driver_for_kind(ty: ProviderType) -> &'static dyn ProviderDriver {
    match ty {
        ProviderType::Antigravity => &ANTIGRAVITY_DRIVER,
        ProviderType::Claude => &CLAUDE_DRIVER,
        ProviderType::Codex => &CODEX_DRIVER,
        ProviderType::Dsh => &DSH_DRIVER,
        ProviderType::Acp => &ACP_DRIVER,
    }
}

/// Returns all registered provider drivers in canonical order.
pub fn all_drivers() -> &'static [&'static dyn ProviderDriver] {
    ALL_DRIVERS
}

/// Collects deduplicated API key environment variable names declared across drivers for `protocol`.
pub fn protocol_api_key_env_names(protocol: ProviderApiProtocol) -> Vec<&'static str> {
    let mut names = Vec::new();

    let matches_protocol = |driver_protocol: ProviderApiProtocol| match protocol {
        ProviderApiProtocol::Gemini | ProviderApiProtocol::CloudCode => matches!(
            driver_protocol,
            ProviderApiProtocol::Gemini | ProviderApiProtocol::CloudCode
        ),
        other => driver_protocol == other,
    };

    for driver in ALL_DRIVERS {
        let default_opts = driver.default_options();

        if !matches_protocol(driver.default_api_protocol(&default_opts)) {
            continue;
        }

        if let Some(key_env) = driver.custom_api_env_names(&default_opts).1
            && !names.contains(&key_env)
        {
            names.push(key_env);
        }

        for &extra in driver.extra_custom_api_key_env_names(&default_opts) {
            if !names.contains(&extra) {
                names.push(extra);
            }
        }
    }

    names
}

/// Collects deduplicated bearer token environment variable names declared across drivers for `protocol`.
pub fn protocol_bearer_token_env_names(protocol: ProviderApiProtocol) -> Vec<&'static str> {
    let mut names = Vec::new();

    for driver in ALL_DRIVERS {
        let default_opts = driver.default_options();

        if driver.default_api_protocol(&default_opts) != protocol {
            continue;
        }

        for &token_env in driver.bearer_token_env_names() {
            if !names.contains(&token_env) {
                names.push(token_env);
            }
        }
    }

    names
}

/// Returns whether a backend ID requires external session CWDs to match the target workspace.
pub fn does_backend_require_cwd_match(backend_id: &str) -> bool {
    ProviderType::parse(backend_id)
        .is_some_and(|ty| driver_for_kind(ty).capabilities().requires_cwd_match)
}

/// Resolves human-readable provider identity, CLI login command, and API key hint for auth errors.
pub fn resolve_auth_guidance(
    provider: Option<&ProviderConfig>,
    fallback_kind: Option<ProviderType>,
) -> ResolvedAuthGuidance {
    let ty = provider.map(ProviderConfig::ty).or(fallback_kind);
    let meta = ty.map(|k| driver_for_kind(k).metadata());

    let provider_name = provider
        .map(|entry| entry.name.trim())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            match ty {
                Some(ProviderType::Acp) | None => "Provider",
                Some(k) => driver_for_kind(k).metadata().display_name,
            }
            .to_string()
        });

    let Some(meta) = meta else {
        return ResolvedAuthGuidance {
            provider_name,
            login_command: None,
            env_var_hint: None,
            custom_hint_i18n_key: None,
        };
    };

    let guidance = meta.auth_guidance;

    let login_command = match (guidance.default_binary, guidance.login_subcommand) {
        (Some(default_bin), Some(subcommand)) => {
            let bin = provider
                .map(|p| p.options.binary_path())
                .unwrap_or(default_bin);
            Some(format_cli_login_command(bin, default_bin, subcommand))
        }
        _ => None,
    };

    ResolvedAuthGuidance {
        provider_name,
        login_command,
        env_var_hint: guidance.api_key_env_var,
        custom_hint_i18n_key: guidance.custom_hint_i18n_key,
    }
}

fn format_cli_login_command(binary_path: &str, default_bin: &str, subcommand: &str) -> String {
    let trimmed = binary_path.trim();

    let executable = if trimmed.is_empty() {
        default_bin
    } else {
        trimmed
    };

    if executable.chars().any(char::is_whitespace) {
        format!("\"{executable}\" {subcommand}")
    } else {
        format!("{executable} {subcommand}")
    }
}

pub fn default_builtin_providers() -> Vec<ProviderConfig> {
    [
        (BUILTIN_ANTIGRAVITY_PROVIDER_ID, ProviderType::Antigravity),
        (BUILTIN_CLAUDE_CODE_PROVIDER_ID, ProviderType::Claude),
        (BUILTIN_CODEX_PROVIDER_ID, ProviderType::Codex),
        (BUILTIN_DSH_PROVIDER_ID, ProviderType::Dsh),
    ]
    .into_iter()
    .enumerate()
    .map(|(sort_order, (id, ty))| {
        let driver = driver_for_kind(ty);
        let meta = driver.metadata();

        ProviderConfig {
            id: ProviderId::from(id),
            name: meta.display_name.to_string(),
            icon: meta.default_icon.to_string(),
            accent_color: Some(meta.default_accent_color.to_string()),
            enabled: true,
            is_builtin: true,
            options: driver.default_options(),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: sort_order as u32,
        }
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_every_provider_kind_and_consistent_metadata() {
        let drivers = all_drivers();
        assert_eq!(drivers.len(), 5);

        for driver in drivers {
            let ty = driver.ty();
            assert_eq!(driver_for_kind(ty).ty(), ty);
            let meta = driver.metadata();
            assert_eq!(meta.ty, ty);
            assert!(!meta.display_name.is_empty());
            assert!(!meta.default_icon.is_empty());
            let default_opts = driver.default_options();
            assert_eq!(default_opts.ty(), ty);
            let mode_opt = driver.default_mode_option();
            assert!(mode_opt.is_mode());
        }
    }

    #[test]
    fn capability_flags_and_cwd_match_follow_driver_contract() {
        assert!(does_backend_require_cwd_match("antigravity"));
        assert!(does_backend_require_cwd_match("claude"));
        assert!(!does_backend_require_cwd_match("codex"));
        assert!(!does_backend_require_cwd_match("dsh"));
        assert!(!does_backend_require_cwd_match("acp"));
        assert!(!does_backend_require_cwd_match("unknown"));
        let codex_caps = driver_for_kind(ProviderType::Codex).capabilities();
        assert!(codex_caps.supports_slash_skill_merge);
        assert_eq!(codex_caps.skill_trigger_prefix, '$');
        let claude_caps = driver_for_kind(ProviderType::Claude).capabilities();
        assert!(!claude_caps.supports_slash_skill_merge);
        assert_eq!(claude_caps.skill_trigger_prefix, '/');
    }

    #[test]
    fn elevated_permission_mode_detection_handles_ids_and_labels() {
        assert!(is_elevated_permission_mode("full-access", None));
        assert!(is_elevated_permission_mode("danger-full-access", None));
        assert!(is_elevated_permission_mode("bypassPermissions", None));
        assert!(is_elevated_permission_mode("yolo", None));
        assert!(is_elevated_permission_mode("custom", Some("Full access")));
        assert!(is_elevated_permission_mode(
            "danger-full-access",
            Some("Full Access")
        ));

        for (value, label) in [
            ("auto", Some("Auto")),
            ("default", Some("Ask")),
            ("ask", Some("Ask")),
            ("acceptEdits", Some("Accept edits")),
            ("plan", Some("Plan")),
            ("dontAsk", Some("Don't ask")),
            ("workspace-write", Some("Workspace Write")),
            ("read-only", Some("Read Only")),
        ] {
            assert!(!is_elevated_permission_mode(value, label));
        }
    }

    #[test]
    fn auth_required_guidance_covers_all_providers() {
        let builtins = default_builtin_providers();

        let find_builtin = |ty: ProviderType| {
            builtins
                .iter()
                .find(|p| p.ty() == ty)
                .expect("builtin provider")
                .clone()
        };

        let claude = find_builtin(ProviderType::Claude);
        let claude_guidance = resolve_auth_guidance(Some(&claude), Some(ProviderType::Claude));
        assert_eq!(claude_guidance.provider_name, "Claude Code");
        assert_eq!(
            claude_guidance.login_command.as_deref(),
            Some("claude auth login")
        );
        assert_eq!(claude_guidance.env_var_hint, Some("ANTHROPIC_API_KEY"));

        let mut custom_claude = claude;
        custom_claude.options = ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: "/Applications/Claude CLI/claude".to_string(),
            ..ClaudeProviderOptions::default()
        });
        let custom_guidance =
            resolve_auth_guidance(Some(&custom_claude), Some(ProviderType::Claude));
        assert_eq!(
            custom_guidance.login_command.as_deref(),
            Some("\"/Applications/Claude CLI/claude\" auth login")
        );

        let codex = find_builtin(ProviderType::Codex);
        let codex_guidance = resolve_auth_guidance(Some(&codex), Some(ProviderType::Codex));
        assert_eq!(codex_guidance.login_command.as_deref(), Some("codex login"));
        assert_eq!(codex_guidance.env_var_hint, Some("OPENAI_API_KEY"));

        let dsh = find_builtin(ProviderType::Dsh);
        let dsh_guidance = resolve_auth_guidance(Some(&dsh), Some(ProviderType::Dsh));
        assert_eq!(dsh_guidance.login_command, None);
        assert_eq!(dsh_guidance.env_var_hint, Some("DEEPSEEK_API_KEY"));

        let antigravity = find_builtin(ProviderType::Antigravity);
        let agy_guidance =
            resolve_auth_guidance(Some(&antigravity), Some(ProviderType::Antigravity));
        assert_eq!(agy_guidance.provider_name, "Antigravity");
        assert_eq!(agy_guidance.login_command, None);
        assert_eq!(agy_guidance.env_var_hint, None);
        assert_eq!(
            agy_guidance.custom_hint_i18n_key,
            Some("auth_required.hint_antigravity")
        );

        let acp = ProviderConfig {
            id: ProviderId::from("gemini-acp"),
            name: "Gemini CLI".to_string(),
            icon: "geminicli".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: ProviderOptions::Acp(AcpProviderOptions {
                preset: Some("gemini-cli".to_string()),
                command: "gemini".to_string(),
                ..AcpProviderOptions::default()
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 4,
        };
        let acp_guidance = resolve_auth_guidance(Some(&acp), Some(ProviderType::Acp));

        assert_eq!(acp_guidance.provider_name, "Gemini CLI");
        assert_eq!(acp_guidance.login_command, None);
        assert_eq!(acp_guidance.env_var_hint, None);
    }

    #[test]
    fn resolve_provider_home_dir_honors_last_match_wins_unset_and_global_env() {
        let driver = driver_for_kind(ProviderType::Claude);
        let mut provider = default_builtin_providers()
            .into_iter()
            .find(|p| p.ty() == ProviderType::Claude)
            .expect("claude builtin");

        let make_var = |id: &str, name: &str, value: &str, unset: Option<bool>| ProviderEnvVar {
            id: id.to_string(),
            name: name.to_string(),
            value: value.to_string(),
            enabled: true,
            sensitive: false,
            unset,
            redacted: None,
        };

        let global = vec![make_var("g1", "CLAUDE_CONFIG_DIR", "/global/claude", None)];

        assert_eq!(
            driver.resolve_provider_home_dir_with_global_env(
                &provider,
                &global,
                Some(Path::new("/fallback/claude")),
            ),
            Some(PathBuf::from("/global/claude"))
        );

        provider.env = vec![
            make_var("p1", "CLAUDE_CONFIG_DIR", "/first/claude", None),
            make_var("p2", "CLAUDE_CONFIG_DIR", "/second/claude", None),
        ];

        assert_eq!(
            driver.resolve_provider_home_dir_with_global_env(
                &provider,
                &global,
                Some(Path::new("/fallback/claude")),
            ),
            Some(PathBuf::from("/second/claude"))
        );

        provider
            .env
            .push(make_var("p3", "CLAUDE_CONFIG_DIR", "", Some(true)));
        provider
            .env
            .push(make_var("p4", "HOME", "/virtual/home", None));
        provider
            .env
            .push(make_var("p5", "USERPROFILE", "/virtual/home", None));

        assert_eq!(
            driver.resolve_provider_home_dir_with_global_env(
                &provider,
                &global,
                Some(Path::new("/fallback/claude")),
            ),
            Some(PathBuf::from("/virtual/home").join(".claude"))
        );
    }
}
