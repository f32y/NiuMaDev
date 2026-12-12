//! Independent GPUI sub-view for a subagent's live metadata chip strip (status, elapsed timer,
//! agent type, model, effort, tool count, and token count).
//!
//! Owns its own 1-second elapsed timer so ticking an active subagent redraws only this 28px bar
//! instead of rebuilding the entire `SubagentSheet` drawer.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, Render, SharedString, Styled,
    Task, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::SubagentSummary;
use nmd_ui::{ActiveTheme, Theme};

use crate::subagent_card::{
    format_compact_tokens, format_subagent_elapsed, subagent_status_colors, subagent_status_label,
};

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
        if !self.should_tick_elapsed() {
            self.elapsed_ticker = None;

            return;
        }

        if self.elapsed_ticker.is_some() {
            return;
        }

        self.elapsed_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;

                let keep_running = this
                    .update(cx, |this, cx| {
                        if !this.should_tick_elapsed() {
                            this.elapsed_ticker = None;

                            return false;
                        }

                        cx.notify();

                        true
                    })
                    .unwrap_or(false);

                if !keep_running {
                    break;
                }
            }
        }));
    }
}

impl Render for SubagentMetadataBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (status_fg, status_bg) = subagent_status_colors(self.summary.status, theme);

        let mut row = div()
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

        if let Some(elapsed) = format_subagent_elapsed(&self.summary, now_ms()) {
            row = row.child(render_meta_chip(elapsed, false, theme));
        }

        if let Some(agent_type) = self
            .summary
            .agent_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row = row.child(render_meta_chip(
                SharedString::from(agent_type.to_string()),
                false,
                theme,
            ));
        }

        if let Some(model) = self
            .summary
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row = row.child(render_meta_chip(
                SharedString::from(model.to_string()),
                true,
                theme,
            ));
        }

        if let Some(effort) = self
            .summary
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row = row.child(render_meta_chip(
                SharedString::from(effort.to_string()),
                false,
                theme,
            ));
        }

        if let Some(tools) = self.summary.tool_count.filter(|&count| count > 0) {
            let label = if tools == 1 {
                tr!(cx, "subagent.tools_one")
            } else {
                tr!(cx, "subagent.tools_many", count = tools)
            };

            row = row.child(render_meta_chip(label, false, theme));
        }

        if let Some(tokens) = self.summary.tokens.filter(|&count| count > 0) {
            row = row.child(render_meta_chip(
                tr!(
                    cx,
                    "subagent.tokens_compact",
                    tokens = format_compact_tokens(tokens)
                ),
                false,
                theme,
            ));
        }

        row
    }
}

fn render_meta_chip(label: SharedString, mono: bool, theme: &Theme) -> AnyElement {
    let mut chip = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .text_size(px(11.0))
        .text_color(theme.fg_secondary);

    if mono {
        chip = chip.font_family(theme.mono_font_family.clone());
    }

    chip.child(label).into_any_element()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
