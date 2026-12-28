//! Three-step onboarding wizard content renderers (Appearance, Harnesses, Workspace).

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, img, px,
};
use nmd_chat::provider_ops::OnboardingDetectState;
use nmd_i18n::tr;
use nmd_storage::preferences::{LocalePreference, ThemePreference};
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Disableable, Icon, IconButton, IconName, ProviderIcon,
    SegmentOption, SegmentedControl, SettingGroup, SettingRow, Spinner, StyledExt, ToggleSwitch,
    UiSize, UiTone, h_between, h_between_gap, h_stack, render_rotating_chevron, text_el,
    tooltip_text, trunc_text, v_flex, v_stack,
};

use crate::APP_ICON_ASSET_PATH;
use crate::utils::resolve_provider_logo;
use crate::views::onboarding_dialog::OnboardingDialog;
use crate::views::onboarding_dialog::harness_sync::HarnessRowState;

impl OnboardingDialog {
    pub(super) fn render_step_appearance(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = self.store.read(cx).preferences();

        let locale_index = match prefs.locale {
            LocalePreference::System => 0,
            LocalePreference::En => 1,
            LocalePreference::ZhCn => 2,
        };

        let appearance_index = match prefs.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };

        let store_locale = self.store.clone();
        let store_theme = self.store.clone();

        v_stack(18.0)
            .pt(px(16.0))
            .child(
                h_stack(14.0)
                    .p(px(16.0))
                    .surface(12.0, theme.border_subtle, theme.bg_control)
                    .child(img(APP_ICON_ASSET_PATH).size(px(44.0)).flex_shrink_0())
                    .child(
                        v_stack(4.0)
                            .flex_min_w_0()
                            .child(
                                text_el(17.0, theme.fg_primary, tr!(cx, "onboarding.title"))
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(text_el(
                                13.0,
                                theme.fg_muted,
                                tr!(cx, "onboarding.subtitle"),
                            )),
                    ),
            )
            .child(
                SettingGroup::new()
                    .row(
                        SettingRow::new(tr!(cx, "onboarding.language_label"))
                            .description(tr!(cx, "onboarding.language_desc"))
                            .control(
                                SegmentedControl::new(
                                    "onboarding-locale-select",
                                    vec![
                                        SegmentOption::text(tr!(cx, "settings.system_mode")),
                                        SegmentOption::text("English"),
                                        SegmentOption::text("简体中文"),
                                    ],
                                    locale_index,
                                )
                                .on_select(
                                    move |&index, _window, cx| {
                                        let next = match index {
                                            1 => LocalePreference::En,
                                            2 => LocalePreference::ZhCn,
                                            _ => LocalePreference::System,
                                        };

                                        store_locale.update(cx, |store, cx| {
                                            store.update_prefs(|p| p.locale = Some(next), cx);
                                        });
                                    },
                                ),
                            ),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "onboarding.appearance_label"))
                            .description(tr!(cx, "onboarding.appearance_desc"))
                            .control(
                                SegmentedControl::new(
                                    "onboarding-appearance-select",
                                    vec![
                                        SegmentOption::with_icon(
                                            IconName::Monitor,
                                            tr!(cx, "settings.system_mode"),
                                        ),
                                        SegmentOption::with_icon(
                                            IconName::Sun,
                                            tr!(cx, "settings.light_mode"),
                                        ),
                                        SegmentOption::with_icon(
                                            IconName::Moon,
                                            tr!(cx, "settings.dark_mode"),
                                        ),
                                    ],
                                    appearance_index,
                                )
                                .on_select(
                                    move |&index, _window, cx| {
                                        let next = match index {
                                            1 => ThemePreference::Light,
                                            2 => ThemePreference::Dark,
                                            _ => ThemePreference::System,
                                        };

                                        store_theme.update(cx, |store, cx| {
                                            store.update_prefs(|p| p.theme = Some(next), cx);
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_step_harnesses(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let installed_rows: Vec<&HarnessRowState> = self
            .rows
            .iter()
            .filter(|row| row.detect_state == OnboardingDetectState::Installed)
            .collect();

        let on_demand_rows: Vec<&HarnessRowState> = self
            .rows
            .iter()
            .filter(|row| {
                matches!(
                    row.detect_state,
                    OnboardingDetectState::AvailableViaPackageRunner { .. }
                )
            })
            .collect();

        let not_detected_rows: Vec<&HarnessRowState> = self
            .rows
            .iter()
            .filter(|row| row.detect_state == OnboardingDetectState::NotFound)
            .collect();

        let mut header_bar = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.0))
            .child(
                v_stack(3.0)
                    .flex_min_w_0()
                    .child(
                        h_stack(8.0)
                            .child(
                                text_el(
                                    15.0,
                                    theme.fg_primary,
                                    tr!(cx, "onboarding.harnesses_heading"),
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                Badge::new(tr!(
                                    cx,
                                    "onboarding.detected_summary",
                                    count = installed_rows.len()
                                ))
                                .tone(
                                    if installed_rows.is_empty() {
                                        UiTone::Neutral
                                    } else {
                                        UiTone::Ok
                                    },
                                ),
                            ),
                    )
                    .child(text_el(
                        12.5,
                        theme.fg_muted,
                        tr!(cx, "onboarding.harnesses_subtitle"),
                    )),
            );

        header_bar = header_bar.child(
            Button::new("onboarding-rescan-btn", tr!(cx, "onboarding.rescan"))
                .debug_selector(|| "onboarding-rescan".to_string())
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::RefreshCw)
                .loading(self.scanning)
                .disabled(self.scanning)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.start_harness_scan(true, cx);
                })),
        );

        let mut content = v_stack(14.0).pt(px(14.0)).child(header_bar);

        if self.scanning && self.rows.is_empty() {
            content = content.child(
                h_stack(10.0)
                    .justify_center()
                    .py(px(40.0))
                    .surface(12.0, theme.border_subtle, theme.bg_control)
                    .child(Spinner::new().size(px(16.0)))
                    .child(text_el(
                        13.0,
                        theme.fg_secondary,
                        tr!(cx, "onboarding.scanning_harnesses"),
                    )),
            );

            return content.into_any_element();
        }

        if installed_rows.is_empty() {
            content = content.child(
                Banner::new(UiTone::Warn, tr!(cx, "onboarding.detected_none_desc"))
                    .title(tr!(cx, "onboarding.detected_none_title")),
            );
        } else {
            content = content.child(self.render_harness_list(&installed_rows, cx));
        }

        if !on_demand_rows.is_empty() {
            let npx_section = v_stack(6.0)
                .child(
                    h_between()
                        .child(
                            text_el(
                                12.0,
                                theme.fg_secondary,
                                tr!(cx, "onboarding.section_on_demand"),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(text_el(
                            11.5,
                            theme.fg_muted,
                            tr!(cx, "onboarding.on_demand_npx_hint"),
                        )),
                )
                .child(self.render_harness_list(&on_demand_rows, cx));
            content = content.child(npx_section);
        }

        if !not_detected_rows.is_empty() {
            let expanded = self.not_detected_expanded;
            let hover_bg = theme.bg_control_hover;

            let toggle_header = h_between()
                .id("onboarding-not-detected-toggle")
                .pad_xy(12.0, 8.0)
                .surface(10.0, theme.border_subtle, theme.bg_control)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.not_detected_expanded = !this.not_detected_expanded;
                    cx.notify();
                }))
                .child(
                    h_stack(8.0)
                        .child(render_rotating_chevron(
                            "onboarding-not-detected-chevron",
                            expanded,
                            px(14.0),
                            theme.fg_muted,
                        ))
                        .child(
                            text_el(
                                12.5,
                                theme.fg_muted,
                                tr!(
                                    cx,
                                    "onboarding.section_not_detected",
                                    count = not_detected_rows.len()
                                ),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        ),
                );
            let mut collapsed_wrap = v_stack(6.0).child(toggle_header);

            if expanded {
                collapsed_wrap = collapsed_wrap
                    .child(self.render_harness_list(&not_detected_rows, cx))
                    .child(
                        div()
                            .px(px(4.0))
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "onboarding.not_detected_hint")),
                    );
            }

            content = content.child(collapsed_wrap);
        }

        content.into_any_element()
    }

    fn render_harness_list(&self, rows: &[&HarnessRowState], cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let mut list = v_flex()
            .surface(12.0, theme.border_subtle, theme.bg_control)
            .overflow_hidden();

        for (idx, row) in rows.iter().enumerate() {
            list = list.child(self.render_harness_row(row, idx > 0, cx));
        }

        list.into_any_element()
    }

    fn render_harness_row(
        &self,
        row: &HarnessRowState,
        with_top_border: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_default = self.selected_default_key.as_deref() == Some(row.key.as_str());
        let is_not_found = row.detect_state == OnboardingDetectState::NotFound;
        let logo = resolve_provider_logo(Some(row.ty), Some(&row.icon))
            .or_else(|| resolve_provider_logo(Some(row.ty), Some(&row.name)));

        let mut title_line = h_stack(6.0).min_w_0().child(
            text_el(
                13.0,
                if is_not_found {
                    theme.fg_muted
                } else {
                    theme.fg_primary
                },
                row.name.clone(),
            )
            .font_weight(FontWeight::MEDIUM),
        );

        if row.is_acp_preset() {
            title_line =
                title_line.child(Badge::new(tr!(cx, "onboarding.acp_badge")).tone(UiTone::Neutral));
        }
        if row.is_new_discovery {
            title_line =
                title_line.child(Badge::new(tr!(cx, "onboarding.new_badge")).tone(UiTone::Accent));
        }

        match &row.detect_state {
            OnboardingDetectState::Installed => {
                let badge_label = row
                    .version
                    .as_ref()
                    .map(|ver| SharedString::from(format!("v{ver}")))
                    .unwrap_or_else(|| tr!(cx, "onboarding.ready_badge"));
                title_line = title_line.child(Badge::new(badge_label).tone(UiTone::Ok));
            }
            OnboardingDetectState::AvailableViaPackageRunner { .. } => {
                title_line = title_line
                    .child(Badge::new(tr!(cx, "onboarding.npx_badge")).tone(UiTone::Warn));
            }
            OnboardingDetectState::NotFound => {
                title_line = title_line
                    .child(Badge::new(tr!(cx, "onboarding.not_found_badge")).tone(UiTone::Neutral));
            }
        }

        let mut info_col = v_stack(2.0).flex_min_w_0().child(title_line);

        if let Some(path) = &row.resolved_path {
            let full_path = SharedString::from(path.clone());

            info_col = info_col.child(
                trunc_text(11.0, theme.fg_muted, path.clone())
                    .id(SharedString::from(format!("onboarding-path-{}", row.key)))
                    .font_family(theme.mono_font_family.clone())
                    .tooltip(tooltip_text(full_path)),
            );
        }

        let mut right_controls = h_stack(10.0).flex_shrink_0();

        if row.enabled && !is_not_found {
            let key_for_default = row.key.clone();
            let debug_key = row.key.clone();

            let default_btn = if is_default {
                Button::new(
                    SharedString::from(format!("onboarding-default-{}", row.key)),
                    tr!(cx, "onboarding.default_badge"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Star)
            } else {
                Button::new(
                    SharedString::from(format!("onboarding-default-{}", row.key)),
                    tr!(cx, "onboarding.set_default"),
                )
                .size(UiSize::Xs)
                .ghost()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_default_harness(&key_for_default, cx);
                }))
            };

            right_controls = right_controls.child(
                default_btn
                    .debug_selector(move || format!("onboarding-harness-default:{debug_key}")),
            );
        }

        let key_for_toggle = row.key.clone();
        let debug_toggle_key = row.key.clone();

        right_controls = right_controls.child(
            div()
                .debug_selector(move || format!("onboarding-harness-toggle:{debug_toggle_key}"))
                .child(
                    ToggleSwitch::new(
                        SharedString::from(format!("onboarding-toggle-{}", row.key)),
                        row.enabled,
                    )
                    .on_toggle(cx.listener(
                        move |this, &checked, _window, cx| {
                            this.toggle_harness_row(&key_for_toggle, checked, cx);
                        },
                    )),
                ),
        );

        let mut container = h_between_gap(12.0)
            .pad_xy(14.0, 11.0)
            .child(
                h_stack(10.0)
                    .flex_min_w_0()
                    .child(ProviderIcon::new(logo).size(px(20.0)))
                    .child(info_col),
            )
            .child(right_controls);

        if with_top_border {
            container = container.border_t_1().border_color(theme.border_subtle);
        }

        container.into_any_element()
    }

    pub(super) fn render_step_workspace(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();

        let choose_label = if workspaces.is_empty() {
            tr!(cx, "onboarding.choose_folder")
        } else {
            tr!(cx, "onboarding.add_another_folder")
        };

        let mut ws_card = div()
            .debug_selector(|| "onboarding-workspace-card".to_string())
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(18.0))
            .surface(12.0, theme.border_subtle, theme.bg_control)
            .child(
                h_between_gap(12.0)
                    .child(
                        h_stack(12.0)
                            .flex_min_w_0()
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(px(20.0))
                                    .color(theme.accent),
                            )
                            .child(
                                v_stack(3.0)
                                    .flex_min_w_0()
                                    .child(
                                        text_el(
                                            15.0,
                                            theme.fg_primary,
                                            tr!(cx, "onboarding.workspace_heading"),
                                        )
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(text_el(
                                        12.5,
                                        theme.fg_muted,
                                        tr!(cx, "onboarding.workspace_desc"),
                                    )),
                            ),
                    )
                    .child(
                        Button::new("onboarding-choose-folder-btn", choose_label)
                            .debug_selector(|| "onboarding-choose-folder".to_string())
                            .size(UiSize::Sm)
                            .secondary()
                            .icon(IconName::Folder)
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.browse_and_add_workspace(window, cx);
                            })),
                    ),
            );

        if workspaces.is_empty() {
            ws_card = ws_card.child(
                div()
                    .pad_xy(14.0, 12.0)
                    .surface(8.0, theme.border_subtle, theme.bg_panel)
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "onboarding.no_workspace_added")),
            );
        } else {
            let mut ws_list = v_stack(8.0);

            for ws in &workspaces {
                let ws_id = ws.id.clone();
                let store_del = self.store.clone();

                ws_list = ws_list.child(
                    h_between_gap(10.0)
                        .pad_xy(14.0, 10.0)
                        .surface(8.0, theme.border_subtle, theme.bg_panel)
                        .child(
                            h_stack(10.0)
                                .flex_min_w_0()
                                .child(
                                    Icon::new(IconName::Folder)
                                        .size(px(15.0))
                                        .color(theme.fg_muted),
                                )
                                .child(
                                    v_stack(2.0)
                                        .flex_min_w_0()
                                        .child(
                                            text_el(13.0, theme.fg_primary, ws.name.clone())
                                                .font_weight(FontWeight::MEDIUM),
                                        )
                                        .child(
                                            trunc_text(11.5, theme.fg_muted, ws.root_path.clone())
                                                .font_family(theme.mono_font_family.clone()),
                                        ),
                                ),
                        )
                        .child(
                            IconButton::new(
                                SharedString::from(format!(
                                    "onboarding-remove-ws-{}",
                                    ws.id.as_str()
                                )),
                                IconName::X,
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_event, _window, cx| {
                                let _ = store_del
                                    .update(cx, |store, cx| store.delete_workspace(&ws_id, cx));
                            }),
                        ),
                );
            }

            ws_card = ws_card.child(ws_list);
        }

        v_stack(16.0).pt(px(16.0)).child(ws_card).into_any_element()
    }
}
