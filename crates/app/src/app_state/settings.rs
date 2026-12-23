//! Preferences, appearance, themes, workspaces, trusts, keybindings, MCP servers, and providers mutations.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use gpui::{Context, Task};
use nmd_base::FieldPatch;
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
use nmd_protocol::quota::{ProviderQuotaSnapshot, QuotaDisplayMode};
use nmd_protocol::remote::MobilePushQuietHoursPatch;
use nmd_protocol::state::{
    CHAT_FONT_SIZE_DEFAULT, ChatWidthPreference, FrameRateLimit, TRANSCRIPT_FONT_SIZE_DEFAULT,
    UpdateChannel, normalize_font_family_preference,
};
use nmd_protocol::theme::ThemeAppearance;
use nmd_protocol::token_usage::TokenUsageSnapshot;
use nmd_storage::mcp::{
    McpManagedLaunch, McpServerConfig, McpServerScope, McpSharedIdleShutdown, McpTransportConfig,
};
use nmd_storage::preferences::{
    AppPreferencesPatch, BusySubmitBehavior, FontAntialiasing, LocalePreference, SendShortcut,
    StatusBarItemConfig, StatusBarItemId, ThemePreference, clamp_chat_font_size,
    clamp_transcript_font_size, normalize_status_bar_items,
};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::WorkspaceConfig;
use nmd_storage::theme::{CustomThemeFile, DEFAULT_THEME_ID, DiffPalettePreference};
use nmd_storage::theme_store::{ThemeDeleteResult, ThemeImportResult};
use nmd_ui::ThemeContrast;
use uuid::Uuid;

use super::theme_locale::contrast_to_preference;
use super::{AppState, ProviderModelNotice, StateChange};
use crate::app_runtime::now_ms;
use crate::shortcuts::{apply_keybindings, normalize_shortcut_spec};

macro_rules! pref_setter {
    ($vis:vis fn $name:ident($arg:ident: $ty:ty) -> $field:ident $(, after: $after:expr)? ) => {
        $vis fn $name(&mut self, $arg: $ty, cx: &mut Context<Self>) {
            if self.preferences.$field == $arg {
                return;
            }
            self.preferences.$field = $arg;
            self.persist_preferences(AppPreferencesPatch {
                $field: Some($arg),
                ..AppPreferencesPatch::default()
            });
            $( ($after)(self, cx); )?
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    };
    (clone $vis:vis fn $name:ident($arg:ident: $ty:ty) -> $field:ident $(, after: $after:expr)? ) => {
        $vis fn $name(&mut self, $arg: $ty, cx: &mut Context<Self>) {
            if self.preferences.$field == $arg {
                return;
            }
            self.preferences.$field = $arg.clone();
            self.persist_preferences(AppPreferencesPatch {
                $field: Some($arg),
                ..AppPreferencesPatch::default()
            });
            $( ($after)(self, cx); )?
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    };
    (font_family $vis:vis fn $name:ident -> $field:ident) => {
        $vis fn $name(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
            let normalized = normalize_font_family_preference(family);
            if self.preferences.$field == normalized {
                return;
            }
            self.preferences.$field = normalized.clone();
            self.persist_preferences(AppPreferencesPatch {
                $field: FieldPatch::from_option(normalized),
                ..AppPreferencesPatch::default()
            });
            self.apply_theme(cx);
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    };
    (font_size $vis:vis fn $name:ident -> $field:ident, clamp: $clamp:path) => {
        $vis fn $name(&mut self, size: f32, cx: &mut Context<Self>) {
            let clamped = $clamp(f64::from(size));
            if (self.preferences.$field - clamped).abs() < f32::EPSILON {
                return;
            }
            self.preferences.$field = clamped;
            self.persist_preferences(AppPreferencesPatch {
                $field: Some(clamped),
                ..AppPreferencesPatch::default()
            });
            self.apply_theme(cx);
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    };
}

impl AppState {
    pref_setter!(pub fn set_confirm_before_close_tab(enabled: bool) -> confirm_before_close_tab);

    pref_setter!(pub fn set_confirm_before_close_window(enabled: bool) -> confirm_before_close_window);

    pref_setter!(pub fn set_auto_check_updates(enabled: bool) -> auto_check_updates);

    pref_setter!(pub fn set_update_channel(channel: UpdateChannel) -> update_channel);

    pub fn go_back(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.nav_history.go_back() else {
            return false;
        };

        self.apply_nav_target(target, cx);

        true
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.nav_history.go_forward() else {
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

        self.set_theme_preference(next, cx);
    }

    pref_setter!(pub fn set_theme_preference(preference: ThemePreference) -> theme, after: Self::apply_theme);

    pub fn set_contrast(&mut self, contrast: ThemeContrast, cx: &mut Context<Self>) {
        if self.contrast == contrast {
            return;
        }

        let pref = contrast_to_preference(contrast);

        self.contrast = contrast;
        self.preferences.theme_contrast = pref;

        self.persist_preferences(AppPreferencesPatch {
            theme_contrast: Some(pref),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn set_accent_color(&mut self, accent: Option<&str>, cx: &mut Context<Self>) {
        let next = accent.map(str::to_string);

        if self.preferences.accent_color == next {
            return;
        }

        self.preferences.accent_color = next.clone();

        self.persist_preferences(AppPreferencesPatch {
            accent_color: FieldPatch::from_option(next),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pref_setter!(pub fn set_diff_palette(palette: DiffPalettePreference) -> diff_palette, after: Self::apply_theme);

    pref_setter!(pub fn set_locale_preference(locale: LocalePreference) -> locale, after: Self::apply_locale);

    #[cfg(test)]
    pub fn toggle_locale(&mut self, cx: &mut Context<Self>) {
        let next = match self.resolved_locale() {
            ResolvedLocale::En => LocalePreference::ZhCn,
            ResolvedLocale::ZhCn => LocalePreference::En,
        };

        self.set_locale_preference(next, cx);
    }

    pref_setter!(pub fn set_send_shortcut(shortcut: SendShortcut) -> send_shortcut);

    pref_setter!(pub fn set_busy_submit_behavior(behavior: BusySubmitBehavior) -> busy_submit_behavior);

    pref_setter!(pub fn set_merge_provider_skills_in_slash(enabled: bool) -> merge_provider_skills_in_slash);

    pref_setter!(pub fn set_notify_on_turn_complete(enabled: bool) -> notify_on_turn_complete);

    pref_setter!(pub fn set_notify_on_approval(enabled: bool) -> notify_on_approval);

    pref_setter!(pub fn set_notify_show_output_preview(enabled: bool) -> notify_show_output_preview);

    pref_setter!(pub fn set_notify_mobile_push(enabled: bool) -> notify_mobile_push);

    pub fn patch_notify_mobile_push_quiet_hours(
        &mut self,
        patch: MobilePushQuietHoursPatch,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.preferences.notify_mobile_push_quiet_hours;

        next.apply_patch(patch);

        if next == self.preferences.notify_mobile_push_quiet_hours {
            return;
        }

        self.preferences.notify_mobile_push_quiet_hours = next;

        self.persist_preferences(AppPreferencesPatch {
            notify_mobile_push_quiet_hours: Some(patch),
            ..AppPreferencesPatch::default()
        });

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pref_setter!(pub fn set_auto_pre_trust_workspaces(enabled: bool) -> auto_pre_trust_workspaces);

    pref_setter!(pub fn set_auto_load_external_images(enabled: bool) -> auto_load_external_images);

    pub fn set_monitor_external_session_changes(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.monitor_external_session_changes == enabled {
            return;
        }

        self.preferences.monitor_external_session_changes = enabled;

        if !enabled {
            self.external_sync_statuses.clear();

            for chat in &mut self.chats {
                chat.has_external_update = false;
            }
        }

        self.persist_preferences(AppPreferencesPatch {
            monitor_external_session_changes: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pref_setter!(pub fn set_reduce_motion(enabled: bool) -> reduce_motion, after: |this: &mut Self, cx: &mut Context<Self>| {
        cx.set_reduce_motion(this.preferences.reduce_motion);
        this.apply_theme(cx);
    });

    pref_setter!(clone pub fn set_light_theme_id(theme_id: ThemeId) -> light_theme_id, after: Self::apply_theme);

    pref_setter!(clone pub fn set_dark_theme_id(theme_id: ThemeId) -> dark_theme_id, after: Self::apply_theme);

    pref_setter!(font_size pub fn set_chat_font_size -> font_size, clamp: clamp_chat_font_size);

    pref_setter!(font_size pub fn set_transcript_font_size -> transcript_font_size, clamp: clamp_transcript_font_size);

    pub fn step_font_sizes(&mut self, delta: f32, cx: &mut Context<Self>) -> bool {
        let next_chat = clamp_chat_font_size(f64::from(self.preferences.font_size + delta));

        let next_transcript =
            clamp_transcript_font_size(f64::from(self.preferences.transcript_font_size + delta));

        self.apply_font_size_pair(next_chat, next_transcript, cx)
    }

    pub fn reset_font_sizes(&mut self, cx: &mut Context<Self>) -> bool {
        self.apply_font_size_pair(CHAT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_DEFAULT, cx)
    }

    fn apply_font_size_pair(
        &mut self,
        next_chat: f32,
        next_transcript: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        let chat_changed = (self.preferences.font_size - next_chat).abs() >= f32::EPSILON;

        let transcript_changed =
            (self.preferences.transcript_font_size - next_transcript).abs() >= f32::EPSILON;

        if !chat_changed && !transcript_changed {
            return false;
        }

        self.preferences.font_size = next_chat;
        self.preferences.transcript_font_size = next_transcript;

        self.persist_preferences(AppPreferencesPatch {
            font_size: chat_changed.then_some(next_chat),
            transcript_font_size: transcript_changed.then_some(next_transcript),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);

        true
    }

    pref_setter!(font_family pub fn set_ui_font_family -> ui_font_family);

    pref_setter!(font_family pub fn set_mono_font_family -> mono_font_family);

    pref_setter!(pub fn set_font_antialiasing(mode: FontAntialiasing) -> font_antialiasing, after: |this: &mut Self, cx: &mut Context<Self>| {
        this.apply_theme(cx);
        cx.refresh_windows();
    });

    pref_setter!(font_family pub fn set_chat_font_family -> chat_font_family);

    pub fn set_code_theme(&mut self, code_theme: &str, cx: &mut Context<Self>) {
        let trimmed = code_theme.trim();

        let next = if trimmed.is_empty() {
            "follow-theme".to_string()
        } else {
            trimmed.to_string()
        };

        if self.preferences.code_theme == next {
            return;
        }

        self.preferences.code_theme = next.clone();

        self.persist_preferences(AppPreferencesPatch {
            code_theme: Some(next),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn set_custom_themes(&mut self, themes: Vec<CustomThemeFile>, cx: &mut Context<Self>) {
        self.custom_themes = themes;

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
        self.custom_themes = outcome.themes;

        let mut patch = AppPreferencesPatch::default();
        let mut changed_selected = false;

        if &self.preferences.light_theme_id == theme_id {
            let fallback = ThemeId::from(DEFAULT_THEME_ID);

            self.preferences.light_theme_id = fallback.clone();
            patch.light_theme_id = Some(fallback);
            changed_selected = true;
        }

        if &self.preferences.dark_theme_id == theme_id {
            let fallback = ThemeId::from(DEFAULT_THEME_ID);

            self.preferences.dark_theme_id = fallback.clone();
            patch.dark_theme_id = Some(fallback);
            changed_selected = true;
        }

        if changed_selected {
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

        let mut deduped_dirs = Vec::new();
        let mut seen = HashSet::new();

        seen.insert(updated.root_path.clone());

        for raw in updated.additional_dirs {
            let trimmed = raw.trim().to_string();

            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                deduped_dirs.push(trimmed);
            }
        }

        updated.additional_dirs = deduped_dirs;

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
                    if this.repo_script_trusts == trusts {
                        return;
                    }

                    this.repo_script_trusts = trusts;

                    this.notify_changed(StateChange::SETTINGS, cx);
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

        let before = self.repo_script_trusts.len();

        self.repo_script_trusts
            .retain(|record| &record.workspace_id != workspace_id);

        let revoked = self.repo_script_trusts.len() != before;

        if revoked {
            self.notify_changed(StateChange::SETTINGS, cx);
        }

        Ok(revoked)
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
            .filter(|value| !value.is_empty());

        self.preferences
            .keybindings
            .insert(action_id.to_string(), normalized);

        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.preferences.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });

        apply_keybindings(&self.preferences.keybindings, cx);

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn reset_keybinding(&mut self, action_id: &str, cx: &mut Context<Self>) {
        if self.preferences.keybindings.remove(action_id).is_none() {
            return;
        }

        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.preferences.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });

        apply_keybindings(&self.preferences.keybindings, cx);

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        if self.preferences.keybindings.is_empty() {
            return;
        }

        self.preferences.keybindings.clear();

        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.preferences.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });

        apply_keybindings(&self.preferences.keybindings, cx);

        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pref_setter!(pub fn set_mcp_shared_idle_shutdown(policy: McpSharedIdleShutdown) -> mcp_shared_idle_shutdown, after: |this: &mut Self, _: &mut Context<Self>| {
        this.runtime
            .set_mcp_shared_idle_shutdown(this.preferences.mcp_shared_idle_shutdown);
    });

    pub fn save_mcp_server(
        &mut self,
        mut server: McpServerConfig,
        cx: &mut Context<Self>,
    ) -> Result<McpServerConfig> {
        let trimmed_name = server.name.trim().to_string();

        if trimmed_name.is_empty() {
            bail!("MCP server name must not be empty");
        }

        server.name = trimmed_name;

        if server.scope == McpServerScope::Global {
            server.workspace_id = None;
        } else if server.workspace_id.is_none() {
            bail!("workspace scope requires selecting a workspace");
        }

        let normalize_launch =
            |launch: Option<McpManagedLaunch>| -> Result<Option<McpManagedLaunch>> {
                let Some(launch) = launch else {
                    return Ok(None);
                };

                let trimmed_cmd = launch.command.trim().to_string();

                if trimmed_cmd.is_empty() {
                    bail!("Managed HTTP/SSE MCP server requires a launch command");
                }

                Ok(Some(McpManagedLaunch {
                    command: trimmed_cmd,
                    args: launch
                        .args
                        .into_iter()
                        .map(|arg| arg.trim().to_string())
                        .filter(|arg| !arg.is_empty())
                        .collect(),
                    env: normalize_mcp_key_value_entries(&launch.env),
                }))
            };

        server.transport = match server.transport {
            McpTransportConfig::Stdio {
                command,
                args,
                env,
                share_via_http,
            } => {
                let trimmed_cmd = command.trim().to_string();

                if trimmed_cmd.is_empty() {
                    bail!("Stdio MCP server requires a command");
                }

                McpTransportConfig::Stdio {
                    command: trimmed_cmd,
                    args: args
                        .into_iter()
                        .map(|arg| arg.trim().to_string())
                        .filter(|arg| !arg.is_empty())
                        .collect(),
                    env: normalize_mcp_key_value_entries(&env),
                    share_via_http,
                }
            }
            McpTransportConfig::Http {
                url,
                headers,
                launch,
            } => McpTransportConfig::Http {
                url: validate_mcp_http_url(&url).map_err(|err| anyhow!(err.user_message()))?,
                headers: normalize_mcp_key_value_entries(&headers),
                launch: normalize_launch(launch)?,
            },
            McpTransportConfig::Sse {
                url,
                headers,
                launch,
            } => McpTransportConfig::Sse {
                url: validate_mcp_http_url(&url).map_err(|err| anyhow!(err.user_message()))?,
                headers: normalize_mcp_key_value_entries(&headers),
                launch: normalize_launch(launch)?,
            },
        };

        if server.id.as_str().trim().is_empty() {
            server.id = McpServerId::from(format!("mcp-{}", Uuid::new_v4()));
        }

        server.updated_at_ms = now_ms();

        self.runtime.upsert_mcp_server(&server);

        if let Some(slot) = self
            .mcp_servers
            .iter_mut()
            .find(|existing| existing.id == server.id)
        {
            *slot = server.clone();
        } else {
            self.mcp_servers.push(server.clone());
        }

        self.mcp_servers = sort_mcp_servers(&self.mcp_servers);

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
            .mcp_servers
            .iter()
            .find(|entry| &entry.id == server_id)
            .cloned()
        else {
            bail!("MCP server not found");
        };

        if server.enabled == enabled {
            return Ok(());
        }

        server.enabled = enabled;

        self.save_mcp_server(server, cx)?;

        Ok(())
    }

    pub fn delete_mcp_server(
        &mut self,
        server_id: &McpServerId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        self.runtime.delete_mcp_server(server_id);

        let before = self.mcp_servers.len();

        self.mcp_servers.retain(|entry| &entry.id != server_id);

        let deleted = self.mcp_servers.len() != before;

        self.notify_changed(StateChange::SETTINGS, cx);

        Ok(deleted)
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
                this.mcp_servers = report.servers.clone();

                this.notify_changed(StateChange::SETTINGS, cx);

                Ok(report)
            })?
        })
    }

    pref_setter!(pub fn set_frame_rate_limit(limit: FrameRateLimit) -> frame_rate_limit, after: |this: &mut Self, _: &mut Context<Self>| {
        this.sync_stream_coalesce();
    });

    pref_setter!(pub fn set_chat_width(width: ChatWidthPreference) -> chat_width);

    pub fn set_status_bar_items(
        &mut self,
        items: Vec<StatusBarItemConfig>,
        cx: &mut Context<Self>,
    ) {
        let normalized = normalize_status_bar_items(&items);

        if self.preferences.status_bar_items == normalized {
            return;
        }

        self.preferences.status_bar_items = normalized.clone();

        self.persist_preferences(AppPreferencesPatch {
            status_bar_items: Some(normalized),
            ..AppPreferencesPatch::default()
        });

        self.notify_changed(StateChange::SETTINGS, cx);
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

        if self.preferences.default_provider_id == provider_id {
            return Ok(());
        }

        self.preferences.default_provider_id = provider_id.clone();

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

        let was_enabled = self
            .providers
            .iter()
            .find(|entry| entry.id == provider.id)
            .is_some_and(|entry| entry.enabled);

        if was_enabled && !provider.enabled {
            let remaining_enabled = self
                .providers
                .iter()
                .filter(|entry| entry.id != provider.id && entry.enabled)
                .count();

            if remaining_enabled == 0 {
                return Task::ready(Err(anyhow!("at least one provider must remain enabled")));
            }
        }

        let save_fut = self.runtime.save_provider(provider, cx);

        cx.spawn(async move |this, cx| {
            let saved = save_fut.await?;

            this.update(cx, |this, cx| {
                if let Some(slot) = this.providers.iter_mut().find(|entry| entry.id == saved.id) {
                    *slot = saved.clone();
                } else {
                    this.providers.push(saved.clone());
                }

                this.providers.sort_by(|left, right| {
                    left.sort_order
                        .cmp(&right.sort_order)
                        .then_with(|| left.id.as_str().cmp(right.id.as_str()))
                });

                if !is_subscription_quota_provider(&saved) {
                    this.provider_quotas.remove(&saved.id);
                    this.in_flight_quota_providers.remove(&saved.id);
                }

                this.providers_revision = this.providers_revision.wrapping_add(1);

                this.ensure_valid_default_provider();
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

        // Verify that applying this batch leaves at least one enabled provider.
        let mut simulated_enabled: HashMap<ProviderId, bool> = self
            .providers
            .iter()
            .map(|entry| (entry.id.clone(), entry.enabled))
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
                    if let Some(slot) = this.providers.iter_mut().find(|entry| entry.id == saved.id)
                    {
                        *slot = saved.clone();
                    } else {
                        this.providers.push(saved.clone());
                    }

                    if !is_subscription_quota_provider(saved) {
                        this.provider_quotas.remove(&saved.id);
                        this.in_flight_quota_providers.remove(&saved.id);
                    }
                }

                this.providers.sort_by(|left, right| {
                    left.sort_order
                        .cmp(&right.sort_order)
                        .then_with(|| left.id.as_str().cmp(right.id.as_str()))
                });

                this.providers_revision = this.providers_revision.wrapping_add(1);

                if let Some(default_id) = default_provider_id
                    && this
                        .provider_by_id(&default_id)
                        .is_some_and(|provider| provider.enabled)
                    && this.preferences.default_provider_id != default_id
                {
                    this.preferences.default_provider_id = default_id.clone();

                    this.persist_preferences(AppPreferencesPatch {
                        default_provider_id: Some(default_id),
                        ..AppPreferencesPatch::default()
                    });
                }

                this.ensure_valid_default_provider();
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
            let remaining_enabled = self
                .providers
                .iter()
                .filter(|entry| &entry.id != provider_id && entry.enabled)
                .count();

            if remaining_enabled == 0 {
                bail!("at least one provider must remain enabled");
            }
        }

        self.runtime.delete_provider(provider_id, cx);

        self.providers.retain(|entry| &entry.id != provider_id);
        self.provider_statuses.remove(provider_id);
        self.provider_model_caches.remove(provider_id);

        let notice_removed = self.provider_model_notices.remove(provider_id).is_some();

        self.refreshing_model_providers.remove(provider_id);
        self.provider_quotas.remove(provider_id);
        self.in_flight_quota_providers.remove(provider_id);

        self.providers_revision = self.providers_revision.wrapping_add(1);

        self.ensure_valid_default_provider();

        let change = if notice_removed {
            StateChange::SETTINGS.union(StateChange::PROVIDER_MODEL_NOTICES)
        } else {
            StateChange::SETTINGS
        };

        self.notify_changed(change, cx);

        Ok(())
    }

    pub fn reset_builtin_provider(
        &mut self,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<ProviderConfig> {
        let existing_sort_order = self
            .provider_by_id(provider_id)
            .map(|entry| entry.sort_order);

        let restored = self
            .runtime
            .reset_builtin_provider(provider_id, existing_sort_order, cx)?;

        if let Some(slot) = self
            .providers
            .iter_mut()
            .find(|entry| entry.id == restored.id)
        {
            *slot = restored.clone();
        } else {
            self.providers.push(restored.clone());
        }

        let notice_removed = self.provider_model_notices.remove(provider_id).is_some();

        self.provider_quotas.remove(provider_id);
        self.in_flight_quota_providers.remove(provider_id);

        self.providers_revision = self.providers_revision.wrapping_add(1);

        self.ensure_valid_default_provider();

        let change = if notice_removed {
            StateChange::SETTINGS.union(StateChange::PROVIDER_MODEL_NOTICES)
        } else {
            StateChange::SETTINGS
        };

        self.notify_changed(change, cx);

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
                this.global_env = saved.clone();

                this.notify_changed(StateChange::SETTINGS, cx);

                Ok(saved)
            })?
        })
    }

    fn apply_provider_status_inner(&mut self, snapshot: ProviderStatusSnapshot) -> (bool, bool) {
        let mut models_changed = false;

        if let Some(models) = &snapshot.discovered_models
            && !models.is_empty()
            && self.provider_model_caches.get(&snapshot.provider_id) != Some(models)
        {
            self.provider_model_caches
                .insert(snapshot.provider_id.clone(), models.clone());

            models_changed = true;
        }

        let next_checked = Some(
            self.providers_last_checked_ms
                .map_or(snapshot.checked_at_ms, |prev| {
                    prev.max(snapshot.checked_at_ms)
                }),
        );

        let checked_changed = self.providers_last_checked_ms != next_checked;

        self.providers_last_checked_ms = next_checked;

        let status_changed = self.provider_statuses.get(&snapshot.provider_id) != Some(&snapshot);

        if status_changed {
            self.provider_statuses
                .insert(snapshot.provider_id.clone(), snapshot);
        }

        (models_changed, status_changed || checked_changed)
    }

    fn emit_provider_status_update(
        &mut self,
        models_changed: bool,
        status_changed: bool,
        cx: &mut Context<Self>,
    ) {
        if models_changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);
        }

        let change = match (models_changed, status_changed) {
            (true, true) => StateChange::SETTINGS.union(StateChange::PROVIDER_STATUS),
            (true, false) => StateChange::SETTINGS,
            (false, true) => StateChange::PROVIDER_STATUS,
            (false, false) => return,
        };

        self.notify_changed(change, cx);
    }

    pub fn apply_provider_status(
        &mut self,
        snapshot: ProviderStatusSnapshot,
        cx: &mut Context<Self>,
    ) {
        let (models_changed, status_changed) = self.apply_provider_status_inner(snapshot);

        self.emit_provider_status_update(models_changed, status_changed, cx);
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
        let mut status_changed = false;

        for snapshot in snapshots {
            let (entry_models, entry_status) = self.apply_provider_status_inner(snapshot);

            models_changed |= entry_models;
            status_changed |= entry_status;
        }

        self.emit_provider_status_update(models_changed, status_changed, cx);
    }

    pub fn set_provider_models_refreshing(
        &mut self,
        provider_id: ProviderId,
        refreshing: bool,
        cx: &mut Context<Self>,
    ) {
        let changed = if refreshing {
            self.refreshing_model_providers.insert(provider_id)
        } else {
            self.refreshing_model_providers.remove(&provider_id)
        };

        if changed {
            self.notify_changed(StateChange::PROVIDER_MODELS_REFRESHING, cx);
        }
    }

    pub fn set_provider_discovered_models(
        &mut self,
        provider_id: ProviderId,
        models: Vec<DiscoveredProviderModel>,
        cx: &mut Context<Self>,
    ) {
        if !models.is_empty() && self.provider_model_caches.get(&provider_id) != Some(&models) {
            self.provider_model_caches.insert(provider_id, models);

            self.providers_revision = self.providers_revision.wrapping_add(1);

            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    fn apply_provider_model_notice_change(
        &mut self,
        provider_id: &ProviderId,
        notice: Option<ProviderModelNotice>,
    ) -> bool {
        let normalized = notice.and_then(|entry| match entry {
            ProviderModelNotice::FallbackWarning(msg) => {
                let trimmed = msg.trim();

                (!trimmed.is_empty())
                    .then(|| ProviderModelNotice::FallbackWarning(trimmed.to_string()))
            }
            ProviderModelNotice::FetchError(msg) => {
                let trimmed = msg.trim();

                (!trimmed.is_empty()).then(|| ProviderModelNotice::FetchError(trimmed.to_string()))
            }
        });

        match normalized {
            Some(next) => {
                if self.provider_model_notices.get(provider_id) == Some(&next) {
                    false
                } else {
                    self.provider_model_notices
                        .insert(provider_id.clone(), next);

                    true
                }
            }
            None => self.provider_model_notices.remove(provider_id).is_some(),
        }
    }

    pub fn set_provider_model_notice(
        &mut self,
        provider_id: ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) {
        if self.apply_provider_model_notice_change(&provider_id, notice) {
            self.notify_changed(StateChange::PROVIDER_MODEL_NOTICES, cx);
        }
    }

    /// Atomically settles a provider model refresh, updating refreshing state, discovered
    /// models, and discovery notices with a single notification and isolated revisions.
    pub fn complete_provider_models_refresh(
        &mut self,
        provider_id: ProviderId,
        models: Option<Vec<DiscoveredProviderModel>>,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) {
        let refreshing_changed = self.refreshing_model_providers.remove(&provider_id);

        let mut models_changed = false;

        if let Some(discovered) = models
            && !discovered.is_empty()
            && self.provider_model_caches.get(&provider_id) != Some(&discovered)
        {
            self.provider_model_caches
                .insert(provider_id.clone(), discovered);

            models_changed = true;
        }

        let notice_changed = self.apply_provider_model_notice_change(&provider_id, notice);

        if models_changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);
        }

        let mut change = StateChange::EMPTY;

        if models_changed {
            change = change.union(StateChange::SETTINGS);
        }

        if refreshing_changed {
            change = change.union(StateChange::PROVIDER_MODELS_REFRESHING);
        }

        if notice_changed {
            change = change.union(StateChange::PROVIDER_MODEL_NOTICES);
        }

        if !change.is_empty() {
            self.notify_changed(change, cx);
        }
    }

    fn ensure_valid_default_provider(&mut self) {
        let current_valid = self
            .providers
            .iter()
            .any(|entry| entry.enabled && entry.id == self.preferences.default_provider_id);

        if current_valid {
            return;
        }

        if let Some(replacement) = self
            .providers
            .iter()
            .find(|entry| entry.enabled)
            .map(|entry| entry.id.clone())
        {
            self.preferences.default_provider_id = replacement.clone();

            self.persist_preferences(AppPreferencesPatch {
                default_provider_id: Some(replacement),
                ..AppPreferencesPatch::default()
            });
        }
    }

    pub fn toggle_status_bar_item(&mut self, id: StatusBarItemId, cx: &mut Context<Self>) {
        let mut items = normalize_status_bar_items(&self.preferences.status_bar_items);

        if let Some(entry) = items.iter_mut().find(|entry| entry.id == id) {
            entry.visible = !entry.visible;
        }

        self.set_status_bar_items(items, cx);
    }

    pub(super) fn apply_provider_quotas_inner(
        &mut self,
        quotas: Vec<ProviderQuotaSnapshot>,
    ) -> bool {
        let next: BTreeMap<ProviderId, ProviderQuotaSnapshot> = quotas
            .into_iter()
            .map(|snap| (snap.provider_id.clone(), snap))
            .collect();

        if self.provider_quotas == next {
            return false;
        }

        self.provider_quotas = next;

        true
    }

    pub fn apply_provider_quotas(
        &mut self,
        quotas: Vec<ProviderQuotaSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if self.apply_provider_quotas_inner(quotas) {
            self.notify_quota_only(cx);
        }
    }

    pub fn refresh_provider_quotas(
        &mut self,
        provider_id: Option<ProviderId>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref pid) = provider_id {
            if self
                .provider_by_id(pid)
                .is_some_and(|p| !p.enabled || !is_subscription_quota_provider(p))
            {
                return;
            }

            if !self.in_flight_quota_providers.insert(pid.clone()) {
                return;
            }
        } else {
            if !self.providers.is_empty()
                && !self
                    .providers
                    .iter()
                    .any(|p| p.enabled && is_subscription_quota_provider(p))
            {
                return;
            }

            if self.in_flight_all_quotas {
                return;
            }

            self.in_flight_all_quotas = true;
        }

        // Do not eagerly emit a GPUI notification here: when `ProviderQuotaService` hits its
        // in-memory TTL or error backoff it returns immediately without starting a probe,
        // avoiding spurious observer wakeups across the shell. Real probes transition affected
        // snapshots to `ProviderQuotaStatus::Fetching` via the watch channel.
        let store_weak = cx.weak_entity();
        let target_for_done = provider_id.clone();

        self.runtime
            .refresh_provider_quota(provider_id, force, cx, move |result, async_cx| {
                let _ = store_weak.update(async_cx, |store, cx| {
                    if let Some(pid) = target_for_done {
                        store.in_flight_quota_providers.remove(&pid);
                    } else {
                        store.in_flight_all_quotas = false;
                    }

                    if let Ok(quotas) = result {
                        store.apply_provider_quotas(quotas, cx);
                    }
                });
            });
    }

    pub fn set_quota_display_mode(&mut self, mode: QuotaDisplayMode, cx: &mut Context<Self>) {
        if self.preferences.quota_display_mode == mode {
            return;
        }

        self.preferences.quota_display_mode = mode;

        self.persist_preferences(AppPreferencesPatch {
            quota_display_mode: Some(mode),
            ..AppPreferencesPatch::default()
        });

        self.notify_quota_only(cx);
    }

    pub(super) fn apply_token_usage_inner(&mut self, incoming: TokenUsageSnapshot) -> bool {
        if self.token_usage == incoming {
            return false;
        }

        self.token_usage = incoming;

        true
    }

    pub fn apply_token_usage(&mut self, incoming: TokenUsageSnapshot, cx: &mut Context<Self>) {
        if self.apply_token_usage_inner(incoming) {
            self.notify_token_usage_only(cx);
        }
    }

    pub fn refresh_token_usage(
        &mut self,
        options: RefreshTokenUsageOptions,
        cx: &mut Context<Self>,
    ) {
        let wants_sessions = options.include_sessions;

        if let Some(in_flight_sessions) = self.in_flight_token_usage_sessions
            && !options.force
            && (!wants_sessions || in_flight_sessions)
        {
            return;
        }

        // Do not eagerly emit a GPUI notification here: when `TokenUsageService` hits its
        // in-memory TTL or error backoff it returns immediately without starting a probe,
        // avoiding spurious observer wakeups across the shell. Real probes transition the
        // snapshot to `TokenUsageStatus::Fetching` via the watch channel.
        self.in_flight_token_usage_sessions = Some(wants_sessions);

        let store_weak = cx.weak_entity();

        self.runtime
            .refresh_token_usage(options, cx, move |result, async_cx| {
                let _ = store_weak.update(async_cx, |store, cx| {
                    store.in_flight_token_usage_sessions = None;

                    if let Ok(snapshot) = result {
                        store.apply_token_usage(snapshot, cx);
                    }
                });
            });
    }
}
