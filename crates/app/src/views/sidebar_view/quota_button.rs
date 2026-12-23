//! Isolated sidebar footer quota trigger button with hover remaining-quota popover card.
//!
//! Subscribes only to `(quota_revision, providers_revision)` and skips redraws whenever the
//! popover is closed and the trigger icon's health tone is unchanged.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Anchor, AnyElement, App, Bounds, Context, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, anchored, canvas, deferred,
    div, point, px, svg,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{ActiveLocale, ResolvedLocale, UiLocale, tr};
use nmd_protocol::quota::{
    ProviderQuotaStatus, QuotaDisplayMode, QuotaHealthTone, quota_health_tone,
    remaining_quota_percent,
};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Icon, IconName, OVERLAY_PRIORITY_POPOVER, OverlayMotion,
    Spinner, Theme, overlay_surface_transition, tooltip_text,
};

use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::utils::{resolve_provider_logo, schedule_relative_time_refresh};
use crate::views::ShellOverlayState;
use crate::views::quota_helpers::{
    build_quota_progress_bar, format_extra_usage_compact, format_plan_label,
    format_quota_reset_duration, format_quota_window_label, group_quota_windows,
    highest_used_percent_across, signed_in_quota_entries,
};

const POPOVER_WIDTH_PX: f32 = 296.0;
const POPOVER_MAX_BODY_HEIGHT_PX: f32 = 384.0;
const HOVER_CLOSE_DELAY: Duration = Duration::from_millis(120);
const COUNTDOWN_TICK_MS: u64 = 60_000;

struct CachedPopoverWindow {
    label: SharedString,
    value_text: SharedString,
    used_percent: f64,
    tone: QuotaHealthTone,
    resets_at_ms: Option<u64>,
}

struct CachedPopoverWindowGroup {
    title: Option<SharedString>,
    windows: Vec<CachedPopoverWindow>,
}

struct CachedPopoverProvider {
    provider_name: SharedString,
    accent_color: Option<String>,
    logo: Option<ProviderLogo>,
    plan_label: Option<SharedString>,
    stale_id: Option<SharedString>,
    window_groups: Vec<CachedPopoverWindowGroup>,
    extra_text: Option<SharedString>,
}

struct PopoverQuotaCache {
    key: (u64, u64, ResolvedLocale),
    any_fetching: bool,
    entries: Vec<CachedPopoverProvider>,
}

pub(super) struct SidebarQuotaButton {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    last_revisions: (u64, u64),
    last_tone: Option<QuotaHealthTone>,
    popover_cache: Option<Rc<PopoverQuotaCache>>,
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    popover_presence: AnimatedPresence<Bounds<Pixels>>,
    close_task: Option<Task<()>>,
    countdown_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarQuotaButton {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (initial_revs, initial_tone) = {
            let state = store.read(cx);

            (
                (state.quota_revision(), state.providers_revision()),
                compute_button_tone(state),
            )
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let state = store.read(cx);
            let revs = (state.quota_revision(), state.providers_revision());

            if revs == this.last_revisions {
                return;
            }

            this.last_revisions = revs;

            let next_tone = compute_button_tone(state);
            let tone_changed = next_tone != this.last_tone;

            this.last_tone = next_tone;

            if tone_changed || this.popover_presence.is_mounted() {
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.popover_presence.is_mounted() {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            last_revisions: initial_revs,
            last_tone: initial_tone,
            popover_cache: None,
            trigger_bounds: Rc::new(Cell::new(None)),
            popover_presence: AnimatedPresence::closed(),
            close_task: None,
            countdown_task: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    fn cancel_close_timer(&mut self) {
        self.close_task = None;
    }

    fn open_popover(&mut self, cx: &mut Context<Self>) {
        self.cancel_close_timer();

        let Some(bounds) = self.trigger_bounds.get() else {
            return;
        };

        if !self.popover_presence.is_open() {
            self.popover_presence.open(bounds, cx);
            self.schedule_countdown_tick(cx);

            cx.notify();
        }
    }

    fn schedule_close_popover(&mut self, cx: &mut Context<Self>) {
        self.cancel_close_timer();

        self.close_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_CLOSE_DELAY).await;

            let _ = this.update(cx, |this, cx| {
                this.close_task = None;

                this.close_popover(cx);
            });
        }));
    }

    fn close_popover(&mut self, cx: &mut Context<Self>) {
        self.cancel_close_timer();

        self.countdown_task = None;

        if self.popover_presence.is_open() {
            self.popover_presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.popover_presence,
                cx,
            );
        }
    }

    fn navigate_to_usage(&mut self, cx: &mut Context<Self>) {
        self.cancel_close_timer();

        self.countdown_task = None;

        self.popover_presence.close_immediately(cx);

        self.overlays.update(cx, |overlays, cx| {
            overlays.open_usage_settings(cx);
        });
    }

    fn schedule_countdown_tick(&mut self, cx: &mut Context<Self>) {
        if !self.popover_presence.is_open() {
            self.countdown_task = None;

            return;
        }

        self.countdown_task = Some(schedule_relative_time_refresh(
            COUNTDOWN_TICK_MS,
            cx,
            |this, cx| {
                if this.popover_presence.is_open() {
                    this.schedule_countdown_tick(cx);

                    cx.notify();
                } else {
                    this.countdown_task = None;
                }
            },
        ));
    }

    fn ensure_popover_cache(&mut self, cx: &App) -> Rc<PopoverQuotaCache> {
        let locale = cx.ui_locale();
        let state = self.store.read(cx);
        let key = (state.quota_revision(), state.providers_revision(), locale);

        if let Some(cached) = self.popover_cache.as_ref()
            && cached.key == key
        {
            return Rc::clone(cached);
        }

        let any_fetching = state.is_refreshing_all_quotas();

        let entries = signed_in_quota_entries(state.providers(), state.provider_quotas())
            .into_iter()
            .map(|(provider, snapshot)| {
                let logo = resolve_provider_logo(Some(provider.kind()), Some(&provider.icon));
                let plan_label = format_plan_label(snapshot.plan_type.as_deref());

                let extra_text = snapshot
                    .extra_usage
                    .as_ref()
                    .and_then(|extra| format_extra_usage_compact(extra, cx));

                let stale_id = (snapshot.status == ProviderQuotaStatus::Error).then(|| {
                    SharedString::from(format!("quota-popover-stale-{}", provider.id.as_str()))
                });

                let window_groups = group_quota_windows(&snapshot.windows)
                    .into_iter()
                    .map(|group| CachedPopoverWindowGroup {
                        title: group.title.map(|t| SharedString::from(t.to_string())),
                        windows: group
                            .windows
                            .into_iter()
                            .map(|window| {
                                let left_pct = remaining_quota_percent(window.used_percent);

                                CachedPopoverWindow {
                                    label: format_quota_window_label(window, cx),
                                    value_text: tr!(cx, "quota.remaining_percent", pct = left_pct),
                                    used_percent: window.used_percent,
                                    tone: quota_health_tone(window.used_percent),
                                    resets_at_ms: window.resets_at_ms,
                                }
                            })
                            .collect(),
                    })
                    .collect();

                CachedPopoverProvider {
                    provider_name: SharedString::from(provider.name.clone()),
                    accent_color: provider.accent_color.clone(),
                    logo,
                    plan_label,
                    stale_id,
                    window_groups,
                    extra_text,
                }
            })
            .collect();

        let built = Rc::new(PopoverQuotaCache {
            key,
            any_fetching,
            entries,
        });

        self.popover_cache = Some(Rc::clone(&built));

        built
    }

    fn render_popover_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let cache = self.ensure_popover_cache(cx);
        let current_ms = now_ms();

        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Icon::new(IconName::Kanban)
                            .size(px(13.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "quota.popover_title")),
                    ),
            );

        if cache.any_fetching {
            header = header.child(Spinner::new().size(px(12.0)).color(theme.fg_muted));
        }

        let mut body = div()
            .id("sidebar-quota-popover-body")
            .flex()
            .flex_col()
            .gap(px(12.0))
            .max_h(px(POPOVER_MAX_BODY_HEIGHT_PX))
            .overflow_y_scroll()
            .px(px(12.0))
            .py(px(10.0));

        if !cache.entries.is_empty() {
            for entry in &cache.entries {
                let mut title_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        ProviderIcon::new(entry.logo)
                            .size(px(13.0))
                            .color(theme.fg_muted)
                            .accent_css(entry.accent_color.as_deref()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(entry.provider_name.clone()),
                    );

                if let Some(plan) = entry.plan_label.clone() {
                    title_row = title_row.child(
                        div()
                            .flex_shrink_0()
                            .rounded(px(4.0))
                            .bg(theme.bg_control)
                            .px(px(5.0))
                            .py(px(1.0))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_muted)
                            .child(plan),
                    );
                }

                let mut provider_header = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(title_row);

                if let Some(stale_id) = entry.stale_id.clone() {
                    provider_header = provider_header.child(
                        div()
                            .id(stale_id)
                            .flex_shrink_0()
                            .tooltip(tooltip_text(tr!(cx, "quota.stale_data_hint")))
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(12.0))
                                    .color(theme.warn),
                            ),
                    );
                }

                let mut windows_col = div().flex().flex_col().gap(px(8.0));

                for group in &entry.window_groups {
                    let mut group_box = div().flex().flex_col().gap(px(6.0));

                    if let Some(title) = group.title.clone() {
                        group_box = group_box.child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_muted)
                                .child(title),
                        );
                    }

                    let mut list = div().flex().flex_col().gap(px(6.0));

                    if group.title.is_some() {
                        list = list
                            .pl(px(8.0))
                            .border_l_1()
                            .border_color(theme.border_subtle);
                    }

                    for window in &group.windows {
                        let value_color = match window.tone {
                            QuotaHealthTone::Danger => theme.danger,
                            QuotaHealthTone::Warn => theme.warn,
                            QuotaHealthTone::Ok => theme.fg_primary,
                        };

                        let reset_text =
                            format_quota_reset_duration(window.resets_at_ms, current_ms, cx);

                        let mut row = div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(11.0))
                                            .text_color(theme.fg_muted)
                                            .child(window.label.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(value_color)
                                            .child(window.value_text.clone()),
                                    ),
                            )
                            .child(build_quota_progress_bar(
                                window.used_percent,
                                QuotaDisplayMode::Remaining,
                                None,
                                true,
                            ));

                        if let Some(reset) = reset_text {
                            row = row.child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.fg_muted)
                                    .child(reset),
                            );
                        }

                        list = list.child(row);
                    }

                    group_box = group_box.child(list);
                    windows_col = windows_col.child(group_box);
                }

                if let Some(extra) = entry.extra_text.clone() {
                    windows_col = windows_col.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .pt(px(2.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "quota.extra_usage")),
                            )
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_primary)
                                    .child(extra),
                            ),
                    );
                }

                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(provider_header)
                        .child(windows_col),
                );
            }
        } else if cache.any_fetching {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .py(px(6.0))
                    .child(Spinner::new().size(px(13.0)).color(theme.fg_muted))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "quota.popover_loading")),
                    ),
            );
        } else {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .py(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "quota.popover_empty_title")),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "quota.popover_empty_desc")),
                    ),
            );
        }

        let hover_bg = theme.bg_control_hover;
        let fg_primary = theme.fg_primary;

        let footer = div()
            .id("sidebar-quota-popover-footer")
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .px(px(12.0))
            .py(px(8.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_frame)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg).text_color(fg_primary))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.navigate_to_usage(cx);
            }))
            .child(tr!(cx, "quota.popover_footer_hint"))
            .child(Icon::new(IconName::ChevronRight).size(px(13.0)));

        div()
            .id("sidebar-quota-popover")
            .debug_selector(|| "sidebar-quota-popover".to_string())
            .w(px(POPOVER_WIDTH_PX))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .overflow_hidden()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.cancel_close_timer();
                } else {
                    this.schedule_close_popover(cx);
                }
            }))
            .child(header)
            .child(body)
            .child(footer)
            .into_any_element()
    }
}

impl Render for SidebarQuotaButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let hover_surface = theme.bg_control_hover;
        let fg_primary = theme.fg_primary;

        let icon_color = match self.last_tone {
            Some(QuotaHealthTone::Danger) => theme.danger,
            Some(QuotaHealthTone::Warn) => theme.warn,
            Some(QuotaHealthTone::Ok) | None => theme.fg_muted,
        };

        let hover_icon_color = match self.last_tone {
            Some(QuotaHealthTone::Danger) => theme.danger,
            Some(QuotaHealthTone::Warn) => theme.warn,
            Some(QuotaHealthTone::Ok) | None => fg_primary,
        };

        let quota_group = SharedString::new_static("nav-quota-btn");
        let bounds_cell = Rc::clone(&self.trigger_bounds);

        let bounds_probe = canvas(
            move |bounds, _window, _cx| {
                bounds_cell.set(Some(bounds));
            },
            |_bounds, _state, _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let trigger = div()
            .id("nav-quota")
            .debug_selector(|| "nav-quota".to_string())
            .group(quota_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(px(32.0))
            .rounded(px(8.0))
            .bg(Hsla::transparent_black())
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.open_popover(cx);
                } else {
                    this.schedule_close_popover(cx);
                }
            }))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.navigate_to_usage(cx);
            }))
            .child(bounds_probe)
            .child(
                svg()
                    .path(IconName::Kanban.path())
                    .size(px(15.0))
                    .flex_shrink_0()
                    .text_color(icon_color)
                    .group_hover(quota_group, move |style| style.text_color(hover_icon_color)),
            );

        let mut container = div().flex().items_center().flex_shrink_0().child(trigger);

        if let Some((&bounds, is_open)) = self.popover_presence.current() {
            let open_epoch = self.popover_presence.open_epoch();
            let popover_body = self.render_popover_body(cx);

            let animated = overlay_surface_transition(
                ("sidebar-quota-popover-anim", open_epoch as usize),
                is_open,
                OverlayMotion::popover(point(1.0, 1.0), px(4.0)),
                popover_body,
            );

            container = container.child(
                deferred(
                    anchored()
                        .attach(bounds, Anchor::TopRight)
                        .anchor(Anchor::BottomRight)
                        .offset(point(px(0.0), px(-8.0)))
                        .snap_to_window_with_margin(px(8.0))
                        .child(animated),
                )
                .with_priority(OVERLAY_PRIORITY_POPOVER),
            );
        }

        container
    }
}

fn compute_button_tone(state: &AppState) -> Option<QuotaHealthTone> {
    let signed_in = signed_in_quota_entries(state.providers(), state.provider_quotas());
    let max_used = highest_used_percent_across(signed_in.into_iter().map(|(_, snap)| snap))?;

    Some(quota_health_tone(max_used))
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, TestAppContext};
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn quota_popover_cache_reuses_entries_until_revision_or_locale_changes(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let store = view.read_with(cx, |v, _| v.store.clone());
        let overlays = view.read_with(cx, |v, _| v.overlays.clone());

        let button = cx.update(|_window, app| {
            app.new(|cx| SidebarQuotaButton::new(store.clone(), overlays.clone(), cx))
        });

        let first_ptr = button.update(cx, |b, cx| Rc::as_ptr(&b.ensure_popover_cache(cx)));
        let second_ptr = button.update(cx, |b, cx| Rc::as_ptr(&b.ensure_popover_cache(cx)));

        assert_eq!(first_ptr, second_ptr);

        store.update(cx, |s, cx| s.toggle_locale(cx));

        let after_locale_ptr = button.update(cx, |b, cx| Rc::as_ptr(&b.ensure_popover_cache(cx)));

        assert_ne!(after_locale_ptr, first_ptr);
    }
}
