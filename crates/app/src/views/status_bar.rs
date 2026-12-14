//! Lightweight leaf status strip below the floating composer showing optional Git branch and
//! latest turn performance metrics, with placeholder states, detailed tooltips, and a hover
//! configuration popover.

use std::cell::Cell;
use std::time::Duration;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, Easing, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, TimedTransformation, Transformation, Window, div, point, px,
};
use nmd_chat_ui::{
    StatusBarItemDisplayModel, format_cache_hit_rate_display, format_git_branch_display,
    format_tokens_per_sec_display, format_ttft_display,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPhase, ChatTurnMetrics};
use nmd_protocol::state::{CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference};
use nmd_protocol::workspace::WorkspaceGitBranch;
use nmd_storage::preferences::StatusBarItemId;
use nmd_ui::{
    ActiveTheme, Checkbox, Icon, IconName, OVERLAY_PRIORITY_POPOVER, PopoverMenu, Theme,
    tooltip_text,
};

use crate::app_state::{AppState, StatusBarPrefsSlice};

const TTFT_PULSE_PERIOD_MS: u64 = 1_400;

/// Independent leaf view isolated from transcript streaming redraws.
pub(crate) struct StatusBar {
    store: Entity<AppState>,
    prefs: StatusBarPrefsSlice,
    last_settings_revision: u64,
    git_branch: Option<WorkspaceGitBranch>,
    has_workspace: bool,
    phase: ChatPhase,
    metrics: Option<ChatTurnMetrics>,
    window_visible: bool,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl StatusBar {
    pub fn new(store: Entity<AppState>, window_visible: bool, cx: &mut Context<Self>) -> Self {
        let (prefs, last_settings_revision) = {
            let s = store.read(cx);

            (s.status_bar_prefs_slice(), s.settings_revision())
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let settings_rev = s.settings_revision();

            if settings_rev == this.last_settings_revision {
                return;
            }

            this.last_settings_revision = settings_rev;

            let next = s.status_bar_prefs_slice();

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
            last_settings_revision,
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
                    .with_timed_transformation(
                        TimedTransformation::new(Duration::from_millis(TTFT_PULSE_PERIOD_MS))
                            .from(Transformation::alpha(0.80))
                            .to(Transformation::alpha(0.35))
                            .with_alpha_easing(Easing::EaseInOut)
                            .alternate()
                            .with_max_fps(20.0),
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
