//! Toolbar, master rail, provider identity/runtime detail sections, and confirm submodals.

use gpui::{
    AnyElement, ClipboardItem, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use nmd_chat::drivers::driver_for_kind;
use nmd_chat::provider_ops::{
    build_command_preview, default_mode_option_for_provider, resolve_provider_default_mode,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::tr;
use nmd_protocol::provider::ProviderStatusState;
use nmd_storage::provider::{
    DEFAULT_CUSTOM_CACHE_TTL_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES, PROMPT_CACHE_TTL_MIN_MINUTES,
    PromptCacheTtl, ProviderOptions,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, ConfirmDialog, Disableable, Divider, Icon, IconButton, IconName,
    RailSectionLabel, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption,
    SettingGroup, SettingRow, StatusDot, ToastTone, ToggleSwitch, UiSize, UiTone,
};

use super::env_editor::EnvEditorTarget;
use super::helpers::{
    build_api_protocol_select_options, custom_api_field_labels, driver_display_label,
    render_verify_banner, section_block,
};
use super::{
    ACP_ICON_OPTIONS, ActiveSelectMenu, PROVIDERS_SELECT_PRIORITY, ProviderDraft,
    ProvidersSettingsPanel, ProvidersSubmodal, RailSelection,
};
use crate::app_runtime::now_ms;
use crate::app_state::format_relative_time;
use crate::utils::resolve_provider_logo;

impl ProvidersSettingsPanel {
    pub(super) fn render_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let providers = store.providers();
        let total = providers.len();
        let enabled_count = providers.iter().filter(|p| p.enabled).count();

        let checked_label = match store.providers_last_checked_ms() {
            Some(ts) => {
                let rel = format_relative_time(ts, now_ms());

                tr!(cx, "providers_page.checked_ago", time = rel)
            }
            None => tr!(cx, "providers_page.checked_never"),
        };

        let refresh_btn = Button::new(
            "providers-refresh-all",
            if self.probing_all {
                tr!(cx, "providers_page.checking")
            } else {
                tr!(cx, "providers_page.refresh_status")
            },
        )
        .size(UiSize::Xs)
        .secondary()
        .icon(IconName::RefreshCw)
        .loading(self.probing_all)
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.refresh_all_statuses(cx);
        }));

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        Badge::new(tr!(
                            cx,
                            "providers_page.enabled_summary",
                            enabled = enabled_count,
                            total = total
                        ))
                        .tone(UiTone::Neutral),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(checked_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(refresh_btn)
                    .child(
                        Button::new("providers-add-btn", tr!(cx, "providers_page.add_provider"))
                            .size(UiSize::Sm)
                            .primary()
                            .icon(IconName::Plus)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.open_add_provider_wizard(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_master_rail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let providers = store.providers().to_vec();
        let default_id = store.default_provider_id().clone();

        let global_env_active_count = store
            .global_env()
            .iter()
            .filter(|entry| entry.enabled && !entry.name.trim().is_empty())
            .count();

        let hover_bg = theme.bg_control_hover;

        let mut list = div().flex().flex_col().gap(px(4.0)).p(px(10.0)).child(
            div()
                .px(px(8.0))
                .pb(px(4.0))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_muted)
                .child(tr!(cx, "providers_page.rail_providers")),
        );

        for (index, provider) in providers.iter().enumerate() {
            let selected = self.selection == RailSelection::Provider(provider.id.clone());
            let is_default = provider.id == default_id;
            let status_snap = store.provider_status(&provider.id);

            let (dot_tone, status_subtitle) = if !provider.enabled {
                (UiTone::Neutral, tr!(cx, "providers_page.status_disabled"))
            } else if self.probing_all && status_snap.is_none() {
                (UiTone::Neutral, tr!(cx, "providers_page.checking"))
            } else if let Some(snap) = status_snap {
                match snap.status {
                    ProviderStatusState::Ready => {
                        let label = snap
                            .version
                            .as_ref()
                            .map(|ver| SharedString::from(format!("v{ver}")))
                            .unwrap_or_else(|| tr!(cx, "providers_page.status_ready"));

                        (UiTone::Ok, label)
                    }
                    ProviderStatusState::NotFound => {
                        (UiTone::Danger, tr!(cx, "providers_page.status_not_found"))
                    }
                    ProviderStatusState::Error => {
                        (UiTone::Danger, tr!(cx, "providers_page.status_error"))
                    }
                    ProviderStatusState::Disabled => {
                        (UiTone::Neutral, tr!(cx, "providers_page.status_disabled"))
                    }
                }
            } else {
                (UiTone::Neutral, tr!(cx, "providers_page.status_unknown"))
            };

            let logo = resolve_provider_logo(Some(provider.kind()), Some(provider.icon.as_str()));
            let provider_id_select = provider.id.clone();
            let provider_id_toggle = provider.id.clone();

            let mut title_row = div().flex().items_center().gap(px(5.0)).min_w_0().child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.5))
                    .font_weight(if selected {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if provider.enabled {
                        theme.fg_primary
                    } else {
                        theme.fg_muted
                    })
                    .child(provider.name.clone()),
            );

            if is_default {
                title_row = title_row.child(
                    Badge::new(tr!(cx, "providers_page.default_badge")).tone(UiTone::Accent),
                );
            }

            let mut row = div()
                .id(("provider-rail-row", index))
                .debug_selector({
                    let id = provider.id.clone();

                    move || format!("provider-rail-row:{}", id.as_str())
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(9.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.select_provider(provider_id_select.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w_0()
                        .child(
                            ProviderIcon::new(logo)
                                .size(px(16.0))
                                .color(if provider.enabled {
                                    theme.fg_primary
                                } else {
                                    theme.fg_muted
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w_0()
                                .child(title_row)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(StatusDot::new(dot_tone).size(6.0))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(11.0))
                                                .text_color(theme.fg_muted)
                                                .child(status_subtitle),
                                        ),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            ToggleSwitch::new(("provider-enable-toggle", index), provider.enabled)
                                .on_toggle(cx.listener(move |this, &checked, _window, cx| {
                                    this.toggle_provider_enabled(&provider_id_toggle, checked, cx);
                                })),
                        ),
                );

            if selected {
                row = row.bg(theme.bg_control);
            }

            list = list.child(row);
        }

        let global_selected = self.selection == RailSelection::GlobalEnv;

        let mut global_row =
            div()
                .id("provider-rail-global-env")
                .debug_selector(|| "provider-rail-global-env".to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(9.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.select_global_env(cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(Icon::new(IconName::KeyRound).size(px(15.0)).color(
                            if global_selected {
                                theme.fg_primary
                            } else {
                                theme.fg_muted
                            },
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.5))
                                .font_weight(if global_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if global_selected {
                                    theme.fg_primary
                                } else {
                                    theme.fg_muted
                                })
                                .child(tr!(cx, "providers_page.global_env")),
                        ),
                );

        if global_env_active_count > 0 {
            global_row = global_row
                .child(Badge::new(global_env_active_count.to_string()).tone(UiTone::Neutral));
        }

        if global_selected {
            global_row = global_row.bg(theme.bg_control);
        }

        list.child(div().my(px(6.0)).child(Divider::horizontal()))
            .child(RailSectionLabel::new(tr!(cx, "providers_page.rail_shared")))
            .child(global_row)
            .into_any_element()
    }

    pub(super) fn render_provider_detail(&self, cx: &Context<Self>) -> AnyElement {
        let Some(draft) = &self.provider_draft else {
            return div().into_any_element();
        };

        let theme = cx.theme();
        let store = self.store.read(cx);
        let is_default = store.default_provider_id() == &draft.base.id;
        let provider_id = draft.base.id.clone();
        let provider_name = draft.name_input.read(cx).text().trim().to_string();

        let display_title = if provider_name.is_empty() {
            draft.base.name.clone()
        } else {
            provider_name
        };

        let logo = resolve_provider_logo(Some(draft.base.kind()), Some(draft.base.icon.as_str()));
        let driver_label = driver_display_label(draft.base.kind());

        let mut left_actions = div().flex().items_center().gap(px(6.0));

        if !is_default && draft.base.enabled {
            let id_for_default = provider_id.clone();

            left_actions = left_actions.child(
                Button::new(
                    "provider-set-default",
                    tr!(cx, "providers_page.set_default"),
                )
                .size(UiSize::Sm)
                .secondary()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_as_default_provider(id_for_default.clone(), cx);
                })),
            );
        }

        left_actions = left_actions.child(
            Button::new(
                "provider-verify-btn",
                if draft.verifying {
                    tr!(cx, "providers_page.verifying")
                } else {
                    tr!(cx, "providers_page.verify")
                },
            )
            .size(UiSize::Sm)
            .secondary()
            .icon(IconName::Play)
            .disabled(draft.verifying)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.verify_current_draft(cx);
            })),
        );

        if draft.base.is_builtin {
            let id_reset = provider_id.clone();
            let name_reset = display_title.clone();

            left_actions = left_actions.child(
                Button::new(
                    "provider-reset-btn",
                    tr!(cx, "providers_page.reset_default"),
                )
                .size(UiSize::Sm)
                .ghost()
                .icon(IconName::RotateCcw)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.submodal = Some(ProvidersSubmodal::ConfirmReset {
                        provider_id: id_reset.clone(),
                        name: name_reset.clone(),
                    });

                    cx.notify();
                })),
            );
        } else {
            let id_del = provider_id.clone();
            let name_del = display_title.clone();

            left_actions = left_actions.child(
                IconButton::new("provider-delete-btn", IconName::Trash)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.submodal = Some(ProvidersSubmodal::ConfirmDelete {
                            provider_id: id_del.clone(),
                            name: name_del.clone(),
                        });

                        cx.notify();
                    })),
            );
        }

        let mut title_row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .min_w_0()
            .child(
                ProviderIcon::new(logo)
                    .size(px(20.0))
                    .color(theme.fg_primary),
            )
            .child(
                div()
                    .debug_selector(|| "provider-detail-title".to_string())
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(16.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(display_title.clone()),
            );

        if !display_title.eq_ignore_ascii_case(driver_label) {
            title_row = title_row.child(Badge::new(driver_label).tone(UiTone::Neutral));
        }

        title_row = title_row.child(
            Badge::new(if draft.base.is_builtin {
                tr!(cx, "providers_page.builtin_badge")
            } else {
                tr!(cx, "providers_page.custom_badge")
            })
            .tone(UiTone::Neutral),
        );

        if is_default {
            title_row = title_row
                .child(Badge::new(tr!(cx, "providers_page.default_badge")).tone(UiTone::Accent));
        }

        let header = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(title_row)
            .child(left_actions);

        let mut body = div().flex().flex_col().gap(px(18.0)).w_full().child(header);

        if let Some(verify_snap) = &draft.verify_result {
            body = body.child(render_verify_banner(verify_snap, cx));
        }

        body = body
            .child(self.render_identity_and_runtime_section(draft, cx))
            .child(self.render_prompt_cache_section(draft, cx))
            .child(self.render_models_section(draft, cx))
            .child(self.render_env_section(EnvEditorTarget::Provider, cx));

        body.into_any_element()
    }

    pub(super) fn render_identity_and_runtime_section(
        &self,
        draft: &ProviderDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "providers_page.display_name"))
                .stacked()
                .control(draft.name_input.clone()),
        );

        if matches!(draft.base.options, ProviderOptions::Acp(_)) {
            let hover_bg = theme.bg_control_hover;

            let mut icon_row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .w_full();

            for (index, &(key, logo)) in ACP_ICON_OPTIONS.iter().enumerate() {
                let selected = ProviderLogo::from_icon_key(&draft.base.icon) == Some(logo);

                let mut chip = div()
                    .id(("acp-icon-choice", index))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if selected {
                        theme.accent_border
                    } else {
                        theme.border_subtle
                    })
                    .bg(if selected {
                        theme.accent_soft
                    } else {
                        theme.bg_panel
                    })
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(draft) = &mut this.provider_draft {
                            draft.base.icon = key.to_string();

                            this.save_discrete_provider_change(cx);
                        }
                    }))
                    .child(ProviderIcon::new(Some(logo)).size(px(15.0)));

                if selected {
                    chip = chip.text_color(theme.accent);
                }

                icon_row = icon_row.child(chip);
            }

            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.icon_label"))
                    .stacked()
                    .control(icon_row),
            );
        }

        let binary_label = if matches!(draft.base.options, ProviderOptions::Acp(_)) {
            tr!(cx, "providers_page.command_label")
        } else {
            tr!(cx, "providers_page.binary_path")
        };

        group = group.row(
            SettingRow::new(binary_label)
                .stacked()
                .control(draft.binary_input.clone()),
        );

        let dir_label = match &draft.base.options {
            ProviderOptions::Claude(_) => Some(tr!(cx, "providers_page.config_dir_claude")),
            ProviderOptions::Codex(_) => Some(tr!(cx, "providers_page.config_dir_codex")),
            ProviderOptions::Dsh(_) => Some(tr!(cx, "providers_page.config_dir_dsh")),
            ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => None,
        };

        if let Some(label) = dir_label {
            let dir_input_for_browse = draft.dir_input.clone();
            let prompt_label = label.clone();

            group = group.row(
                SettingRow::new(label).stacked().control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .w_full()
                        .child(div().flex_1().min_w_0().child(draft.dir_input.clone()))
                        .child(
                            Button::new("provider-browse-dir", tr!(cx, "common.browse"))
                                .size(UiSize::Sm)
                                .secondary()
                                .icon(IconName::FolderOpen)
                                .on_click(cx.listener(move |this, _event, window, cx| {
                                    this.browse_directory_for_input(
                                        dir_input_for_browse.clone(),
                                        prompt_label.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                ),
            );
        }

        let (endpoint_label, api_key_label) = custom_api_field_labels(&draft.base.options, cx);

        group = group.row(
            SettingRow::new(endpoint_label).stacked().control(
                div()
                    .debug_selector(|| "provider-api-endpoint".to_string())
                    .w_full()
                    .child(draft.api_endpoint_input.clone()),
            ),
        );

        let (protocol_values, protocol_options) =
            build_api_protocol_select_options(&draft.base.options, cx);

        let selected_protocol_index = protocol_values
            .iter()
            .position(|val| *val == draft.base.options.custom_api_protocol())
            .unwrap_or(0);

        let protocol_select_open = self.active_select == Some(ActiveSelectMenu::ApiProtocol);

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.custom_api_protocol")).control(
                div()
                    .debug_selector(|| "provider-api-protocol".to_string())
                    .child(
                        Select::new(
                            "provider-api-protocol-select",
                            protocol_options,
                            selected_protocol_index,
                            protocol_select_open,
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(184.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            let next = open.then_some(ActiveSelectMenu::ApiProtocol);

                            if this.active_select != next {
                                this.active_select = next;

                                cx.notify();
                            }
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                let was_open = this.active_select.take().is_some();
                                let chosen = protocol_values.get(index).copied().flatten();

                                if !this.set_draft_api_protocol(chosen, cx) && was_open {
                                    cx.notify();
                                }
                            },
                        )),
                    ),
            ),
        );

        let api_key_has_typed = !draft.api_key_input.read(cx).text().is_empty();
        let api_key_redacted = draft.api_key_redacted;
        let api_key_revealed = draft.api_key_revealed;

        let mut api_key_row = div().flex().items_center().gap(px(6.0)).w_full().child(
            div()
                .debug_selector(|| "provider-api-key".to_string())
                .flex_1()
                .min_w_0()
                .child(draft.api_key_input.clone()),
        );

        if api_key_has_typed {
            api_key_row = api_key_row.child(
                IconButton::new(
                    "provider-api-key-reveal",
                    if api_key_revealed {
                        IconName::EyeOff
                    } else {
                        IconName::Eye
                    },
                )
                .size(UiSize::Sm)
                .ghost()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    if let Some(draft) = &mut this.provider_draft {
                        draft.api_key_revealed = !draft.api_key_revealed;

                        let masked = !draft.api_key_revealed;
                        let input = draft.api_key_input.clone();

                        input.update(cx, |view, cx| {
                            view.set_masked(masked, cx);
                        });

                        cx.notify();
                    }
                })),
            );
        }

        if api_key_redacted {
            api_key_row = api_key_row.child(
                Button::new(
                    "provider-api-key-clear",
                    tr!(cx, "providers_page.clear_api_key"),
                )
                .size(UiSize::Sm)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    let placeholder = tr!(cx, "providers_page.custom_api_key_placeholder");

                    if let Some(draft) = &mut this.provider_draft {
                        draft.api_key_redacted = false;
                        draft.api_key_revealed = false;
                        draft.text_dirty = true;

                        let input = draft.api_key_input.clone();

                        input.update(cx, |view, cx| {
                            view.set_value("", cx);
                            view.set_masked(true, cx);
                            view.set_placeholder(placeholder, cx);
                        });
                    }

                    this.flush_pending_saves(cx);
                })),
            );
        }

        group = group.row(
            SettingRow::new(api_key_label)
                .stacked()
                .control(api_key_row),
        );

        let args_label = if matches!(draft.base.options, ProviderOptions::Acp(_)) {
            tr!(cx, "providers_page.acp_args")
        } else {
            tr!(cx, "providers_page.extra_args")
        };

        group = group.row(
            SettingRow::new(args_label)
                .stacked()
                .control(draft.args_input.clone()),
        );

        let mode_opt = default_mode_option_for_provider(&draft.base);

        let has_native_auto = mode_opt
            .options
            .iter()
            .any(|choice| choice.value.eq_ignore_ascii_case("auto"));

        let has_implicit_default = driver_for_kind(draft.base.kind())
            .implicit_default_mode()
            .is_some();

        let mut perm_options: Vec<SelectOption> = Vec::new();
        let mut perm_values: Vec<Option<String>> = Vec::new();

        if !has_native_auto && !has_implicit_default {
            perm_options.push(SelectOption::new("Auto"));
            perm_values.push(None);
        }

        for choice in &mode_opt.options {
            let opt = if let Some(desc) = &choice.description {
                SelectOption::with_description(choice.name.clone(), desc.clone())
            } else {
                SelectOption::new(choice.name.clone())
            };

            perm_options.push(opt.warn_highlight(choice.is_elevated_permission));
            perm_values.push(Some(choice.value.clone()));
        }

        let effective_default_mode = resolve_provider_default_mode(&draft.base);

        let selected_perm_index = effective_default_mode
            .as_deref()
            .and_then(|target| {
                perm_values
                    .iter()
                    .position(|val| val.as_deref() == Some(target))
            })
            .or_else(|| perm_values.iter().position(Option::is_none))
            .unwrap_or(0);

        let selected_perm_is_full = perm_values
            .get(selected_perm_index)
            .and_then(|val| val.as_deref())
            .is_some_and(|val| {
                mode_opt
                    .options
                    .iter()
                    .any(|choice| choice.value == val && choice.is_elevated_permission)
            });

        let perm_select_open = self.active_select == Some(ActiveSelectMenu::Permission);

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.default_permission")).control(
                Select::new(
                    "provider-default-permission",
                    perm_options,
                    selected_perm_index,
                    perm_select_open,
                )
                .align(SelectAlign::Right)
                .min_width(px(164.0))
                .warn_highlight(selected_perm_is_full)
                .priority(PROVIDERS_SELECT_PRIORITY)
                .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                    this.active_select = open.then_some(ActiveSelectMenu::Permission);

                    cx.notify();
                }))
                .on_select(cx.listener(
                    move |this, &index: &usize, _window, cx| {
                        this.active_select = None;

                        let chosen = perm_values.get(index).cloned().flatten();

                        this.mutate_model_settings(cx, |settings| {
                            settings.default_mode = chosen;
                        });
                    },
                )),
            ),
        );

        if let ProviderOptions::Antigravity(opts) = &draft.base.options {
            let auto_allow_mcp = opts.auto_allow_mcp_in_auto_mode;

            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.antigravity_auto_allow_mcp")).control(
                    div()
                        .debug_selector(|| "provider-antigravity-auto-allow-mcp".to_string())
                        .child(
                            ToggleSwitch::new(
                                "provider-antigravity-auto-allow-mcp",
                                auto_allow_mcp,
                            )
                            .on_toggle(cx.listener(
                                |this, &checked, _window, cx| {
                                    if let Some(draft) = &mut this.provider_draft
                                        && let ProviderOptions::Antigravity(opts) =
                                            &mut draft.base.options
                                    {
                                        opts.auto_allow_mcp_in_auto_mode = checked;

                                        this.save_discrete_provider_change(cx);
                                    }
                                },
                            )),
                        ),
                ),
            );
        }

        let debug_log = draft.base.options.debug_log();

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.debug_log")).control(
                ToggleSwitch::new("provider-debug-log", debug_log).on_toggle(cx.listener(
                    |this, &checked, _window, cx| {
                        if let Some(draft) = &mut this.provider_draft {
                            draft.base.options.set_debug_log(checked);

                            this.save_discrete_provider_change(cx);
                        }
                    },
                )),
            ),
        );

        let preview_text = self
            .materialize_provider_draft(cx)
            .map(|cfg| build_command_preview(&cfg, self.store.read(cx).global_env()))
            .unwrap_or_default();

        let copy_preview = preview_text.clone();

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.command_preview"))
                .stacked()
                .header_action(
                    Button::new("provider-copy-preview", tr!(cx, "common.copy"))
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::Copy)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_preview.clone()));

                            this.push_toast(
                                ToastTone::Success,
                                tr!(cx, "providers_page.toast_command_copied"),
                                None,
                                cx,
                            );
                        })),
                )
                .control(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .bg(theme.bg_inline_code)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(theme.fg_primary)
                        .child(preview_text),
                ),
        );

        section_block(tr!(cx, "providers_page.section_identity"), group, theme)
    }

    pub(super) fn render_prompt_cache_section(
        &self,
        draft: &ProviderDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let ttl_index = match draft.base.prompt_cache_ttl {
            None | Some(PromptCacheTtl::Off) => 0,
            Some(PromptCacheTtl::FiveMinutes) => 1,
            Some(PromptCacheTtl::OneHour) => 2,
            Some(PromptCacheTtl::Custom { .. }) => 3,
        };

        let mut group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "providers_page.section_cache")).control(
                SegmentedControl::new(
                    "provider-cache-ttl",
                    vec![
                        SegmentOption::text(tr!(cx, "providers_page.cache_off")),
                        SegmentOption::text(tr!(cx, "providers_page.cache_5m")),
                        SegmentOption::text(tr!(cx, "providers_page.cache_1h")),
                        SegmentOption::text(tr!(cx, "providers_page.cache_custom")),
                    ],
                    ttl_index,
                )
                .on_select(cx.listener(|this, &index, _window, cx| {
                    if let Some(draft) = &mut this.provider_draft {
                        let parsed_custom = draft
                            .cache_minutes_input
                            .read(cx)
                            .text()
                            .trim()
                            .parse::<u32>()
                            .unwrap_or(DEFAULT_CUSTOM_CACHE_TTL_MINUTES)
                            .clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES);

                        draft.base.prompt_cache_ttl = match index {
                            1 => Some(PromptCacheTtl::FiveMinutes),
                            2 => Some(PromptCacheTtl::OneHour),
                            3 => Some(PromptCacheTtl::Custom {
                                minutes: parsed_custom,
                            }),
                            _ => None,
                        };

                        this.save_discrete_provider_change(cx);
                    }
                })),
            ),
        );

        if ttl_index == 3 {
            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.cache_minutes_label"))
                    .control(div().w(px(120.0)).child(draft.cache_minutes_input.clone())),
            );
        }

        section_block(tr!(cx, "providers_page.section_cache"), group, theme)
    }

    pub(super) fn render_submodal(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let submodal = self.submodal.as_ref()?;

        match submodal {
            ProvidersSubmodal::AddProvider(wizard) => Some(self.render_wizard_modal(wizard, cx)),
            ProvidersSubmodal::EditModel(dialog) => Some(self.render_model_edit_modal(dialog, cx)),
            ProvidersSubmodal::PasteEnv(dialog) => Some(self.render_paste_env_modal(dialog, cx)),
            ProvidersSubmodal::ConfirmReset { provider_id, name }
            | ProvidersSubmodal::ConfirmDelete { provider_id, name } => {
                let is_delete = matches!(submodal, ProvidersSubmodal::ConfirmDelete { .. });

                let (dialog_id, title, message, confirm_label) = if is_delete {
                    (
                        "confirm-delete-provider",
                        tr!(
                            cx,
                            "providers_page.confirm_delete_title",
                            name = name.as_str()
                        ),
                        tr!(cx, "providers_page.confirm_delete_message"),
                        tr!(cx, "common.delete"),
                    )
                } else {
                    (
                        "confirm-reset-provider",
                        tr!(
                            cx,
                            "providers_page.confirm_reset_title",
                            name = name.as_str()
                        ),
                        tr!(cx, "providers_page.confirm_reset_message"),
                        tr!(cx, "providers_page.reset_default"),
                    )
                };

                let id_confirm = provider_id.clone();
                let entity_cancel = cx.entity().clone();
                let entity_confirm = cx.entity().clone();

                Some(
                    ConfirmDialog::new(dialog_id, title, message)
                        .confirm_label(confirm_label)
                        .cancel_label(tr!(cx, "common.cancel"))
                        .destructive(true)
                        .on_cancel(move |_window, cx| {
                            entity_cancel.update(cx, |this, cx| {
                                this.submodal = None;

                                cx.notify();
                            });
                        })
                        .on_confirm(move |_window, cx| {
                            let id = id_confirm.clone();

                            entity_confirm.update(cx, |this, cx| {
                                if is_delete {
                                    this.confirm_delete_provider(id, cx);
                                } else {
                                    this.confirm_reset_provider(id, cx);
                                }
                            });
                        })
                        .into_any_element(),
                )
            }
        }
    }
}
