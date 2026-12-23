//! Terminal settings panel covering prompt layout, command blocks, shell integration,
//! macOS Option-as-Meta, and the master-detail Terminal Profiles manager.

use std::collections::BTreeMap;

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement,
    OperatingSystem, ParentElement, Render, ScrollHandle, SharedString, Styled, Subscription,
    Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::FieldPatch;
use nmd_base::id::TerminalProfileId;
use nmd_i18n::{ActiveLocale, ResolvedLocale, tr};
use nmd_protocol::terminal::{
    TERMINAL_COLOR_SCHEME_FOLLOW_APP, TERMINAL_PROFILE_NAME_MAX_LEN, TerminalProfile,
    TerminalProfileIcon, TerminalProfileSource, TerminalPromptPosition,
};
use nmd_terminal::{
    detect_terminal_profiles, format_args, parse_args, resolve_effective_default_profile,
};
use nmd_terminal_ui::terminal_profile_icon;
use nmd_terminal_ui::terminal_theme::collect_unique_terminal_color_schemes;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, MasterDetailLayout,
    RailItem, SelectOption, SettingGroup, SettingRow, TextInputView, Theme, ToggleSwitch, UiSize,
    UiTone, parse_css_color,
};
use uuid::Uuid;

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{
    OverlayToastExt, enum_segmented_control, icon_choice_chip, observe_settings_section,
    patch_terminal_prefs, path_input_with_browse, pick_path_into_input, rounded_text_input,
    toggle_setting_row, value_select,
};
use crate::app_state::AppState;

const ALL_PROFILE_ICONS: &[TerminalProfileIcon] = &[
    TerminalProfileIcon::Terminal,
    TerminalProfileIcon::Powershell,
    TerminalProfileIcon::Cmd,
    TerminalProfileIcon::Bash,
    TerminalProfileIcon::Zsh,
    TerminalProfileIcon::Fish,
    TerminalProfileIcon::Wsl,
    TerminalProfileIcon::Ssh,
    TerminalProfileIcon::Custom,
];

struct EnvDraftRow {
    id: u64,
    key_input: Entity<TextInputView>,
    value_input: Entity<TextInputView>,
}

struct ProfileDraft {
    profile_id: TerminalProfileId,
    source: TerminalProfileSource,
    name_input: Entity<TextInputView>,
    command_input: Entity<TextInputView>,
    args_input: Entity<TextInputView>,
    cwd_input: Entity<TextInputView>,
    icon: TerminalProfileIcon,
    color_scheme_id: Option<String>,
    hidden: bool,
    env_rows: Vec<EnvDraftRow>,
    next_env_row_id: u64,
    validation_error: Option<SharedString>,
}

impl ProfileDraft {
    fn from_profile(profile: &TerminalProfile, cx: &mut App) -> Self {
        let name_input = rounded_text_input(
            tr!(cx, "terminal_settings.profile_name_placeholder"),
            &profile.name,
            cx,
        );

        let command_input = rounded_text_input(
            tr!(cx, "terminal_settings.profile_command_placeholder"),
            &profile.command,
            cx,
        );

        let args_input = rounded_text_input(
            tr!(cx, "terminal_settings.profile_args_placeholder"),
            format_args(&profile.args),
            cx,
        );

        let cwd_input = rounded_text_input(
            tr!(cx, "terminal_settings.profile_cwd_placeholder"),
            profile.starting_directory.as_deref().unwrap_or(""),
            cx,
        );

        let mut draft = Self {
            profile_id: profile.id.clone(),
            source: profile.source,
            name_input,
            command_input,
            args_input,
            cwd_input,
            icon: profile.icon,
            color_scheme_id: profile.color_scheme_id.clone(),
            hidden: profile.hidden,
            env_rows: Vec::with_capacity(profile.env.len()),
            next_env_row_id: 1,
            validation_error: None,
        };

        for (k, v) in &profile.env {
            draft.push_env_row(k.clone(), v.clone(), cx);
        }

        draft
    }

    fn push_env_row(&mut self, key: String, value: String, cx: &mut App) {
        let key_input =
            rounded_text_input(tr!(cx, "terminal_settings.env_key_placeholder"), key, cx);

        let value_input = rounded_text_input(
            tr!(cx, "terminal_settings.env_value_placeholder"),
            value,
            cx,
        );

        let id = self.next_env_row_id;

        self.next_env_row_id += 1;

        self.env_rows.push(EnvDraftRow {
            id,
            key_input,
            value_input,
        });
    }

    fn materialize(&self, cx: &App) -> Result<TerminalProfile, ProfileValidationError> {
        let env_pairs = self.env_rows.iter().map(|row| {
            (
                row.key_input.read(cx).text(),
                row.value_input.read(cx).text(),
            )
        });

        validate_terminal_profile_fields(
            &self.profile_id,
            self.source,
            self.name_input.read(cx).text(),
            self.command_input.read(cx).text(),
            self.args_input.read(cx).text(),
            self.cwd_input.read(cx).text(),
            self.icon,
            self.color_scheme_id.clone(),
            self.hidden,
            env_pairs,
        )
    }
}

struct ProfileSchemeSelectCache {
    settings_revision: u64,
    locale: ResolvedLocale,
    bg_canvas: Hsla,
    fg_primary: Hsla,
    values: Vec<Option<String>>,
    options: Vec<SelectOption>,
}

pub(crate) struct TerminalSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    selected_profile_id: Option<TerminalProfileId>,
    draft: Option<ProfileDraft>,
    scheme_select_open: bool,
    scheme_cache: Option<ProfileSchemeSelectCache>,
    scanning: bool,
    rail_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl TerminalSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_profile = {
            let store_ref = store.read(cx);

            store_ref
                .effective_default_terminal_profile()
                .or_else(|| store_ref.merged_terminal_profiles().into_iter().next())
        };

        let selected_profile_id = initial_profile.as_ref().map(|p| p.id.clone());

        let draft = initial_profile
            .as_ref()
            .map(|p| ProfileDraft::from_profile(p, cx));

        let subscriptions = observe_settings_section(
            &store,
            &overlays,
            SettingsSection::Terminal,
            cx,
            Self::reconcile_selection,
        );

        Self {
            store,
            overlays,
            selected_profile_id,
            draft,
            scheme_select_open: false,
            scheme_cache: None,
            scanning: false,
            rail_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();

        self.reconcile_selection(&store, cx);

        cx.notify();
    }

    pub fn has_active_submodal(&self) -> bool {
        self.scheme_select_open
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.scheme_select_open {
            self.scheme_select_open = false;

            cx.notify();

            return true;
        }

        false
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        if self.scheme_select_open {
            self.scheme_select_open = false;

            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn rail_scroll_offset_y_for_test(&self) -> f32 {
        f32::from(self.rail_scroll.offset().y)
    }

    #[cfg(test)]
    pub(crate) fn rail_scroll_max_y_for_test(&self) -> f32 {
        f32::from(self.rail_scroll.max_offset().y)
    }

    fn reconcile_selection(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let merged = store.read(cx).merged_terminal_profiles();

        if let Some(selected_id) = &self.selected_profile_id
            && merged.iter().any(|p| &p.id == selected_id)
        {
            if self.draft.as_ref().map(|d| &d.profile_id) != Some(selected_id)
                && let Some(profile) = merged.iter().find(|p| &p.id == selected_id)
            {
                self.draft = Some(ProfileDraft::from_profile(profile, cx));
            }

            return;
        }

        let fallback = store
            .read(cx)
            .effective_default_terminal_profile()
            .or_else(|| merged.into_iter().next());

        self.selected_profile_id = fallback.as_ref().map(|p| p.id.clone());
        self.draft = fallback.as_ref().map(|p| ProfileDraft::from_profile(p, cx));
    }

    fn select_profile(&mut self, profile_id: TerminalProfileId, cx: &mut Context<Self>) {
        if self.selected_profile_id.as_ref() == Some(&profile_id)
            && self
                .draft
                .as_ref()
                .is_some_and(|draft| draft.profile_id == profile_id)
        {
            self.close_transient_popovers(cx);

            return;
        }

        let profile = self
            .store
            .read(cx)
            .merged_terminal_profiles()
            .into_iter()
            .find(|p| p.id == profile_id);

        if let Some(profile) = profile {
            self.scheme_select_open = false;
            self.selected_profile_id = Some(profile.id.clone());
            self.draft = Some(ProfileDraft::from_profile(&profile, cx));

            cx.notify();
        } else {
            self.close_transient_popovers(cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_scanning_for_test(&self) -> bool {
        self.scanning
    }

    pub(crate) fn scan_system_shells(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            return;
        }

        self.scanning = true;

        cx.notify();

        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let detect_task = Tokio::spawn(cx, detect_terminal_profiles());

        cx.spawn(async move |this, cx| {
            let Ok(detected) = detect_task.await else {
                let _ = this.update(cx, |this, cx| {
                    this.scanning = false;

                    cx.notify();
                });

                return;
            };

            let count = detected.len();

            store.update(cx, |store, cx| {
                store.set_detected_terminal_profiles(detected, cx);
            });

            let _ = this.update(cx, |this, cx| {
                this.scanning = false;

                this.reconcile_selection(&store, cx);

                let toast = tr!(cx, "terminal_settings.scan_done_toast", count = count);

                overlays.toast_ok(toast, None, cx);

                cx.notify();
            });
        })
        .detach();
    }

    fn append_and_select_profile(&mut self, profile: TerminalProfile, cx: &mut Context<Self>) {
        let mut profiles = self.store.read(cx).preferences().terminal.profiles.clone();

        profiles.push(profile.clone());

        patch_terminal_prefs(&self.store, cx, |p| p.profiles = Some(profiles));

        self.selected_profile_id = Some(profile.id.clone());
        self.draft = Some(ProfileDraft::from_profile(&profile, cx));
        self.scheme_select_open = false;

        cx.notify();
    }

    fn create_new_profile(&mut self, cx: &mut Context<Self>) {
        let default_command = {
            let store = self.store.read(cx);
            let merged = store.merged_terminal_profiles();

            resolve_effective_default_profile(
                &merged,
                store.preferences().terminal.default_profile_id.as_ref(),
            )
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .unwrap_or_default()
        };

        let new_profile = TerminalProfile {
            id: TerminalProfileId::from(format!("custom-{}", Uuid::new_v4())),
            name: tr!(cx, "terminal_settings.new_profile").to_string(),
            command: default_command,
            args: Vec::new(),
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Custom,
            hidden: false,
            source: TerminalProfileSource::Custom,
            color_scheme_id: None,
        };

        self.append_and_select_profile(new_profile, cx);
    }

    fn duplicate_selected_profile(&mut self, cx: &mut Context<Self>) {
        let Some(selected_id) = &self.selected_profile_id else {
            return;
        };

        let Some(mut cloned) = self
            .store
            .read(cx)
            .merged_terminal_profiles()
            .into_iter()
            .find(|p| &p.id == selected_id)
        else {
            return;
        };

        cloned.id = TerminalProfileId::from(format!("custom-{}", Uuid::new_v4()));
        cloned.source = TerminalProfileSource::Custom;
        cloned.name = truncate_profile_name(&format!("{} (Copy)", cloned.name));

        self.append_and_select_profile(cloned, cx);
    }

    fn set_selected_as_default(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.selected_profile_id.clone() else {
            return;
        };

        patch_terminal_prefs(&self.store, cx, |p| {
            p.default_profile_id = FieldPatch::Set(profile_id);
        });
    }

    fn reset_detected_profile(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.selected_profile_id.clone() else {
            return;
        };

        let detected_match = self
            .store
            .read(cx)
            .detected_terminal_profiles()
            .iter()
            .find(|p| p.id == profile_id)
            .cloned();

        let Some(detected) = detected_match else {
            return;
        };

        let mut profiles = self.store.read(cx).preferences().terminal.profiles.clone();

        profiles.retain(|p| p.id != profile_id);

        patch_terminal_prefs(&self.store, cx, |p| p.profiles = Some(profiles));

        self.draft = Some(ProfileDraft::from_profile(&detected, cx));

        let toast = tr!(
            cx,
            "terminal_settings.reset_toast",
            name = detected.name.as_str()
        );

        self.overlays.toast_info(toast, None, cx);

        cx.notify();
    }

    fn delete_custom_profile(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.selected_profile_id.clone() else {
            return;
        };

        let (mut profiles, current_default, deleted_name) = {
            let store_ref = self.store.read(cx);
            let prefs = &store_ref.preferences().terminal;

            let name = prefs
                .profiles
                .iter()
                .find(|p| p.id == profile_id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| profile_id.as_str().to_string());

            (
                prefs.profiles.clone(),
                prefs.default_profile_id.clone(),
                name,
            )
        };

        let before = profiles.len();

        profiles.retain(|p| p.id != profile_id);

        if profiles.len() == before {
            return;
        }

        let next_default = FieldPatch::clear_if(current_default.as_ref() == Some(&profile_id));

        patch_terminal_prefs(&self.store, cx, |p| {
            p.profiles = Some(profiles);
            p.default_profile_id = next_default;
        });

        let store = self.store.clone();

        self.selected_profile_id = None;

        self.reconcile_selection(&store, cx);

        let toast = tr!(
            cx,
            "terminal_settings.deleted_toast",
            name = deleted_name.as_str()
        );

        self.overlays.toast_info(toast, None, cx);

        cx.notify();
    }

    fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };

        let updated = match draft.materialize(cx) {
            Ok(profile) => profile,
            Err(err) => {
                draft.validation_error = Some(match err {
                    ProfileValidationError::EmptyName => {
                        tr!(cx, "terminal_settings.error_empty_name")
                    }
                    ProfileValidationError::EmptyCommand => {
                        tr!(cx, "terminal_settings.error_empty_command")
                    }
                });

                cx.notify();

                return;
            }
        };

        draft.validation_error = None;

        let saved_name = updated.name.clone();

        let mut profiles = self.store.read(cx).preferences().terminal.profiles.clone();

        if let Some(slot) = profiles.iter_mut().find(|p| p.id == updated.id) {
            *slot = updated;
        } else {
            profiles.push(updated);
        }

        patch_terminal_prefs(&self.store, cx, |p| p.profiles = Some(profiles));

        let toast = tr!(
            cx,
            "terminal_settings.saved_toast",
            name = saved_name.as_str()
        );

        self.overlays.toast_ok(toast, None, cx);

        cx.notify();
    }

    fn browse_command_path(&self, cx: &mut Context<Self>) {
        pick_path_into_input(
            self.draft.as_ref().map(|d| d.command_input.clone()),
            true,
            tr!(cx, "terminal_settings.profile_command"),
            cx,
        );
    }

    fn browse_starting_directory(&self, cx: &mut Context<Self>) {
        pick_path_into_input(
            self.draft.as_ref().map(|d| d.cwd_input.clone()),
            false,
            tr!(cx, "terminal_settings.profile_cwd"),
            cx,
        );
    }

    fn render_behavior_card(&self, cx: &Context<Self>) -> AnyElement {
        let prefs = &self.store.read(cx).preferences().terminal;
        let prompt_position = prefs.prompt_position;
        let command_blocks = prefs.command_blocks;
        let shell_integration = prefs.shell_integration;
        let option_as_meta = prefs.option_as_meta;
        let store_prompt = self.store.clone();
        let store_blocks = self.store.clone();
        let store_integration = self.store.clone();
        let store_meta = self.store.clone();

        let mut group = SettingGroup::new()
            .title(tr!(cx, "terminal_settings.behavior_group"))
            .row(
                SettingRow::new(tr!(cx, "terminal_settings.prompt_position")).control(
                    enum_segmented_control(
                        "settings-terminal-prompt-pos",
                        &[
                            (
                                TerminalPromptPosition::Bottom,
                                tr!(cx, "terminal_settings.prompt_bottom"),
                            ),
                            (
                                TerminalPromptPosition::Top,
                                tr!(cx, "terminal_settings.prompt_top"),
                            ),
                        ],
                        prompt_position,
                        move |next, _window, cx| {
                            patch_terminal_prefs(&store_prompt, cx, |p| {
                                p.prompt_position = Some(next);
                            });
                        },
                    ),
                ),
            )
            .row(toggle_setting_row(
                "settings-terminal-command-blocks",
                tr!(cx, "terminal_settings.command_blocks"),
                Some(tr!(cx, "terminal_settings.command_blocks_desc")),
                command_blocks,
                None,
                move |&enabled, _window, cx| {
                    patch_terminal_prefs(&store_blocks, cx, |p| p.command_blocks = Some(enabled));
                },
            ))
            .row(toggle_setting_row(
                "settings-terminal-shell-integration",
                tr!(cx, "terminal_settings.shell_integration"),
                Some(tr!(cx, "terminal_settings.shell_integration_desc")),
                shell_integration,
                None,
                move |&enabled, _window, cx| {
                    patch_terminal_prefs(&store_integration, cx, |p| {
                        p.shell_integration = Some(enabled);
                    });
                },
            ));

        if cx.platform_info().os == OperatingSystem::Mac {
            group = group.row(toggle_setting_row(
                "settings-terminal-option-as-meta",
                tr!(cx, "terminal_settings.option_as_meta"),
                Some(tr!(cx, "terminal_settings.option_as_meta_desc")),
                option_as_meta,
                None,
                move |&enabled, _window, cx| {
                    patch_terminal_prefs(&store_meta, cx, |p| p.option_as_meta = Some(enabled));
                },
            ));
        }

        group.into_any_element()
    }

    fn ensure_profile_scheme_cache(&mut self, cx: &App) {
        let settings_revision = self.store.read(cx).settings_revision();
        let locale = cx.ui_locale();
        let theme = cx.theme();
        let bg_canvas = theme.bg_canvas;
        let fg_primary = theme.fg_primary;

        if let Some(cache) = &self.scheme_cache
            && cache.settings_revision == settings_revision
            && cache.locale == locale
            && cache.bg_canvas == bg_canvas
            && cache.fg_primary == fg_primary
        {
            return;
        }

        let store_ref = self.store.read(cx);

        let schemes =
            collect_unique_terminal_color_schemes(&store_ref.preferences().terminal.color_schemes);

        let mut values: Vec<Option<String>> = Vec::with_capacity(schemes.len() + 2);

        values.push(None);
        values.push(Some(TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string()));

        let mut options = Vec::with_capacity(schemes.len() + 2);

        options.push(SelectOption::new(tr!(
            cx,
            "terminal_settings.profile_scheme_inherit"
        )));

        options.push(SelectOption::new(tr!(
            cx,
            "terminal_appearance.follow_app_theme"
        )));

        for scheme in schemes {
            let bg = parse_css_color(&scheme.background).unwrap_or(bg_canvas);
            let fg = parse_css_color(&scheme.foreground).unwrap_or(fg_primary);

            values.push(Some(scheme.id.clone()));
            options.push(SelectOption::new(scheme.name.clone()).leading_split_color(bg, fg));
        }

        self.scheme_cache = Some(ProfileSchemeSelectCache {
            settings_revision,
            locale,
            bg_canvas,
            fg_primary,
            values,
            options,
        });
    }

    fn render_profiles_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store_ref = self.store.read(cx);
        let merged = store_ref.merged_terminal_profiles();

        let effective_default_id = store_ref.effective_default_terminal_profile().map(|p| p.id);

        let has_override_for_selected = self.selected_profile_id.as_ref().is_some_and(|id| {
            store_ref
                .preferences()
                .terminal
                .profiles
                .iter()
                .any(|p| &p.id == id && p.source == TerminalProfileSource::Detected)
        });

        let toolbar_left = div()
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.fg_primary)
            .child(tr!(cx, "terminal_settings.profiles_group"));

        let toolbar_right = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .flex_shrink_0()
            .child(
                Button::new(
                    "terminal-profiles-scan",
                    if self.scanning {
                        tr!(cx, "terminal_settings.scanning_shells")
                    } else {
                        tr!(cx, "terminal_settings.scan_shells")
                    },
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::RefreshCw)
                .disabled(self.scanning)
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.scan_system_shells(cx);
                })),
            )
            .child(
                Button::new(
                    "terminal-profiles-new",
                    tr!(cx, "terminal_settings.new_profile"),
                )
                .size(UiSize::Xs)
                .primary()
                .icon(IconName::Plus)
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.create_new_profile(cx);
                })),
            );

        let mut rail_items = div().flex().flex_col().gap(px(2.0)).p(px(8.0));

        if merged.is_empty() {
            rail_items = rail_items.child(
                div()
                    .px(px(8.0))
                    .py(px(12.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "terminal_settings.empty_profiles")),
            );
        } else {
            for (idx, profile) in merged.iter().enumerate() {
                let selected = self.selected_profile_id.as_ref() == Some(&profile.id);
                let is_default = effective_default_id.as_ref() == Some(&profile.id);
                let pid = profile.id.clone();

                let mut badges = div().flex().items_center().gap(px(4.0));

                if is_default {
                    badges = badges.child(
                        Badge::new(tr!(cx, "terminal_settings.badge_default")).tone(UiTone::Accent),
                    );
                }

                if profile.hidden {
                    badges = badges.child(
                        Badge::new(tr!(cx, "terminal_settings.badge_hidden")).tone(UiTone::Neutral),
                    );
                }

                let row = RailItem::new(("terminal-profile-rail-item", idx), profile.name.clone())
                    .debug_selector({
                        let id = profile.id.clone();

                        move || format!("terminal-profile-item:{}", id.as_str())
                    })
                    .selected(selected)
                    .muted(profile.hidden)
                    .compact()
                    .leading(
                        Icon::new(terminal_profile_icon(Some(profile.icon)))
                            .size(px(14.0))
                            .color(if selected {
                                theme.accent
                            } else {
                                theme.fg_muted
                            }),
                    )
                    .trailing(badges)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.select_profile(pid.clone(), cx);
                    }));

                rail_items = rail_items.child(row);
            }
        }

        let detail_content = if let Some(draft) = &self.draft {
            let is_default = effective_default_id.as_ref() == Some(&draft.profile_id);
            let is_custom = draft.source == TerminalProfileSource::Custom;

            let mut action_bar = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .flex_wrap()
                .pb(px(10.0))
                .border_b_1()
                .border_color(theme.border_subtle);

            let mut left_actions = div().flex().items_center().gap(px(6.0)).flex_wrap();

            if !is_default {
                left_actions = left_actions.child(
                    Button::new(
                        "terminal-profile-set-default",
                        tr!(cx, "terminal_settings.set_default"),
                    )
                    .size(UiSize::Xs)
                    .secondary()
                    .icon(IconName::Star)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.set_selected_as_default(cx);
                    })),
                );
            }

            left_actions = left_actions.child(
                Button::new(
                    "terminal-profile-duplicate",
                    tr!(cx, "terminal_settings.duplicate"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Copy)
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.duplicate_selected_profile(cx);
                })),
            );

            if is_custom {
                left_actions = left_actions.child(
                    Button::new(
                        "terminal-profile-delete",
                        tr!(cx, "terminal_settings.delete_profile"),
                    )
                    .size(UiSize::Xs)
                    .danger()
                    .icon(IconName::Trash)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.delete_custom_profile(cx);
                    })),
                );
            } else if has_override_for_selected {
                left_actions = left_actions.child(
                    Button::new(
                        "terminal-profile-reset-detected",
                        tr!(cx, "terminal_settings.reset_detected"),
                    )
                    .size(UiSize::Xs)
                    .outline()
                    .icon(IconName::RotateCcw)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.reset_detected_profile(cx);
                    })),
                );
            }

            action_bar = action_bar.child(left_actions).child(
                Badge::new(if is_custom {
                    tr!(cx, "terminal_settings.badge_custom")
                } else {
                    tr!(cx, "terminal_settings.badge_detected")
                })
                .tone(UiTone::Neutral),
            );

            let mut icon_row = div().flex().items_center().flex_wrap().gap(px(6.0));

            for &icon_opt in ALL_PROFILE_ICONS {
                let active = draft.icon == icon_opt;

                icon_row = icon_row.child(icon_choice_chip(
                    ("terminal-profile-icon-opt", icon_opt as usize),
                    active,
                    Icon::new(terminal_profile_icon(Some(icon_opt)))
                        .size(px(15.0))
                        .color(if active {
                            theme.accent
                        } else {
                            theme.fg_secondary
                        }),
                    theme,
                    cx.listener(move |this, _ev, _window, cx| {
                        if let Some(d) = this.draft.as_mut()
                            && d.icon != icon_opt
                        {
                            d.icon = icon_opt;

                            cx.notify();
                        }
                    }),
                ));
            }

            let (scheme_values, scheme_options) = self
                .scheme_cache
                .as_ref()
                .map(|cache| (cache.values.clone(), cache.options.clone()))
                .unwrap_or_default();

            let scheme_select = value_select(
                "terminal-profile-scheme-select",
                scheme_values,
                scheme_options,
                &draft.color_scheme_id,
                self.scheme_select_open,
                px(196.0),
                cx.listener(|this, &open: &bool, _window, cx| {
                    if this.scheme_select_open != open {
                        this.scheme_select_open = open;

                        cx.notify();
                    }
                }),
                cx.listener(|this, next_val: &Option<String>, _window, cx| {
                    if let Some(d) = this.draft.as_mut() {
                        let changed = d.color_scheme_id != *next_val || this.scheme_select_open;

                        d.color_scheme_id.clone_from(next_val);

                        this.scheme_select_open = false;

                        if changed {
                            cx.notify();
                        }
                    }
                }),
            );

            let mut env_list = div().flex().flex_col().gap(px(6.0));

            for row in &draft.env_rows {
                let row_id = row.id;

                env_list = env_list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().w(px(150.0)).child(row.key_input.clone()))
                        .child(div().flex_1().min_w_0().child(row.value_input.clone()))
                        .child(
                            IconButton::new(("terminal-env-remove", row_id as usize), IconName::X)
                                .size(UiSize::Sm)
                                .ghost()
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    if let Some(d) = this.draft.as_mut() {
                                        d.env_rows.retain(|r| r.id != row_id);

                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }

            env_list = env_list.child(
                div().pt(px(2.0)).child(
                    Button::new("terminal-env-add", tr!(cx, "terminal_settings.add_env"))
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            if let Some(d) = this.draft.as_mut() {
                                d.push_env_row(String::new(), String::new(), cx);

                                cx.notify();
                            }
                        })),
                ),
            );

            let mut form = div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .p(px(14.0))
                .child(action_bar)
                .child(field_block(
                    tr!(cx, "terminal_settings.profile_name"),
                    draft.name_input.clone(),
                    cx,
                ))
                .child(field_block(
                    tr!(cx, "terminal_settings.profile_icon"),
                    icon_row,
                    cx,
                ))
                .child(field_block(
                    tr!(cx, "terminal_settings.profile_command"),
                    path_input_with_browse(
                        draft.command_input.clone(),
                        "terminal-profile-browse-cmd",
                        tr!(cx, "terminal_settings.browse"),
                        None,
                        cx.listener(|this, _ev, _window, cx| {
                            this.browse_command_path(cx);
                        }),
                    ),
                    cx,
                ))
                .child(field_block(
                    tr!(cx, "terminal_settings.profile_args"),
                    draft.args_input.clone(),
                    cx,
                ))
                .child(field_block(
                    tr!(cx, "terminal_settings.profile_cwd"),
                    path_input_with_browse(
                        draft.cwd_input.clone(),
                        "terminal-profile-browse-cwd",
                        tr!(cx, "terminal_settings.browse"),
                        None,
                        cx.listener(|this, _ev, _window, cx| {
                            this.browse_starting_directory(cx);
                        }),
                    ),
                    cx,
                ))
                .child(inline_form_row(
                    tr!(cx, "terminal_settings.profile_scheme"),
                    None,
                    scheme_select,
                    theme,
                ))
                .child(inline_form_row(
                    tr!(cx, "terminal_settings.profile_hidden"),
                    Some(tr!(cx, "terminal_settings.profile_hidden_desc")),
                    ToggleSwitch::new("terminal-profile-hidden", draft.hidden).on_toggle(
                        cx.listener(|this, &hidden, _window, cx| {
                            if let Some(d) = this.draft.as_mut()
                                && d.hidden != hidden
                            {
                                d.hidden = hidden;

                                cx.notify();
                            }
                        }),
                    ),
                    theme,
                ))
                .child(field_block(
                    tr!(cx, "terminal_settings.profile_env"),
                    env_list,
                    cx,
                ));

            if let Some(err) = &draft.validation_error {
                form = form.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.danger)
                        .child(err.clone()),
                );
            }

            form = form.child(
                div().flex().justify_end().pt(px(4.0)).child(
                    Button::new(
                        "terminal-profile-save",
                        tr!(cx, "terminal_settings.save_profile"),
                    )
                    .size(UiSize::Sm)
                    .primary()
                    .icon(IconName::Check)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.save_draft(cx);
                    })),
                ),
            );

            form.into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .justify_center()
                .size_full()
                .p(px(20.0))
                .text_size(px(12.5))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "terminal_settings.select_profile_hint"))
                .into_any_element()
        };

        MasterDetailLayout::new(
            "terminal-profiles-master-detail",
            self.rail_scroll.clone(),
            rail_items,
            self.detail_scroll.clone(),
            detail_content,
        )
        .toolbar_bar(toolbar_left, toolbar_right)
        .rail_width(px(218.0))
        .rail_bg(theme.bg_frame)
        .rail_scroll_id("terminal-profiles-rail-scroll")
        .rail_debug_selector(|| "terminal-profiles-rail-scroll".to_string())
        .detail_scroll_id("terminal-profiles-detail-scroll")
        .detail_bg(theme.bg_panel)
        .bordered_card(px(430.0))
        .into_any_element()
    }
}

impl Render for TerminalSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_profile_scheme_cache(cx);

        div()
            .debug_selector(|| "settings-terminal-panel".to_string())
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(self.render_behavior_card(cx))
            .child(self.render_profiles_section(cx))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProfileValidationError {
    EmptyName,
    EmptyCommand,
}

#[allow(clippy::too_many_arguments)]
fn validate_terminal_profile_fields<'a>(
    id: &TerminalProfileId,
    source: TerminalProfileSource,
    name: &str,
    command: &str,
    args: &str,
    cwd: &str,
    icon: TerminalProfileIcon,
    color_scheme_id: Option<String>,
    hidden: bool,
    env_pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<TerminalProfile, ProfileValidationError> {
    let raw_name = name.trim();

    if raw_name.is_empty() {
        return Err(ProfileValidationError::EmptyName);
    }

    let raw_command = command.trim();

    if raw_command.is_empty() {
        return Err(ProfileValidationError::EmptyCommand);
    }

    let raw_cwd = cwd.trim();

    let mut env = BTreeMap::new();

    for (key, value) in env_pairs {
        let key = key.trim();

        if !key.is_empty() {
            env.insert(key.to_string(), value.to_string());
        }
    }

    Ok(TerminalProfile {
        id: id.clone(),
        name: truncate_profile_name(raw_name),
        command: raw_command.to_string(),
        args: parse_args(args),
        starting_directory: (!raw_cwd.is_empty()).then(|| raw_cwd.to_string()),
        env,
        icon,
        hidden,
        source,
        color_scheme_id,
    })
}

fn inline_form_row(
    label: SharedString,
    description: Option<SharedString>,
    control: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    let mut title = div().flex().flex_col().gap(px(1.0)).child(
        div()
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_primary)
            .child(label),
    );

    if let Some(desc) = description {
        title = title.child(
            div()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(desc),
        );
    }

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(title)
        .child(control)
        .into_any_element()
}

fn field_block(label: SharedString, control: impl IntoElement, cx: &App) -> AnyElement {
    let theme = cx.theme();

    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .w_full()
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_secondary)
                .child(label),
        )
        .child(control)
        .into_any_element()
}

fn truncate_profile_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .take(TERMINAL_PROFILE_NAME_MAX_LEN)
        .collect()
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn terminal_profile_reselection_keeps_unsaved_draft(cx: &mut TestAppContext) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let (overlays, panel) = view.read_with(cx, |v, app| {
            (
                v.overlays().clone(),
                v.settings_dialog()
                    .read(app)
                    .terminal_panel_for_test()
                    .clone(),
            )
        });

        overlays.update(cx, |o, cx| o.open_terminal_settings(cx));

        panel.update(cx, |p, cx| {
            p.create_new_profile(cx);

            let draft = p.draft.as_mut().unwrap();
            let id = draft.profile_id.clone();
            let name = draft.name_input.clone();

            name.update(cx, |input, cx| input.set_value("Unsaved", cx));

            draft.icon = TerminalProfileIcon::Fish;

            draft.push_env_row("KEY".into(), "VALUE".into(), cx);

            p.scheme_select_open = true;

            p.select_profile(id.clone(), cx);

            assert!(!p.scheme_select_open);

            let draft = p.draft.as_ref().unwrap();

            assert_eq!(draft.name_input.entity_id(), name.entity_id());
            assert_eq!(draft.name_input.read(cx).text(), "Unsaved");
            assert_eq!(draft.icon, TerminalProfileIcon::Fish);
            assert_eq!(
                draft.env_rows.last().unwrap().value_input.read(cx).text(),
                "VALUE"
            );

            p.draft = None;

            p.select_profile(id.clone(), cx);

            assert_eq!(p.draft.as_ref().unwrap().profile_id, id);
        });

        overlays.update(cx, |o, cx| o.open_terminal_settings(cx));
        panel.read_with(cx, |p, _| assert!(p.draft.is_some()));
    }

    #[test]
    fn terminal_profile_draft_validation_and_env_filtering() {
        let id = TerminalProfileId::from("custom-test");

        assert_eq!(
            validate_terminal_profile_fields(
                &id,
                TerminalProfileSource::Custom,
                "   ",
                "/bin/zsh",
                "",
                "",
                TerminalProfileIcon::Zsh,
                None,
                false,
                [],
            ),
            Err(ProfileValidationError::EmptyName)
        );

        assert_eq!(
            validate_terminal_profile_fields(
                &id,
                TerminalProfileSource::Custom,
                "My Shell",
                "   ",
                "",
                "",
                TerminalProfileIcon::Zsh,
                None,
                false,
                [],
            ),
            Err(ProfileValidationError::EmptyCommand)
        );

        let long_name = "a".repeat(TERMINAL_PROFILE_NAME_MAX_LEN + 10);

        let built = validate_terminal_profile_fields(
            &id,
            TerminalProfileSource::Custom,
            &format!("  {long_name}  "),
            " /usr/bin/fish ",
            "-l -c \"echo hi\"",
            "   ",
            TerminalProfileIcon::Fish,
            Some("nord".into()),
            true,
            [("  ", "ignored"), (" FOO ", "bar")],
        )
        .expect("valid profile");

        assert_eq!(built.name.chars().count(), TERMINAL_PROFILE_NAME_MAX_LEN);
        assert_eq!(built.command, "/usr/bin/fish");
        assert_eq!(built.args, vec!["-l", "-c", "echo hi"]);
        assert_eq!(built.starting_directory, None);
        assert_eq!(built.env.len(), 1);
        assert_eq!(built.env.get("FOO").map(String::as_str), Some("bar"));
        assert!(built.hidden);
    }

    #[gpui::test]
    async fn terminal_profile_hide_return_path_cancel_and_save_failure(cx: &mut TestAppContext) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, visual_cx) = mount_main_view(runtime, cx);

        let (store, overlays, settings_dialog, panel) = view.read_with(visual_cx, |v, app| {
            let dlg = v.settings_dialog().clone();

            (
                v.state().clone(),
                v.overlays().clone(),
                dlg.clone(),
                dlg.read(app).terminal_panel_for_test().clone(),
            )
        });

        overlays.update(visual_cx, |o, cx| o.open_terminal_settings(cx));
        visual_cx.run_until_parked();

        let (profile_id, cmd_input, cwd_input) = panel.update(visual_cx, |p, cx| {
            p.create_new_profile(cx);

            let draft = p.draft.as_mut().unwrap();

            draft
                .name_input
                .update(cx, |input, cx| input.set_value("Unsaved Profile", cx));

            draft
                .command_input
                .update(cx, |input, cx| input.set_value("/bin/sh", cx));

            draft
                .cwd_input
                .update(cx, |input, cx| input.set_value("/initial/cwd", cx));

            p.scheme_select_open = true;

            (
                draft.profile_id.clone(),
                draft.command_input.clone(),
                draft.cwd_input.clone(),
            )
        });

        // Leaving and returning closes popovers while keeping unsaved explicit-save draft edits.
        settings_dialog.update(visual_cx, |dlg, cx| {
            dlg.set_section_for_test(SettingsSection::General, cx);
        });

        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, cx| {
            assert!(!p.scheme_select_open);
            assert_eq!(
                p.draft.as_ref().unwrap().name_input.read(cx).text(),
                "Unsaved Profile"
            );
        });

        settings_dialog.update(visual_cx, |dlg, cx| {
            dlg.set_section_for_test(SettingsSection::Terminal, cx);
        });

        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, cx| {
            assert_eq!(p.draft.as_ref().unwrap().profile_id, profile_id);
            assert_eq!(
                p.draft.as_ref().unwrap().name_input.read(cx).text(),
                "Unsaved Profile"
            );
        });

        // Canceling the path picker leaves command & cwd untouched without modifying store.
        let rev_before_browse = store.read_with(visual_cx, |s, _| s.settings_revision());

        panel.update(visual_cx, |p, cx| p.browse_command_path(cx));

        assert!(visual_cx.did_prompt_for_paths());

        visual_cx.simulate_path_prompt_response(|_| None);
        visual_cx.run_until_parked();

        assert_eq!(
            cmd_input.read_with(visual_cx, |i, _| i.text().to_string()),
            "/bin/sh"
        );
        assert_eq!(
            store.read_with(visual_cx, |s, _| s.settings_revision()),
            rev_before_browse
        );

        let chosen_cwd = dir.path().join("work");

        panel.update(visual_cx, |p, cx| p.browse_starting_directory(cx));

        assert!(visual_cx.did_prompt_for_paths());

        visual_cx.simulate_path_prompt_response({
            let chosen = chosen_cwd.clone();

            move |_| Some(vec![chosen])
        });

        visual_cx.run_until_parked();

        assert_eq!(
            cwd_input.read_with(visual_cx, |i, _| i.text().to_string()),
            chosen_cwd.to_string_lossy()
        );
        assert_eq!(
            store.read_with(visual_cx, |s, _| s.settings_revision()),
            rev_before_browse
        );

        // Save failure on empty command sets validation_error and preserves the rest of the draft.
        cmd_input.update(visual_cx, |input, cx| input.set_value("   ", cx));

        panel.update(visual_cx, |p, cx| p.save_draft(cx));
        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, cx| {
            let draft = p.draft.as_ref().unwrap();

            assert!(draft.validation_error.is_some());
            assert_eq!(draft.name_input.read(cx).text(), "Unsaved Profile");
        });

        assert_eq!(
            store.read_with(visual_cx, |s, _| s.settings_revision()),
            rev_before_browse
        );

        // Fixing command clears validation_error and persists the profile.
        cmd_input.update(visual_cx, |input, cx| input.set_value("/bin/zsh", cx));

        panel.update(visual_cx, |p, cx| p.save_draft(cx));
        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, _| {
            assert!(p.draft.as_ref().unwrap().validation_error.is_none());
        });

        let saved = store.read_with(visual_cx, |s, _| {
            s.preferences()
                .terminal
                .profiles
                .iter()
                .find(|p| p.id == profile_id)
                .cloned()
                .expect("profile persisted")
        });

        assert_eq!(saved.name, "Unsaved Profile");
        assert_eq!(saved.command, "/bin/zsh");
        assert_eq!(
            saved.starting_directory.as_deref(),
            Some(chosen_cwd.to_string_lossy().as_ref())
        );
    }
}
