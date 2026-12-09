//! Terminal settings panel covering prompt layout, command blocks, shell integration,
//! macOS Option-as-Meta, and the master-detail Terminal Profiles manager.

use std::collections::BTreeMap;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_protocol::id::TerminalProfileId;
use nmd_protocol::terminal::{
    TERMINAL_COLOR_SCHEME_FOLLOW_APP, TERMINAL_PROFILE_NAME_MAX_LEN, TerminalPreferencesPatch,
    TerminalProfile, TerminalProfileIcon, TerminalProfileSource, TerminalPromptPosition,
};
use nmd_protocol::terminal_theme::list_all_terminal_color_schemes;
use nmd_terminal::{detect_terminal_profiles, format_args, parse_args, resolve_default_shell};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, OVERLAY_PRIORITY_DIALOG,
    Scrollbar, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption, SettingGroup,
    SettingRow, TextInputView, Theme, ToastTone, ToggleSwitch, UiLocale, UiSize, UiTone,
    parse_css_color, tr,
};
use uuid::Uuid;

use super::ShellOverlayState;
use crate::app_store::AppStore;
use crate::terminal_format::terminal_profile_icon;

const TERMINAL_SETTINGS_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;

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
        let name_val = profile.name.clone();
        let cmd_val = profile.command.clone();
        let args_val = format_args(&profile.args);
        let cwd_val = profile.starting_directory.clone().unwrap_or_default();

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_settings.profile_name_placeholder"))
                .value(name_val)
        });

        let command_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_settings.profile_command_placeholder"))
                .value(cmd_val)
        });

        let args_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_settings.profile_args_placeholder"))
                .value(args_val)
        });

        let cwd_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_settings.profile_cwd_placeholder"))
                .value(cwd_val)
        });

        let mut env_rows = Vec::with_capacity(profile.env.len());
        let mut next_env_row_id = 1u64;

        for (k, v) in &profile.env {
            let key_val = k.clone();
            let val_str = v.clone();

            let key_input = cx.new(|cx| {
                TextInputView::new(cx)
                    .rounded_rect()
                    .placeholder(tr!(cx, "terminal_settings.env_key_placeholder"))
                    .value(key_val)
            });

            let value_input = cx.new(|cx| {
                TextInputView::new(cx)
                    .rounded_rect()
                    .placeholder(tr!(cx, "terminal_settings.env_value_placeholder"))
                    .value(val_str)
            });

            env_rows.push(EnvDraftRow {
                id: next_env_row_id,
                key_input,
                value_input,
            });

            next_env_row_id += 1;
        }

        Self {
            profile_id: profile.id.clone(),
            source: profile.source,
            name_input,
            command_input,
            args_input,
            cwd_input,
            icon: profile.icon,
            color_scheme_id: profile.color_scheme_id.clone(),
            hidden: profile.hidden,
            env_rows,
            next_env_row_id,
            validation_error: None,
        }
    }

    fn push_empty_env_row(&mut self, cx: &mut App) {
        let key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_settings.env_key_placeholder"))
        });

        let value_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_settings.env_value_placeholder"))
        });

        let id = self.next_env_row_id;

        self.next_env_row_id += 1;

        self.env_rows.push(EnvDraftRow {
            id,
            key_input,
            value_input,
        });
    }
}

pub(crate) struct TerminalSettingsPanel {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    selected_profile_id: Option<TerminalProfileId>,
    draft: Option<ProfileDraft>,
    scheme_select_open: bool,
    scanning: bool,
    rail_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl TerminalSettingsPanel {
    pub fn new(
        store: Entity<AppStore>,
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

        let store_sub = cx.observe(&store, |this, store, cx| {
            this.reconcile_selection(&store, cx);

            cx.notify();
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            selected_profile_id,
            draft,
            scheme_select_open: false,
            scanning: false,
            rail_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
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

    fn reconcile_selection(&mut self, store: &Entity<AppStore>, cx: &mut Context<Self>) {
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
        let profile = self
            .store
            .read(cx)
            .merged_terminal_profiles()
            .into_iter()
            .find(|p| p.id == profile_id);

        self.scheme_select_open = false;

        if let Some(profile) = profile {
            self.selected_profile_id = Some(profile.id.clone());
            self.draft = Some(ProfileDraft::from_profile(&profile, cx));
        }

        cx.notify();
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

                overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "terminal_settings.scan_done_toast", count = count),
                        None,
                        cx,
                    );
                });

                cx.notify();
            });
        })
        .detach();
    }

    fn create_new_profile(&mut self, cx: &mut Context<Self>) {
        let new_profile = TerminalProfile {
            id: TerminalProfileId::from(format!("custom-{}", Uuid::new_v4())),
            name: tr!(cx, "terminal_settings.new_profile").to_string(),
            command: resolve_default_shell(),
            args: Vec::new(),
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Custom,
            hidden: false,
            source: TerminalProfileSource::Custom,
            color_scheme_id: None,
        };

        let mut profiles = self.store.read(cx).preferences().terminal.profiles.clone();

        profiles.push(new_profile.clone());

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    profiles: Some(profiles),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        self.selected_profile_id = Some(new_profile.id.clone());
        self.draft = Some(ProfileDraft::from_profile(&new_profile, cx));
        self.scheme_select_open = false;

        cx.notify();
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

        let mut profiles = self.store.read(cx).preferences().terminal.profiles.clone();

        profiles.push(cloned.clone());

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    profiles: Some(profiles),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        self.selected_profile_id = Some(cloned.id.clone());
        self.draft = Some(ProfileDraft::from_profile(&cloned, cx));

        cx.notify();
    }

    fn set_selected_as_default(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.selected_profile_id.clone() else {
            return;
        };

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    default_profile_id: Some(Some(profile_id)),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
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

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    profiles: Some(profiles),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        self.draft = Some(ProfileDraft::from_profile(&detected, cx));

        let name = detected.name;

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Info,
                tr!(cx, "terminal_settings.reset_toast", name = name.as_str()),
                None,
                cx,
            );
        });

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

        let next_default = if current_default.as_ref() == Some(&profile_id) {
            Some(None)
        } else {
            None
        };

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    profiles: Some(profiles),
                    default_profile_id: next_default,
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        let store = self.store.clone();

        self.selected_profile_id = None;

        self.reconcile_selection(&store, cx);

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Info,
                tr!(
                    cx,
                    "terminal_settings.deleted_toast",
                    name = deleted_name.as_str()
                ),
                None,
                cx,
            );
        });

        cx.notify();
    }

    fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };

        let raw_name = draft.name_input.read(cx).text().trim().to_string();
        let raw_command = draft.command_input.read(cx).text().trim().to_string();
        let raw_args = draft.args_input.read(cx).text().to_string();
        let raw_cwd = draft.cwd_input.read(cx).text().trim().to_string();

        if raw_name.is_empty() {
            draft.validation_error = Some(tr!(cx, "terminal_settings.error_empty_name"));

            cx.notify();

            return;
        }

        if raw_command.is_empty() {
            draft.validation_error = Some(tr!(cx, "terminal_settings.error_empty_command"));

            cx.notify();

            return;
        }

        let mut env = BTreeMap::new();

        for row in &draft.env_rows {
            let key = row.key_input.read(cx).text().trim().to_string();

            if !key.is_empty() {
                let value = row.value_input.read(cx).text().to_string();

                env.insert(key, value);
            }
        }

        draft.validation_error = None;

        let saved_name = truncate_profile_name(&raw_name);

        let updated = TerminalProfile {
            id: draft.profile_id.clone(),
            name: saved_name.clone(),
            command: raw_command,
            args: parse_args(&raw_args),
            starting_directory: (!raw_cwd.is_empty()).then_some(raw_cwd),
            env,
            icon: draft.icon,
            hidden: draft.hidden,
            source: draft.source,
            color_scheme_id: draft.color_scheme_id.clone(),
        };

        let mut profiles = self.store.read(cx).preferences().terminal.profiles.clone();

        if let Some(slot) = profiles.iter_mut().find(|p| p.id == updated.id) {
            *slot = updated;
        } else {
            profiles.push(updated);
        }

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    profiles: Some(profiles),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Success,
                tr!(
                    cx,
                    "terminal_settings.saved_toast",
                    name = saved_name.as_str()
                ),
                None,
                cx,
            );
        });

        cx.notify();
    }

    fn browse_command_path(&self, cx: &mut Context<Self>) {
        let Some(input) = self.draft.as_ref().map(|d| d.command_input.clone()) else {
            return;
        };

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!(cx, "terminal_settings.profile_command")),
            file_types: Vec::new(),
        });

        cx.spawn(async move |_this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let text = path.to_string_lossy().into_owned();

                input.update(cx, |input, cx| {
                    input.set_value(text, cx);
                });
            }
        })
        .detach();
    }

    fn browse_starting_directory(&self, cx: &mut Context<Self>) {
        let Some(input) = self.draft.as_ref().map(|d| d.cwd_input.clone()) else {
            return;
        };

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!(cx, "terminal_settings.profile_cwd")),
            file_types: Vec::new(),
        });

        cx.spawn(async move |_this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let text = path.to_string_lossy().into_owned();

                input.update(cx, |input, cx| {
                    input.set_value(text, cx);
                });
            }
        })
        .detach();
    }

    fn render_behavior_card(&self, cx: &Context<Self>) -> AnyElement {
        let prefs = &self.store.read(cx).preferences().terminal;

        let prompt_index = match prefs.prompt_position {
            TerminalPromptPosition::Bottom => 0,
            TerminalPromptPosition::Top => 1,
        };

        let command_blocks = prefs.command_blocks;
        let shell_integration = prefs.shell_integration;
        let option_as_meta = prefs.option_as_meta;

        let store_prompt = self.store.clone();
        let store_blocks = self.store.clone();
        let store_integration = self.store.clone();
        let store_meta = self.store.clone();

        SettingGroup::new()
            .title(tr!(cx, "terminal_settings.behavior_group"))
            .row(
                SettingRow::new(tr!(cx, "terminal_settings.prompt_position"))
                    .description(tr!(cx, "terminal_settings.prompt_position_desc"))
                    .control(
                        SegmentedControl::new(
                            "settings-terminal-prompt-pos",
                            vec![
                                SegmentOption::text(tr!(cx, "terminal_settings.prompt_bottom")),
                                SegmentOption::text(tr!(cx, "terminal_settings.prompt_top")),
                            ],
                            prompt_index,
                        )
                        .on_select(move |&idx, _window, cx| {
                            let next = if idx == 1 {
                                TerminalPromptPosition::Top
                            } else {
                                TerminalPromptPosition::Bottom
                            };

                            store_prompt.update(cx, |store, cx| {
                                store.patch_terminal_preferences(
                                    TerminalPreferencesPatch {
                                        prompt_position: Some(next),
                                        ..TerminalPreferencesPatch::default()
                                    },
                                    cx,
                                );
                            });
                        }),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "terminal_settings.command_blocks"))
                    .description(tr!(cx, "terminal_settings.command_blocks_desc"))
                    .control(
                        ToggleSwitch::new("settings-terminal-command-blocks", command_blocks)
                            .on_toggle(move |&enabled, _window, cx| {
                                store_blocks.update(cx, |store, cx| {
                                    store.patch_terminal_preferences(
                                        TerminalPreferencesPatch {
                                            command_blocks: Some(enabled),
                                            ..TerminalPreferencesPatch::default()
                                        },
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "terminal_settings.shell_integration"))
                    .description(tr!(cx, "terminal_settings.shell_integration_desc"))
                    .control(
                        ToggleSwitch::new("settings-terminal-shell-integration", shell_integration)
                            .on_toggle(move |&enabled, _window, cx| {
                                store_integration.update(cx, |store, cx| {
                                    store.patch_terminal_preferences(
                                        TerminalPreferencesPatch {
                                            shell_integration: Some(enabled),
                                            ..TerminalPreferencesPatch::default()
                                        },
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "terminal_settings.option_as_meta"))
                    .description(tr!(cx, "terminal_settings.option_as_meta_desc"))
                    .control(
                        ToggleSwitch::new("settings-terminal-option-as-meta", option_as_meta)
                            .on_toggle(move |&enabled, _window, cx| {
                                store_meta.update(cx, |store, cx| {
                                    store.patch_terminal_preferences(
                                        TerminalPreferencesPatch {
                                            option_as_meta: Some(enabled),
                                            ..TerminalPreferencesPatch::default()
                                        },
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
            .into_any_element()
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

        let custom_schemes = store_ref.preferences().terminal.color_schemes.clone();
        let all_schemes = list_all_terminal_color_schemes(&custom_schemes);

        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(14.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "terminal_settings.profiles_group")),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "terminal_settings.profiles_desc")),
                    ),
            )
            .child(
                div()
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
                    ),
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
            let hover_bg = theme.bg_control_hover;

            for (idx, profile) in merged.iter().enumerate() {
                let selected = self.selected_profile_id.as_ref() == Some(&profile.id);
                let is_default = effective_default_id.as_ref() == Some(&profile.id);
                let pid = profile.id.clone();

                let mut row = div()
                    .id(("terminal-profile-rail-item", idx))
                    .debug_selector({
                        let id = profile.id.clone();

                        move || format!("terminal-profile-item:{}", id.as_str())
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .w_full()
                    .px(px(8.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.select_profile(pid.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                Icon::new(terminal_profile_icon(Some(profile.icon)))
                                    .size(px(14.0))
                                    .color(if selected {
                                        theme.accent
                                    } else {
                                        theme.fg_muted
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if profile.hidden {
                                        theme.fg_muted
                                    } else {
                                        theme.fg_primary
                                    })
                                    .child(profile.name.clone()),
                            ),
                    );

                let mut badges = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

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

                row = row.child(badges);

                if selected {
                    row = row.bg(theme.bg_control);
                }

                rail_items = rail_items.child(row);
            }
        }

        let left_rail = div()
            .relative()
            .w(px(218.0))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_frame)
            .child(
                div()
                    .id("terminal-profiles-rail-scroll")
                    .debug_selector(|| "terminal-profiles-rail-scroll".to_string())
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.rail_scroll)
                    .child(rail_items),
            )
            .child(Scrollbar::vertical(self.rail_scroll.clone()));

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

            let icon_hover = theme.bg_control_hover;

            for &icon_opt in ALL_PROFILE_ICONS {
                let active = draft.icon == icon_opt;

                icon_row = icon_row.child(
                    div()
                        .id(("terminal-profile-icon-opt", icon_opt as usize))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(30.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(if active {
                            theme.accent
                        } else {
                            theme.border_subtle
                        })
                        .bg(if active {
                            theme.accent_soft
                        } else {
                            theme.bg_control
                        })
                        .cursor_pointer()
                        .hover(move |s| s.bg(icon_hover))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            if let Some(d) = this.draft.as_mut() {
                                d.icon = icon_opt;

                                cx.notify();
                            }
                        }))
                        .child(
                            Icon::new(terminal_profile_icon(Some(icon_opt)))
                                .size(px(15.0))
                                .color(if active {
                                    theme.accent
                                } else {
                                    theme.fg_secondary
                                }),
                        ),
                );
            }

            let mut scheme_values: Vec<Option<String>> =
                vec![None, Some(TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string())];

            let mut scheme_options = vec![
                SelectOption::new(tr!(cx, "terminal_settings.profile_scheme_inherit")),
                SelectOption::new(tr!(cx, "terminal_appearance.follow_app_theme")),
            ];

            for scheme in &all_schemes {
                let bg = parse_css_color(&scheme.background).unwrap_or(theme.bg_canvas);
                let fg = parse_css_color(&scheme.foreground).unwrap_or(theme.fg_primary);

                scheme_values.push(Some(scheme.id.clone()));

                scheme_options
                    .push(SelectOption::new(scheme.name.clone()).leading_split_color(bg, fg));
            }

            let selected_scheme_idx = scheme_values
                .iter()
                .position(|val| val == &draft.color_scheme_id)
                .unwrap_or(0);

            let scheme_select = Select::new(
                "terminal-profile-scheme-select",
                scheme_options,
                selected_scheme_idx,
                self.scheme_select_open,
            )
            .align(SelectAlign::Right)
            .min_width(px(196.0))
            .priority(TERMINAL_SETTINGS_SELECT_PRIORITY)
            .on_open_change(cx.listener(|this, open: &bool, _window, cx| {
                this.scheme_select_open = *open;

                cx.notify();
            }))
            .on_select(cx.listener(move |this, idx: &usize, _window, cx| {
                if let Some(next_val) = scheme_values.get(*idx).cloned()
                    && let Some(d) = this.draft.as_mut()
                {
                    d.color_scheme_id = next_val;
                    this.scheme_select_open = false;

                    cx.notify();
                }
            }));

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
                                d.push_empty_env_row(cx);

                                cx.notify();
                            }
                        })),
                ),
            );

            let mut form =
                div()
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
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().flex_1().min_w_0().child(draft.command_input.clone()))
                            .child(
                                Button::new(
                                    "terminal-profile-browse-cmd",
                                    tr!(cx, "terminal_settings.browse"),
                                )
                                .size(UiSize::Sm)
                                .secondary()
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.browse_command_path(cx);
                                    },
                                )),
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
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().flex_1().min_w_0().child(draft.cwd_input.clone()))
                            .child(
                                Button::new(
                                    "terminal-profile-browse-cwd",
                                    tr!(cx, "terminal_settings.browse"),
                                )
                                .size(UiSize::Sm)
                                .secondary()
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.browse_starting_directory(cx);
                                    },
                                )),
                            ),
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "terminal_settings.profile_scheme")),
                            )
                            .child(scheme_select),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.fg_primary)
                                            .child(tr!(cx, "terminal_settings.profile_hidden")),
                                    )
                                    .child(
                                        div().text_size(px(11.5)).text_color(theme.fg_muted).child(
                                            tr!(cx, "terminal_settings.profile_hidden_desc"),
                                        ),
                                    ),
                            )
                            .child(
                                ToggleSwitch::new("terminal-profile-hidden", draft.hidden)
                                    .on_toggle(cx.listener(|this, &hidden, _window, cx| {
                                        if let Some(d) = this.draft.as_mut() {
                                            d.hidden = hidden;

                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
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

        let right_detail = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.bg_panel)
            .child(
                div()
                    .id("terminal-profiles-detail-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .child(detail_content),
            )
            .child(Scrollbar::vertical(self.detail_scroll.clone()));

        div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .overflow_hidden()
            .child(toolbar)
            .child(
                div()
                    .flex()
                    .w_full()
                    .h(px(430.0))
                    .child(left_rail)
                    .child(right_detail),
            )
            .into_any_element()
    }
}

impl Render for TerminalSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "settings-terminal-panel".to_string())
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(self.render_behavior_card(cx))
            .child(self.render_profiles_section(cx))
    }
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
