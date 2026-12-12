//! Feed Task Card (`JKd`-style multi-session task overview card) supporting 4 status pills,
//! linear working progress bar + 2x2 spinner + shimmer, nested plan sub-card, inline blocker,
//! contextual actions, and an undoable 2200ms completion countdown bar.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    Window, div, px, relative,
};
use nmd_i18n::tr;
use nmd_protocol::id::ChatId;
use nmd_ui::{
    ActiveTheme, Button, DotPulseSpinner, Icon, IconName, ProgressBar, ShimmerText, SurfaceRim,
    UiSize, UiTone, render_status_dot_ring,
};

use crate::provider_assets::{ProviderIcon, ProviderLogo};

pub type FeedCardAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// 2200ms exit countdown before a marked-done card leaves the active feed.
pub const FEED_CARD_COMPLETE_UNDO_MS: u64 = 2_200;

/// Primary lifecycle bucket rendered as a top-right pill on `FeedTaskCard`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FeedCardStatus {
    NeedsYou,
    Working,
    Unread,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedWorkingProgress {
    pub completed: usize,
    pub total: usize,
    pub current_step: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedPlanPreview {
    pub title: SharedString,
    pub summary: Option<SharedString>,
    pub path: Option<SharedString>,
    pub awaiting_review: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedBlockerPreview {
    pub title: SharedString,
    pub detail: Option<SharedString>,
    pub approve_label: Option<SharedString>,
    pub deny_label: Option<SharedString>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FeedCardData {
    pub chat_id: ChatId,
    pub title: SharedString,
    pub workspace_name: SharedString,
    pub provider_logo: Option<ProviderLogo>,
    pub status: FeedCardStatus,
    pub active_subagents: usize,
    pub active_background_tasks: usize,
    pub changed_files: usize,
    pub relative_time: SharedString,
    pub latest_preview: Option<SharedString>,
    pub working: Option<FeedWorkingProgress>,
    pub plan: Option<FeedPlanPreview>,
    pub blocker: Option<FeedBlockerPreview>,

    /// Remaining ratio (`1.0 -> 0.0`) during the 2200ms mark-done undo window.
    pub completing_remaining: Option<f32>,
}

/// Stateless Onyx Feed Task Card used in `FeedView` and the `UI Gallery`.
#[derive(IntoElement)]
pub struct FeedTaskCard {
    id: ElementId,
    data: FeedCardData,
    on_open: Option<FeedCardAction>,
    on_view_plan: Option<FeedCardAction>,
    on_approve_proceed: Option<FeedCardAction>,
    on_deny_blocker: Option<FeedCardAction>,
    on_pause: Option<FeedCardAction>,
    on_mark_done: Option<FeedCardAction>,
    on_undo_done: Option<FeedCardAction>,
}

impl FeedTaskCard {
    pub fn new(id: impl Into<ElementId>, data: FeedCardData) -> Self {
        Self {
            id: id.into(),
            data,
            on_open: None,
            on_view_plan: None,
            on_approve_proceed: None,
            on_deny_blocker: None,
            on_pause: None,
            on_mark_done: None,
            on_undo_done: None,
        }
    }

    pub fn on_open(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_open = handler;

        self
    }

    pub fn on_view_plan(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_view_plan = handler;

        self
    }

    pub fn on_approve_proceed(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_approve_proceed = handler;

        self
    }

    pub fn on_deny_blocker(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_deny_blocker = handler;

        self
    }

    pub fn on_pause(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_pause = handler;

        self
    }

    pub fn on_mark_done(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_mark_done = handler;

        self
    }

    pub fn on_undo_done(mut self, handler: Option<FeedCardAction>) -> Self {
        self.on_undo_done = handler;

        self
    }
}

impl RenderOnce for FeedTaskCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let surface = if theme.is_dark() {
            theme.bg_popover
        } else {
            theme.bg_panel
        };

        let border_color = match self.data.status {
            FeedCardStatus::NeedsYou => theme.warn.opacity(0.45),
            FeedCardStatus::Working => theme.accent_border,
            FeedCardStatus::Unread => theme.accent.opacity(0.30),
            FeedCardStatus::Done => theme.border_subtle,
        };

        let hover_border = theme.border_strong;

        let mut meta_parts: Vec<String> = Vec::new();

        if !self.data.workspace_name.is_empty() {
            meta_parts.push(self.data.workspace_name.to_string());
        }

        if self.data.active_subagents > 0 {
            meta_parts.push(
                tr!(
                    cx,
                    "feed.meta_subagents",
                    count = self.data.active_subagents
                )
                .to_string(),
            );
        }

        if self.data.active_background_tasks > 0 {
            meta_parts.push(
                tr!(
                    cx,
                    "feed.meta_tasks",
                    count = self.data.active_background_tasks
                )
                .to_string(),
            );
        }

        if self.data.changed_files > 0 {
            meta_parts
                .push(tr!(cx, "feed.meta_files", count = self.data.changed_files).to_string());
        }

        if !self.data.relative_time.is_empty() {
            meta_parts.push(self.data.relative_time.to_string());
        }

        let meta_line = meta_parts.join(" · ");

        let status_pill = render_feed_status_pill(&self.id, self.data.status, cx);

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_control)
                            .flex_shrink_0()
                            .child(
                                ProviderIcon::new(self.data.provider_logo)
                                    .size(px(16.0))
                                    .color(theme.fg_primary),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(self.data.title.clone()),
                            )
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(11.5))
                                    .text_color(theme.fg_muted)
                                    .child(meta_line),
                            ),
                    ),
            )
            .child(status_pill);

        let mut inner = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .p(px(14.0))
            .child(header);

        if let Some(preview) = self
            .data
            .latest_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let truncated = truncate_chars(preview, 180);

            inner = inner.child(
                div()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .text_color(theme.fg_secondary)
                    .child(truncated),
            );
        }

        if let Some(working) = &self.data.working {
            let ratio = if working.total > 0 {
                (working.completed as f32 / working.total as f32).clamp(0.0, 1.0)
            } else {
                0.25
            };

            let progress_row = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .child(
                    div()
                        .flex_1()
                        .child(ProgressBar::new(ratio).height(4.0).tone(UiTone::Accent)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(format!("{}/{}", working.completed, working.total)),
                );

            let mut working_block = div()
                .debug_selector(|| "feed-card-working-block".to_string())
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control.opacity(0.45));

            if working.total > 0 {
                working_block = working_block.child(progress_row);
            }

            working_block = working_block.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        DotPulseSpinner::new((self.id.clone(), "working-spinner"))
                            .size(px(12.0))
                            .color(theme.accent),
                    )
                    .child(
                        div().min_w_0().flex_1().overflow_hidden().child(
                            ShimmerText::new(
                                (self.id.clone(), "working-shimmer"),
                                working.current_step.clone(),
                            )
                            .active(true)
                            .font_size(px(12.0))
                            .colors(theme.fg_secondary, theme.fg_primary),
                        ),
                    ),
            );

            inner = inner.child(working_block);
        }

        if let Some(plan) = &self.data.plan {
            let view_plan_handler = self.on_view_plan.clone().or_else(|| self.on_open.clone());
            let plan_hover = theme.bg_control_hover;

            let mut plan_text = div()
                .flex()
                .flex_col()
                .gap(px(1.5))
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(plan.title.clone()),
                );

            if let Some(summary) = plan
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                plan_text = plan_text.child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(11.5))
                        .text_color(theme.fg_muted)
                        .child(truncate_chars(summary, 110)),
                );
            }

            let mut plan_card = div()
                .id((self.id.clone(), "feed-plan"))
                .debug_selector(|| "feed-card-plan".to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(if plan.awaiting_review {
                    theme.warn.opacity(0.38)
                } else {
                    theme.border_subtle
                })
                .bg(theme.bg_control.opacity(0.35))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(24.0))
                                .rounded(px(7.0))
                                .bg(theme.warn_soft)
                                .flex_shrink_0()
                                .child(
                                    Icon::new(IconName::FileText)
                                        .size(px(13.0))
                                        .color(theme.warn),
                                ),
                        )
                        .child(plan_text),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .child(tr!(cx, "artifact.view_plan"))
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size(px(12.0))
                                .color(theme.accent),
                        ),
                );

            if let Some(handler) = view_plan_handler {
                plan_card = plan_card
                    .cursor_pointer()
                    .hover(move |s| s.bg(plan_hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        handler(window, cx);
                    });
            }

            inner = inner.child(plan_card);
        }

        if let Some(blocker) = &self.data.blocker {
            let mut blocker_box = div()
                .debug_selector(|| "feed-card-blocker".to_string())
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.warn.opacity(0.40))
                .bg(theme.warn_soft.opacity(0.65))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(Icon::new(IconName::Shield).size(px(13.0)).color(theme.warn))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(blocker.title.clone()),
                        ),
                );

            if let Some(detail) = blocker
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                blocker_box = blocker_box.child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.5))
                        .text_color(theme.fg_secondary)
                        .child(truncate_chars(detail, 120)),
                );
            }

            if self.on_approve_proceed.is_some() || self.on_deny_blocker.is_some() {
                let mut blocker_actions = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

                if let Some(on_approve) = self.on_approve_proceed.clone() {
                    let label = blocker
                        .approve_label
                        .clone()
                        .unwrap_or_else(|| tr!(cx, "feed.action_approve_proceed"));

                    blocker_actions = blocker_actions.child(
                        Button::new((self.id.clone(), "blocker-approve"), label)
                            .primary()
                            .size(UiSize::Xs)
                            .on_click(move |_ev, window, cx| {
                                cx.stop_propagation();

                                on_approve(window, cx);
                            }),
                    );
                }

                if let Some(on_deny) = self.on_deny_blocker.clone() {
                    let label = blocker
                        .deny_label
                        .clone()
                        .unwrap_or_else(|| tr!(cx, "subagent.tree_deny"));

                    blocker_actions = blocker_actions.child(
                        Button::new((self.id.clone(), "blocker-deny"), label)
                            .danger()
                            .size(UiSize::Xs)
                            .on_click(move |_ev, window, cx| {
                                cx.stop_propagation();

                                on_deny(window, cx);
                            }),
                    );
                }

                blocker_box = blocker_box.child(blocker_actions);
            }

            inner = inner.child(blocker_box);
        }

        // Bottom contextual action row (or undo row when marking done).
        if self.data.completing_remaining.is_some() {
            let mut undo_row = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pt(px(2.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "feed.completing_hint")),
                );

            if let Some(on_undo) = self.on_undo_done {
                undo_row = undo_row.child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Button::new(
                                (self.id.clone(), "undo-done"),
                                tr!(cx, "feed.action_undo"),
                            )
                            .outline()
                            .size(UiSize::Xs)
                            .icon(IconName::RotateCcw)
                            .on_click(move |_ev, window, cx| {
                                cx.stop_propagation();

                                on_undo(window, cx);
                            }),
                        ),
                );
            }

            inner = inner.child(undo_row);
        } else {
            let mut footer_left = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            if self.data.blocker.is_none()
                && self.data.plan.as_ref().is_some_and(|p| p.awaiting_review)
                && let Some(on_approve) = self.on_approve_proceed
            {
                footer_left = footer_left.child(
                    Button::new(
                        (self.id.clone(), "plan-approve"),
                        tr!(cx, "feed.action_approve_proceed"),
                    )
                    .primary()
                    .size(UiSize::Xs)
                    .icon(IconName::Play)
                    .on_click(move |_ev, window, cx| {
                        cx.stop_propagation();

                        on_approve(window, cx);
                    }),
                );
            }

            if self.data.status == FeedCardStatus::Working
                && let Some(on_pause) = self.on_pause
            {
                footer_left = footer_left.child(
                    Button::new((self.id.clone(), "pause"), tr!(cx, "feed.action_pause"))
                        .secondary()
                        .size(UiSize::Xs)
                        .icon(IconName::Square)
                        .on_click(move |_ev, window, cx| {
                            cx.stop_propagation();

                            on_pause(window, cx);
                        }),
                );
            }

            let mut footer_right = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            if self.data.status != FeedCardStatus::Done
                && let Some(on_done) = self.on_mark_done
            {
                footer_right = footer_right.child(
                    Button::new(
                        (self.id.clone(), "mark-done"),
                        tr!(cx, "feed.action_mark_done"),
                    )
                    .ghost()
                    .size(UiSize::Xs)
                    .icon(IconName::Check)
                    .on_click(move |_ev, window, cx| {
                        cx.stop_propagation();

                        on_done(window, cx);
                    }),
                );
            }

            if let Some(on_open) = self.on_open.clone() {
                footer_right = footer_right.child(
                    Button::new((self.id.clone(), "open-chat"), tr!(cx, "feed.action_open"))
                        .outline()
                        .size(UiSize::Xs)
                        .icon(IconName::ArrowRight)
                        .on_click(move |_ev, window, cx| {
                            cx.stop_propagation();

                            on_open(window, cx);
                        }),
                );
            }

            inner = inner.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .pt(px(2.0))
                    .child(footer_left)
                    .child(footer_right),
            );
        }

        let chat_dbg = self.data.chat_id.clone();

        let mut card = div()
            .id(self.id)
            .debug_selector(move || format!("feed-task-card:{}", chat_dbg.as_str()))
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(16.0))
            .border_1()
            .border_color(border_color)
            .bg(surface)
            .shadow(theme.shadow_card.clone())
            .overflow_hidden()
            .hover(move |s| s.border_color(hover_border))
            .child(SurfaceRim::inset_hairline(px(16.0), theme.surface_hairline));

        if let Some(remaining) = self.data.completing_remaining {
            card = card.child(
                div().w_full().h(px(3.0)).bg(theme.bg_control).child(
                    div()
                        .h_full()
                        .w(relative(remaining.clamp(0.0, 1.0)))
                        .bg(theme.ok),
                ),
            );
        }

        card = card.child(inner);

        if let Some(on_open) = self.on_open {
            card = card
                .cursor_pointer()
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_open(window, cx);
                });
        }

        card.into_any_element()
    }
}

fn render_feed_status_pill(card_id: &ElementId, status: FeedCardStatus, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let (bg, fg, label, leading): (_, _, SharedString, Option<AnyElement>) = match status {
        FeedCardStatus::NeedsYou => (
            theme.warn_soft,
            theme.warn,
            tr!(cx, "feed.status_needs_you"),
            Some(
                Icon::new(IconName::Shield)
                    .size(px(11.0))
                    .color(theme.warn)
                    .into_any_element(),
            ),
        ),
        FeedCardStatus::Working => (
            theme.accent_soft,
            theme.accent,
            tr!(cx, "feed.status_working"),
            Some(
                DotPulseSpinner::new((card_id.clone(), "pill-dots"))
                    .size(px(10.0))
                    .color(theme.accent)
                    .into_any_element(),
            ),
        ),
        FeedCardStatus::Unread => (
            theme.accent_soft,
            theme.accent,
            tr!(cx, "feed.status_unread"),
            Some(render_status_dot_ring(theme.accent, px(10.0))),
        ),
        FeedCardStatus::Done => (
            theme.bg_control,
            theme.fg_muted,
            tr!(cx, "feed.status_done"),
            Some(
                Icon::new(IconName::CircleCheck)
                    .size(px(11.0))
                    .color(theme.fg_muted)
                    .into_any_element(),
            ),
        ),
    };

    let mut pill = div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .px(px(8.0))
        .py(px(3.0))
        .rounded_full()
        .bg(bg)
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .flex_shrink_0();

    if let Some(icon) = leading {
        pill = pill.child(icon);
    }

    pill.child(label).into_any_element()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut end = text.len();

    for (count, (idx, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            end = idx;

            break;
        }
    }

    if end == text.len() {
        text.to_string()
    } else {
        format!("{}…", text[..end].trim_end())
    }
}
