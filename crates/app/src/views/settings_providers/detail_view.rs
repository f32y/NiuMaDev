//! Toolbar, master rail, provider identity/runtime detail sections, and confirm submodals.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, Styled, div, px,
};
use nmd_chat::provider_ops::resolve_provider_default_mode_with_ops;
use nmd_i18n::{ActiveLocale, tr};
use nmd_protocol::provider::{ProviderApiProtocol, ProviderStatus};
use nmd_storage::provider::{HarnessSettingKind, PromptCacheTtl};
use nmd_ui::{
    ActiveTheme, Badge, Button, ConfirmDialog, IconButton, IconChoiceChip, IconName, ProviderIcon,
    ProviderLogo, RailItem, RailSection, RailSectionLabel, SecretInputField, SegmentedControl,
    SelectOption, Selectable, SettingGroup, SettingRow, StatusDot, StyledExt, ToggleSwitch, UiSize,
    UiTone, h_stack, h_wrap, text_el, trunc_text, v_stack,
};

use crate::app_runtime::now_ms;
use crate::app_state::format_relative_time;
use crate::utils::resolve_provider_config_logo;
use crate::views::settings_helpers::{RowOpts, toggle_setting_row, value_select};
use crate::views::settings_providers::env_editor::EnvEditorTarget;
use crate::views::settings_providers::helpers::{
    ProviderRuntimeFieldsSpec, RuntimeFieldsMode, build_provider_runtime_fields,
    driver_display_label, render_verify_banner, verify_action_button,
};
use crate::views::settings_providers::{
    ProviderDraft, ProvidersSettingsPanel, ProvidersSubmodal, RailSelection,
};
use crate::views::view_helpers::copy_to_clipboard_toast;

impl ProvidersSettingsPanel {
    pub(super) fn render_toolbar_sides(&self, cx: &Context<Self>) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let providers = store.providers();
        let total = providers.len();
        let enabled_count = providers.iter().filter(|p| p.enabled).count();

        let checked_label = match store.providers_last_checked_ms(cx) {
            Some(ts) => tr!(
                cx,
                "providers_page.checked_ago",
                time = format_relative_time(ts, now_ms())
            ),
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

        (
            h_stack(10.0)
                .child(
                    Badge::new(tr!(
                        cx,
                        "providers_page.enabled_summary",
                        enabled = enabled_count,
                        total = total
                    ))
                    .tone(UiTone::Neutral),
                )
                .child(text_el(11.5, theme.fg_muted, checked_label))
                .into_any_element(),
            h_stack(8.0)
                .child(refresh_btn)
                .child(
                    Button::new("providers-add-btn", tr!(cx, "providers_page.add_provider"))
                        .size(UiSize::Sm)
                        .primary()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.open_add_provider_wizard(cx);
                        })),
                )
                .into_any_element(),
        )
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

        let mut list = v_stack(4.0).p(px(10.0)).child(RailSectionLabel::new(tr!(
            cx,
            "providers_page.rail_providers"
        )));

        for (index, provider) in providers.iter().enumerate() {
            let selected = self.selection == RailSelection::Provider(provider.id.clone());
            let is_default = provider.id == default_id;
            let status_snap = store.provider_status(&provider.id, cx);

            let (dot_tone, status_subtitle) = match (provider.enabled, status_snap) {
                (false, _) => (UiTone::Neutral, tr!(cx, "providers_page.status_disabled")),
                (true, None) if self.probing_all => {
                    (UiTone::Neutral, tr!(cx, "providers_page.checking"))
                }
                (true, None) => (UiTone::Neutral, tr!(cx, "providers_page.status_unknown")),
                (true, Some(snap)) => match snap.status {
                    ProviderStatus::Ready => (
                        UiTone::Ok,
                        snap.version
                            .as_ref()
                            .map(|ver| SharedString::from(format!("v{ver}")))
                            .unwrap_or_else(|| tr!(cx, "providers_page.status_ready")),
                    ),
                    ProviderStatus::NotFound => {
                        (UiTone::Danger, tr!(cx, "providers_page.status_not_found"))
                    }
                    ProviderStatus::Error => {
                        (UiTone::Danger, tr!(cx, "providers_page.status_error"))
                    }
                    ProviderStatus::Disabled => {
                        (UiTone::Neutral, tr!(cx, "providers_page.status_disabled"))
                    }
                },
            };

            let logo = resolve_provider_config_logo(provider);
            let provider_id_select = provider.id.clone();
            let provider_id_toggle = provider.id.clone();
            let row_debug_id = provider.id.clone();

            let mut row = RailItem::new(("provider-rail-row", index), provider.name.clone())
                .debug_selector(move || format!("provider-rail-row:{}", row_debug_id.as_str()))
                .selected(selected)
                .muted(!provider.enabled)
                .leading(
                    ProviderIcon::new(logo)
                        .size(px(16.0))
                        .color(if provider.enabled {
                            theme.fg_primary
                        } else {
                            theme.fg_muted
                        }),
                )
                .subtitle(
                    h_stack(5.0)
                        .child(StatusDot::new(dot_tone).size(6.0))
                        .child(trunc_text(11.0, theme.fg_muted, status_subtitle)),
                )
                .trailing(
                    div()
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            ToggleSwitch::new(("provider-enable-toggle", index), provider.enabled)
                                .on_toggle(cx.listener(move |this, &checked, _window, cx| {
                                    this.toggle_provider_enabled(&provider_id_toggle, checked, cx);
                                })),
                        ),
                )
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.select_provider(provider_id_select.clone(), cx);
                }));

            if is_default {
                row = row.title_badge(
                    Badge::new(tr!(cx, "providers_page.default_badge")).tone(UiTone::Accent),
                );
            }

            list = list.child(row);
        }

        let global_selected = self.selection == RailSelection::GlobalEnv;

        let global_badge = (global_env_active_count > 0).then(|| {
            Badge::new(global_env_active_count.to_string())
                .tone(UiTone::Neutral)
                .into_any_element()
        });

        list.child(
            RailSection::new(tr!(cx, "providers_page.rail_shared")).child(
                RailItem::new(
                    "provider-rail-global-env",
                    tr!(cx, "providers_page.global_env"),
                )
                .debug_selector(|| "provider-rail-global-env".to_string())
                .selected(global_selected)
                .muted(!global_selected)
                .leading_icon(IconName::KeyRound)
                .optional_trailing(global_badge)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.select_global_env(cx);
                })),
            ),
        )
        .into_any_element()
    }

    pub(super) fn render_provider_detail(&self, cx: &Context<Self>) -> AnyElement {
        let Some(draft) = &self.provider_draft else {
            return div().into_any_element();
        };

        let theme = cx.theme();
        let is_default = self.store.read(cx).default_provider_id() == &draft.base.id;
        let provider_id = draft.base.id.clone();
        let typed_name = draft.inputs.name.read(cx).text().trim();

        let display_title = if typed_name.is_empty() {
            draft.base.name.clone()
        } else {
            typed_name.to_string()
        };

        let logo = resolve_provider_config_logo(&draft.base);
        let harnesses = self.store.read(cx).runtime().harnesses();
        let driver_label = driver_display_label(harnesses, draft.base.ty());
        let mut actions = h_stack(6.0);

        if !is_default && draft.base.enabled {
            let id_for_default = provider_id.clone();

            actions = actions.child(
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

        actions = actions.child(verify_action_button(
            "provider-verify-btn",
            draft.verifying,
            UiSize::Sm,
            cx,
            cx.listener(|this, _event, _window, cx| {
                this.verify_current_draft(cx);
            }),
        ));

        let confirm_id = provider_id.clone();
        let confirm_name = display_title.clone();

        if draft.base.is_builtin {
            actions = actions.child(
                Button::new(
                    "provider-reset-btn",
                    tr!(cx, "providers_page.reset_default"),
                )
                .size(UiSize::Sm)
                .ghost()
                .icon(IconName::RotateCcw)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.submodal = Some(ProvidersSubmodal::ConfirmReset {
                        provider_id: confirm_id.clone(),
                        name: confirm_name.clone(),
                    });
                    cx.notify();
                })),
            );
        } else {
            actions = actions.child(
                IconButton::new("provider-delete-btn", IconName::Trash)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.submodal = Some(ProvidersSubmodal::ConfirmDelete {
                            provider_id: confirm_id.clone(),
                            name: confirm_name.clone(),
                        });
                        cx.notify();
                    })),
            );
        }

        let mut title_row = h_stack(8.0)
            .w_full()
            .min_w_0()
            .child(
                ProviderIcon::new(logo)
                    .size(px(20.0))
                    .color(theme.fg_primary),
            )
            .child(
                trunc_text(16.0, theme.fg_primary, display_title.clone())
                    .debug_selector(|| "provider-detail-title".to_string())
                    .font_weight(FontWeight::SEMIBOLD),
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

        let header = v_stack(10.0)
            .w_full()
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(title_row)
            .child(actions);

        let mut body = v_stack(18.0).w_full().child(header);

        if let Some(verify_snap) = &draft.verify_result {
            body = body.child(render_verify_banner(verify_snap, cx));
        }

        body.child(self.render_identity_and_runtime_section(draft, cx))
            .child(self.render_prompt_cache_section(draft, cx))
            .child(self.render_models_section(draft, cx))
            .child(self.render_env_section(EnvEditorTarget::Provider, cx))
            .into_any_element()
    }

    pub(super) fn render_identity_and_runtime_section(
        &self,
        draft: &ProviderDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let harnesses = self.store.read(cx).runtime().harnesses();
        let harness = harnesses.get(draft.base.ty());

        let mut group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "providers_page.display_name"))
                .stacked()
                .control(draft.inputs.name.clone()),
        );

        if harness.is_some_and(|h| h.descriptor().ui.allow_custom_icon) {
            let mut icon_row = h_wrap(6.0).w_full();

            for (index, &logo) in ProviderLogo::ALL.iter().enumerate() {
                let key = logo.icon_key();
                let selected = ProviderLogo::from_icon_key(&draft.base.icon) == Some(logo);

                icon_row = icon_row.child(
                    IconChoiceChip::new(
                        ("acp-icon-choice", index),
                        ProviderIcon::new(Some(logo)).size(px(15.0)),
                    )
                    .selected(selected)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(draft) = &mut this.provider_draft
                            && draft.base.icon != key
                        {
                            draft.base.icon = key.to_string();
                            this.save_discrete_provider_change(cx);
                        }
                    })),
                );
            }

            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.icon_label"))
                    .stacked()
                    .control(icon_row),
            );
        }

        let mut api_key_row =
            SecretInputField::new(draft.inputs.api_key.clone()).debug_selector("provider-api-key");

        if !draft.inputs.api_key.read(cx).text().is_empty() {
            api_key_row = api_key_row.reveal_toggle(
                "provider-api-key-reveal",
                draft.api_key_revealed,
                cx.listener(|this, _event, _window, cx| {
                    if let Some(draft) = &mut this.provider_draft {
                        draft.api_key_revealed = !draft.api_key_revealed;
                        let masked = !draft.api_key_revealed;
                        let input = draft.inputs.api_key.clone();
                        input.update(cx, |view, cx| view.set_masked(masked, cx));
                        cx.notify();
                    }
                }),
            );
        }

        if draft.api_key_redacted {
            api_key_row = api_key_row.clear_action(
                "provider-api-key-clear",
                tr!(cx, "providers_page.clear_api_key"),
                cx.listener(|this, _event, _window, cx| {
                    if let Some(draft) = &mut this.provider_draft {
                        draft.sync_api_key_redaction(false, true, cx);
                        draft.text_dirty = true;
                        draft.bump_preview_rev();
                    }

                    this.flush_pending_saves(cx);
                }),
            );
        }

        let dir_input = draft.inputs.dir.clone();
        let panel_for_dir = cx.entity().clone();

        let runtime_fields = build_provider_runtime_fields(
            ProviderRuntimeFieldsSpec {
                harnesses,
                mode: RuntimeFieldsMode::Detail,
                options: &draft.base.options,
                inputs: &draft.inputs,
                protocol_value: draft.base.options.custom_api_protocol(),
                api_key_control: api_key_row.into_any_element(),
                on_browse_dir: Box::new(move |prompt_label, window, cx| {
                    panel_for_dir.update(cx, |this, cx| {
                        this.browse_provider_dir(dir_input.clone(), prompt_label, window, cx);
                    });
                }),
                on_select_protocol: Box::new(cx.listener(
                    |this, &chosen: &Option<ProviderApiProtocol>, _window, cx| {
                        this.set_draft_api_protocol(chosen, cx);
                    },
                )),
            },
            cx,
        );

        for field in runtime_fields {
            let mut row = SettingRow::new(field.label);
            if !field.inline_in_settings {
                row = row.stacked();
            }
            group = group.row(row.control(field.control));
        }

        if let Some(harness) = harness {
            let config_ops = harness.config_ops();
            let mode_opt = config_ops.default_mode_option();
            let has_native_auto = mode_opt
                .options
                .iter()
                .any(|choice| choice.value.eq_ignore_ascii_case("auto"));
            let has_implicit_default = config_ops.implicit_default_mode().is_some();
            let mut perm_options = Vec::new();
            let mut perm_values = Vec::new();

            if !has_native_auto && !has_implicit_default {
                perm_options.push(SelectOption::new("Auto"));
                perm_values.push(None);
            }

            for choice in &mode_opt.options {
                let opt = match &choice.description {
                    Some(desc) => SelectOption::with_description(choice.name.clone(), desc.clone()),
                    None => SelectOption::new(choice.name.clone()),
                };

                perm_options.push(opt.warn_highlight(choice.is_elevated_permission));
                perm_values.push(Some(choice.value.clone()));
            }

            let effective_default_mode =
                resolve_provider_default_mode_with_ops(&draft.base, config_ops);

            let selected_perm_is_full = effective_default_mode.as_deref().is_some_and(|val| {
                mode_opt
                    .options
                    .iter()
                    .any(|choice| choice.value == val && choice.is_elevated_permission)
            });

            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.default_permission")).control(
                    value_select(
                        "provider-default-permission",
                        perm_values,
                        perm_options,
                        &effective_default_mode,
                        px(164.0),
                        cx.listener(|this, chosen: &Option<String>, _window, cx| {
                            this.select_model_default(
                                chosen,
                                |settings| &mut settings.default_mode,
                                cx,
                            );
                        }),
                    )
                    .warn_highlight(selected_perm_is_full),
                ),
            );

            for setting in harness.descriptor().ui.custom_settings {
                match setting.kind {
                    HarnessSettingKind::Toggle { default } => {
                        let key = setting.key;
                        let checked = draft.base.options.ext_bool(key, default);
                        let desc = setting.desc_i18n_key.map(|k| cx.t(k));

                        group = group.row(toggle_setting_row(
                            key,
                            cx.t(setting.label_i18n_key),
                            checked,
                            RowOpts {
                                description: desc,
                                debug_selector: Some(key),
                                ..RowOpts::default()
                            },
                            cx.listener(move |this, &checked, _window, cx| {
                                if let Some(draft) = &mut this.provider_draft {
                                    draft.base.options.set_ext_bool(key, checked, default);
                                    draft.bump_preview_rev();
                                    this.save_discrete_provider_change(cx);
                                }
                            }),
                        ));
                    }
                }
            }
        }

        group = group.row(toggle_setting_row(
            "provider-debug-log",
            tr!(cx, "providers_page.debug_log"),
            draft.base.options.debug_log(),
            RowOpts::default(),
            cx.listener(|this, &checked, _window, cx| {
                if let Some(draft) = &mut this.provider_draft {
                    draft.base.options.set_debug_log(checked);
                    draft.bump_preview_rev();
                    this.save_discrete_provider_change(cx);
                }
            }),
        ));

        let preview_text = self
            .command_preview_cache
            .as_ref()
            .map(|cache| cache.preview_text.clone())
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
                            let title = tr!(cx, "providers_page.toast_command_copied");

                            copy_to_clipboard_toast(
                                &this.overlays,
                                copy_preview.as_ref(),
                                title,
                                cx,
                            );
                        })),
                )
                .control(
                    div()
                        .w_full()
                        .pad_xy(10.0, 8.0)
                        .surface(8.0, theme.border_subtle, theme.bg_inline_code)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(theme.fg_primary)
                        .child(preview_text),
                ),
        );

        group
            .title(tr!(cx, "providers_page.section_identity"))
            .into_any_element()
    }

    pub(super) fn render_prompt_cache_section(
        &self,
        draft: &ProviderDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let ttl_index = match draft.base.prompt_cache_ttl {
            None | Some(PromptCacheTtl::Off) => 0,
            Some(PromptCacheTtl::FiveMinutes) => 1,
            Some(PromptCacheTtl::OneHour) => 2,
            Some(PromptCacheTtl::Custom { .. }) => 3,
        };

        let panel = cx.entity().clone();

        let mut group = SettingGroup::new()
            .title(tr!(cx, "providers_page.section_cache"))
            .row(
                SettingRow::new(tr!(cx, "providers_page.cache_ttl_label")).control(
                    SegmentedControl::for_value(
                        "provider-cache-ttl",
                        &[
                            (0usize, tr!(cx, "providers_page.cache_off")),
                            (1, tr!(cx, "providers_page.cache_5m")),
                            (2, tr!(cx, "providers_page.cache_1h")),
                            (3, tr!(cx, "providers_page.cache_custom")),
                        ],
                        ttl_index,
                        move |index, _window, cx| {
                            panel.update(cx, |this, cx| this.select_cache_ttl(index, cx));
                        },
                    ),
                ),
            );

        if ttl_index == 3 {
            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.cache_minutes_label"))
                    .control(div().w(px(120.0)).child(draft.cache_minutes_input.clone())),
            );
        }

        group.into_any_element()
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
                                this.dismiss_active_submodal(cx);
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
