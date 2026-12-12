//! Prompt cache expiry watcher/banner, queued-message edit banner, and provider/mode toolbar selectors.

use std::time::Duration;

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatConfigOption, ChatPhase};
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{PromptCacheTtl, ProviderConfig};
use nmd_ui::{
    ActiveTheme, Disableable, Icon, IconName, OVERLAY_PRIORITY_SELECT, Select, SelectAlign,
    SelectOption, tooltip_text,
};

use super::super::cache_expiry::{
    CacheExpiryEvaluation, evaluate_cache_expiry, format_cache_minutes_label,
    format_elapsed_cache_duration, next_cache_timer_delay_ms,
};
use super::layout::{dropdown_state, is_full_access_mode, resolve_provider_logo};
use super::{ActiveDropdown, ComposerEvent, ComposerView};
use crate::runtime_bridge::now_ms;

impl ComposerView {
    pub(super) fn active_provider(&self) -> Option<&ProviderConfig> {
        let provider_id = self.session.provider_id.as_ref()?;

        self.providers
            .iter()
            .find(|provider| &provider.id == provider_id)
    }

    pub(super) fn active_cache_ttl_minutes(&self) -> Option<u32> {
        self.active_provider()?
            .prompt_cache_ttl
            .and_then(PromptCacheTtl::minutes)
    }

    pub(super) fn is_cache_expiry_watch_active(&self) -> bool {
        self.session.phase != ChatPhase::Closed
            && !self.is_running()
            && self.session.phase != ChatPhase::Cancelling
            && self.active_cache_ttl_minutes().is_some()
            && self.session.last_model_activity_at_ms.is_some()
    }

    pub(super) fn evaluate_cache_expiry_at(&self, clock_ms: u64) -> Option<CacheExpiryEvaluation> {
        if !self.is_cache_expiry_watch_active() {
            return None;
        }

        evaluate_cache_expiry(
            self.session.last_model_activity_at_ms,
            self.active_cache_ttl_minutes(),
            clock_ms,
        )
    }

    pub(super) fn is_cache_expired_banner_visible(&self) -> bool {
        self.editing_queued_id.is_none()
            && self
                .evaluate_cache_expiry_at(self.cache_clock_ms)
                .is_some_and(|eval| eval.expired)
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible {
            let prev_banner = self.is_cache_expired_banner_visible();

            self.sync_cache_expiry_timer(cx);

            let next_banner = self.is_cache_expired_banner_visible();

            if prev_banner != next_banner || next_banner {
                self.report_height_if_changed(cx);

                cx.notify();
            }
        } else {
            self.cache_expiry_task = None;
        }
    }

    pub(super) fn sync_cache_expiry_timer(&mut self, cx: &mut Context<Self>) {
        self.cache_expiry_task = None;

        if !self.window_visible || !self.is_cache_expiry_watch_active() {
            return;
        }

        let now = now_ms();

        let prev_expired = self
            .evaluate_cache_expiry_at(self.cache_clock_ms)
            .is_some_and(|eval| eval.expired);

        self.cache_clock_ms = now;

        let Some(eval) = self.evaluate_cache_expiry_at(now) else {
            return;
        };

        if prev_expired != eval.expired {
            self.report_height_if_changed(cx);
        }

        let delay_ms = next_cache_timer_delay_ms(eval);

        self.cache_expiry_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;

            let _ = this.update(cx, |this, cx| {
                this.on_cache_expiry_tick(cx);
            });
        }));
    }

    pub(super) fn on_cache_expiry_tick(&mut self, cx: &mut Context<Self>) {
        self.cache_expiry_task = None;

        if !self.window_visible || !self.is_cache_expiry_watch_active() {
            return;
        }

        let prev_banner = self.is_cache_expired_banner_visible();

        self.cache_clock_ms = now_ms();

        let next_banner = self.is_cache_expired_banner_visible();

        if prev_banner != next_banner {
            self.report_height_if_changed(cx);
        }

        self.sync_cache_expiry_timer(cx);

        cx.notify();
    }

    pub(super) fn render_cache_expired_banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.editing_queued_id.is_some() {
            return None;
        }

        let expiry = self
            .evaluate_cache_expiry_at(self.cache_clock_ms)
            .filter(|eval| eval.expired)?;

        let theme = cx.theme();
        let elapsed = format_elapsed_cache_duration(expiry.elapsed_ms, cx);
        let ttl = format_cache_minutes_label(expiry.ttl_minutes, cx);

        Some(
            div()
                .debug_selector(|| "composer-cache-expired-banner".to_string())
                .flex()
                .items_start()
                .gap(px(7.0))
                .w_full()
                .px(px(12.0))
                .py(px(7.0))
                .rounded_t(px(19.0))
                .border_b_1()
                .border_color(theme.warn.opacity(0.25))
                .bg(theme.warn_soft)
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
        let hover_bg = theme.bg_control_hover;
        let accent_hover = theme.accent_hover;

        let mut save_btn = div()
            .id("composer-editing-save")
            .debug_selector(|| "queued-editing-save".to_string())
            .flex()
            .items_center()
            .gap(px(4.0))
            .h(px(22.0))
            .px(px(9.0))
            .rounded_full()
            .bg(theme.accent)
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.accent_fg)
            .child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            )
            .child(tr!(cx, "composer.editing_queued_save"));

        if has_content {
            save_btn = save_btn
                .cursor_pointer()
                .hover(move |s| s.bg(accent_hover))
                .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                    this.submit_current(window, cx);
                }));
        } else {
            save_btn = save_btn.opacity(0.35);
        }

        let cancel_btn = div()
            .id("composer-editing-cancel")
            .debug_selector(|| "queued-editing-cancel".to_string())
            .flex()
            .items_center()
            .h(px(22.0))
            .px(px(8.0))
            .rounded_full()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                this.cancel_edit_queued_prompt(Some(window), cx);
            }))
            .child(tr!(cx, "composer.editing_queued_cancel"));

        Some(
            div()
                .debug_selector(|| "queued-editing-banner".to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .rounded_t(px(19.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .bg(theme.accent_soft)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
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
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(cancel_btn)
                        .child(save_btn),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_provider_selector(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let enabled_providers: Vec<&ProviderConfig> =
            self.providers.iter().filter(|p| p.enabled).collect();

        if enabled_providers.is_empty() {
            return None;
        }

        let current_idx = self
            .session
            .provider_id
            .as_ref()
            .and_then(|id| enabled_providers.iter().position(|p| &p.id == id))
            .unwrap_or(0);

        let current = enabled_providers[current_idx];

        if self.session.is_live {
            let logo = resolve_provider_logo(current);

            return Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().fg_secondary)
                    .child(ProviderIcon::new(logo).size(px(14.0)))
                    .child(current.name.clone())
                    .into_any_element(),
            );
        }

        let options: Vec<SelectOption> = enabled_providers
            .iter()
            .map(|provider| {
                SelectOption::new(provider.name.clone()).leading_svg_path(
                    ProviderLogo::asset_path_or_fallback(resolve_provider_logo(provider)),
                )
            })
            .collect();

        let ids: Vec<ProviderId> = enabled_providers.iter().map(|p| p.id.clone()).collect();

        let (mounted, open) = dropdown_state(&self.dropdown, ActiveDropdown::Provider);
        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        Some(
            Select::new("composer-provider-select", options, current_idx, open)
                .mounted(mounted)
                .compact(true)
                .open_upward(true)
                .align(SelectAlign::Left)
                .priority(OVERLAY_PRIORITY_SELECT)
                .on_select(move |idx, _window, cx| {
                    if let Some(provider_id) = ids.get(*idx).cloned() {
                        this_select.update(cx, |_this, cx| {
                            cx.emit(ComposerEvent::SelectProvider(provider_id));
                        });
                    }
                })
                .on_open_change(move |next_open, window, cx| {
                    this_open.update(cx, |this, cx| {
                        this.set_dropdown_open(
                            ActiveDropdown::Provider,
                            *next_open,
                            Some(window),
                            cx,
                        );
                    });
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
            .position(|entry| entry.value == option.current_value)
            .unwrap_or(0);

        let select_options: Vec<SelectOption> = option
            .options
            .iter()
            .map(|entry| {
                let opt = if let Some(desc) = &entry.description {
                    SelectOption::with_description(entry.name.clone(), desc.clone())
                } else {
                    SelectOption::new(entry.name.clone())
                };

                opt.warn_highlight(is_full_access_mode(&entry.value, Some(&entry.name)))
            })
            .collect();

        let values: Vec<String> = option.options.iter().map(|e| e.value.clone()).collect();
        let locked = self.is_mode_locked();

        let (mounted, open) = if locked {
            (false, false)
        } else {
            dropdown_state(&self.dropdown, ActiveDropdown::Mode)
        };

        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        let selected_name = option
            .options
            .get(current_idx)
            .map(|entry| entry.name.as_str());

        let is_full_access = is_full_access_mode(&option.current_value, selected_name);

        let mut select = Select::new("composer-cfg-mode", select_options, current_idx, open)
            .mounted(mounted)
            .disabled(locked)
            .compact(true)
            .open_upward(true)
            .align(SelectAlign::Left)
            .leading_icon(IconName::Shield)
            .warn_highlight(is_full_access)
            .priority(OVERLAY_PRIORITY_SELECT)
            .on_select(move |idx, _window, cx| {
                if let Some(value) = values.get(*idx).cloned() {
                    this_select.update(cx, |this, cx| {
                        if !this.is_mode_locked() {
                            cx.emit(ComposerEvent::SetMode(value));
                        }
                    });
                }
            })
            .on_open_change(move |next_open, window, cx| {
                this_open.update(cx, |this, cx| {
                    this.set_dropdown_open(ActiveDropdown::Mode, *next_open, Some(window), cx);
                });
            });

        if locked {
            select = select.tooltip(tooltip_text(tr!(cx, "composer.mode_locked_working")));
        }

        Some(select.into_any_element())
    }
}
