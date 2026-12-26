//! Independent GPUI sub-view for a subagent's live metadata chip strip (status, elapsed timer,
//! agent type, model, effort, tool count, and token count).
//!
//! Owns its own 1-second elapsed timer so ticking an active subagent redraws only this 28px bar
//! instead of rebuilding the entire `SubagentSheet` drawer.

use gpui::{
    Context, FontWeight, IntoElement, ParentElement, Render, Styled, Task, Window, div, px,
};
use nmd_base::now_ms;
use nmd_protocol::chat::SubagentSummary;
use nmd_ui::ActiveTheme;

use crate::subagent_card::{
    append_subagent_meta_chips, format_subagent_elapsed, subagent_status_colors,
    subagent_status_label,
};
use crate::utils::sync_elapsed_ticker;

pub struct SubagentMetadataBar {
    summary: SubagentSummary,
    window_visible: bool,
    elapsed_ticker: Option<Task<()>>,
}

impl SubagentMetadataBar {
    pub fn new(summary: SubagentSummary, window_visible: bool, cx: &mut Context<Self>) -> Self {
        let mut bar = Self {
            summary,
            window_visible,
            elapsed_ticker: None,
        };
        bar.sync_elapsed_ticker(cx);

        bar
    }

    pub fn set_state(
        &mut self,
        summary: SubagentSummary,
        window_visible: bool,
        cx: &mut Context<Self>,
    ) {
        if self.summary == summary && self.window_visible == window_visible {
            return;
        }

        self.summary = summary;
        self.window_visible = window_visible;
        self.sync_elapsed_ticker(cx);
        cx.notify();
    }

    fn should_tick_elapsed(&self) -> bool {
        self.window_visible && self.summary.status.is_active()
    }

    fn sync_elapsed_ticker(&mut self, cx: &mut Context<Self>) {
        sync_elapsed_ticker(
            self,
            cx,
            |this| &mut this.elapsed_ticker,
            Self::should_tick_elapsed,
        );
    }
}

impl Render for SubagentMetadataBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (status_fg, status_bg) = subagent_status_colors(self.summary.status, theme);

        let row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .px(px(14.0))
            .py(px(7.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.45))
            .child(
                div()
                    .px(px(7.0))
                    .py(px(1.5))
                    .rounded_full()
                    .bg(status_bg)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(status_fg)
                    .child(subagent_status_label(self.summary.status, cx)),
            );

        append_subagent_meta_chips(
            row,
            &self.summary,
            format_subagent_elapsed(&self.summary, now_ms()),
            theme,
            cx,
        )
    }
}
