//! Isolated composer context-usage 18px ring trigger with hover detail popover card.
//!
//! Owns hover open/close timers, painted-bounds probing, and popover transition state so
//! hover interactions and streaming usage updates never force full `ComposerView` redraws.

use std::cell::Cell;
use std::cmp::Reverse;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    Anchor, AnyElement, App, Bounds, Context, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, anchored, canvas, deferred, div, point, px, relative,
};
use nmd_base::format::{format_compact_tokens, format_elapsed_duration_ms};
use nmd_chat_ui::ContextUsageRing;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    ChatSessionStats, ContextComposition, ContextSegment, ContextUsage, ContextUsageScope,
    TokenUsageBreakdown,
};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, OVERLAY_PRIORITY_POPOVER, OverlayMotion, ScrollArea, Theme,
    overlay_surface_transition,
};

const POPOVER_WIDTH_PX: f32 = 264.0;
const POPOVER_VIEWPORT_MARGIN_PX: f32 = 8.0;
const POPOVER_BORDER_TOTAL_PX: f32 = 2.0;
const POPOVER_MIN_HEIGHT_PX: f32 = 120.0;
const HOVER_OPEN_DELAY: Duration = Duration::from_millis(200);
const HOVER_CLOSE_DELAY: Duration = Duration::from_millis(140);
const WARN_THRESHOLD: f32 = 0.65;
const DANGER_THRESHOLD: f32 = 0.85;

/// Computes the maximum inner content height that still fits inside the current window viewport
/// with `POPOVER_VIEWPORT_MARGIN_PX` top/bottom margin and the card's 1px top/bottom borders.
fn popover_max_content_height(viewport_height: Pixels) -> Pixels {
    let vertical_chrome = px(POPOVER_VIEWPORT_MARGIN_PX * 2.0 + POPOVER_BORDER_TOTAL_PX);
    (viewport_height - vertical_chrome).max(px(POPOVER_MIN_HEIGHT_PX))
}

/// Returns `true` when the trigger ring should be visible in the composer toolbar.
pub(super) fn is_context_usage_visible(usage: Option<ContextUsage>) -> bool {
    usage.is_some_and(|u| u.used_tokens > 0 || u.window_tokens > 0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContextSegmentRowModel {
    pub label: String,
    pub tokens: u64,
    pub percent: u32,
    pub deferred: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TokenUsageRowModel {
    pub label: SharedString,
    pub tokens: u64,
    pub nested: bool,
}

/// Computes visual trigger fingerprint so updates while the popover is closed skip redraws
/// when the 18px ring appearance has not changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TriggerVisualFingerprint {
    visible: bool,
    ratio_per_mille: u16,
}

impl TriggerVisualFingerprint {
    fn from_usage(usage: Option<ContextUsage>) -> Self {
        let visible = is_context_usage_visible(usage);
        let ratio_per_mille = usage
            .and_then(ContextUsage::used_ratio)
            .map(|r| (r * 1000.0).round() as u16)
            .unwrap_or(0);

        Self {
            visible,
            ratio_per_mille,
        }
    }
}

pub(crate) struct ContextUsagePopover {
    usage: Option<ContextUsage>,
    composition: Option<ContextComposition>,
    session_stats: Option<ChatSessionStats>,
    last_trigger_visual: TriggerVisualFingerprint,
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    popover_presence: AnimatedPresence<Bounds<Pixels>>,
    open_task: Option<Task<()>>,
    close_task: Option<Task<()>>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl ContextUsagePopover {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if is_context_usage_visible(this.usage) || this.popover_presence.is_mounted() {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            // The ring trigger renders no localized text, so only redraw while the popover is mounted.
            if this.popover_presence.is_mounted() {
                cx.notify();
            }
        });

        Self {
            usage: None,
            composition: None,
            session_stats: None,
            last_trigger_visual: TriggerVisualFingerprint::from_usage(None),
            trigger_bounds: Rc::new(Cell::new(None)),
            popover_presence: AnimatedPresence::closed(),
            open_task: None,
            close_task: None,
            render_count: Cell::new(0),
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(test)]
    pub(crate) fn is_popover_open(&self) -> bool {
        self.popover_presence.is_open()
    }

    #[cfg(test)]
    pub(crate) fn open_popover_for_test(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        self.trigger_bounds.set(Some(bounds));
        self.open_popover_now(cx);
    }

    pub(super) fn is_visible(&self) -> bool {
        is_context_usage_visible(self.usage)
    }

    pub(super) fn sync(
        &mut self,
        usage: Option<ContextUsage>,
        composition: Option<ContextComposition>,
        session_stats: Option<ChatSessionStats>,
        reset_popover: bool,
        cx: &mut Context<Self>,
    ) {
        let data_changed = self.usage != usage
            || self.composition != composition
            || self.session_stats != session_stats;

        if reset_popover {
            self.cancel_timers();
            self.popover_presence.close_immediately(cx);
        }
        if !data_changed {
            return;
        }

        self.usage = usage;
        self.composition = composition;
        self.session_stats = session_stats;
        let next_visual = TriggerVisualFingerprint::from_usage(self.usage);
        let visual_changed = next_visual != self.last_trigger_visual;
        self.last_trigger_visual = next_visual;

        if !next_visual.visible {
            self.cancel_timers();
            self.popover_presence.close_immediately(cx);
        }
        if visual_changed || self.popover_presence.is_mounted() {
            cx.notify();
        }
    }

    fn cancel_open_timer(&mut self) {
        self.open_task = None;
    }

    fn cancel_close_timer(&mut self) {
        self.close_task = None;
    }

    fn cancel_timers(&mut self) {
        self.open_task = None;
        self.close_task = None;
    }

    fn schedule_open_popover(&mut self, cx: &mut Context<Self>) {
        self.cancel_close_timer();

        if self.popover_presence.is_open() || self.open_task.is_some() {
            return;
        }

        self.open_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_OPEN_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.open_task = None;
                this.open_popover_now(cx);
            });
        }));
    }

    fn open_popover_now(&mut self, cx: &mut Context<Self>) {
        self.cancel_timers();

        if !self.is_visible() {
            return;
        }
        let Some(bounds) = self.trigger_bounds.get() else {
            return;
        };
        if !self.popover_presence.is_open() {
            self.popover_presence.open(bounds, cx);
            cx.notify();
        }
    }

    fn schedule_close_popover(&mut self, cx: &mut Context<Self>) {
        self.cancel_open_timer();
        self.cancel_close_timer();

        if !self.popover_presence.is_open() {
            return;
        }

        self.close_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_CLOSE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.close_task = None;
                this.close_popover(cx);
            });
        }));
    }

    fn close_popover(&mut self, cx: &mut Context<Self>) {
        self.cancel_timers();

        if self.popover_presence.is_open() {
            self.popover_presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.popover_presence,
                cx,
            );
        }
    }

    fn render_popover_card(
        &self,
        usage: ContextUsage,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let ratio = usage.used_ratio();
        let used_percent = usage.used_percent();

        let accent_tone = match ratio {
            Some(r) if r >= DANGER_THRESHOLD => theme.danger,
            Some(r) if r >= WARN_THRESHOLD => theme.warn,
            _ => theme.accent,
        };

        let capacity_label = match usage.max_tokens() {
            Some(max_tokens) => format!(
                "{} / {}",
                format_compact_tokens(usage.used_tokens),
                format_compact_tokens(max_tokens)
            ),
            None => tr!(
                cx,
                "composer.context_used_only",
                tokens = format_compact_tokens(usage.used_tokens)
            )
            .to_string(),
        };

        let header = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "composer.context_panel_title")),
                    )
                    .when_some(used_percent, |el, percent| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(accent_tone)
                                .child(tr!(cx, "composer.context_percent_used", percent = percent)),
                        )
                    }),
            )
            .child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(capacity_label),
            )
            .when_some(ratio, |el, ratio| {
                el.child(
                    div()
                        .w_full()
                        .h(px(4.0))
                        .rounded_full()
                        .bg(theme.border_subtle)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(ratio))
                                .rounded_full()
                                .bg(accent_tone),
                        ),
                )
            });

        let segment_rows = self
            .composition
            .as_ref()
            .map(|comp| build_context_segment_rows(comp, usage.max_tokens()))
            .unwrap_or_default();

        let current_rows = usage
            .current
            .filter(|breakdown| {
                has_token_breakdown_categories(*breakdown) || usage.cumulative.is_some()
            })
            .map(|breakdown| build_token_usage_rows(breakdown, cx))
            .unwrap_or_default();

        let session_stats = self.session_stats.filter(|stats| stats.steps > 0);
        let cumulative = usage.cumulative;
        let max_content_height = popover_max_content_height(window.viewport_size().height);
        let mut content = ScrollArea::keyed("composer-context-usage-popover-body")
            .debug_selector(|| "composer-context-usage-popover-body".to_string())
            .max_h(max_content_height)
            .child(header);

        if !segment_rows.is_empty() {
            content = content.child(render_section(
                tr!(cx, "composer.context_composition_heading"),
                segment_rows
                    .into_iter()
                    .map(|row| render_segment_row(row, theme))
                    .collect(),
                theme,
                "composer-context-usage-section-composition",
            ));
        }

        if !current_rows.is_empty() {
            content = content.child(render_section(
                tr!(cx, "composer.context_current_heading"),
                current_rows
                    .into_iter()
                    .map(|row| render_token_usage_row(row, theme))
                    .collect(),
                theme,
                "composer-context-usage-section-current",
            ));
        }

        if let Some(stats) = session_stats {
            let stat_rows = [
                (
                    tr!(cx, "composer.context_session_turns"),
                    stats.turns.to_string(),
                ),
                (
                    tr!(cx, "composer.context_session_steps"),
                    stats.steps.to_string(),
                ),
                (
                    tr!(cx, "composer.context_session_model_time"),
                    format_session_wall_time(stats.model_ms),
                ),
                (
                    tr!(cx, "composer.context_session_tool_time"),
                    format_session_wall_time(stats.tool_ms),
                ),
            ];

            content = content.child(render_section(
                tr!(cx, "composer.context_session_heading"),
                stat_rows
                    .into_iter()
                    .map(|(label, value)| render_stat_row(label, value, theme))
                    .collect(),
                theme,
                "composer-context-usage-section-session",
            ));
        }

        if let Some(cumulative) = cumulative {
            let heading = match cumulative.scope {
                ContextUsageScope::Thread => tr!(cx, "composer.context_thread_total"),
                ContextUsageScope::LastTurn => tr!(cx, "composer.context_last_turn"),
            };

            let rows = build_token_usage_rows(cumulative.breakdown, cx);

            content = content.child(render_section(
                heading,
                rows.into_iter()
                    .map(|row| render_token_usage_row(row, theme))
                    .collect(),
                theme,
                "composer-context-usage-section-cumulative",
            ));
        }

        div()
            .id("composer-context-usage-popover")
            .debug_selector(|| "composer-context-usage-popover".to_string())
            .w(px(POPOVER_WIDTH_PX))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .overflow_hidden()
            .occlude()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.cancel_close_timer();
                } else {
                    this.schedule_close_popover(cx);
                }
            }))
            .child(content)
            .into_any_element()
    }
}

impl Render for ContextUsagePopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let Some(usage) = self.usage.filter(|u| is_context_usage_visible(Some(*u))) else {
            return div().into_any_element();
        };

        let ratio = usage.used_ratio().unwrap_or(0.0);
        let bounds_cell = Rc::clone(&self.trigger_bounds);

        let bounds_probe = canvas(
            move |bounds, _window, _cx| {
                bounds_cell.set(Some(bounds));
            },
            |_bounds, _state, _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let hover_surface = cx.theme().bg_control_hover;

        let trigger = div()
            .id("composer-context-usage")
            .debug_selector(|| "composer-context-usage".to_string())
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.0))
            .rounded(px(6.0))
            .bg(Hsla::transparent_black())
            .hover(move |style| style.bg(hover_surface))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.schedule_open_popover(cx);
                } else {
                    this.schedule_close_popover(cx);
                }
            }))
            .child(bounds_probe)
            .child(ContextUsageRing::new(ratio).size(18.0));
        let mut container = div().flex().items_center().flex_shrink_0().child(trigger);

        if let Some((&bounds, is_open)) = self.popover_presence.current() {
            let open_epoch = self.popover_presence.open_epoch();
            let popover_card = self.render_popover_card(usage, window, cx);

            let animated = overlay_surface_transition(
                ("composer-context-usage-popover-anim", open_epoch as usize),
                is_open,
                OverlayMotion::popover(point(1.0, 1.0), px(4.0)),
                popover_card,
            );

            container = container.child(
                deferred(
                    anchored()
                        .attach(bounds, Anchor::TopRight)
                        .anchor(Anchor::BottomRight)
                        .offset(point(px(0.0), px(-8.0)))
                        .snap_to_window_with_margin(px(POPOVER_VIEWPORT_MARGIN_PX))
                        .child(animated),
                )
                .with_priority(OVERLAY_PRIORITY_POPOVER),
            );
        }

        container.into_any_element()
    }
}

pub(super) fn has_token_breakdown_categories(breakdown: TokenUsageBreakdown) -> bool {
    breakdown.input_tokens.is_some()
        || breakdown.cache_read_input_tokens.is_some()
        || breakdown.cache_write_input_tokens.is_some()
        || breakdown.output_tokens.is_some()
        || breakdown.reasoning_output_tokens.is_some()
}

pub(super) fn build_context_segment_rows(
    composition: &ContextComposition,
    fallback_max_tokens: Option<u64>,
) -> Vec<ContextSegmentRowModel> {
    let denominator = composition
        .max_tokens
        .filter(|&max| max > 0)
        .or_else(|| fallback_max_tokens.filter(|&max| max > 0))
        .unwrap_or_else(|| composition.segments.iter().map(|s| s.tokens).sum());

    let mut rows: Vec<ContextSegmentRowModel> = composition
        .segments
        .iter()
        .filter(|segment| segment.tokens > 0)
        .map(|segment: &ContextSegment| ContextSegmentRowModel {
            label: segment.label.clone(),
            tokens: segment.tokens,
            percent: if denominator == 0 {
                0
            } else {
                (segment.tokens as f64 * 100.0 / denominator as f64).round() as u32
            },
            deferred: segment.deferred,
        })
        .collect();
    rows.sort_by_key(|row| Reverse(row.tokens));

    rows
}

pub(super) fn build_token_usage_rows(
    usage: TokenUsageBreakdown,
    cx: &App,
) -> Vec<TokenUsageRowModel> {
    let mut rows = vec![TokenUsageRowModel {
        label: tr!(cx, "composer.context_total"),
        tokens: usage.total_tokens,
        nested: false,
    }];

    if let Some(tokens) = usage.input_tokens {
        rows.push(TokenUsageRowModel {
            label: tr!(cx, "composer.context_input"),
            tokens,
            nested: false,
        });
    }

    if let Some(tokens) = usage.cache_read_input_tokens {
        rows.push(TokenUsageRowModel {
            label: tr!(cx, "composer.context_cache_read"),
            tokens,
            nested: true,
        });
    }

    if let Some(tokens) = usage.cache_write_input_tokens {
        rows.push(TokenUsageRowModel {
            label: tr!(cx, "composer.context_cache_write"),
            tokens,
            nested: true,
        });
    }

    if let Some(tokens) = usage.output_tokens {
        rows.push(TokenUsageRowModel {
            label: tr!(cx, "composer.context_output"),
            tokens,
            nested: false,
        });
    }

    if let Some(tokens) = usage.reasoning_output_tokens {
        rows.push(TokenUsageRowModel {
            label: tr!(cx, "composer.context_reasoning"),
            tokens,
            nested: true,
        });
    }

    rows
}

pub(super) fn format_session_wall_time(millis: u64) -> String {
    if millis == 0 {
        "0s".to_string()
    } else {
        format_elapsed_duration_ms(millis)
    }
}

fn render_section(
    heading: SharedString,
    rows: Vec<AnyElement>,
    theme: &Theme,
    debug_name: &'static str,
) -> AnyElement {
    div()
        .debug_selector(move || debug_name.to_string())
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(4.0))
        .px(px(12.0))
        .py(px(8.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_muted)
                .child(heading),
        )
        .children(rows)
        .into_any_element()
}

fn render_segment_row(row: ContextSegmentRowModel, theme: &Theme) -> AnyElement {
    let label_color = if row.deferred {
        theme.fg_muted
    } else {
        theme.fg_primary
    };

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
                .text_color(label_color)
                .child(row.label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_shrink_0()
                .gap(px(6.0))
                .font_family(theme.mono_font_family.clone())
                .child(
                    div()
                        .text_color(theme.fg_muted)
                        .child(format!("{}%", row.percent)),
                )
                .child(
                    div()
                        .text_color(label_color)
                        .child(format_compact_tokens(row.tokens)),
                ),
        )
        .into_any_element()
}

fn render_token_usage_row(row: TokenUsageRowModel, theme: &Theme) -> AnyElement {
    let color = if row.nested {
        theme.fg_muted
    } else {
        theme.fg_primary
    };

    let mut el = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .text_size(px(11.0));

    if row.nested {
        el = el.pl(px(10.0));
    }

    el.child(
        div()
            .min_w_0()
            .truncate()
            .text_color(color)
            .child(row.label),
    )
    .child(
        div()
            .flex_shrink_0()
            .font_family(theme.mono_font_family.clone())
            .text_color(color)
            .child(format_compact_tokens(row.tokens)),
    )
    .into_any_element()
}

fn render_stat_row(label: SharedString, value: String, theme: &Theme) -> AnyElement {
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
                .child(label),
        )
        .child(
            div()
                .flex_shrink_0()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.fg_primary)
                .child(value),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    #[test]
    fn segment_rows_sort_descending_drop_zeros_and_compute_percentages() {
        let comp = ContextComposition {
            segments: vec![
                ContextSegment {
                    label: "Messages".to_string(),
                    tokens: 20_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Empty".to_string(),
                    tokens: 0,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "System prompt".to_string(),
                    tokens: 50_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "MCP tools (deferred)".to_string(),
                    tokens: 10_000,
                    color: None,
                    deferred: true,
                },
            ],
            used_tokens: 80_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        };
        let rows = build_context_segment_rows(&comp, None);

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].label, "System prompt");
        assert_eq!(rows[0].percent, 25);
        assert_eq!(rows[1].label, "Messages");
        assert_eq!(rows[1].percent, 10);
        assert_eq!(rows[2].label, "MCP tools (deferred)");
        assert_eq!(rows[2].percent, 5);
        assert!(rows[2].deferred);
    }

    #[test]
    fn session_wall_time_formats_zero_and_non_zero_durations() {
        assert_eq!(format_session_wall_time(0), "0s");
        assert_eq!(format_session_wall_time(500), "<1s");
        assert_eq!(format_session_wall_time(14_000), "14s");
        assert_eq!(format_session_wall_time(125_000), "2m 5s");
        assert_eq!(format_session_wall_time(4_320_000), "1h 12m");
    }

    #[test]
    fn popover_max_content_height_tracks_viewport_with_minimum_floor() {
        assert_eq!(popover_max_content_height(px(900.0)), px(882.0));
        assert_eq!(popover_max_content_height(px(480.0)), px(462.0));
        assert_eq!(popover_max_content_height(px(100.0)), px(120.0));
    }

    #[gpui::test]
    fn popover_clamps_to_compact_viewport_without_overflowing_window(cx: &mut TestAppContext) {
        use gpui::{VisualTestContext, size};
        use nmd_protocol::chat::ScopedTokenUsage;

        use crate::views::test_support::init_test_app;

        init_test_app(cx);
        let viewport_height = 420.0;
        let window = cx.open_window(size(px(600.0), px(viewport_height)), |_window, cx| {
            ContextUsagePopover::new(cx)
        });
        let mut visual_cx = VisualTestContext::from_window(window.into(), cx);
        let popover = window.root(&mut visual_cx).expect("popover root");

        let usage = ContextUsage {
            used_tokens: 150_000,
            window_tokens: 200_000,
            current: Some(TokenUsageBreakdown {
                total_tokens: 150_000,
                input_tokens: Some(140_000),
                cache_read_input_tokens: Some(110_000),
                cache_write_input_tokens: Some(10_000),
                output_tokens: Some(10_000),
                reasoning_output_tokens: Some(2_000),
            }),
            cumulative: Some(ScopedTokenUsage {
                scope: ContextUsageScope::Thread,
                breakdown: TokenUsageBreakdown {
                    total_tokens: 450_000,
                    input_tokens: Some(410_000),
                    cache_read_input_tokens: Some(320_000),
                    cache_write_input_tokens: Some(40_000),
                    output_tokens: Some(40_000),
                    reasoning_output_tokens: Some(8_000),
                },
            }),
        };

        let composition = ContextComposition {
            segments: vec![
                ContextSegment {
                    label: "System prompt".to_string(),
                    tokens: 25_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "System tools".to_string(),
                    tokens: 15_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "MCP tools".to_string(),
                    tokens: 10_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Messages".to_string(),
                    tokens: 100_000,
                    color: None,
                    deferred: false,
                },
            ],
            used_tokens: 150_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        };

        let stats = ChatSessionStats {
            turns: 4,
            steps: 12,
            model_ms: 48_000,
            tool_ms: 9_000,
            decode_tokens: 5_000,
            decode_ms: 35_000,
        };

        popover.update(&mut visual_cx, |p, cx| {
            p.sync(Some(usage), Some(composition), Some(stats), false, cx);
        });
        visual_cx.run_until_parked();
        let trigger_bounds = Bounds::new(point(px(550.0), px(380.0)), size(px(24.0), px(24.0)));
        popover.update(&mut visual_cx, |p, cx| {
            p.open_popover_for_test(trigger_bounds, cx);
        });
        visual_cx.run_until_parked();

        let popover_bounds = visual_cx
            .debug_bounds("composer-context-usage-popover")
            .expect("compact viewport popover bounds");
        let max_expected = viewport_height - POPOVER_VIEWPORT_MARGIN_PX * 2.0;

        assert!(
            f32::from(popover_bounds.size.height) <= max_expected + 0.5,
            "compact viewport popover must clamp within viewport margins ({max_expected}px), got {}",
            f32::from(popover_bounds.size.height)
        );
        assert!(
            f32::from(popover_bounds.top()) >= POPOVER_VIEWPORT_MARGIN_PX - 0.5
                && f32::from(popover_bounds.bottom())
                    <= viewport_height - POPOVER_VIEWPORT_MARGIN_PX + 0.5,
            "compact viewport popover must stay inside window vertical margins: top={}, bottom={}",
            f32::from(popover_bounds.top()),
            f32::from(popover_bounds.bottom())
        );
    }
}
