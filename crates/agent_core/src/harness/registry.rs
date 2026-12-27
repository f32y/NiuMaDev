//! O(1) indexed registry aggregating all registered [`Harness`] implementations.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nmd_base::id::ProviderId;
use nmd_protocol::provider::{HarnessType, ProviderApiProtocol};
use nmd_storage::provider::ProviderConfig;

use crate::agent_client::ClientIdentity;
use crate::harness::Harness;
use crate::harness::descriptor::InstructionShimFile;

/// Harness-resolved authentication recovery metadata ready to format into a UI card model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAuthGuidance {
    pub provider_name: String,
    pub login_command: Option<String>,
    pub env_var_hint: Option<&'static str>,
    pub custom_hint_i18n_key: Option<&'static str>,
}

/// Initialization parameters passed by the host composition root when assembling a registry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HarnessRegistryInit {
    pub client_identity: ClientIdentity,
}

/// Process-scoped registry storing registered [`Harness`] facades with O(1) lookup by [`HarnessType`].
pub struct HarnessRegistry {
    by_type: [Option<Arc<dyn Harness>>; HarnessType::COUNT],
    ordered: Vec<Arc<dyn Harness>>,
}

impl fmt::Debug for HarnessRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let types: Vec<HarnessType> = self.ordered.iter().map(|harness| harness.ty()).collect();

        f.debug_struct("HarnessRegistry")
            .field("registered", &types)
            .finish()
    }
}

impl HarnessRegistry {
    /// Builds a registry from an ordered list of harness implementations.
    ///
    /// If the input contains duplicate [`HarnessType`] entries, the later registration replaces
    /// the earlier one in-place so each harness type appears at most once.
    pub fn from_harnesses(harnesses: Vec<Arc<dyn Harness>>) -> Self {
        let mut by_type: [Option<Arc<dyn Harness>>; HarnessType::COUNT] =
            [const { None }; HarnessType::COUNT];
        let mut ordered: Vec<Arc<dyn Harness>> = Vec::with_capacity(harnesses.len());

        for harness in harnesses {
            let ty = harness.ty();
            let slot = ty.index();

            if by_type[slot].is_some() {
                if let Some(existing) = ordered.iter_mut().find(|item| item.ty() == ty) {
                    *existing = Arc::clone(&harness);
                }
            } else {
                ordered.push(Arc::clone(&harness));
            }

            by_type[slot] = Some(harness);
        }

        Self { by_type, ordered }
    }

    /// Looks up a registered harness by its opaque [`HarnessType`] key in O(1) time.
    #[inline]
    pub fn get(&self, ty: HarnessType) -> Option<&Arc<dyn Harness>> {
        self.by_type[ty.index()].as_ref()
    }

    /// Returns all registered harnesses in deterministic registration order.
    #[inline]
    pub fn all(&self) -> &[Arc<dyn Harness>] {
        &self.ordered
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ordered.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    /// Builds the default built-in provider profiles declared by registered harnesses,
    /// sorted by [`BuiltinProfileSpec::sort_order`](super::BuiltinProfileSpec::sort_order).
    pub fn default_builtin_providers(&self) -> Vec<ProviderConfig> {
        let mut entries: Vec<(u32, &Arc<dyn Harness>, &'static str)> = self
            .ordered
            .iter()
            .filter_map(|harness| {
                let spec = harness.descriptor().builtin_default_profile?;
                Some((spec.sort_order, harness, spec.id))
            })
            .collect();

        entries.sort_by_key(|(sort_order, _, _)| *sort_order);

        entries
            .into_iter()
            .map(|(sort_order, harness, id)| {
                let desc = harness.descriptor();

                ProviderConfig {
                    id: ProviderId::from(id),
                    name: desc.display_name.to_string(),
                    icon: desc.default_icon.to_string(),
                    accent_color: Some(desc.default_accent_color.to_string()),
                    enabled: true,
                    is_builtin: true,
                    options: harness.default_options(None),
                    env: Vec::new(),
                    models: None,
                    prompt_cache_ttl: None,
                    sort_order,
                }
            })
            .collect()
    }

    /// Returns the default built-in provider ID declared with `is_default == true`,
    /// falling back to the lowest `sort_order` built-in profile.
    pub fn default_provider_id(&self) -> Option<ProviderId> {
        let mut fallback: Option<(u32, &'static str)> = None;

        for harness in &self.ordered {
            let Some(spec) = harness.descriptor().builtin_default_profile else {
                continue;
            };

            if spec.is_default {
                return Some(ProviderId::from(spec.id));
            }

            if fallback.is_none_or(|(best_order, _)| spec.sort_order < best_order) {
                fallback = Some((spec.sort_order, spec.id));
            }
        }

        fallback.map(|(_, id)| ProviderId::from(id))
    }

    /// Resolves human-readable provider identity, CLI login command, and API key hint for auth errors.
    pub fn resolve_auth_guidance(
        &self,
        provider: Option<&ProviderConfig>,
        fallback_kind: Option<HarnessType>,
    ) -> ResolvedAuthGuidance {
        let ty = provider.map(ProviderConfig::ty).or(fallback_kind);
        let harness = ty.and_then(|kind| self.get(kind));

        let effective_meta = harness.map(|entry| {
            if let Some(cfg) = provider {
                entry.config_ops().effective_preset_meta(&cfg.options)
            } else {
                entry.descriptor().default_effective_meta()
            }
        });

        let provider_name = provider
            .map(|entry| entry.name.trim())
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                effective_meta
                    .map(|meta| meta.display_name)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("Provider")
                    .to_string()
            });

        let Some(meta) = effective_meta else {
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

    /// Returns whether two saved provider configurations have identical process-runtime settings.
    pub fn is_runtime_config_equal(&self, left: &ProviderConfig, right: &ProviderConfig) -> bool {
        if left.ty() != right.ty() {
            return false;
        }

        self.get(left.ty())
            .is_some_and(|harness| harness.config_ops().is_runtime_config_equal(left, right))
    }

    /// Collects deduplicated extra Unix fallback `PATH` directories declared across all harnesses.
    pub fn collect_extra_path_search_dirs(&self, home: &Path, platform: &str) -> Vec<PathBuf> {
        let mut dirs = Vec::new();

        for harness in &self.ordered {
            for dir in harness.config_ops().extra_path_search_dirs(home, platform) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }

        dirs
    }

    /// Collects deduplicated sensitive repository-relative paths declared across all harnesses.
    pub fn collect_sensitive_repo_paths(&self) -> Vec<&'static str> {
        let mut paths = Vec::new();

        for harness in &self.ordered {
            let Some(workspace) = harness.workspace() else {
                continue;
            };

            for &path in workspace.sensitive_repo_paths() {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }

        paths
    }

    /// Collects deduplicated Bot Home instruction shim files declared across all harnesses.
    pub fn collect_instruction_shims(&self) -> Vec<InstructionShimFile> {
        let mut shims: Vec<InstructionShimFile> = Vec::new();

        for harness in &self.ordered {
            for &shim in harness.descriptor().instruction_shims {
                if !shims
                    .iter()
                    .any(|existing| existing.filename == shim.filename)
                {
                    shims.push(shim);
                }
            }
        }

        shims
    }

    /// Collects deduplicated silent-probe environment pairs declared across all harnesses.
    pub fn collect_silent_probe_env(&self) -> Vec<(&'static str, &'static str)> {
        let mut pairs: Vec<(&'static str, &'static str)> = Vec::new();

        for harness in &self.ordered {
            for &(key, val) in harness.descriptor().silent_probe_env {
                if !pairs.iter().any(|(existing_key, _)| *existing_key == key) {
                    pairs.push((key, val));
                }
            }
        }

        pairs
    }

    /// Collects deduplicated API key environment variable names declared across harnesses for `protocol`.
    pub fn protocol_api_key_env_names(&self, protocol: ProviderApiProtocol) -> Vec<&'static str> {
        let mut names = Vec::new();

        let matches_protocol = |driver_protocol: ProviderApiProtocol| match protocol {
            ProviderApiProtocol::Gemini | ProviderApiProtocol::CloudCode => matches!(
                driver_protocol,
                ProviderApiProtocol::Gemini | ProviderApiProtocol::CloudCode
            ),
            other => driver_protocol == other,
        };

        for harness in &self.ordered {
            for preset in collect_harness_presets(harness.as_ref()) {
                let opts = harness.default_options(preset);
                let spec = harness.config_ops().custom_api_spec(&opts);

                if !matches_protocol(spec.default_protocol) {
                    continue;
                }

                if let Some(key_env) = spec.api_key_env
                    && !names.contains(&key_env)
                {
                    names.push(key_env);
                }

                for &extra in spec.extra_api_key_envs {
                    if !names.contains(&extra) {
                        names.push(extra);
                    }
                }
            }
        }

        names
    }

    /// Collects deduplicated bearer token environment variable names declared across harnesses for `protocol`.
    pub fn protocol_bearer_token_env_names(
        &self,
        protocol: ProviderApiProtocol,
    ) -> Vec<&'static str> {
        let mut names = Vec::new();

        for harness in &self.ordered {
            for preset in collect_harness_presets(harness.as_ref()) {
                let opts = harness.default_options(preset);
                let spec = harness.config_ops().custom_api_spec(&opts);

                if spec.default_protocol != protocol {
                    continue;
                }

                for &token_env in spec.bearer_token_envs {
                    if !names.contains(&token_env) {
                        names.push(token_env);
                    }
                }
            }
        }

        names
    }

    /// Invalidates cached runtime process pools across every registered harness.
    pub async fn invalidate_all_pools(&self, provider_id: Option<&ProviderId>) {
        for harness in &self.ordered {
            harness.runtime().invalidate_pool(provider_id).await;
        }
    }

    /// Invalidates cached quota metadata across every registered harness with quota support.
    pub fn invalidate_quota_caches(&self, provider_id: Option<&ProviderId>) {
        for harness in &self.ordered {
            if let Some(quota) = harness.quota() {
                quota.invalidate_cache(provider_id);
            }
        }
    }

    /// Shuts down all background pools and child processes across every registered harness.
    pub async fn shutdown_all(&self) {
        for harness in &self.ordered {
            harness.runtime().shutdown().await;
        }
    }
}

fn collect_harness_presets(harness: &dyn Harness) -> Vec<Option<&'static str>> {
    let mut presets = vec![None];

    for tpl in harness.templates() {
        if let Some(preset_id) = tpl.preset_id
            && !presets.contains(&Some(preset_id))
        {
            presets.push(Some(preset_id));
        }
    }

    presets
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
