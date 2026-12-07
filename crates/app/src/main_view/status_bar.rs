//! Lightweight leaf status strip below the floating composer showing optional Git branch and
//! latest turn performance metrics, with a hover configuration popover.

use std::cell::Cell;

use gpui::{
    Anchor, AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, anchored, deferred, div, point, px,
};
use nmt_protocol::chat::ChatTurnMetrics;
use nmt_protocol::state::{
    CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference, StatusBarItemId,
};
use nmt_protocol::workspace::WorkspaceGitBranch;
use nmt_ui::{
    ActiveTheme, AnimatedPresence, Checkbox, Icon, IconName, OVERLAY_PRIORITY_POPOVER,
    OverlayMotion, Theme, UiLocale, overlay_surface_transition, tr,
};

use crate::app_store::{AppStore, StatusBarPrefsSlice};

/// Independent leaf view isolated from transcript streaming redraws.
pub(crate) struct StatusBar {
    store: Entity<AppStore>,
    prefs: StatusBarPrefsSlice,
    git_branch: Option<WorkspaceGitBranch>,
    metrics: Option<ChatTurnMetrics>,
    popover: AnimatedPresence<()>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl StatusBar {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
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
            metrics: None,
            popover: AnimatedPresence::closed(),
            render_count: Cell::new(0),
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub fn set_git_branch(&mut self, branch: Option<WorkspaceGitBranch>, cx: &mut Context<Self>) {
        let prev_label = format_branch_label(self.git_branch.as_ref());
        let next_label = format_branch_label(branch.as_ref());

        self.git_branch = branch;

        if prev_label != next_label {
            cx.notify();
        }
    }

    pub fn set_metrics(&mut self, metrics: Option<ChatTurnMetrics>, cx: &mut Context<Self>) {
        if self.metrics != metrics {
            self.metrics = metrics;

            cx.notify();
        }
    }

    fn toggle_popover(&mut self, cx: &mut Context<Self>) {
        if self.popover.is_open() {
            self.popover.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.popover,
                cx,
            );
        } else {
            self.popover.open((), cx);
        }
    }

    fn close_popover(&mut self, cx: &mut Context<Self>) {
        self.popover.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.popover,
            cx,
        );
    }

    fn format_visible_items(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();

        let mut rendered = Vec::new();

        for item in &self.prefs.items {
            if !item.visible {
                continue;
            }

            match item.id {
                StatusBarItemId::GitBranch => {
                    if let Some(label) = format_branch_label(self.git_branch.as_ref()) {
                        rendered.push(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    Icon::new(IconName::GitBranch)
                                        .size(px(11.0))
                                        .color(theme.fg_muted),
                                )
                                .child(label)
                                .into_any_element(),
                        );
                    }
                }
                StatusBarItemId::Ttft => {
                    if let Some(ttft_ms) = self.metrics.as_ref().and_then(|m| m.ttft_ms) {
                        let text = if ttft_ms >= 1000 {
                            format!("TTFT {:.1}s", ttft_ms as f64 / 1000.0)
                        } else {
                            format!("TTFT {ttft_ms}ms")
                        };

                        rendered.push(div().child(text).into_any_element());
                    }
                }
                StatusBarItemId::CacheHitRate => {
                    if let Some(rate) = self.metrics.as_ref().and_then(|m| m.cache_hit_rate) {
                        let pct = (rate * 100.0).clamp(0.0, 100.0).round() as u32;

                        rendered.push(div().child(format!("Cache {pct}%")).into_any_element());
                    }
                }
                StatusBarItemId::TokensPerSec => {
                    if let Some(tps) = self.metrics.as_ref().and_then(|m| m.tokens_per_sec)
                        && tps.is_finite()
                        && tps > 0.0
                    {
                        rendered.push(
                            div()
                                .child(format!("{} tok/s", tps.round() as u64))
                                .into_any_element(),
                        );
                    }
                }
            }
        }

        rendered
    }

    fn render_config_popover(&self, open: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let row_hover = theme.bg_control;

        let mut sheet = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .w(px(230.0))
            .p(px(6.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "status_bar.configure")),
            );

        if open {
            sheet = sheet
                .occlude()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down_out(cx.listener(|this, _event, _window, cx| {
                    this.close_popover(cx);
                }));
        }

        for item in &self.prefs.items {
            let label = match item.id {
                StatusBarItemId::GitBranch => tr!(cx, "status_bar.git_branch"),
                StatusBarItemId::Ttft => tr!(cx, "status_bar.ttft"),
                StatusBarItemId::CacheHitRate => tr!(cx, "status_bar.cache_hit_rate"),
                StatusBarItemId::TokensPerSec => tr!(cx, "status_bar.tokens_per_sec"),
            };

            let item_id = item.id;
            let store = self.store.clone();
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

        let animated = overlay_surface_transition(
            "status-bar-popover",
            open,
            OverlayMotion::popover(point(1.0, 1.0), px(4.0)),
            sheet,
        );

        div()
            .relative()
            .size_0()
            .child(
                deferred(
                    anchored()
                        .anchor(Anchor::BottomRight)
                        .offset(point(px(0.0), px(-24.0)))
                        .snap_to_window_with_margin(px(8.0))
                        .child(animated),
                )
                .with_priority(OVERLAY_PRIORITY_POPOVER),
            )
            .into_any_element()
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let hover_fg = theme.fg_primary;
        let popover_open = self.popover.is_open();
        let popover_mounted = self.popover.is_mounted();

        let entries = self.format_visible_items(cx);

        let mut left = div()
            .flex()
            .items_center()
            .gap(px(6.0))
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

        let mut gear_btn = div()
            .id("status-bar-settings-trigger")
            .flex()
            .items_center()
            .justify_center()
            .size(px(18.0))
            .rounded(px(5.0))
            .cursor_pointer()
            .text_color(theme.fg_muted)
            .hover(move |s| s.text_color(hover_fg))
            .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                this.toggle_popover(cx);
            }))
            .child(
                Icon::new(IconName::Settings)
                    .size(px(12.5))
                    .color(theme.fg_muted),
            );

        if !popover_open {
            gear_btn = gear_btn
                .opacity(0.0)
                .group_hover("status-bar-strip", |s| s.opacity(1.0));
        }

        let mut right = div().flex().items_end().flex_col().child(gear_btn);

        if popover_mounted {
            right = right.child(self.render_config_popover(popover_open, cx));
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
            .child(right);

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

fn format_branch_label(branch: Option<&WorkspaceGitBranch>) -> Option<SharedString> {
    let info = branch?;

    if let Some(name) = &info.branch
        && !name.trim().is_empty()
    {
        return Some(SharedString::from(name.clone()));
    }

    if info.detached
        && let Some(short) = &info.commit_short
        && !short.trim().is_empty()
    {
        return Some(SharedString::from(format!("@{short}")));
    }

    None
}
