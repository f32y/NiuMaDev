//! Preferences, appearance, themes, workspaces, trusts, keybindings, MCP servers, and providers mutations.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use gpui::{Context, Task};
use nmd_base::id::{McpServerId, ProviderId, ThemeId, WorkspaceId};
use nmd_chat::quota::is_subscription_quota_provider;
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_chat::workspace::{
    McpImportConflictStrategy, McpImportReport, ParsedMcpImport, normalize_mcp_key_value_entries,
    sort_mcp_servers, validate_mcp_http_url,
};
#[cfg(test)]
use nmd_i18n::ResolvedLocale;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderStatusSnapshot};
use nmd_protocol::state::{CHAT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_DEFAULT};
use nmd_protocol::theme::ThemeAppearance;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpTransportConfig,
};
#[cfg(test)]
use nmd_storage::preferences::LocalePreference;
use nmd_storage::preferences::{
    AppPreferencesPatch, StatusBarItemId, ThemePreference, clamp_chat_font_size,
    clamp_transcript_font_size, normalize_status_bar_items,
};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::WorkspaceConfig;
use nmd_storage::theme::{CustomThemeFile, DEFAULT_THEME_ID};
use nmd_storage::theme_store::{ThemeDeleteResult, ThemeImportResult};
use uuid::Uuid;

use super::theme_locale::contrast_from_preference;
use super::{AppState, ProviderModelNotice, StateChange, bump};
use crate::app_runtime::now_ms;
use crate::shortcuts::{apply_keybindings, normalize_shortcut_spec};

fn trim_non_empty(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

fn normalize_http_transport(
    url: &str,
    headers: &[McpKeyValueEntry],
    launch: Option<McpManagedLaunch>,
) -> Result<(String, Vec<McpKeyValueEntry>, Option<McpManagedLaunch>)> {
    let url = validate_mcp_http_url(url).map_err(|err| anyhow!(err.user_message()))?;
    let headers = normalize_mcp_key_value_entries(headers);

    let launch = match launch {
        None => None,
        Some(launch) => {
            let command = launch.command.trim().to_string();

            if command.is_empty() {
                bail!("Managed HTTP/SSE MCP server requires a launch command");
            }

            Some(McpManagedLaunch {
                command,
                args: trim_non_empty(launch.args),
                env: normalize_mcp_key_value_entries(&launch.env),
            })
        }
    };

    Ok((url, headers, launch))
}

fn normalize_mcp_server(mut server: McpServerConfig) -> Result<McpServerConfig> {
    let name = server.name.trim().to_string();

    if name.is_empty() {
        bail!("MCP server name must not be empty");
    }

    server.name = name;

    if server.scope == McpServerScope::Global {
        server.workspace_id = None;
    } else if server.workspace_id.is_none() {
        bail!("workspace scope requires selecting a workspace");
    }

    server.transport = match server.transport {
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            share_via_http,
        } => {
            let command = command.trim().to_string();

            if command.is_empty() {
                bail!("Stdio MCP server requires a command");
            }

            McpTransportConfig::Stdio {
                command,
                args: trim_non_empty(args),
                env: normalize_mcp_key_value_entries(&env),
                share_via_http,
            }
        }
        McpTransportConfig::Http {
            url,
            headers,
            launch,
        } => {
            let (url, headers, launch) = normalize_http_transport(&url, &headers, launch)?;
            McpTransportConfig::Http {
                url,
                headers,
                launch,
            }
        }
        McpTransportConfig::Sse {
            url,
            headers,
            launch,
        } => {
            let (url, headers, launch) = normalize_http_transport(&url, &headers, launch)?;
            McpTransportConfig::Sse {
                url,
                headers,
                launch,
            }
        }
    };

    if server.id.as_str().trim().is_empty() {
        server.id = McpServerId::from(format!("mcp-{}", Uuid::new_v4()));
    }

    server.updated_at_ms = now_ms();

    Ok(server)
}

impl AppState {
    /// Applies a partial preferences patch, persists it, runs affected UI/runtime side effects,
    /// and notifies only when the effective preferences value changed.
    pub fn patch_preferences(
        &mut self,
        mut patch: AppPreferencesPatch,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(code_theme) = patch.code_theme.as_mut() {
            let trimmed = code_theme.trim();
            *code_theme = if trimmed.is_empty() {
                "follow-theme".to_string()
            } else {
                trimmed.to_string()
            };
        }

        let prev = self.cfg.prefs.clone();
        self.cfg.prefs.apply_patch(patch.clone());

        if self.cfg.prefs == prev {
            return false;
        }

        let prefs = &self.cfg.prefs;
        let quota_mode_changed = prefs.quota_display_mode != prev.quota_display_mode;

        let quota_only = quota_mode_changed && {
            let mut probe = prev.clone();
            probe.quota_display_mode = prefs.quota_display_mode;
            probe == *prefs
        };

        let contrast_changed = prefs.theme_contrast != prev.theme_contrast;
        let reduce_motion_changed = prefs.reduce_motion != prev.reduce_motion;
        let antialiasing_changed = prefs.font_antialiasing != prev.font_antialiasing;

        let theme_changed = prefs.theme != prev.theme
            || contrast_changed
            || prefs.light_theme_id != prev.light_theme_id
            || prefs.dark_theme_id != prev.dark_theme_id
            || prefs.accent_color != prev.accent_color
            || prefs.code_theme != prev.code_theme
            || prefs.diff_palette != prev.diff_palette
            || reduce_motion_changed
            || (prefs.font_size - prev.font_size).abs() >= f32::EPSILON
            || (prefs.transcript_font_size - prev.transcript_font_size).abs() >= f32::EPSILON
            || prefs.ui_font_family != prev.ui_font_family
            || prefs.mono_font_family != prev.mono_font_family
            || prefs.chat_font_family != prev.chat_font_family
            || antialiasing_changed;

        if contrast_changed {
            self.host.contrast = contrast_from_preference(self.cfg.prefs.theme_contrast);
        }

        if prev.monitor_external_session_changes && !self.cfg.prefs.monitor_external_session_changes
        {
            self.external_sync_statuses.clear();

            for chat in &mut self.chats {
                chat.has_external_update = false;
            }
        }

        let has_terminal_patch = patch.terminal.is_some();

        if self.cfg.prefs.terminal != prev.terminal {
            bump(&mut self.revs.terminal_prefs);
        }

        self.persist_preferences(patch);

        if reduce_motion_changed {
            cx.set_reduce_motion(self.cfg.prefs.reduce_motion);
        }

        if theme_changed {
            self.apply_theme(cx);
        }

        if antialiasing_changed {
            cx.refresh_windows();
        }

        if self.cfg.prefs.locale != prev.locale {
            self.apply_locale(cx);
        }

        if self.cfg.prefs.frame_rate_limit != prev.frame_rate_limit {
            self.sync_stream_coalesce();
            let limit = self.cfg.prefs.frame_rate_limit;
            self.stores
                .window
                .update(cx, |rt, cx| rt.set_frame_rate_limit(limit, cx));
        }

        if self.cfg.prefs.mcp_shared_idle_shutdown != prev.mcp_shared_idle_shutdown {
            self.runtime
                .set_mcp_shared_idle_shutdown(self.cfg.prefs.mcp_shared_idle_shutdown);
        }

        if self.cfg.prefs.keybindings != prev.keybindings {
            apply_keybindings(&self.cfg.prefs.keybindings, cx);
        }

        if quota_mode_changed {
            let mode = self.cfg.prefs.quota_display_mode;
            self.stores
                .quota
                .update(cx, |store, cx| store.set_display_mode(mode, cx));
        }

        let change = if has_terminal_patch {
            StateChange::SETTINGS.union(StateChange::TERMINALS)
        } else {
            StateChange::SETTINGS
        };

        self.notify_if(!quota_only, change, cx);

        true
    }

    /// Convenience helper for patching one or more fields on `AppPreferencesPatch`.
    pub fn update_prefs(
        &mut self,
        mutate: impl FnOnce(&mut AppPreferencesPatch),
        cx: &mut Context<Self>,
    ) -> bool {
        let mut patch = AppPreferencesPatch::default();
        mutate(&mut patch);
        self.patch_preferences(patch, cx)
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.sel.nav.go_back() else {
            return false;
        };

        self.apply_nav_target(target, cx);

        true
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.sel.nav.go_forward() else {
            return false;
        };

        self.apply_nav_target(target, cx);

        true
    }

    pub fn toggle_quick_appearance(&mut self, cx: &mut Context<Self>) {
        let next = match self.resolved_appearance() {
            ThemeAppearance::Light => ThemePreference::Dark,
            ThemeAppearance::Dark => ThemePreference::Light,
        };

        self.update_prefs(|p| p.theme = Some(next), cx);
    }

    #[cfg(test)]
    pub fn toggle_locale(&mut self, cx: &mut Context<Self>) {
        let next = match self.resolved_locale() {
            ResolvedLocale::En => LocalePreference::ZhCn,
            ResolvedLocale::ZhCn => LocalePreference::En,
        };

        self.update_prefs(|p| p.locale = Some(next), cx);
    }

    pub fn step_font_sizes(&mut self, delta: f32, cx: &mut Context<Self>) -> bool {
        let next_chat = clamp_chat_font_size(f64::from(self.cfg.prefs.font_size + delta));
        let next_transcript =
            clamp_transcript_font_size(f64::from(self.cfg.prefs.transcript_font_size + delta));

        self.update_prefs(
            |p| {
                p.font_size = Some(next_chat);
                p.transcript_font_size = Some(next_transcript);
            },
            cx,
        )
    }

    pub fn reset_font_sizes(&mut self, cx: &mut Context<Self>) -> bool {
        self.update_prefs(
            |p| {
                p.font_size = Some(CHAT_FONT_SIZE_DEFAULT);
                p.transcript_font_size = Some(TRANSCRIPT_FONT_SIZE_DEFAULT);
            },
            cx,
        )
    }

    pub fn set_custom_themes(&mut self, themes: Vec<CustomThemeFile>, cx: &mut Context<Self>) {
        self.cfg.custom_themes = themes;
        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn apply_custom_theme_import(
        &mut self,
        imported: ThemeImportResult,
        cx: &mut Context<Self>,
    ) -> CustomThemeFile {
        self.set_custom_themes(imported.themes, cx);
        imported.theme
    }

    pub fn apply_custom_theme_delete(
        &mut self,
        theme_id: &ThemeId,
        outcome: ThemeDeleteResult,
        cx: &mut Context<Self>,
    ) -> bool {
        self.cfg.custom_themes = outcome.themes;
        let mut patch = AppPreferencesPatch::default();
        let fallback = ThemeId::from(DEFAULT_THEME_ID);

        if &self.cfg.prefs.light_theme_id == theme_id {
            self.cfg.prefs.light_theme_id = fallback.clone();
            patch.light_theme_id = Some(fallback.clone());
        }

        if &self.cfg.prefs.dark_theme_id == theme_id {
            self.cfg.prefs.dark_theme_id = fallback.clone();
            patch.dark_theme_id = Some(fallback);
        }

        if patch.light_theme_id.is_some() || patch.dark_theme_id.is_some() {
            self.persist_preferences(patch);
        }

        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);

        outcome.deleted
    }

    #[cfg(test)]
    pub fn import_custom_theme(
        &mut self,
        raw_json: &str,
        cx: &mut Context<Self>,
    ) -> Result<CustomThemeFile> {
        let imported = self.runtime.import_custom_theme(raw_json)?;
        Ok(self.apply_custom_theme_import(imported, cx))
    }

    #[cfg(test)]
    pub fn delete_custom_theme(
        &mut self,
        theme_id: &ThemeId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let outcome = self.runtime.delete_custom_theme(theme_id)?;
        Ok(self.apply_custom_theme_delete(theme_id, outcome, cx))
    }

    pub fn update_workspace(
        &mut self,
        mut updated: WorkspaceConfig,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        let trimmed_name = updated.name.trim().to_string();

        if trimmed_name.is_empty() {
            bail!("workspace name must not be empty");
        }

        updated.name = trimmed_name;
        let mut seen = HashSet::from([updated.root_path.clone()]);
        updated.additional_dirs = trim_non_empty(updated.additional_dirs)
            .into_iter()
            .filter(|dir| seen.insert(dir.clone()))
            .collect();

        let existing = self.workspaces.iter_mut().find(|ws| ws.id == updated.id);

        if let Some(current) = existing.as_deref() {
            updated.updated_at_ms = current.updated_at_ms;
            if *current == updated {
                return Ok(updated);
            }
        }

        updated.updated_at_ms = now_ms();
        self.runtime.upsert_workspace(&updated);

        if let Some(slot) = existing {
            *slot = updated.clone();
        } else {
            self.workspaces.push(updated.clone());
        }

        self.notify_changed(StateChange::SETTINGS.union(StateChange::FEED), cx);

        Ok(updated)
    }

    pub fn refresh_repo_script_trusts(&mut self, cx: &mut Context<Self>) {
        let bridge = self.runtime.clone();

        cx.spawn(async move |this, cx| {
            if let Ok(trusts) = bridge.list_repo_script_trusts().await {
                let _ = this.update(cx, |this, cx| {
                    if this.cfg.trusts != trusts {
                        this.cfg.trusts = trusts;
                        this.notify_changed(StateChange::SETTINGS, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn revoke_workspace_trust(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        self.runtime.delete_repo_script_trust(workspace_id);
        let before = self.cfg.trusts.len();
        self.cfg.trusts.retain(|r| &r.workspace_id != workspace_id);
        let revoked = self.cfg.trusts.len() != before;
        self.notify_if(revoked, StateChange::SETTINGS, cx);

        Ok(revoked)
    }

    fn commit_keybindings(&mut self, cx: &mut Context<Self>) {
        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.cfg.prefs.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });
        apply_keybindings(&self.cfg.prefs.keybindings, cx);
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn set_keybinding(
        &mut self,
        action_id: &str,
        spec: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let normalized = spec
            .as_deref()
            .map(normalize_shortcut_spec)
            .filter(|v| !v.is_empty());
        self.cfg
            .prefs
            .keybindings
            .insert(action_id.to_string(), normalized);
        self.commit_keybindings(cx);
    }

    pub fn reset_keybinding(&mut self, action_id: &str, cx: &mut Context<Self>) {
        if self.cfg.prefs.keybindings.remove(action_id).is_some() {
            self.commit_keybindings(cx);
        }
    }

    pub fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        if !self.cfg.prefs.keybindings.is_empty() {
            self.cfg.prefs.keybindings.clear();
            self.commit_keybindings(cx);
        }
    }

    pub fn save_mcp_server(
        &mut self,
        server: McpServerConfig,
        cx: &mut Context<Self>,
    ) -> Result<McpServerConfig> {
        let server = normalize_mcp_server(server)?;
        self.runtime.upsert_mcp_server(&server);

        if let Some(slot) = self.cfg.mcp_servers.iter_mut().find(|s| s.id == server.id) {
            *slot = server.clone();
        } else {
            self.cfg.mcp_servers.push(server.clone());
        }

        self.cfg.mcp_servers = sort_mcp_servers(&self.cfg.mcp_servers);
        self.notify_changed(StateChange::SETTINGS, cx);

        Ok(server)
    }

    pub fn toggle_mcp_server_enabled(
        &mut self,
        server_id: &McpServerId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(mut server) = self
            .cfg
            .mcp_servers
            .iter()
            .find(|e| &e.id == server_id)
            .cloned()
        else {
            bail!("MCP server not found");
        };

        if server.enabled != enabled {
            server.enabled = enabled;
            self.save_mcp_server(server, cx)?;
        }

        Ok(())
    }

    pub fn delete_mcp_server(
        &mut self,
        server_id: &McpServerId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        self.runtime.delete_mcp_server(server_id);
        let before = self.cfg.mcp_servers.len();
        self.cfg.mcp_servers.retain(|e| &e.id != server_id);
        self.notify_changed(StateChange::SETTINGS, cx);

        Ok(self.cfg.mcp_servers.len() != before)
    }

    pub fn import_mcp_servers(
        &mut self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
        cx: &mut Context<Self>,
    ) -> Task<Result<McpImportReport>> {
        let bridge = self.runtime.clone();

        cx.spawn(async move |this, cx| {
            let report = bridge.import_mcp_servers(incoming, strategy).await?;
            this.update(cx, |this, cx| {
                this.cfg.mcp_servers = report.servers.clone();
                this.notify_changed(StateChange::SETTINGS, cx);
                Ok(report)
            })?
        })
    }

    fn upsert_provider_in_memory(&mut self, saved: &ProviderConfig) {
        if let Some(slot) = self.cfg.providers.iter_mut().find(|e| e.id == saved.id) {
            *slot = saved.clone();
        } else {
            self.cfg.providers.push(saved.clone());
        }
    }

    fn sort_providers(&mut self) {
        self.cfg.providers.sort_by(|l, r| {
            l.sort_order
                .cmp(&r.sort_order)
                .then_with(|| l.id.as_str().cmp(r.id.as_str()))
        });
    }

    fn ensure_another_provider_enabled(&self, excluded_id: &ProviderId) -> Result<()> {
        if self
            .cfg
            .providers
            .iter()
            .any(|e| &e.id != excluded_id && e.enabled)
        {
            Ok(())
        } else {
            bail!("at least one provider must remain enabled")
        }
    }

    pub(super) fn bump_providers_and_sync_quota(
        &mut self,
        clear_quota: Option<&ProviderId>,
        cx: &mut Context<Self>,
    ) {
        bump(&mut self.revs.providers);
        self.ensure_valid_default_provider();
        self.stores.quota.update(cx, |store, cx| {
            store.on_providers_changed(clear_quota, true, cx)
        });
    }

    pub fn set_default_provider_id(
        &mut self,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(provider) = self.provider_by_id(&provider_id) else {
            bail!("provider not found");
        };

        if !provider.enabled {
            bail!("enable the provider before setting it as default");
        }

        if self.cfg.prefs.default_provider_id == provider_id {
            return Ok(());
        }

        self.cfg.prefs.default_provider_id = provider_id.clone();
        self.persist_preferences(AppPreferencesPatch {
            default_provider_id: Some(provider_id),
            ..AppPreferencesPatch::default()
        });
        self.notify_changed(StateChange::SETTINGS, cx);

        Ok(())
    }

    pub fn save_provider(
        &mut self,
        mut provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) -> Task<Result<ProviderConfig>> {
        let trimmed_name = provider.name.trim().to_string();

        if trimmed_name.is_empty() {
            return Task::ready(Err(anyhow!("provider name must not be empty")));
        }

        provider.name = trimmed_name;

        let was_enabled = self.provider_by_id(&provider.id).is_some_and(|e| e.enabled);

        if was_enabled
            && !provider.enabled
            && let Err(err) = self.ensure_another_provider_enabled(&provider.id)
        {
            return Task::ready(Err(err));
        }

        let save_fut = self.runtime.save_provider(provider, cx);

        cx.spawn(async move |this, cx| {
            let saved = save_fut.await?;

            this.update(cx, |this, cx| {
                this.upsert_provider_in_memory(&saved);
                this.sort_providers();
                let clear_quota = (!is_subscription_quota_provider(&saved)).then_some(&saved.id);
                this.bump_providers_and_sync_quota(clear_quota, cx);
                this.notify_changed(StateChange::SETTINGS, cx);

                Ok(saved)
            })?
        })
    }

    pub fn set_provider_enabled(
        &mut self,
        provider_id: &ProviderId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<ProviderConfig>> {
        let Some(mut provider) = self.provider_by_id(provider_id).cloned() else {
            return Task::ready(Err(anyhow!("provider not found")));
        };

        if provider.enabled == enabled {
            return Task::ready(Ok(provider));
        }

        provider.enabled = enabled;

        self.save_provider(provider, cx)
    }

    /// Saves multiple provider additions/updates and an optional default provider selection in
    /// one background DB pass and one `AppState` settings notification.
    pub fn apply_provider_batch(
        &mut self,
        mut providers: Vec<ProviderConfig>,
        default_provider_id: Option<ProviderId>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<ProviderConfig>>> {
        for provider in &mut providers {
            let trimmed_name = provider.name.trim().to_string();

            if trimmed_name.is_empty() {
                return Task::ready(Err(anyhow!("provider name must not be empty")));
            }

            provider.name = trimmed_name;
        }

        let mut simulated_enabled: HashMap<ProviderId, bool> = self
            .cfg
            .providers
            .iter()
            .map(|e| (e.id.clone(), e.enabled))
            .collect();

        for provider in &providers {
            simulated_enabled.insert(provider.id.clone(), provider.enabled);
        }

        if !simulated_enabled.values().any(|&enabled| enabled) {
            return Task::ready(Err(anyhow!("at least one provider must remain enabled")));
        }

        if providers.is_empty() {
            if let Some(default_id) = default_provider_id {
                let _ = self.set_default_provider_id(default_id, cx);
            }
            return Task::ready(Ok(Vec::new()));
        }

        let save_fut = self.runtime.save_providers_batch(providers, cx);

        cx.spawn(async move |this, cx| {
            let saved_batch = save_fut.await?;

            this.update(cx, |this, cx| {
                for saved in &saved_batch {
                    this.upsert_provider_in_memory(saved);

                    if !is_subscription_quota_provider(saved) {
                        this.stores.quota.update(cx, |s, cx| {
                            s.on_providers_changed(Some(&saved.id), false, cx)
                        });
                    }
                }

                this.sort_providers();

                if let Some(default_id) = default_provider_id
                    && this.provider_by_id(&default_id).is_some_and(|p| p.enabled)
                    && this.cfg.prefs.default_provider_id != default_id
                {
                    this.cfg.prefs.default_provider_id = default_id.clone();
                    this.persist_preferences(AppPreferencesPatch {
                        default_provider_id: Some(default_id),
                        ..AppPreferencesPatch::default()
                    });
                }

                this.bump_providers_and_sync_quota(None, cx);
                this.notify_changed(StateChange::SETTINGS, cx);

                Ok(saved_batch)
            })?
        })
    }

    pub fn delete_provider(
        &mut self,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(target) = self.provider_by_id(provider_id).cloned() else {
            bail!("provider not found");
        };

        if target.is_builtin {
            bail!("built-in providers cannot be deleted");
        }

        if target.enabled {
            self.ensure_another_provider_enabled(provider_id)?;
        }

        self.runtime.delete_provider(provider_id, cx);
        self.cfg.providers.retain(|e| &e.id != provider_id);
        self.cfg.model_caches.remove(provider_id);
        self.stores
            .health
            .update(cx, |s, cx| s.remove_provider(provider_id, cx));
        self.bump_providers_and_sync_quota(Some(provider_id), cx);
        self.notify_changed(StateChange::SETTINGS, cx);

        Ok(())
    }

    pub fn reset_builtin_provider(
        &mut self,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<ProviderConfig> {
        let sort_order = self.provider_by_id(provider_id).map(|e| e.sort_order);
        let restored = self
            .runtime
            .reset_builtin_provider(provider_id, sort_order, cx)?;

        self.upsert_provider_in_memory(&restored);
        self.stores
            .health
            .update(cx, |s, cx| s.clear_notice(provider_id, cx));
        self.bump_providers_and_sync_quota(Some(provider_id), cx);
        self.notify_changed(StateChange::SETTINGS, cx);

        Ok(restored)
    }

    pub fn set_global_env(
        &mut self,
        env: Vec<ProviderEnvVar>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<ProviderEnvVar>>> {
        let save_fut = self.runtime.set_global_env(env, cx);

        cx.spawn(async move |this, cx| {
            let saved = save_fut.await?;
            this.update(cx, |this, cx| {
                this.cfg.global_env = saved.clone();
                this.notify_changed(StateChange::SETTINGS, cx);
                Ok(saved)
            })?
        })
    }

    fn cache_discovered_models(
        &mut self,
        provider_id: &ProviderId,
        models: Vec<DiscoveredProviderModel>,
    ) -> bool {
        if models.is_empty() || self.cfg.model_caches.get(provider_id) == Some(&models) {
            return false;
        }

        self.cfg.model_caches.insert(provider_id.clone(), models);

        true
    }

    fn apply_discovered_models_from_status(&mut self, snapshot: &ProviderStatusSnapshot) -> bool {
        snapshot
            .discovered_models
            .as_ref()
            .is_some_and(|m| self.cache_discovered_models(&snapshot.provider_id, m.clone()))
    }

    fn notify_provider_models_changed(&mut self, cx: &mut Context<Self>) {
        bump(&mut self.revs.providers);
        self.stores
            .quota
            .update(cx, |s, cx| s.on_providers_changed(None, true, cx));
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn apply_provider_status(
        &mut self,
        snapshot: ProviderStatusSnapshot,
        cx: &mut Context<Self>,
    ) {
        let models_changed = self.apply_discovered_models_from_status(&snapshot);
        self.stores
            .health
            .update(cx, |s, cx| s.apply_status(snapshot, cx));

        if models_changed {
            self.notify_provider_models_changed(cx);
        }
    }

    pub fn apply_provider_statuses(
        &mut self,
        snapshots: Vec<ProviderStatusSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if snapshots.is_empty() {
            return;
        }

        let mut models_changed = false;

        for snapshot in &snapshots {
            models_changed |= self.apply_discovered_models_from_status(snapshot);
        }

        self.stores
            .health
            .update(cx, |s, cx| s.apply_statuses(snapshots, cx));

        if models_changed {
            self.notify_provider_models_changed(cx);
        }
    }

    pub fn set_provider_models_refreshing(
        &mut self,
        provider_id: ProviderId,
        refreshing: bool,
        cx: &mut Context<Self>,
    ) {
        self.stores.health.update(cx, |s, cx| {
            s.set_models_refreshing(provider_id, refreshing, cx)
        });
    }

    pub fn set_provider_discovered_models(
        &mut self,
        provider_id: ProviderId,
        models: Vec<DiscoveredProviderModel>,
        cx: &mut Context<Self>,
    ) {
        if self.cache_discovered_models(&provider_id, models) {
            bump(&mut self.revs.providers);
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    pub fn set_provider_model_notice(
        &mut self,
        provider_id: ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) {
        self.stores
            .health
            .update(cx, |s, cx| s.set_model_notice(provider_id, notice, cx));
    }

    /// Atomically settles a provider model refresh, updating refreshing state, discovered
    /// models, and discovery notices with isolated notifications per domain.
    pub fn complete_provider_models_refresh(
        &mut self,
        provider_id: ProviderId,
        models: Option<Vec<DiscoveredProviderModel>>,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) {
        let models_changed = models.is_some_and(|m| self.cache_discovered_models(&provider_id, m));
        self.stores.health.update(cx, |s, cx| {
            s.complete_models_refresh(&provider_id, notice, cx)
        });

        if models_changed {
            bump(&mut self.revs.providers);
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    pub(super) fn ensure_valid_default_provider(&mut self) {
        let current_valid = self
            .cfg
            .providers
            .iter()
            .any(|e| e.enabled && e.id == self.cfg.prefs.default_provider_id);

        if current_valid {
            return;
        }

        if let Some(replacement) = self
            .cfg
            .providers
            .iter()
            .find(|e| e.enabled)
            .map(|e| e.id.clone())
        {
            self.cfg.prefs.default_provider_id = replacement.clone();
            self.persist_preferences(AppPreferencesPatch {
                default_provider_id: Some(replacement),
                ..AppPreferencesPatch::default()
            });
        }
    }

    pub fn toggle_status_bar_item(&mut self, id: StatusBarItemId, cx: &mut Context<Self>) {
        let mut items = normalize_status_bar_items(&self.cfg.prefs.status_bar_items);

        if let Some(entry) = items.iter_mut().find(|e| e.id == id) {
            entry.visible = !entry.visible;
        }

        self.update_prefs(|p| p.status_bar_items = Some(items), cx);
    }

    pub fn refresh_provider_quotas(
        &mut self,
        provider_id: Option<ProviderId>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let providers = self.cfg.providers.clone();
        self.stores
            .quota
            .update(cx, |s, cx| s.refresh(provider_id, force, &providers, cx));
    }

    pub fn refresh_token_usage(
        &mut self,
        options: RefreshTokenUsageOptions,
        cx: &mut Context<Self>,
    ) {
        self.stores.usage.update(cx, |s, cx| s.refresh(options, cx));
    }
}
