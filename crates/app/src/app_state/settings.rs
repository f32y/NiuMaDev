//! Preferences, appearance, themes, workspaces, trusts, keybindings, MCP servers, and providers mutations.

use std::collections::{HashMap, HashSet};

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
use nmd_protocol::quota::QuotaDisplayMode;
use nmd_protocol::remote::MobilePushQuietHoursPatch;
use nmd_protocol::state::{
    CHAT_FONT_SIZE_DEFAULT, ChatWidthPreference, FrameRateLimit, TRANSCRIPT_FONT_SIZE_DEFAULT,
    UpdateChannel, normalize_font_family_preference,
};
use nmd_protocol::theme::ThemeAppearance;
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

use super::theme_locale::{contrast_from_preference, contrast_to_preference};
use super::{AppState, ProviderModelNotice, StateChange};
use crate::app_runtime::now_ms;
use crate::shortcuts::{apply_keybindings, normalize_shortcut_spec};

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

        let prev = self.preferences.clone();
        self.preferences.apply_patch(patch.clone());

        if self.preferences == prev {
            return false;
        }

        let quota_mode_changed = self.preferences.quota_display_mode != prev.quota_display_mode;

        let quota_only = quota_mode_changed && {
            let mut probe = prev.clone();
            probe.quota_display_mode = self.preferences.quota_display_mode;
            probe == self.preferences
        };

        let contrast_changed = self.preferences.theme_contrast != prev.theme_contrast;
        let reduce_motion_changed = self.preferences.reduce_motion != prev.reduce_motion;
        let antialiasing_changed = self.preferences.font_antialiasing != prev.font_antialiasing;
        let locale_changed = self.preferences.locale != prev.locale;
        let frame_rate_changed = self.preferences.frame_rate_limit != prev.frame_rate_limit;
        let mcp_idle_changed =
            self.preferences.mcp_shared_idle_shutdown != prev.mcp_shared_idle_shutdown;
        let keybindings_changed = self.preferences.keybindings != prev.keybindings;
        let terminal_changed = self.preferences.terminal != prev.terminal;
        let monitor_ext_disabled = prev.monitor_external_session_changes
            && !self.preferences.monitor_external_session_changes;

        let theme_changed = self.preferences.theme != prev.theme
            || contrast_changed
            || self.preferences.light_theme_id != prev.light_theme_id
            || self.preferences.dark_theme_id != prev.dark_theme_id
            || self.preferences.accent_color != prev.accent_color
            || self.preferences.code_theme != prev.code_theme
            || self.preferences.diff_palette != prev.diff_palette
            || reduce_motion_changed
            || (self.preferences.font_size - prev.font_size).abs() >= f32::EPSILON
            || (self.preferences.transcript_font_size - prev.transcript_font_size).abs()
                >= f32::EPSILON
            || self.preferences.ui_font_family != prev.ui_font_family
            || self.preferences.mono_font_family != prev.mono_font_family
            || self.preferences.chat_font_family != prev.chat_font_family
            || antialiasing_changed;

        if contrast_changed {
            self.contrast = contrast_from_preference(self.preferences.theme_contrast);
        }

        if monitor_ext_disabled {
            self.external_sync_statuses.clear();
            for chat in &mut self.chats {
                chat.has_external_update = false;
            }
        }

        if terminal_changed {
            self.terminal_prefs_revision = self.terminal_prefs_revision.wrapping_add(1);
        }

        self.persist_preferences(patch);

        if reduce_motion_changed {
            cx.set_reduce_motion(self.preferences.reduce_motion);
        }
        if theme_changed {
            self.apply_theme(cx);
        }
        if antialiasing_changed {
            cx.refresh_windows();
        }
        if locale_changed {
            self.apply_locale(cx);
        }
        if frame_rate_changed {
            self.sync_stream_coalesce();
        }
        if mcp_idle_changed {
            self.runtime
                .set_mcp_shared_idle_shutdown(self.preferences.mcp_shared_idle_shutdown);
        }
        if keybindings_changed {
            apply_keybindings(&self.preferences.keybindings, cx);
        }

        if quota_mode_changed {
            let mode = self.preferences.quota_display_mode;
            self.quota_store.update(cx, |store, cx| {
                store.set_display_mode(mode, cx);
            });
        }

        if !quota_only {
            self.notify_changed(StateChange::SETTINGS, cx);
        }

        true
    }

    pub fn set_confirm_before_close_tab(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                confirm_before_close_tab: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_confirm_before_close_window(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                confirm_before_close_window: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_auto_check_updates(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                auto_check_updates: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_update_channel(&mut self, channel: UpdateChannel, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                update_channel: Some(channel),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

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

    pub fn set_theme_preference(&mut self, preference: ThemePreference, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                theme: Some(preference),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_contrast(&mut self, contrast: ThemeContrast, cx: &mut Context<Self>) {
        let pref = contrast_to_preference(contrast);

        self.patch_preferences(
            AppPreferencesPatch {
                theme_contrast: Some(pref),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_accent_color(&mut self, accent: Option<&str>, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                accent_color: FieldPatch::from_option(accent.map(str::to_string)),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_diff_palette(&mut self, palette: DiffPalettePreference, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                diff_palette: Some(palette),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_locale_preference(&mut self, locale: LocalePreference, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                locale: Some(locale),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    #[cfg(test)]
    pub fn toggle_locale(&mut self, cx: &mut Context<Self>) {
        let next = match self.resolved_locale() {
            ResolvedLocale::En => LocalePreference::ZhCn,
            ResolvedLocale::ZhCn => LocalePreference::En,
        };

        self.set_locale_preference(next, cx);
    }

    pub fn set_send_shortcut(&mut self, shortcut: SendShortcut, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                send_shortcut: Some(shortcut),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_busy_submit_behavior(
        &mut self,
        behavior: BusySubmitBehavior,
        cx: &mut Context<Self>,
    ) {
        self.patch_preferences(
            AppPreferencesPatch {
                busy_submit_behavior: Some(behavior),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_merge_provider_skills_in_slash(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                merge_provider_skills_in_slash: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_notify_on_turn_complete(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                notify_on_turn_complete: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_notify_on_approval(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                notify_on_approval: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_notify_show_output_preview(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                notify_show_output_preview: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_notify_mobile_push(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                notify_mobile_push: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn patch_notify_mobile_push_quiet_hours(
        &mut self,
        patch: MobilePushQuietHoursPatch,
        cx: &mut Context<Self>,
    ) {
        self.patch_preferences(
            AppPreferencesPatch {
                notify_mobile_push_quiet_hours: Some(patch),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_auto_pre_trust_workspaces(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                auto_pre_trust_workspaces: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_auto_load_external_images(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                auto_load_external_images: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_monitor_external_session_changes(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                monitor_external_session_changes: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_reduce_motion(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(enabled),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_light_theme_id(&mut self, theme_id: ThemeId, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                light_theme_id: Some(theme_id),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_dark_theme_id(&mut self, theme_id: ThemeId, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                dark_theme_id: Some(theme_id),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_chat_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                font_size: Some(clamp_chat_font_size(f64::from(size))),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_transcript_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                transcript_font_size: Some(clamp_transcript_font_size(f64::from(size))),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn step_font_sizes(&mut self, delta: f32, cx: &mut Context<Self>) -> bool {
        let next_chat = clamp_chat_font_size(f64::from(self.preferences.font_size + delta));
        let next_transcript =
            clamp_transcript_font_size(f64::from(self.preferences.transcript_font_size + delta));

        self.patch_preferences(
            AppPreferencesPatch {
                font_size: Some(next_chat),
                transcript_font_size: Some(next_transcript),
                ..AppPreferencesPatch::default()
            },
            cx,
        )
    }

    pub fn reset_font_sizes(&mut self, cx: &mut Context<Self>) -> bool {
        self.patch_preferences(
            AppPreferencesPatch {
                font_size: Some(CHAT_FONT_SIZE_DEFAULT),
                transcript_font_size: Some(TRANSCRIPT_FONT_SIZE_DEFAULT),
                ..AppPreferencesPatch::default()
            },
            cx,
        )
    }

    pub fn set_ui_font_family(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                ui_font_family: FieldPatch::from_option(normalize_font_family_preference(family)),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_mono_font_family(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                mono_font_family: FieldPatch::from_option(normalize_font_family_preference(family)),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_font_antialiasing(&mut self, mode: FontAntialiasing, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                font_antialiasing: Some(mode),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_chat_font_family(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                chat_font_family: FieldPatch::from_option(normalize_font_family_preference(family)),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_code_theme(&mut self, code_theme: &str, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                code_theme: Some(code_theme.to_string()),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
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

    pub fn set_mcp_shared_idle_shutdown(
        &mut self,
        policy: McpSharedIdleShutdown,
        cx: &mut Context<Self>,
    ) {
        self.patch_preferences(
            AppPreferencesPatch {
                mcp_shared_idle_shutdown: Some(policy),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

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

    pub fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                frame_rate_limit: Some(limit),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                chat_width: Some(width),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn set_status_bar_items(
        &mut self,
        items: Vec<StatusBarItemConfig>,
        cx: &mut Context<Self>,
    ) {
        let normalized = normalize_status_bar_items(&items);

        self.patch_preferences(
            AppPreferencesPatch {
                status_bar_items: Some(normalized),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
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

                let clear_quota = (!is_subscription_quota_provider(&saved)).then_some(&saved.id);
                this.providers_revision = this.providers_revision.wrapping_add(1);
                this.ensure_valid_default_provider();
                this.quota_store.update(cx, |store, cx| {
                    store.on_providers_changed(clear_quota, true, cx);
                });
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
                        this.quota_store.update(cx, |store, cx| {
                            store.on_providers_changed(Some(&saved.id), false, cx);
                        });
                    }
                }

                this.providers.sort_by(|left, right| {
                    left.sort_order
                        .cmp(&right.sort_order)
                        .then_with(|| left.id.as_str().cmp(right.id.as_str()))
                });

                this.providers_revision = this.providers_revision.wrapping_add(1);
                this.quota_store.update(cx, |store, cx| {
                    store.on_providers_changed(None, true, cx);
                });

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
        self.provider_model_caches.remove(provider_id);
        self.provider_health_store.update(cx, |store, cx| {
            store.remove_provider(provider_id, cx);
        });
        self.quota_store.update(cx, |store, cx| {
            store.on_providers_changed(Some(provider_id), true, cx);
        });
        self.providers_revision = self.providers_revision.wrapping_add(1);
        self.ensure_valid_default_provider();
        self.notify_changed(StateChange::SETTINGS, cx);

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

        self.provider_health_store.update(cx, |store, cx| {
            store.clear_notice(provider_id, cx);
        });
        self.quota_store.update(cx, |store, cx| {
            store.on_providers_changed(Some(provider_id), true, cx);
        });
        self.providers_revision = self.providers_revision.wrapping_add(1);
        self.ensure_valid_default_provider();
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
                this.global_env = saved.clone();
                this.notify_changed(StateChange::SETTINGS, cx);
                Ok(saved)
            })?
        })
    }

    fn apply_discovered_models_from_status(&mut self, snapshot: &ProviderStatusSnapshot) -> bool {
        if let Some(models) = &snapshot.discovered_models
            && !models.is_empty()
            && self.provider_model_caches.get(&snapshot.provider_id) != Some(models)
        {
            self.provider_model_caches
                .insert(snapshot.provider_id.clone(), models.clone());
            true
        } else {
            false
        }
    }

    pub fn apply_provider_status(
        &mut self,
        snapshot: ProviderStatusSnapshot,
        cx: &mut Context<Self>,
    ) {
        let models_changed = self.apply_discovered_models_from_status(&snapshot);
        self.provider_health_store.update(cx, |store, cx| {
            store.apply_status(snapshot, cx);
        });

        if models_changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);
            self.quota_store.update(cx, |store, cx| {
                store.on_providers_changed(None, true, cx);
            });
            self.notify_changed(StateChange::SETTINGS, cx);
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

        self.provider_health_store.update(cx, |store, cx| {
            store.apply_statuses(snapshots, cx);
        });

        if models_changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);
            self.quota_store.update(cx, |store, cx| {
                store.on_providers_changed(None, true, cx);
            });
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    pub fn set_provider_models_refreshing(
        &mut self,
        provider_id: ProviderId,
        refreshing: bool,
        cx: &mut Context<Self>,
    ) {
        self.provider_health_store.update(cx, |store, cx| {
            store.set_models_refreshing(provider_id, refreshing, cx);
        });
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

    pub fn set_provider_model_notice(
        &mut self,
        provider_id: ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) {
        self.provider_health_store.update(cx, |store, cx| {
            store.set_model_notice(provider_id, notice, cx);
        });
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
        let mut models_changed = false;

        if let Some(discovered) = models
            && !discovered.is_empty()
            && self.provider_model_caches.get(&provider_id) != Some(&discovered)
        {
            self.provider_model_caches
                .insert(provider_id.clone(), discovered);
            models_changed = true;
        }

        self.provider_health_store.update(cx, |store, cx| {
            store.complete_models_refresh(&provider_id, notice, cx);
        });

        if models_changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    pub(super) fn ensure_valid_default_provider(&mut self) {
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

    pub fn refresh_provider_quotas(
        &mut self,
        provider_id: Option<ProviderId>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let providers = self.providers.clone();
        self.quota_store.update(cx, |store, cx| {
            store.refresh(provider_id, force, &providers, cx);
        });
    }

    pub fn set_quota_display_mode(&mut self, mode: QuotaDisplayMode, cx: &mut Context<Self>) {
        self.patch_preferences(
            AppPreferencesPatch {
                quota_display_mode: Some(mode),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    }

    pub fn refresh_token_usage(
        &mut self,
        options: RefreshTokenUsageOptions,
        cx: &mut Context<Self>,
    ) {
        self.token_usage_store.update(cx, |store, cx| {
            store.refresh(options, cx);
        });
    }
}
