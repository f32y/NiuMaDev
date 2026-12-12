//! Claude Code CLI stream connector trait, process launcher, and sanitized launch logging.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;

use super::CLAUDE_FILE_CHECKPOINTING_ENV;
use crate::agent_client::BoxFuture;
use crate::claude::normalize::apply_env_overrides;
use crate::error::RuntimeError;
use crate::login_env::LoginShellEnv;
use crate::managed_process::{ManagedProcess, ProcessLaunchSpec};
use crate::provider_ops::{
    contains_env_key, env_key_eq, get_env_value, sanitize_endpoint_for_log, set_env_key,
};
use crate::stdio_transport::{StdioIncoming, StdioLineTransport, StdioTransportConfig};

#[derive(Clone, Debug)]
pub struct ClaudeLaunchConfig {
    pub binary_path: String,
    pub config_dir: Option<String>,
    pub allow_bypass_permissions: bool,
    pub extra_args: Vec<String>,
    pub cwd: PathBuf,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub transport_config: StdioTransportConfig,
    pub debug_log_path: Option<PathBuf>,
}

impl Default for ClaudeLaunchConfig {
    fn default() -> Self {
        Self {
            binary_path: "claude".to_string(),
            config_dir: None,
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            cwd: PathBuf::from("."),
            env_overrides: BTreeMap::new(),
            unset_env: Vec::new(),
            transport_config: StdioTransportConfig::default(),
            debug_log_path: None,
        }
    }
}

pub struct ConnectedClaudeStreams {
    pub transport: Arc<StdioLineTransport>,
    pub incoming_rx: mpsc::Receiver<StdioIncoming>,
    pub process: Option<ManagedProcess>,
}

/// Strategy creating the underlying `StdioLineTransport` for each Claude Code chat session.
pub trait ClaudeStreamConnector: Send + Sync {
    fn connect(
        &self,
        args: Vec<String>,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Result<ConnectedClaudeStreams, RuntimeError>>;
}

pub(super) struct ProcessClaudeConnector {
    pub(super) launch: ClaudeLaunchConfig,
}

impl ClaudeStreamConnector for ProcessClaudeConnector {
    fn connect(
        &self,
        args: Vec<String>,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Result<ConnectedClaudeStreams, RuntimeError>> {
        let launch = self.launch.clone();

        Box::pin(async move {
            let mut env = LoginShellEnv::resolve();

            apply_env_overrides(
                &mut env,
                &launch.env_overrides,
                &launch.unset_env,
                launch.config_dir.as_deref(),
            );

            if !contains_env_key(&env, CLAUDE_FILE_CHECKPOINTING_ENV)
                && !launch
                    .unset_env
                    .iter()
                    .any(|key| env_key_eq(key, CLAUDE_FILE_CHECKPOINTING_ENV))
            {
                set_env_key(&mut env, CLAUDE_FILE_CHECKPOINTING_ENV, "1");
            }

            let command_name = if launch.binary_path.trim().is_empty() {
                "claude"
            } else {
                launch.binary_path.trim()
            };

            let resolved = LoginShellEnv::resolve_executable(command_name, &env)
                .unwrap_or_else(|| PathBuf::from(command_name));

            let mut cli_args = args;

            if let Some(debug_path) = &launch.debug_log_path
                && !cli_args
                    .iter()
                    .any(|arg| arg == "--debug-file" || arg.starts_with("--debug-file="))
            {
                cli_args.push("--debug-file".to_string());
                cli_args.push(debug_path.to_string_lossy().into_owned());
            }

            let (program, final_args) = if let Some((node_bin, script_path)) =
                LoginShellEnv::unwrap_windows_npm_shim_with_env(&resolved, &env)
            {
                let mut wrapped = vec![script_path.to_string_lossy().to_string()];

                wrapped.extend(cli_args);

                (node_bin, wrapped)
            } else {
                (resolved, cli_args)
            };

            log_claude_process_launch(
                &program,
                &final_args,
                &cwd,
                &env,
                &launch.env_overrides,
                &launch.unset_env,
                launch.config_dir.as_deref(),
            );

            let (process, stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
                program,
                args: final_args,
                cwd: Some(cwd),
                env,
                unset_env: launch.unset_env,
                debug_log_path: launch.debug_log_path,
            })?;

            let (transport, incoming_rx) =
                StdioLineTransport::start(stdout, stdin, launch.transport_config);

            Ok(ConnectedClaudeStreams {
                transport,
                incoming_rx,
                process: Some(process),
            })
        })
    }
}

pub(super) fn sanitize_claude_cli_args_for_log(args: &[String]) -> Vec<String> {
    let mut sanitized = Vec::with_capacity(args.len());
    let mut redact_next = false;

    for arg in args {
        if redact_next {
            sanitized.push("<redacted>".to_string());

            redact_next = false;

            continue;
        }

        if arg == "--mcp-config" {
            sanitized.push(arg.clone());

            redact_next = true;
        } else if arg.starts_with("--mcp-config=") {
            sanitized.push("--mcp-config=<redacted>".to_string());
        } else {
            sanitized.push(arg.clone());
        }
    }

    sanitized
}

pub(super) fn secret_env_summary(env: &BTreeMap<String, String>, key: &str) -> String {
    match get_env_value(env, key) {
        Some(val) if !val.is_empty() => format!("<set len={}>", val.len()),
        Some(_) => "<empty>".to_string(),
        None => "<unset>".to_string(),
    }
}

pub(super) fn inspect_claude_settings_json_for_log(env: &BTreeMap<String, String>) -> String {
    let config_dir = get_env_value(env, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            get_env_value(env, "HOME")
                .or_else(|| get_env_value(env, "USERPROFILE"))
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(|home| PathBuf::from(home).join(".claude"))
        });

    let Some(dir) = config_dir else {
        return "<unknown-config-dir>".to_string();
    };

    let settings_path = dir.join("settings.json");

    let Ok(raw) = fs::read_to_string(&settings_path) else {
        return format!("missing ({})", settings_path.display());
    };

    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return format!("invalid-json ({})", settings_path.display());
    };

    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let env_keys: Vec<&str> = parsed
        .get("env")
        .and_then(Value::as_object)
        .map(|obj| obj.keys().map(String::as_str).collect())
        .unwrap_or_default();

    let api_key_helper = parsed
        .get("apiKeyHelper")
        .and_then(Value::as_str)
        .is_some_and(|val| !val.trim().is_empty());

    format!(
        "present ({}) model={} apiKeyHelper={} env_keys={:?}",
        settings_path.display(),
        model,
        api_key_helper,
        env_keys
    )
}

pub(super) fn summarize_claude_account_for_log(raw: Option<&Value>) -> String {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return "<none>".to_string();
    };

    let api_key_source = obj
        .get("apiKeySource")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let billing_type = obj
        .get("billingType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let subscription_type = obj
        .get("subscriptionType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let token_source = obj
        .get("tokenSource")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    format!(
        "apiKeySource={api_key_source} tokenSource={token_source} billingType={billing_type} subscriptionType={subscription_type}"
    )
}

pub(super) fn log_claude_process_launch(
    program: &Path,
    final_args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    launch_overrides: &BTreeMap<String, String>,
    launch_unset_env: &[String],
    config_dir: Option<&str>,
) {
    let sanitized_args = sanitize_claude_cli_args_for_log(final_args);

    let anthropic_base_url = get_env_value(env, "ANTHROPIC_BASE_URL")
        .map(sanitize_endpoint_for_log)
        .unwrap_or_else(|| "<unset>".to_string());

    let anthropic_api_key = secret_env_summary(env, "ANTHROPIC_API_KEY");
    let anthropic_auth_token = secret_env_summary(env, "ANTHROPIC_AUTH_TOKEN");
    let anthropic_model = get_env_value(env, "ANTHROPIC_MODEL").unwrap_or("<unset>");
    let default_opus = get_env_value(env, "ANTHROPIC_DEFAULT_OPUS_MODEL").unwrap_or("<unset>");
    let default_sonnet = get_env_value(env, "ANTHROPIC_DEFAULT_SONNET_MODEL").unwrap_or("<unset>");
    let default_haiku = get_env_value(env, "ANTHROPIC_DEFAULT_HAIKU_MODEL").unwrap_or("<unset>");
    let claude_config_dir = get_env_value(env, "CLAUDE_CONFIG_DIR").unwrap_or("<unset>");
    let use_bedrock = get_env_value(env, "CLAUDE_CODE_USE_BEDROCK").unwrap_or("<unset>");
    let use_vertex = get_env_value(env, "CLAUDE_CODE_USE_VERTEX").unwrap_or("<unset>");
    let use_foundry = get_env_value(env, "CLAUDE_CODE_USE_FOUNDRY").unwrap_or("<unset>");

    let override_keys: Vec<&str> = launch_overrides.keys().map(String::as_str).collect();
    let settings_summary = inspect_claude_settings_json_for_log(env);

    tracing::debug!(
        program = %program.display(),
        args = ?sanitized_args,
        cwd = %cwd.display(),
        config_dir_option = ?config_dir,
        claude_config_dir,
        anthropic_base_url = anthropic_base_url.as_str(),
        anthropic_api_key = anthropic_api_key.as_str(),
        anthropic_auth_token = anthropic_auth_token.as_str(),
        anthropic_model,
        anthropic_default_opus_model = default_opus,
        anthropic_default_sonnet_model = default_sonnet,
        anthropic_default_haiku_model = default_haiku,
        use_bedrock,
        use_vertex,
        use_foundry,
        launch_override_keys = ?override_keys,
        launch_unset_env = ?launch_unset_env,
        settings_json = settings_summary.as_str(),
        "spawning Claude CLI process"
    );
}
