//! Synchronous configuration, launch spec, and option normalization for DeepSeek Harness.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, ProviderLaunchSpec,
    apply_dir_field_env, default_is_runtime_config_equal, resolve_dot_dir_in_env,
};
use nmd_agent_core::normalize_common::options_from_presets;
use nmd_agent_core::provider_env::provider_has_custom_endpoint_with_ops;
use nmd_platform::fs::is_executable_file;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};

use crate::dsh::descriptor::{DSH_DESCRIPTOR, dsh_capabilities};
use crate::dsh::normalize::{
    DSH_BYPASS_MODE_ID, DSH_CUSTOM_PROVIDER_ID, DSH_DEFAULT_MODE_ID, DSH_PLAN_MODE_ID,
    ParsedDshCommandLine, build_dsh_web_cli_args, ensure_npx_yes_arg, is_dsh_js_entrypoint,
    parse_dsh_command_line, parse_dsh_command_line_pure,
};

pub const DSH_DEFAULT_COMMAND: &str = "npx @deepseek-ai/dsh@0.2.2-rc.5";

/// Resolved OS launch target for a DSH command (shared by CLI probing, onboarding, and spawning).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedDshLaunch {
    /// Effective parsed command line after applying default command fallback.
    pub(crate) parsed: ParsedDshCommandLine,
    /// Original resolved binary or JS entrypoint path reported in status/diagnostics.
    pub(crate) resolved_target: PathBuf,
    /// Actual OS executable to spawn (`node` for JS scripts / Windows npm shims, or the binary).
    pub(crate) program: PathBuf,
    /// Arguments placed before probe or web-server flags (unwrapped script path + prefix args).
    pub(crate) leading_args: Vec<String>,
}

/// Resolution failure when locating the DSH executable or its Node.js runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DshResolveError {
    EmptyCommand,
    ExecutableNotFound(String),
    NodeNotFoundForScript(PathBuf),
}

fn parse_dsh_runtime_command(raw: &str) -> ParsedDshCommandLine {
    let mut parsed = parse_dsh_command_line(raw);

    if parsed.is_npx {
        parsed.prefix_args = ensure_npx_yes_arg(&parsed.prefix_args);
    }

    parsed
}

/// Resolves a DSH command string to its runnable OS program and leading arguments,
/// supporting non-executable `.js`/`.mjs`/`.cjs` entrypoints via Node.js and Windows npm shims.
///
/// When `binary_path` is empty (default configuration), a locally installed `dsh` binary is
/// preferred before falling back to [`DSH_DEFAULT_COMMAND`] (`npx`). Explicit commands
/// (including explicit `npx ...` commands) are resolved as specified.
pub(crate) fn resolve_dsh_command_launch(
    binary_path: &str,
    env: &BTreeMap<String, String>,
) -> Result<ResolvedDshLaunch, DshResolveError> {
    let trimmed = binary_path.trim();

    if trimmed.is_empty() {
        let local_parsed = parse_dsh_runtime_command("dsh");

        return match resolve_dsh_runtime_launch(local_parsed, env) {
            Ok(launch) => Ok(launch),
            Err(local_err) => {
                let default_parsed = parse_dsh_runtime_command(DSH_DEFAULT_COMMAND);

                resolve_dsh_runtime_launch(default_parsed, env).map_err(|default_err| {
                    if matches!(local_err, DshResolveError::NodeNotFoundForScript(_)) {
                        local_err
                    } else {
                        default_err
                    }
                })
            }
        };
    }

    let parsed = parse_dsh_runtime_command(trimmed);
    resolve_dsh_runtime_launch(parsed, env)
}

fn resolve_dsh_runtime_launch(
    parsed: ParsedDshCommandLine,
    env: &BTreeMap<String, String>,
) -> Result<ResolvedDshLaunch, DshResolveError> {
    if parsed.executable.is_empty() {
        return Err(DshResolveError::EmptyCommand);
    }

    let resolved_target =
        if is_dsh_js_entrypoint(&parsed.executable) && Path::new(&parsed.executable).is_file() {
            PathBuf::from(&parsed.executable)
        } else {
            LoginShellEnv::resolve_executable(&parsed.executable, env)
                .ok_or_else(|| DshResolveError::ExecutableNotFound(parsed.executable.clone()))?
        };

    #[cfg(windows)]
    if let Some((node_bin, script_path)) =
        LoginShellEnv::unwrap_windows_npm_shim_with_env(&resolved_target, env)
    {
        if node_bin == Path::new("node") {
            return Err(DshResolveError::NodeNotFoundForScript(resolved_target));
        }

        let mut leading_args = Vec::with_capacity(parsed.prefix_args.len() + 1);
        leading_args.push(script_path.to_string_lossy().into_owned());
        leading_args.extend(parsed.prefix_args.iter().cloned());

        return Ok(ResolvedDshLaunch {
            parsed,
            resolved_target,
            program: node_bin,
            leading_args,
        });
    }

    let canonical = fs::canonicalize(&resolved_target).unwrap_or_else(|_| resolved_target.clone());
    let canonical_str = canonical.to_string_lossy();

    if is_dsh_js_entrypoint(&canonical_str) {
        let node_bin = resolve_node_for_dsh_script(&resolved_target, env)
            .ok_or_else(|| DshResolveError::NodeNotFoundForScript(resolved_target.clone()))?;
        let mut leading_args = Vec::with_capacity(parsed.prefix_args.len() + 1);
        leading_args.push(canonical_str.into_owned());
        leading_args.extend(parsed.prefix_args.iter().cloned());

        return Ok(ResolvedDshLaunch {
            parsed,
            resolved_target,
            program: node_bin,
            leading_args,
        });
    }

    let leading_args = parsed.prefix_args.clone();

    Ok(ResolvedDshLaunch {
        parsed,
        program: resolved_target.clone(),
        resolved_target,
        leading_args,
    })
}

fn resolve_node_for_dsh_script(
    script_path: &Path,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if let Some(parent) = script_path.parent() {
        let sibling_name = if cfg!(windows) { "node.exe" } else { "node" };
        let sibling = parent.join(sibling_name);

        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }

    LoginShellEnv::resolve_executable("node", env)
}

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

pub(crate) struct DshConfigOps;

impl HarnessConfigOps for DshConfigOps {
    fn effective_preset_meta(&self, _options: &HarnessOptions) -> EffectiveHarnessMeta {
        DSH_DESCRIPTOR.default_effective_meta()
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let raw = if options.command.trim().is_empty() {
            DSH_DEFAULT_COMMAND
        } else {
            options.command.trim()
        };

        let parsed = parse_dsh_command_line_pure(raw);

        let mut args = if parsed.is_npx {
            ensure_npx_yes_arg(&parsed.prefix_args)
        } else {
            parsed.prefix_args
        };

        args.extend(build_dsh_web_cli_args(None, options.args.as_slice()));

        ProviderLaunchSpec {
            command: parsed.executable,
            args,
        }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        dsh_capabilities().default_session_policy
    }

    fn apply_dir_env(&self, env: &mut BTreeMap<String, String>, options: &HarnessOptions) {
        apply_dir_field_env(DSH_DESCRIPTOR.ui.dir_field, env, options);
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".dsh")
    }

    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        resolve_dot_dir_in_env(
            DSH_DESCRIPTOR.ui.dir_field,
            self.default_dot_dir(),
            env_map,
            fallback_home,
        )
    }

    fn custom_api_spec(&self, _options: &HarnessOptions) -> CustomApiEnvSpec {
        CustomApiEnvSpec {
            endpoint_env: Some("DSH_BASE_URL"),
            api_key_env: Some("DEEPSEEK_API_KEY"),
            extra_endpoint_envs: &["DEEPSEEK_BASE_URL"],
            extra_api_key_envs: &["OPENAI_API_KEY"],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://api.deepseek.com",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::OpenAi,
        }
    }

    fn is_runtime_config_equal(&self, left: &ProviderConfig, right: &ProviderConfig) -> bool {
        let models_affect_runtime = provider_has_custom_endpoint_with_ops(left, self)
            || provider_has_custom_endpoint_with_ops(right, self);

        default_is_runtime_config_equal(&DSH_DESCRIPTOR, left, right)
            && (!models_affect_runtime || left.models == right.models)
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

    fn normalize_current_model_slug(&self, raw_slug: &str) -> String {
        let prefix = format!("{DSH_CUSTOM_PROVIDER_ID}/");
        raw_slug
            .strip_prefix(&prefix)
            .unwrap_or(raw_slug)
            .to_string()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn path_env(dir: &Path) -> BTreeMap<String, String> {
        BTreeMap::from([("PATH".to_string(), dir.to_string_lossy().into_owned())])
    }

    #[test]
    fn default_command_prefers_local_dsh_and_preserves_explicit_npx() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");

        let dsh_bin = bin_dir.join("dsh");
        fs::write(&dsh_bin, "#!/bin/sh\necho dsh 0.2.5\n").expect("write dsh");
        fs::set_permissions(&dsh_bin, fs::Permissions::from_mode(0o755)).expect("chmod dsh");

        let env = path_env(&bin_dir);

        // Empty default command resolves local `dsh` even when `npx` is absent.
        let default_launch =
            resolve_dsh_command_launch("", &env).expect("default resolves local dsh");
        assert!(!default_launch.parsed.is_npx);
        assert_eq!(default_launch.program, dsh_bin);
        assert_eq!(default_launch.resolved_target, dsh_bin);

        // Explicit `npx` command must not silently switch to local `dsh`.
        let explicit_err = resolve_dsh_command_launch(DSH_DEFAULT_COMMAND, &env)
            .expect_err("explicit npx should fail when npx is missing");
        assert_eq!(
            explicit_err,
            DshResolveError::ExecutableNotFound("npx".to_string())
        );

        let npx_bin = bin_dir.join("npx");
        fs::write(&npx_bin, "#!/bin/sh\necho 10.9.0\n").expect("write npx");
        fs::set_permissions(&npx_bin, fs::Permissions::from_mode(0o755)).expect("chmod npx");

        let explicit_launch =
            resolve_dsh_command_launch(DSH_DEFAULT_COMMAND, &env).expect("explicit npx resolves");
        assert!(explicit_launch.parsed.is_npx);
        assert_eq!(explicit_launch.program, npx_bin);
    }

    #[test]
    fn non_executable_sibling_node_falls_back_to_path_node() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        let script_dir = dir.path().join("scripts");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&script_dir).expect("mkdir scripts");

        let path_node = bin_dir.join("node");
        fs::write(&path_node, "#!/bin/sh\necho v22.0.0\n").expect("write path node");
        fs::set_permissions(&path_node, fs::Permissions::from_mode(0o755)).expect("chmod node");

        let non_exec_sibling = script_dir.join("node");
        fs::write(&non_exec_sibling, "not executable\n").expect("write sibling node");
        fs::set_permissions(&non_exec_sibling, fs::Permissions::from_mode(0o644))
            .expect("chmod sibling non-executable");

        let script = script_dir.join("entry.mjs");
        fs::write(&script, "console.log('hi');\n").expect("write script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).expect("chmod script");

        let env = path_env(&bin_dir);
        let launch = resolve_dsh_command_launch(&script.to_string_lossy(), &env)
            .expect("should skip non-executable sibling node and use PATH node");
        assert_eq!(launch.program, path_node);
        assert_eq!(launch.resolved_target, script);
    }

    #[test]
    fn npx_symlink_to_js_requires_executable_node() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        let lib_dir = dir.path().join("lib");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&lib_dir).expect("mkdir lib");

        let npx_cli = lib_dir.join("npx-cli.js");
        fs::write(&npx_cli, "#!/usr/bin/env node\n").expect("write npx-cli.js");
        fs::set_permissions(&npx_cli, fs::Permissions::from_mode(0o755)).expect("chmod npx-cli.js");

        let npx_link = bin_dir.join("npx");
        symlink(&npx_cli, &npx_link).expect("symlink npx");

        let env = path_env(&bin_dir);
        let err = resolve_dsh_command_launch("", &env)
            .expect_err("npx symlink to js must fail without node");
        assert_eq!(err, DshResolveError::NodeNotFoundForScript(npx_link));
    }
}
