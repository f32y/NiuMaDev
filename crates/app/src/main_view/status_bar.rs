//! Lightweight leaf status strip below the floating composer showing optional Git branch and
//! latest turn performance metrics, with placeholder states, detailed tooltips, and a hover
//! configuration popover.

use std::cell::Cell;
use std::f32::consts::TAU;
use std::time::Duration;

use gpui::{
    Anchor, Animation, AnimationExt, AnyElement, App, ClickEvent, Context, Entity, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, point, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPhase, ChatTurnMetrics};
use nmd_protocol::state::{
    CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference, StatusBarItemId,
};
use nmd_protocol::workspace::WorkspaceGitBranch;
use nmd_ui::{
    ActiveTheme, Checkbox, Icon, IconName, OVERLAY_PRIORITY_POPOVER, PopoverMenu, Theme,
    tooltip_text,
};

use crate::app_store::{AppStore, StatusBarPrefsSlice};

pub(crate) const STATUS_BAR_PLACEHOLDER: &str = "--";

const TTFT_PULSE_PERIOD_MS: u64 = 1_400;

/// Resolved display model for a single status bar metric or Git branch entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusBarItemDisplayModel {
    pub label: SharedString,
    pub tooltip: SharedString,
    pub is_placeholder: bool,
    pub pulse: bool,
}

/// Independent leaf view isolated from transcript streaming redraws.
pub(crate) struct StatusBar {
    store: Entity<AppStore>,
    prefs: StatusBarPrefsSlice,
    git_branch: Option<WorkspaceGitBranch>,
    has_workspace: bool,
    phase: ChatPhase,
    metrics: Option<ChatTurnMetrics>,
    window_visible: bool,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl StatusBar {
    pub fn new(store: Entity<AppStore>, window_visible: bool, cx: &mut Context<Self>) -> Self {
        let prefs = store.read(cx).status_bar_prefs_slice();

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).status_bar_prefs_slice();

            if this.prefs != next {
                this.prefs = next;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            prefs,
            git_branch: None,
            has_workspace: false,
            phase: ChatPhase::Idle,
            metrics: None,
            window_visible,
            render_count: Cell::new(0),
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(test)]
    pub(crate) fn metrics_for_test(&self) -> Option<&ChatTurnMetrics> {
        self.metrics.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn item_displays_for_test(
        &self,
        cx: &App,
    ) -> Vec<(StatusBarItemId, StatusBarItemDisplayModel)> {
        self.prefs
            .items
            .iter()
            .filter(|item| item.visible)
            .map(|item| (item.id, self.format_item_display(item.id, cx)))
            .collect()
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if self.is_ttft_pulsing() {
            cx.notify();
        }
    }

    pub fn set_has_workspace(&mut self, has_workspace: bool, cx: &mut Context<Self>) {
        if self.has_workspace == has_workspace {
            return;
        }

        self.has_workspace = has_workspace;

        if self.git_branch.is_none() {
            cx.notify();
        }
    }

    pub fn set_phase(&mut self, phase: ChatPhase, cx: &mut Context<Self>) {
        if self.phase == phase {
            return;
        }

        let prev_pulsing = self.is_ttft_pulsing();

        self.phase = phase;

        let next_pulsing = self.is_ttft_pulsing();

        if prev_pulsing != next_pulsing {
            cx.notify();
        }
    }

    pub fn set_git_branch(&mut self, branch: Option<WorkspaceGitBranch>, cx: &mut Context<Self>) {
        if self.git_branch != branch {
            self.git_branch = branch;

            cx.notify();
        }
    }

    pub fn set_metrics(&mut self, metrics: Option<ChatTurnMetrics>, cx: &mut Context<Self>) {
        if self.metrics != metrics {
            self.metrics = metrics;

            cx.notify();
        }
    }

    fn is_ttft_pulsing(&self) -> bool {
        let has_ttft = self.metrics.as_ref().is_some_and(|m| m.ttft_ms.is_some());

        !has_ttft
            && (self.phase == ChatPhase::Prompting
                || self.metrics.as_ref().is_some_and(|m| m.streaming))
    }

    fn format_item_display(&self, id: StatusBarItemId, cx: &App) -> StatusBarItemDisplayModel {
        match id {
            StatusBarItemId::GitBranch => {
                format_git_branch_display(self.git_branch.as_ref(), self.has_workspace, cx)
            }
            StatusBarItemId::Ttft => format_ttft_display(self.metrics.as_ref(), self.phase, cx),
            StatusBarItemId::CacheHitRate => {
                format_cache_hit_rate_display(self.metrics.as_ref(), cx)
            }
            StatusBarItemId::TokensPerSec => {
                format_tokens_per_sec_display(self.metrics.as_ref(), cx)
            }
        }
    }

    fn render_visible_items(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let allow_motion = self.window_visible && !cx.reduce_motion();

        let mut rendered = Vec::new();

        for item in &self.prefs.items {
            if !item.visible {
                continue;
            }

            let display = self.format_item_display(item.id, cx);
            let is_git_branch = item.id == StatusBarItemId::GitBranch;

            let (elem_id, debug_name) = match item.id {
                StatusBarItemId::GitBranch => {
                    ("status-bar-entry-git-branch", "status-bar-item-git-branch")
                }
                StatusBarItemId::Ttft => ("status-bar-entry-ttft", "status-bar-item-ttft"),
                StatusBarItemId::CacheHitRate => (
                    "status-bar-entry-cache-hit-rate",
                    "status-bar-item-cache-hit-rate",
                ),
                StatusBarItemId::TokensPerSec => (
                    "status-bar-entry-tokens-per-sec",
                    "status-bar-item-tokens-per-sec",
                ),
            };

            let mut label_el = div().child(display.label);

            if is_git_branch {
                label_el = label_el.max_w(px(220.0)).truncate();
            } else {
                label_el = label_el.whitespace_nowrap();
            }

            if display.is_placeholder && (!display.pulse || !allow_motion) {
                label_el = label_el.opacity(0.65);
            }

            let label_node: AnyElement = if display.pulse && allow_motion {
                label_el
                    .with_animation(
                        "status-bar-ttft-pulse",
                        Animation::new(Duration::from_millis(TTFT_PULSE_PERIOD_MS)).repeat(),
                        move |el, delta| {
                            let wave = ((delta * TAU).cos() + 1.0) * 0.5;

                            el.opacity(0.35 + 0.45 * wave)
                        },
                    )
                    .into_any_element()
            } else {
                label_el.into_any_element()
            };

            let mut entry = div()
                .id(elem_id)
                .debug_selector(move || debug_name.to_string())
                .flex()
                .items_center()
                .gap(px(4.0))
                .min_w_0()
                .tooltip(tooltip_text(display.tooltip));

            if is_git_branch {
                entry = entry.child(
                    Icon::new(IconName::GitBranch)
                        .size(px(11.0))
                        .color(theme.fg_muted),
                );
            }

            rendered.push(entry.child(label_node).into_any_element());
        }

        rendered
    }

    fn render_config_popover(&self, cx: &Context<Self>) -> impl IntoElement {
        let items = self.prefs.items.clone();
        let store = self.store.clone();
        let theme = cx.theme();
        let hover_fg = theme.fg_primary;
        let muted_fg = theme.fg_muted;

        PopoverMenu::new("status-bar-popover")
            .attach(Anchor::TopRight)
            .anchor(Anchor::BottomRight)
            .offset(point(px(0.0), px(-6.0)))
            .priority(OVERLAY_PRIORITY_POPOVER)
            .trigger_with_open(move |popover_open, _window, _cx| {
                let mut gear_btn = div()
                    .id("status-bar-settings-trigger")
                    .debug_selector(|| "status-bar-settings-trigger".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .text_color(muted_fg)
                    .hover(move |s| s.text_color(hover_fg))
                    .child(Icon::new(IconName::Settings).size(px(12.5)).color(muted_fg));

                if !popover_open {
                    gear_btn = gear_btn
                        .opacity(0.0)
                        .group_hover("status-bar-strip", |s| s.opacity(1.0));
                }

                gear_btn
            })
            .content_with_debug_selector("status-bar-popover", move |_window, cx| {
                let theme = cx.theme();
                let row_hover = theme.bg_control;

                let mut sheet = div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w(px(230.0))
                    .p(px(6.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(4.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "status_bar.configure")),
                    );

                for item in &items {
                    let label = match item.id {
                        StatusBarItemId::GitBranch => tr!(cx, "status_bar.git_branch"),
                        StatusBarItemId::Ttft => tr!(cx, "status_bar.ttft"),
                        StatusBarItemId::CacheHitRate => tr!(cx, "status_bar.cache_hit_rate"),
                        StatusBarItemId::TokensPerSec => tr!(cx, "status_bar.tokens_per_sec"),
                    };

                    let item_id = item.id;
                    let store = store.clone();
                    let toggle_id = SharedString::from(format!("status-bar-item-{item_id:?}"));

                    let row = div()
                        .id(SharedString::from(format!("status-bar-row-{item_id:?}")))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .w_full()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(row_hover))
                        .on_click(move |_event: &ClickEvent, _window, cx| {
                            store.update(cx, |store, cx| {
                                store.toggle_status_bar_item(item_id, cx);
                            });
                        })
                        .child(Checkbox::new(toggle_id, item.visible))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.fg_primary)
                                .child(label),
                        );

                    sheet = sheet.child(row);
                }

                sheet
            })
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let entries = self.render_visible_items(cx);

        let mut left = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .flex_1()
            .font_family(theme.mono_font_family.clone())
            .text_size(px(11.0))
            .text_color(theme.fg_muted);

        for (idx, entry) in entries.into_iter().enumerate() {
            if idx > 0 {
                left = left.child(div().text_color(theme.border_strong).child("·"));
            }

            left = left.child(entry);
        }

        let mut inner = div()
            .group("status-bar-strip")
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .mx_auto()
            .h(px(20.0))
            .px(px(8.0))
            .child(left)
            .child(self.render_config_popover(cx));

        match self.prefs.chat_width {
            ChatWidthPreference::Comfortable => {
                inner = inner.max_w(px(CHAT_WIDTH_COMFORTABLE_PX as f32));
            }
            ChatWidthPreference::Wide => {
                inner = inner.max_w(px(CHAT_WIDTH_WIDE_PX as f32));
            }
            ChatWidthPreference::Full => {}
        }

        div()
            .w_full()
            .px(px(24.0))
            .mt(px(6.0))
            .mb(px(8.0))
            .child(inner)
    }
}

pub(crate) fn format_latency_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }

    let seconds = ms as f64 / 1_000.0;

    if seconds < 10.0 {
        return format!("{seconds:.2}s");
    }

    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }

    let total_seconds = (ms + 500) / 1_000;
    let minutes = total_seconds / 60;
    let rem_seconds = total_seconds % 60;

    format!("{minutes}m {rem_seconds}s")
}

pub(crate) fn format_generation_seconds(ms: u64) -> String {
    let seconds = ms as f64 / 1_000.0;

    if seconds < 10.0 {
        format!("{seconds:.2}s")
    } else {
        format!("{seconds:.1}s")
    }
}

pub(crate) fn format_cache_percent(ratio: f64) -> String {
    let pct = (ratio * 100.0).clamp(0.0, 100.0);

    if (pct > 0.0 && pct < 1.0) || (pct > 99.0 && pct < 100.0) {
        format!("{pct:.1}%")
    } else {
        format!("{}%", pct.round() as u32)
    }
}

pub(crate) fn format_integer_grouped(value: u64) -> String {
    let digits = value.to_string();

    if digits.len() <= 3 {
        return digits;
    }

    let mut out = String::with_capacity(digits.len() + digits.len() / 3);

    let len = digits.len();

    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }

        out.push(ch);
    }

    out
}

pub(crate) fn format_git_branch_display(
    branch: Option<&WorkspaceGitBranch>,
    has_workspace: bool,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let Some(info) = branch else {
        return StatusBarItemDisplayModel {
            label: SharedString::new_static(STATUS_BAR_PLACEHOLDER),
            tooltip: if has_workspace {
                tr!(cx, "status_bar.git_branch_loading")
            } else {
                tr!(cx, "status_bar.not_git_repo")
            },
            is_placeholder: true,
            pulse: false,
        };
    };

    if let Some(name) = info.branch.as_deref().map(str::trim)
        && !name.is_empty()
    {
        let tooltip = if info.detached {
            tr!(cx, "status_bar.detached_tag_title", tag = name)
        } else {
            tr!(cx, "status_bar.git_branch_title", branch = name)
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(name.to_string()),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    if info.detached
        && let Some(short) = info.commit_short.as_deref().map(str::trim)
        && !short.is_empty()
    {
        let commit_ref = info
            .commit_full
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .unwrap_or(short);

        return StatusBarItemDisplayModel {
            label: SharedString::from(format!("@{short}")),
            tooltip: tr!(cx, "status_bar.detached_head_title", commit = commit_ref),
            is_placeholder: false,
            pulse: false,
        };
    }

    StatusBarItemDisplayModel {
        label: SharedString::new_static(STATUS_BAR_PLACEHOLDER),
        tooltip: tr!(cx, "status_bar.not_git_repo"),
        is_placeholder: true,
        pulse: false,
    }
}

pub(crate) fn format_ttft_display(
    metrics: Option<&ChatTurnMetrics>,
    phase: ChatPhase,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let label_prefix = tr!(cx, "status_bar.ttft_label");

    if let Some(m) = metrics
        && let Some(ttft_ms) = m.ttft_ms
    {
        let formatted = format_latency_ms(ttft_ms);

        let tooltip = match m.api_ttft_ms {
            Some(api_ms) => tr!(
                cx,
                "status_bar.ttft_with_api_title",
                value = formatted.as_str(),
                api = format_latency_ms(api_ms)
            ),
            None => tr!(cx, "status_bar.ttft_title", value = formatted.as_str()),
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(format!("{label_prefix} {formatted}")),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    let awaiting_first_token =
        phase == ChatPhase::Prompting || metrics.is_some_and(|m| m.streaming);

    StatusBarItemDisplayModel {
        label: SharedString::from(format!("{label_prefix} {STATUS_BAR_PLACEHOLDER}")),
        tooltip: if awaiting_first_token {
            tr!(cx, "status_bar.ttft_waiting")
        } else {
            tr!(cx, "status_bar.ttft_unavailable")
        },
        is_placeholder: true,
        pulse: awaiting_first_token,
    }
}

pub(crate) fn format_cache_hit_rate_display(
    metrics: Option<&ChatTurnMetrics>,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let label_prefix = tr!(cx, "status_bar.cache_hit_label");

    if let Some(m) = metrics
        && let Some(rate) = m.cache_hit_rate
        && rate.is_finite()
    {
        let percent = format_cache_percent(rate);
        let cached = format_integer_grouped(m.cached_read_tokens.unwrap_or(0));
        let total = format_integer_grouped(m.total_input_tokens.unwrap_or(0));

        let tooltip = match m.cache_write_tokens {
            Some(written) if written > 0 => tr!(
                cx,
                "status_bar.cache_hit_with_write_title",
                percent = percent.as_str(),
                cached = cached.as_str(),
                total = total.as_str(),
                written = format_integer_grouped(written)
            ),
            _ => tr!(
                cx,
                "status_bar.cache_hit_title",
                percent = percent.as_str(),
                cached = cached.as_str(),
                total = total.as_str()
            ),
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(format!("{label_prefix} {percent}")),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    StatusBarItemDisplayModel {
        label: SharedString::from(format!("{label_prefix} {STATUS_BAR_PLACEHOLDER}")),
        tooltip: tr!(cx, "status_bar.cache_hit_unavailable"),
        is_placeholder: true,
        pulse: false,
    }
}

pub(crate) fn format_tokens_per_sec_display(
    metrics: Option<&ChatTurnMetrics>,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let unit = tr!(cx, "status_bar.tokens_per_sec_unit");

    if let Some(m) = metrics
        && let Some(tps) = m.tokens_per_sec
        && tps.is_finite()
        && tps > 0.0
    {
        let prefix = if m.tokens_per_sec_estimated { "~" } else { "" };

        let rate_num = if tps >= 100.0 {
            format!("{}", tps.round() as u64)
        } else {
            format!("{tps:.1}")
        };

        let label = format!("{prefix}{rate_num} {unit}");
        let tokens = format_integer_grouped(m.output_tokens.unwrap_or(0));
        let duration = format_generation_seconds(m.generation_ms.unwrap_or(0));

        let tooltip = if m.tokens_per_sec_estimated {
            tr!(
                cx,
                "status_bar.tokens_per_sec_estimated_title",
                rate = label.as_str(),
                tokens = tokens.as_str(),
                duration = duration.as_str()
            )
        } else {
            tr!(
                cx,
                "status_bar.tokens_per_sec_title",
                rate = label.as_str(),
                tokens = tokens.as_str(),
                duration = duration.as_str()
            )
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(label),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    StatusBarItemDisplayModel {
        label: SharedString::from(format!("{STATUS_BAR_PLACEHOLDER} {unit}")),
        tooltip: tr!(cx, "status_bar.tokens_per_sec_unavailable"),
        is_placeholder: true,
        pulse: false,
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_i18n::UiLocale;
    use nmd_protocol::state::ResolvedLocale;

    use super::*;

    #[test]
    fn numeric_and_latency_formatters_cover_ranges() {
        assert_eq!(format_latency_ms(420), "420ms");
        assert_eq!(format_latency_ms(1_250), "1.25s");
        assert_eq!(format_latency_ms(12_400), "12.4s");
        assert_eq!(format_latency_ms(72_000), "1m 12s");

        assert_eq!(format_generation_seconds(850), "0.85s");
        assert_eq!(format_generation_seconds(25_740), "25.7s");

        assert_eq!(format_cache_percent(0.0), "0%");
        assert_eq!(format_cache_percent(0.004), "0.4%");
        assert_eq!(format_cache_percent(0.842), "84%");
        assert_eq!(format_cache_percent(0.996), "99.6%");
        assert_eq!(format_cache_percent(1.0), "100%");

        assert_eq!(format_integer_grouped(42), "42");
        assert_eq!(format_integer_grouped(1_240), "1,240");
        assert_eq!(format_integer_grouped(1_024_500), "1,024,500");
    }

    #[gpui::test]
    fn status_bar_display_models_render_placeholders_pulse_and_tooltips(cx: &mut TestAppContext) {
        cx.update(|cx| {
            UiLocale::init(cx, ResolvedLocale::En);

            let waiting = format_ttft_display(None, ChatPhase::Prompting, cx);

            assert_eq!(waiting.label.as_ref(), "TTFT --");
            assert!(waiting.is_placeholder);
            assert!(waiting.pulse);
            assert!(waiting.tooltip.contains("Waiting"));

            let idle_cache = format_cache_hit_rate_display(None, cx);

            assert_eq!(idle_cache.label.as_ref(), "Cache --");
            assert!(idle_cache.is_placeholder);

            let metrics = ChatTurnMetrics {
                turn: 1,
                ttft_ms: Some(1_250),
                api_ttft_ms: Some(980),
                cache_hit_rate: Some(0.995),
                cached_read_tokens: Some(12_000),
                cache_write_tokens: Some(250),
                total_input_tokens: Some(12_060),
                output_tokens: Some(1_240),
                generation_ms: Some(25_700),
                tokens_per_sec: Some(48.2),
                tokens_per_sec_estimated: true,
                streaming: true,
                updated_at_ms: 10_000,
            };

            let ttft = format_ttft_display(Some(&metrics), ChatPhase::Prompting, cx);

            assert_eq!(ttft.label.as_ref(), "TTFT 1.25s");
            assert!(!ttft.is_placeholder);
            assert!(!ttft.pulse);
            assert!(ttft.tooltip.contains("API: 980ms"));

            let cache = format_cache_hit_rate_display(Some(&metrics), cx);

            assert_eq!(cache.label.as_ref(), "Cache 99.5%");
            assert!(cache.tooltip.contains("12,000 / 12,060"));
            assert!(cache.tooltip.contains("250 written"));

            let tps = format_tokens_per_sec_display(Some(&metrics), cx);

            assert_eq!(tps.label.as_ref(), "~48.2 tok/s");
            assert!(tps.tooltip.contains("Estimated"));
            assert!(tps.tooltip.contains("~1,240"));
            assert!(tps.tooltip.contains("25.7s"));

            let exact_metrics = ChatTurnMetrics {
                tokens_per_sec: Some(112.4),
                tokens_per_sec_estimated: false,
                streaming: false,
                ..metrics
            };

            let exact_tps = format_tokens_per_sec_display(Some(&exact_metrics), cx);

            assert_eq!(exact_tps.label.as_ref(), "112 tok/s");
            assert!(!exact_tps.tooltip.contains("Estimated"));

            let detached = WorkspaceGitBranch {
                cwd: "/repo".to_string(),
                branch: None,
                detached: true,
                commit_short: Some("abc1234".to_string()),
                commit_full: Some("abc1234567890".to_string()),
            };

            let git = format_git_branch_display(Some(&detached), true, cx);

            assert_eq!(git.label.as_ref(), "@abc1234");
            assert!(git.tooltip.contains("abc1234567890"));
        });
    }
}
