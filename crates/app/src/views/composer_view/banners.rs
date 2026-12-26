//! Prompt cache expiry watcher/banner, queued-message edit banner, and provider/mode toolbar selectors.

use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};
use nmd_base::id::ProviderId;
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatConfigOption, ChatPhase};
use nmd_storage::provider::{PromptCacheTtl, ProviderConfig};
use nmd_ui::{
    ActiveTheme, Disableable, Icon, IconName, OVERLAY_PRIORITY_SELECT, ProviderIcon, ProviderLogo,
    Select, SelectAlign, SelectOption, h_stack, tooltip_text,
};

use super::super::cache_expiry::{
    CacheExpiryEvaluation, evaluate_cache_expiry, format_cache_minutes_label,
    format_elapsed_cache_duration, next_cache_timer_delay_ms,
};
use super::layout::{dropdown_state, resolve_provider_logo};
use super::{ActiveDropdown, ComposerEvent, ComposerView};
use crate::app_runtime::now_ms;

fn composer_top_banner(debug_selector: &'static str, bg: Hsla, border: Hsla, py_px: f32) -> Div {
    div()
        .debug_selector(move || debug_selector.to_string())
        .flex()
        .w_full()
        .px(px(12.0))
        .py(px(py_px))
        .rounded_t(px(19.0))
        .border_b_1()
        .border_color(border)
        .bg(bg)
}

fn editing_banner_pill(
    id: &'static str,
    debug_selector: &'static str,
    px_pad: f32,
    fg: Hsla,
    icon: Option<Icon>,
    label: SharedString,
) -> Stateful<Div> {
    h_stack(4.0)
        .id(id)
        .debug_selector(move || debug_selector.to_string())
        .h(px(22.0))
        .px(px(px_pad))
        .rounded_full()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .when_some(icon, |el, icon| el.child(icon))
        .child(label)
}

impl ComposerView {
    pub(super) fn active_provider(&self) -> Option<&ProviderConfig> {
        let id = self.session.provider_id.as_ref()?;
        self.providers.iter().find(|p| &p.id == id)
    }

    pub(super) fn evaluate_cache_expiry_at(&self, clock_ms: u64) -> Option<CacheExpiryEvaluation> {
        if self.session.phase == ChatPhase::Closed
            || self.is_running()
            || self.session.phase == ChatPhase::Cancelling
        {
            return None;
        }

        let ttl = self
            .active_provider()?
            .prompt_cache_ttl
            .and_then(PromptCacheTtl::minutes)?;

        evaluate_cache_expiry(self.session.last_model_activity_at_ms, Some(ttl), clock_ms)
    }

    pub(super) fn is_cache_expired_banner_visible(&self) -> bool {
        self.editing_queued_id.is_none()
            && self
                .evaluate_cache_expiry_at(self.cache_clock_ms)
                .is_some_and(|e| e.expired)
    }

    pub(super) fn sync_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible {
            let prev = self.is_cache_expired_banner_visible();
            self.sync_cache_expiry_timer(cx);
            let next = self.is_cache_expired_banner_visible();

            if prev != next || next {
                self.report_height_if_changed(cx);
                cx.notify();
            }
        } else {
            self.cache_expiry_task = None;
        }
    }

    pub(super) fn sync_cache_expiry_timer(&mut self, cx: &mut Context<Self>) {
        self.refresh_cache_expiry_timer(false, cx);
    }

    fn refresh_cache_expiry_timer(&mut self, notify_on_tick: bool, cx: &mut Context<Self>) {
        self.cache_expiry_task = None;

        if !self.window_visible {
            return;
        }

        let prev_expired = self
            .evaluate_cache_expiry_at(self.cache_clock_ms)
            .is_some_and(|e| e.expired);
        let now = now_ms();

        let Some(eval) = self.evaluate_cache_expiry_at(now) else {
            return;
        };

        self.cache_clock_ms = now;

        if prev_expired != eval.expired {
            self.report_height_if_changed(cx);
        }

        let delay_ms = next_cache_timer_delay_ms(eval);

        self.cache_expiry_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = this.update(cx, |this, cx| this.refresh_cache_expiry_timer(true, cx));
        }));

        if notify_on_tick {
            cx.notify();
        }
    }

    pub(super) fn render_cache_expired_banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.editing_queued_id.is_some() {
            return None;
        }

        let expiry = self
            .evaluate_cache_expiry_at(self.cache_clock_ms)
            .filter(|e| e.expired)?;
        let theme = cx.theme();
        let elapsed = format_elapsed_cache_duration(expiry.elapsed_ms, cx);
        let ttl = format_cache_minutes_label(expiry.ttl_minutes, cx);

        Some(
            composer_top_banner(
                "composer-cache-expired-banner",
                theme.warn_soft,
                theme.warn.opacity(0.25),
                7.0,
            )
            .items_start()
            .gap(px(7.0))
            .child(
                div().mt(px(1.5)).flex_shrink_0().child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(13.0))
                        .color(theme.warn),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap_x(px(6.0))
                    .gap_y(px(2.0))
                    .min_w_0()
                    .flex_1()
                    .text_size(px(12.0))
                    .line_height(px(16.0))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.warn)
                            .child(tr!(cx, "composer.cache_expired_title")),
                    )
                    .child(div().text_color(theme.fg_secondary).child(tr!(
                        cx,
                        "composer.cache_expired_detail",
                        elapsed = elapsed,
                        ttl = ttl
                    ))),
            )
            .into_any_element(),
        )
    }

    pub(super) fn render_editing_queued_banner(
        &self,
        has_content: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        self.editing_queued_id.as_ref()?;
        let theme = cx.theme();
        let (hover_bg, accent_hover) = (theme.bg_control_hover, theme.accent_hover);

        let mut save_btn = editing_banner_pill(
            "composer-editing-save",
            "queued-editing-save",
            9.0,
            theme.accent_fg,
            Some(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            ),
            tr!(cx, "composer.editing_queued_save"),
        )
        .bg(theme.accent);

        if has_content {
            save_btn = save_btn
                .cursor_pointer()
                .hover(move |s| s.bg(accent_hover))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.submit_current(window, cx);
                }));
        } else {
            save_btn = save_btn.opacity(0.35);
        }

        let cancel_btn = editing_banner_pill(
            "composer-editing-cancel",
            "queued-editing-cancel",
            8.0,
            theme.fg_secondary,
            None,
            tr!(cx, "composer.editing_queued_cancel"),
        )
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            this.cancel_edit_queued_prompt(Some(window), cx);
        }));

        Some(
            composer_top_banner(
                "queued-editing-banner",
                theme.accent_soft,
                theme.border_subtle,
                6.0,
            )
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                h_stack(6.0)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .child(
                        Icon::new(IconName::Pencil)
                            .size(px(12.0))
                            .color(theme.accent),
                    )
                    .child(tr!(cx, "composer.editing_queued_banner")),
            )
            .child(h_stack(4.0).child(cancel_btn).child(save_btn))
            .into_any_element(),
        )
    }

    fn toolbar_select(
        &self,
        id: &'static str,
        target: ActiveDropdown,
        options: Vec<SelectOption>,
        current_idx: usize,
        disabled: bool,
        cx: &Context<Self>,
    ) -> Select {
        let (mounted, open) = if disabled {
            (false, false)
        } else {
            dropdown_state(&self.dropdown, target)
        };

        let this_open = cx.entity();

        Select::new(id, options, current_idx, open)
            .mounted(mounted)
            .disabled(disabled)
            .compact(true)
            .open_upward(true)
            .align(SelectAlign::Left)
            .priority(OVERLAY_PRIORITY_SELECT)
            .on_open_change(move |next_open, window, cx| {
                this_open.update(cx, |this, cx| {
                    this.set_dropdown_open(target, *next_open, Some(window), cx);
                });
            })
    }

    pub(super) fn render_provider_selector(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let enabled: Vec<&ProviderConfig> = self.providers.iter().filter(|p| p.enabled).collect();

        if enabled.is_empty() {
            return None;
        }

        let current_idx = self
            .session
            .provider_id
            .as_ref()
            .and_then(|id| enabled.iter().position(|p| &p.id == id))
            .unwrap_or(0);
        let current = enabled[current_idx];

        if self.session.is_live {
            return Some(
                h_stack(6.0)
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().fg_secondary)
                    .child(ProviderIcon::new(resolve_provider_logo(current)).size(px(14.0)))
                    .child(current.name.clone())
                    .into_any_element(),
            );
        }

        let options = enabled
            .iter()
            .map(|p| {
                SelectOption::new(p.name.clone()).leading_svg_path(
                    ProviderLogo::asset_path_or_fallback(resolve_provider_logo(p)),
                )
            })
            .collect();

        let ids: Vec<ProviderId> = enabled.iter().map(|p| p.id.clone()).collect();
        let this_select = cx.entity();

        Some(
            self.toolbar_select(
                "composer-provider-select",
                ActiveDropdown::Provider,
                options,
                current_idx,
                false,
                cx,
            )
            .on_select(move |idx, _, cx| {
                if let Some(id) = ids.get(*idx) {
                    this_select.update(cx, |this, cx| {
                        if this.session.provider_id.as_ref() != Some(id) {
                            cx.emit(ComposerEvent::SelectProvider(id.clone()));
                        }
                    });
                }
            })
            .into_any_element(),
        )
    }

    pub(super) fn render_mode_select(
        &self,
        option: &ChatConfigOption,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if option.options.is_empty() {
            return None;
        }

        let current_idx = option
            .options
            .iter()
            .position(|e| e.value == option.current_value)
            .unwrap_or(0);

        let select_options = option
            .options
            .iter()
            .map(|e| {
                let opt = match &e.description {
                    Some(desc) => SelectOption::with_description(e.name.clone(), desc.clone()),
                    None => SelectOption::new(e.name.clone()),
                };

                opt.warn_highlight(e.is_elevated_permission)
            })
            .collect();

        let values: Vec<String> = option.options.iter().map(|e| e.value.clone()).collect();
        let locked = self.is_mode_locked();
        let this_select = cx.entity();
        let is_full_access = option
            .options
            .get(current_idx)
            .is_some_and(|e| e.is_elevated_permission);

        let mut select = self
            .toolbar_select(
                "composer-cfg-mode",
                ActiveDropdown::Mode,
                select_options,
                current_idx,
                locked,
                cx,
            )
            .leading_icon(IconName::Shield)
            .warn_highlight(is_full_access)
            .on_select(move |idx, _, cx| {
                if let Some(value) = values.get(*idx).cloned() {
                    this_select.update(cx, |this, cx| {
                        if !this.is_mode_locked() {
                            cx.emit(ComposerEvent::SetMode(value));
                        }
                    });
                }
            });

        if locked {
            select = select.tooltip(tooltip_text(tr!(cx, "composer.mode_locked_working")));
        }

        Some(select.into_any_element())
    }
}
