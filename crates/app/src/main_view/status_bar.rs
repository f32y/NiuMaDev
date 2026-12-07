//! Lightweight leaf status strip below the floating composer showing optional Git branch and
//! latest turn performance metrics, with a hover configuration popover.

use std::cell::Cell;

use gpui::{
    Anchor, AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, point, px,
};
use nmt_protocol::chat::ChatTurnMetrics;
use nmt_protocol::state::{
    CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference, StatusBarItemId,
};
use nmt_protocol::workspace::WorkspaceGitBranch;
use nmt_ui::{
    ActiveTheme, Checkbox, Icon, IconName, OVERLAY_PRIORITY_POPOVER, PopoverMenu, Theme, UiLocale,
    tr,
};

use crate::app_store::{AppStore, StatusBarPrefsSlice};

/// Independent leaf view isolated from transcript streaming redraws.
pub(crate) struct StatusBar {
    store: Entity<AppStore>,
    prefs: StatusBarPrefsSlice,
    git_branch: Option<WorkspaceGitBranch>,
    metrics: Option<ChatTurnMetrics>,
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
