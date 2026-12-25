//! Isolated sidebar footer today-token trigger button with hover summary popover card.
//!
//! Subscribes only to `token_usage_revision` and skips redraws whenever the popover is closed
//! and the trigger readout label is unchanged.

use std::cell::Cell;
use std::cmp::Reverse;
use std::rc::Rc;
use std::time::Duration;

use chrono::{Local, NaiveDate};
use gpui::{
    Anchor, AnyElement, App, Bounds, Context, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, anchored, canvas, deferred,
    div, point, px, relative,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::token_usage::{
    TokenUsageAgentBreakdown, TokenUsageModelBreakdown, TokenUsageStatus,
    format_compact_token_count,
};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Icon, IconName, OVERLAY_PRIORITY_POPOVER, OverlayMotion,
    Spinner, Theme, overlay_surface_transition, tooltip_text,
};

use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::token_stats_helpers::{
    format_agent_display_name, format_integer_tokens, format_usd_cost, get_today_day_entry,
};

const POPOVER_WIDTH_PX: f32 = 296.0;
const POPOVER_MAX_BODY_HEIGHT_PX: f32 = 384.0;
const HOVER_CLOSE_DELAY: Duration = Duration::from_millis(120);

struct CachedTodayPopoverData {
    input_tokens: u64,
    output_tokens: u64,
    cache_tokens: u64,
    other_tokens: u64,
    total_tokens: u64,
    total_cost: f64,
    sorted_agents: Vec<TokenUsageAgentBreakdown>,
    top_models: Vec<TokenUsageModelBreakdown>,
}

struct PopoverTodayCache {
    revision: u64,
    anchor_date: NaiveDate,
    today_key: SharedString,
    today: Option<CachedTodayPopoverData>,
}

pub(super) struct SidebarTokenUsageButton {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    last_revision: u64,
    last_label: String,
    popover_cache: Option<PopoverTodayCache>,
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    popover_presence: AnimatedPresence<Bounds<Pixels>>,
    close_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarTokenUsageButton {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (initial_rev, initial_label) = {
            let state = store.read(cx);
            (state.token_usage_revision(), compute_compact_label(state))
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let state = store.read(cx);
            let rev = state.token_usage_revision();

            if rev == this.last_revision {
                return;
            }

            this.last_revision = rev;
            let next_label = compute_compact_label(state);
            let label_changed = next_label != this.last_label;
            this.last_label = next_label;

            if label_changed || this.popover_presence.is_mounted() {
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            // The compact trigger label is locale-independent, so skip redraws when closed.
            if this.popover_presence.is_mounted() {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            last_revision: initial_rev,
            last_label: initial_label,
            popover_cache: None,
            trigger_bounds: Rc::new(Cell::new(None)),
            popover_presence: AnimatedPresence::closed(),
            close_task: None,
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

        if self.popover_presence.is_open() {
            self.popover_presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.popover_presence,
                cx,
            );
        }
    }

    fn navigate_to_token_stats(&mut self, cx: &mut Context<Self>) {
        self.cancel_close_timer();

        self.popover_presence.close_immediately(cx);
        self.overlays.update(cx, |overlays, cx| {
            overlays.open_token_stats_settings(cx);
        });
    }

    fn ensure_popover_cache(&mut self, cx: &App) -> &PopoverTodayCache {
        let state = self.store.read(cx);
        let rev = state.token_usage_revision();
        let anchor_date = Local::now().date_naive();
        let is_valid = self
            .popover_cache
            .as_ref()
            .is_some_and(|cache| cache.revision == rev && cache.anchor_date == anchor_date);

        if !is_valid {
            let snapshot = state.token_usage();
            let today_key = SharedString::from(anchor_date.format("%Y-%m-%d").to_string());

            let today = get_today_day_entry(snapshot, anchor_date)
                .filter(|entry| entry.total_tokens > 0)
                .map(|entry| {
                    let cache_tokens = entry
                        .cache_read_tokens
                        .saturating_add(entry.cache_creation_tokens);
                    let known_parts = entry
                        .input_tokens
                        .saturating_add(entry.output_tokens)
                        .saturating_add(cache_tokens);
                    let other_tokens = entry.total_tokens.saturating_sub(known_parts);
                    let mut sorted_agents = entry.agents.clone();
                    sorted_agents.sort_by_key(|agent| Reverse(agent.total_tokens));

                    let mut top_models = entry.model_breakdowns.clone();
                    top_models.sort_by_key(|model| Reverse(model.total_tokens));
                    top_models.truncate(4);

                    CachedTodayPopoverData {
                        input_tokens: entry.input_tokens,
                        output_tokens: entry.output_tokens,
                        cache_tokens,
                        other_tokens,
                        total_tokens: entry.total_tokens,
                        total_cost: entry.total_cost,
                        sorted_agents,
                        top_models,
                    }
                });

            self.popover_cache = Some(PopoverTodayCache {
                revision: rev,
                anchor_date,
                today_key,
                today,
            });
        }

        self.popover_cache
            .as_ref()
            .expect("popover cache populated above")
    }

    fn render_popover_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.ensure_popover_cache(cx);
        let cache = self
            .popover_cache
            .as_ref()
            .expect("popover cache populated above");
        let theme = cx.theme();
        let state = self.store.read(cx);
        let snapshot = state.token_usage();
        let has_snapshot_data = snapshot.updated_at_ms.is_some();
        let is_fetching = state.is_refreshing_token_usage();
        let today_key = cache.today_key.clone();
        let mut header_status = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if snapshot.status == TokenUsageStatus::Error && has_snapshot_data {
            header_status = header_status.child(
                div()
                    .id("sidebar-token-usage-error-hint")
                    .flex()
                    .items_center()
                    .tooltip(tooltip_text(tr!(cx, "token_usage.popover_error_hint")))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(12.0))
                            .color(theme.warn),
                    ),
            );
        }

        if is_fetching {
            header_status =
                header_status.child(Spinner::new().size(px(12.0)).color(theme.fg_muted));
        }

        let header = div()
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
                    .gap(px(8.0))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .truncate()
                            .child(tr!(cx, "token_usage.popover_title")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(10.0))
                            .text_color(theme.fg_muted)
                            .child(today_key),
                    ),
            )
            .child(header_status);

        let mut body = div()
            .id("sidebar-token-usage-popover-body")
            .flex()
            .flex_col()
            .gap(px(10.0))
            .max_h(px(POPOVER_MAX_BODY_HEIGHT_PX))
            .overflow_y_scroll()
            .px(px(12.0))
            .py(px(10.0));

        if let Some(today) = &cache.today {
            let cache_tokens = today.cache_tokens;
            let other_tokens = today.other_tokens;
            let total_f = today.total_tokens as f32;

            body = body.child(
                div()
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(format_compact_token_count(today.total_tokens)),
                            )
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(10.0))
                                    .text_color(theme.fg_muted)
                                    .child(format!(
                                        "{} tokens",
                                        format_integer_tokens(today.total_tokens)
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(format_usd_cost(today.total_cost)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "token_usage.est_cost_label")),
                            ),
                    ),
            );

            // Mix bar + 3-column compact legend.
            let mut mix_bar = div()
                .flex()
                .h(px(7.0))
                .w_full()
                .rounded_full()
                .overflow_hidden()
                .bg(theme.bg_control);

            if today.input_tokens > 0 {
                mix_bar = mix_bar.child(
                    div()
                        .h_full()
                        .w(relative(today.input_tokens as f32 / total_f))
                        .bg(theme.accent),
                );
            }

            if today.output_tokens > 0 {
                mix_bar = mix_bar.child(
                    div()
                        .h_full()
                        .w(relative(today.output_tokens as f32 / total_f))
                        .bg(theme.ok),
                );
            }

            if cache_tokens > 0 {
                mix_bar = mix_bar.child(
                    div()
                        .h_full()
                        .w(relative(cache_tokens as f32 / total_f))
                        .bg(theme.fg_muted.opacity(0.45)),
                );
            }

            if other_tokens > 0 {
                mix_bar = mix_bar.child(
                    div()
                        .h_full()
                        .w(relative(other_tokens as f32 / total_f))
                        .bg(theme.warn.opacity(0.70)),
                );
            }

            let legend = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(render_popover_mix_legend_item(
                    theme.accent,
                    tr!(cx, "token_usage.input_label"),
                    format_compact_token_count(today.input_tokens),
                    theme,
                ))
                .child(render_popover_mix_legend_item(
                    theme.ok,
                    tr!(cx, "token_usage.output_label"),
                    format_compact_token_count(today.output_tokens),
                    theme,
                ))
                .child(render_popover_mix_legend_item(
                    theme.fg_muted.opacity(0.45),
                    tr!(cx, "token_usage.cache_label"),
                    format_compact_token_count(cache_tokens),
                    theme,
                ));

            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(mix_bar)
                    .child(legend),
            );

            if !today.sorted_agents.is_empty() {
                let mut agents_box = div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "token_usage.by_agent_title")),
                    );

                for entry in &today.sorted_agents {
                    let logo = ProviderLogo::from_icon_key(&entry.agent);

                    agents_box = agents_box.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(
                                        ProviderIcon::new(logo)
                                            .size(px(13.0))
                                            .color(theme.fg_muted),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_color(theme.fg_primary)
                                            .child(format_agent_display_name(&entry.agent)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.fg_muted)
                                    .child(format_compact_token_count(entry.total_tokens)),
                            ),
                    );
                }

                body = body.child(agents_box);
            }

            if !today.top_models.is_empty() {
                let mut models_box = div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "token_usage.by_model_title")),
                    );

                for model in &today.top_models {
                    models_box = models_box.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.fg_muted)
                                    .child(model.model_name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.fg_primary)
                                    .child(format_compact_token_count(model.total_tokens)),
                            ),
                    );
                }

                body = body.child(models_box);
            }
        } else if snapshot.status == TokenUsageStatus::Unavailable {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .py(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "token_usage.popover_unavailable_title")),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "token_usage.popover_unavailable_desc")),
                    ),
            );
        } else if is_fetching && !has_snapshot_data {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(Spinner::new().size(px(13.0)).color(theme.fg_muted))
                    .child(tr!(cx, "token_usage.popover_loading")),
            );
        } else {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .py(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "token_usage.popover_empty_title")),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "token_usage.popover_empty_desc")),
                    ),
            );
        }

        let hover_bg = theme.bg_control_hover;
        let fg_primary = theme.fg_primary;

        let footer = div()
            .id("sidebar-token-usage-popover-footer")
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
                this.navigate_to_token_stats(cx);
            }))
            .child(tr!(cx, "token_usage.popover_footer_hint"))
            .child(Icon::new(IconName::ChevronRight).size(px(13.0)));

        div()
            .id("sidebar-token-usage-popover")
            .debug_selector(|| "sidebar-token-usage-popover".to_string())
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

fn render_popover_mix_legend_item(
    dot_color: Hsla,
    label: SharedString,
    value: String,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .min_w_0()
        .text_size(px(10.0))
        .text_color(theme.fg_muted)
        .child(
            div()
                .size(px(6.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(dot_color),
        )
        .child(div().truncate().child(label))
        .child(
            div()
                .flex_shrink_0()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.fg_primary)
                .child(value),
        )
        .into_any_element()
}

impl Render for SidebarTokenUsageButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let hover_surface = theme.bg_control_hover;
        let fg_primary = theme.fg_primary;
        let label = self.last_label.clone();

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
            .id("nav-token-usage")
            .debug_selector(|| "nav-token-usage".to_string())
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .h(px(28.0))
            .px(px(6.0))
            .rounded(px(6.0))
            .bg(Hsla::transparent_black())
            .font_family(theme.mono_font_family.clone())
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface).text_color(fg_primary))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.open_popover(cx);
                } else {
                    this.schedule_close_popover(cx);
                }
            }))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.navigate_to_token_stats(cx);
            }))
            .child(bounds_probe)
            .child(label);
        let mut container = div().flex().items_center().flex_shrink_0().child(trigger);

        if let Some((&bounds, is_open)) = self.popover_presence.current() {
            let open_epoch = self.popover_presence.open_epoch();
            let popover_body = self.render_popover_body(cx);

            let animated = overlay_surface_transition(
                ("sidebar-token-usage-popover-anim", open_epoch as usize),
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

fn compute_compact_label(state: &AppState) -> String {
    let snapshot = state.token_usage();

    if snapshot.updated_at_ms.is_none() {
        return "--".to_string();
    }

    let today_tokens = get_today_day_entry(snapshot, Local::now().date_naive())
        .map_or(0, |entry| entry.total_tokens);
    format_compact_token_count(today_tokens)
}
