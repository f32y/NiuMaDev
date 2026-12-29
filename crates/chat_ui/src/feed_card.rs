//! Feed Task Card (`JKd`-style multi-session task overview card) supporting 4 status pills,
//! linear working progress bar + 2x2 spinner + shimmer, nested plan sub-card, inline blocker,
//! contextual actions, and an undoable 2200ms completion countdown bar.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px, relative,
};
use nmd_base::format::{collapse_whitespace_truncated, truncate_chars};
use nmd_base::id::ChatId;
use nmd_i18n::tr;
use nmd_protocol::chat::ChatFeedBucket;
use nmd_ui::{
    ActiveTheme, Button, CardShell, DotPulseSpinner, Icon, IconBadge, IconName, ProgressBar,
    ProviderIcon, ProviderLogo, ShimmerText, StyledExt, Theme, UiSize, UiTone, center_box,
    h_between, h_between_gap, h_stack, shrink0_text, text_el, trunc_text, v_flex, v_stack,
};

use crate::agent_status::{AgentStatusIcon, AgentVisualStatus};
use crate::utils::{card_icon_action_btn, on_stop_click, stop_prop_button};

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

impl From<ChatFeedBucket> for FeedCardStatus {
    fn from(bucket: ChatFeedBucket) -> Self {
        match bucket {
            ChatFeedBucket::NeedsYou => Self::NeedsYou,
            ChatFeedBucket::Working => Self::Working,
            ChatFeedBucket::Unread => Self::Unread,
            ChatFeedBucket::Earlier => Self::Done,
        }
    }
}

impl From<FeedCardStatus> for ChatFeedBucket {
    fn from(status: FeedCardStatus) -> Self {
        match status {
            FeedCardStatus::NeedsYou => Self::NeedsYou,
            FeedCardStatus::Working => Self::Working,
            FeedCardStatus::Unread => Self::Unread,
            FeedCardStatus::Done => Self::Earlier,
        }
    }
}

impl FeedCardStatus {
    /// Returns the shared [`AgentVisualStatus`] rendered inside the status pill.
    pub fn visual_status(self) -> AgentVisualStatus {
        AgentVisualStatus::from_feed_bucket(ChatFeedBucket::from(self), false)
    }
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

/// Presentation density for [`FeedTaskCard`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FeedCardLayout {
    /// Rich card with full preview, nested plan/blocker sub-cards, and footer action bar.
    #[default]
    Expanded,
    /// Compact fixed-proportion tile (`<= 1/3` width) for the unified `Working / Unread / Done`
    /// multi-column grid, maintaining uniform row heights across mixed statuses.
    Compact,
}

/// Stateless Onyx Feed Task Card used in `FeedView` and the `UI Gallery`.
#[derive(IntoElement)]
pub struct FeedTaskCard {
    id: ElementId,
    data: FeedCardData,
    layout: FeedCardLayout,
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
            layout: FeedCardLayout::Expanded,
            on_open: None,
            on_view_plan: None,
            on_approve_proceed: None,
            on_deny_blocker: None,
            on_pause: None,
            on_mark_done: None,
            on_undo_done: None,
        }
    }

    pub fn layout(mut self, layout: FeedCardLayout) -> Self {
        self.layout = layout;
        self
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

    fn action_btn(
        &self,
        suffix: &'static str,
        label: SharedString,
        handler: FeedCardAction,
    ) -> Button {
        stop_prop_button((self.id.clone(), suffix), label, move |w, cx| {
            handler(w, cx)
        })
        .size(UiSize::Xs)
    }

    fn build_meta_parts(&self, cx: &App) -> Vec<String> {
        let mut parts = Vec::new();

        if !self.data.workspace_name.is_empty() {
            parts.push(self.data.workspace_name.to_string());
        }

        if self.data.active_subagents > 0 {
            parts.push(
                tr!(
                    cx,
                    "feed.meta_subagents",
                    count = self.data.active_subagents
                )
                .to_string(),
            );
        }

        if self.data.active_background_tasks > 0 {
            parts.push(
                tr!(
                    cx,
                    "feed.meta_tasks",
                    count = self.data.active_background_tasks
                )
                .to_string(),
            );
        }

        if self.data.changed_files > 0 {
            parts.push(tr!(cx, "feed.meta_files", count = self.data.changed_files).to_string());
        }
        if !self.data.relative_time.is_empty() {
            parts.push(self.data.relative_time.to_string());
        }

        parts
    }

    fn render_working_block(&self, working: &FeedWorkingProgress, theme: &Theme) -> AnyElement {
        let mut block = v_stack(6.0)
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(10.0))
            .bg(theme.bg_control.opacity(0.45))
            .debug_selector(|| "feed-card-working-block".to_string());

        if working.total > 0 {
            let ratio = (working.completed as f32 / working.total as f32).clamp(0.0, 1.0);

            block = block.child(
                h_stack(8.0)
                    .w_full()
                    .child(
                        div()
                            .flex_1()
                            .child(ProgressBar::new(ratio).height(4.0).tone(UiTone::Accent)),
                    )
                    .child(
                        shrink0_text(
                            11.0,
                            theme.fg_muted,
                            format!("{}/{}", working.completed, working.total),
                        )
                        .font_weight(FontWeight::MEDIUM),
                    ),
            );
        }

        block
            .child(
                h_stack(6.0)
                    .min_w_0()
                    .child(
                        DotPulseSpinner::new((self.id.clone(), "working-spinner"))
                            .size(px(12.0))
                            .color(theme.accent),
                    )
                    .child(
                        div().flex_min_w_0().overflow_hidden().child(
                            ShimmerText::new(
                                (self.id.clone(), "working-shimmer"),
                                working.current_step.clone(),
                            )
                            .active(true)
                            .truncate()
                            .font_size(px(12.0))
                            .colors(theme.fg_secondary, theme.fg_primary),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn render_plan_preview(&self, plan: &FeedPlanPreview, theme: &Theme, cx: &App) -> AnyElement {
        let mut plan_text = v_stack(1.5).flex_min_w_0().child(
            trunc_text(12.5, theme.fg_primary, plan.title.clone()).font_weight(FontWeight::MEDIUM),
        );

        if let Some(summary) = plan
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            plan_text = plan_text.child(trunc_text(
                11.5,
                theme.fg_muted,
                truncate_chars(summary, 110),
            ));
        }

        let plan_hover = theme.bg_control_hover;

        let mut plan_card = h_between()
            .id((self.id.clone(), "feed-plan"))
            .debug_selector(|| "feed-card-plan".to_string())
            .gap(px(8.0))
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(10.0))
            .bg(if plan.awaiting_review {
                theme.warn_soft.opacity(0.55)
            } else {
                theme.bg_control.opacity(0.40)
            })
            .child(
                h_stack(8.0)
                    .flex_min_w_0()
                    .child(
                        IconBadge::new(IconName::FileText)
                            .size(px(24.0))
                            .radius(px(7.0))
                            .icon_size(px(13.0))
                            .colors(theme.warn_soft, theme.warn),
                    )
                    .child(plan_text),
            )
            .child(
                h_stack(3.0)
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

        if let Some(handler) = self.on_view_plan.clone().or_else(|| self.on_open.clone()) {
            plan_card = on_stop_click(
                plan_card.cursor_pointer().hover(move |s| s.bg(plan_hover)),
                false,
                move |_ev, window, cx| handler(window, cx),
            );
        }

        plan_card.into_any_element()
    }

    fn render_blocker_box(
        &self,
        blocker: &FeedBlockerPreview,
        theme: &Theme,
        cx: &App,
    ) -> AnyElement {
        let mut box_el = v_stack(6.0)
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(10.0))
            .bg(theme.warn_soft.opacity(0.65))
            .debug_selector(|| "feed-card-blocker".to_string())
            .child(
                h_stack(6.0)
                    .child(Icon::new(IconName::Shield).size(px(13.0)).color(theme.warn))
                    .child(
                        text_el(12.0, theme.fg_primary, blocker.title.clone())
                            .ellipsis()
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            );

        if let Some(detail) = blocker
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            box_el = box_el.child(
                trunc_text(11.5, theme.fg_secondary, truncate_chars(detail, 120))
                    .font_family(theme.mono_font_family.clone()),
            );
        }

        if self.on_approve_proceed.is_some() || self.on_deny_blocker.is_some() {
            let mut actions = h_stack(6.0);

            if let Some(on_approve) = self.on_approve_proceed.clone() {
                let label = blocker
                    .approve_label
                    .clone()
                    .unwrap_or_else(|| tr!(cx, "feed.action_approve_proceed"));
                actions = actions.child(
                    self.action_btn("blocker-approve", label, on_approve)
                        .primary(),
                );
            }

            if let Some(on_deny) = self.on_deny_blocker.clone() {
                let label = blocker
                    .deny_label
                    .clone()
                    .unwrap_or_else(|| tr!(cx, "subagent.tree_deny"));
                actions = actions.child(self.action_btn("blocker-deny", label, on_deny).danger());
            }

            box_el = box_el.child(actions);
        }

        box_el.into_any_element()
    }

    fn build_compact_secondary_meta(&self, cx: &App) -> Option<String> {
        let mut parts = Vec::new();

        if self.data.active_subagents > 0 {
            parts.push(
                tr!(
                    cx,
                    "feed.meta_subagents",
                    count = self.data.active_subagents
                )
                .to_string(),
            );
        }

        if self.data.active_background_tasks > 0 {
            parts.push(
                tr!(
                    cx,
                    "feed.meta_tasks",
                    count = self.data.active_background_tasks
                )
                .to_string(),
            );
        }

        if self.data.changed_files > 0 {
            parts.push(tr!(cx, "feed.meta_files", count = self.data.changed_files).to_string());
        }

        (!parts.is_empty()).then(|| parts.join(", "))
    }

    fn render_top_accent_bar(&self, theme: &Theme) -> Option<AnyElement> {
        if let Some(remaining) = self.data.completing_remaining {
            return Some(
                div()
                    .w_full()
                    .h(px(3.0))
                    .bg(theme.bg_control)
                    .child(
                        div()
                            .h_full()
                            .w(relative(remaining.clamp(0.0, 1.0)))
                            .bg(theme.ok),
                    )
                    .into_any_element(),
            );
        }

        let bar_color = match self.data.status {
            FeedCardStatus::NeedsYou => Some(theme.warn.opacity(0.80)),
            FeedCardStatus::Working => Some(theme.accent.opacity(0.82)),
            FeedCardStatus::Unread => Some(theme.accent.opacity(0.42)),
            FeedCardStatus::Done => None,
        }?;

        Some(div().w_full().h(px(2.5)).bg(bar_color).into_any_element())
    }

    fn render_expanded(self, cx: &mut App) -> AnyElement {
        let theme = cx.theme();

        let border_color = match self.data.status {
            FeedCardStatus::NeedsYou => theme.warn.opacity(0.42),
            FeedCardStatus::Working => theme.accent_border,
            FeedCardStatus::Unread => theme.accent.opacity(0.30),
            FeedCardStatus::Done => theme.border_subtle,
        };

        let hover_border = match self.data.status {
            FeedCardStatus::NeedsYou => theme.warn.opacity(0.70),
            FeedCardStatus::Working => theme.accent.opacity(0.68),
            FeedCardStatus::Unread | FeedCardStatus::Done => theme.border_strong,
        };

        let meta_parts = self.build_meta_parts(cx);
        let mut meta_row = h_stack(8.0).min_w_0().overflow_hidden();

        for (idx, part) in meta_parts.into_iter().enumerate() {
            if idx == 0 {
                meta_row = meta_row.child(trunc_text(11.5, theme.fg_muted, part));
            } else {
                meta_row = meta_row.child(shrink0_text(11.5, theme.fg_muted, part));
            }
        }

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .child(
                h_stack(10.0)
                    .flex_min_w_0()
                    .child(
                        center_box()
                            .size(px(32.0))
                            .rounded(px(10.0))
                            .bg(theme.bg_control)
                            .flex_shrink_0()
                            .child(
                                ProviderIcon::new(self.data.provider_logo)
                                    .size(px(16.0))
                                    .color(theme.fg_primary),
                            ),
                    )
                    .child(
                        v_stack(2.0)
                            .flex_min_w_0()
                            .child(
                                trunc_text(13.5, theme.fg_primary, self.data.title.clone())
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(meta_row),
                    ),
            )
            .child(render_feed_status_pill(&self.id, self.data.status, cx));

        let mut inner = v_stack(10.0).flex_1().w_full().p(px(14.0)).child(header);

        if let Some(preview) = self
            .data
            .latest_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            inner = inner.child(
                text_el(12.5, theme.fg_secondary, truncate_chars(preview, 150))
                    .line_height(px(18.0)),
            );
        }

        if let Some(working) = &self.data.working {
            inner = inner.child(self.render_working_block(working, theme));
        }
        if let Some(plan) = &self.data.plan {
            inner = inner.child(self.render_plan_preview(plan, theme, cx));
        }
        if let Some(blocker) = &self.data.blocker {
            inner = inner.child(self.render_blocker_box(blocker, theme, cx));
        }

        if self.data.completing_remaining.is_some() {
            let mut undo_row = h_between_gap(8.0).mt_auto().pt(px(2.0)).child(text_el(
                12.0,
                theme.fg_muted,
                tr!(cx, "feed.completing_hint"),
            ));

            if let Some(on_undo) = self.on_undo_done.clone() {
                undo_row = undo_row.child(
                    self.action_btn("undo-done", tr!(cx, "feed.action_undo"), on_undo)
                        .outline()
                        .icon(IconName::RotateCcw),
                );
            }

            inner = inner.child(undo_row);
        } else {
            let mut footer_left = h_stack(6.0);

            if self.data.blocker.is_none()
                && self.data.plan.as_ref().is_some_and(|p| p.awaiting_review)
                && let Some(on_approve) = self.on_approve_proceed.clone()
            {
                footer_left = footer_left.child(
                    self.action_btn(
                        "plan-approve",
                        tr!(cx, "feed.action_approve_proceed"),
                        on_approve,
                    )
                    .primary()
                    .icon(IconName::Play),
                );
            }

            if self.data.status == FeedCardStatus::Working
                && let Some(on_pause) = self.on_pause.clone()
            {
                footer_left = footer_left.child(
                    self.action_btn("pause", tr!(cx, "feed.action_pause"), on_pause)
                        .secondary()
                        .icon(IconName::Square),
                );
            }

            let mut footer_right = h_stack(6.0);

            if self.data.status != FeedCardStatus::Done
                && let Some(on_done) = self.on_mark_done.clone()
            {
                footer_right = footer_right.child(
                    self.action_btn("mark-done", tr!(cx, "feed.action_mark_done"), on_done)
                        .ghost()
                        .icon(IconName::Check),
                );
            }

            if let Some(on_open) = self.on_open.clone() {
                footer_right = footer_right.child(
                    self.action_btn("open-chat", tr!(cx, "feed.action_open"), on_open)
                        .outline()
                        .icon(IconName::ArrowRight),
                );
            }

            inner = inner.child(
                h_between_gap(8.0)
                    .mt_auto()
                    .pt(px(2.0))
                    .child(footer_left)
                    .child(footer_right),
            );
        }

        let top_bar = self.render_top_accent_bar(theme);
        let chat_dbg = self.data.chat_id.clone();

        let mut content = v_flex().id(self.id).flex_1().w_full();

        if let Some(bar) = top_bar {
            content = content.child(bar);
        }

        content = content.child(inner);

        if let Some(on_open) = self.on_open {
            content = content
                .cursor_pointer()
                .on_click(move |_ev: &ClickEvent, window, cx| on_open(window, cx));
        }

        CardShell::elevated()
            .radius(px(14.0))
            .border_color(border_color)
            .hover_border_color(hover_border)
            .debug_selector(move || format!("feed-task-card:{}", chat_dbg.as_str()))
            .child(content)
            .into_any_element()
    }

    fn render_compact(self, cx: &mut App) -> AnyElement {
        let theme = cx.theme();
        let is_done = self.data.status == FeedCardStatus::Done;

        let border_color = match self.data.status {
            FeedCardStatus::NeedsYou => theme.warn.opacity(0.42),
            FeedCardStatus::Working => theme.accent_border,
            FeedCardStatus::Unread => theme.accent.opacity(0.32),
            FeedCardStatus::Done => theme.border_subtle,
        };

        let hover_border = match self.data.status {
            FeedCardStatus::NeedsYou => theme.warn.opacity(0.70),
            FeedCardStatus::Working | FeedCardStatus::Unread => theme.accent.opacity(0.65),
            FeedCardStatus::Done => theme.border_strong,
        };

        // Compact status badge on top-right: Working shows a concise animated pill,
        // Unread shows the accent dot, Done shows a quiet check icon (reclaiming width).
        let status_indicator: AnyElement = match self.data.status {
            FeedCardStatus::Working => h_stack(4.0)
                .pad_xy(6.0, 2.0)
                .rounded_full()
                .bg(theme.accent_soft)
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .flex_shrink_0()
                .child(
                    DotPulseSpinner::new((self.id.clone(), "compact-working"))
                        .size(px(9.5))
                        .color(theme.accent),
                )
                .child(tr!(cx, "feed.status_working"))
                .into_any_element(),
            FeedCardStatus::Unread => AgentStatusIcon::new(
                (self.id.clone(), "compact-unread"),
                self.data.status.visual_status(),
            )
            .size(px(13.0))
            .color(theme.accent)
            .into_any_element(),
            FeedCardStatus::Done => Icon::new(IconName::CircleCheck)
                .size(px(13.5))
                .color(theme.ok.opacity(0.72))
                .into_any_element(),
            FeedCardStatus::NeedsYou => AgentStatusIcon::new(
                (self.id.clone(), "compact-needs-you"),
                self.data.status.visual_status(),
            )
            .size(px(13.0))
            .color(theme.warn)
            .into_any_element(),
        };

        let header = h_between_gap(8.0)
            .w_full()
            .child(
                h_stack(7.0)
                    .flex_min_w_0()
                    .child(
                        center_box()
                            .size(px(22.0))
                            .surface(6.0, theme.border_subtle, theme.bg_control)
                            .flex_shrink_0()
                            .child(
                                ProviderIcon::new(self.data.provider_logo)
                                    .size(px(12.0))
                                    .color(theme.fg_primary),
                            ),
                    )
                    .child(
                        trunc_text(12.5, theme.fg_primary, self.data.title.clone())
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(status_indicator);

        // Uniform-height 36px body slot so mixed Working / Unread / Done cards stay aligned.
        let body: AnyElement = if self.data.completing_remaining.is_some() {
            let mut undo_row = h_between_gap(6.0).h(px(36.0)).w_full().child(trunc_text(
                11.5,
                theme.fg_muted,
                tr!(cx, "feed.completing_hint"),
            ));

            if let Some(on_undo) = self.on_undo_done.clone() {
                undo_row = undo_row.child(
                    self.action_btn("undo-done", tr!(cx, "feed.action_undo"), on_undo)
                        .outline()
                        .icon(IconName::RotateCcw),
                );
            }

            undo_row.into_any_element()
        } else if let Some(working) = &self.data.working {
            let mut working_col = v_stack(5.0).h(px(36.0)).justify_center().w_full().min_w_0();

            if working.total > 0 {
                let ratio = (working.completed as f32 / working.total as f32).clamp(0.0, 1.0);

                working_col = working_col.child(
                    h_stack(7.0)
                        .w_full()
                        .child(
                            div()
                                .flex_1()
                                .child(ProgressBar::new(ratio).height(4.0).tone(UiTone::Accent)),
                        )
                        .child(
                            shrink0_text(
                                10.5,
                                theme.fg_muted,
                                format!("{}/{}", working.completed, working.total),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        ),
                );
            } else if let Some(preview) = self
                .data
                .latest_preview
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let line = collapse_whitespace_truncated(preview, 80);
                working_col = working_col.child(trunc_text(11.5, theme.fg_secondary, line));
            }

            working_col
                .child(
                    h_stack(5.0)
                        .w_full()
                        .min_w_0()
                        .child(
                            DotPulseSpinner::new((self.id.clone(), "compact-step-spinner"))
                                .size(px(10.0))
                                .color(theme.accent),
                        )
                        .child(
                            div().flex_min_w_0().overflow_hidden().child(
                                ShimmerText::new(
                                    (self.id.clone(), "compact-step-shimmer"),
                                    working.current_step.clone(),
                                )
                                .active(true)
                                .truncate()
                                .font_size(px(11.5))
                                .colors(theme.fg_secondary, theme.fg_primary),
                            ),
                        ),
                )
                .into_any_element()
        } else if let Some(preview) = self
            .data
            .latest_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let compact_preview = if preview.contains(['\n', '\r']) {
                truncate_chars(&collapse_whitespace_truncated(preview, 93), 92)
            } else {
                truncate_chars(preview, 92)
            };

            div()
                .h(px(36.0))
                .w_full()
                .overflow_hidden()
                .child(text_el(11.5, theme.fg_muted, compact_preview).line_height(px(17.5)))
                .into_any_element()
        } else if let Some(plan) = &self.data.plan {
            h_stack(6.0)
                .h(px(36.0))
                .w_full()
                .min_w_0()
                .child(
                    Icon::new(IconName::FileText)
                        .size(px(12.0))
                        .color(theme.fg_muted),
                )
                .child(trunc_text(11.5, theme.fg_muted, plan.title.clone()))
                .into_any_element()
        } else {
            div().h(px(36.0)).w_full().into_any_element()
        };

        // Compact footer: workspace chip + optional count on left, time + subtle icon actions on right.
        let mut footer_left = h_stack(6.0).flex_min_w_0();

        if !self.data.workspace_name.is_empty() {
            footer_left = footer_left.child(
                div()
                    .pad_xy(6.0, 1.5)
                    .rounded(px(5.0))
                    .bg(theme.bg_control)
                    .max_w(px(130.0))
                    .overflow_hidden()
                    .child(
                        trunc_text(10.5, theme.fg_secondary, self.data.workspace_name.clone())
                            .font_weight(FontWeight::MEDIUM),
                    ),
            );
        }

        if let Some(meta) = self.build_compact_secondary_meta(cx) {
            footer_left = footer_left.child(trunc_text(10.5, theme.fg_muted, meta));
        }

        let mut footer_right = h_stack(4.0).flex_shrink_0();

        if !self.data.relative_time.is_empty() {
            footer_right = footer_right.child(shrink0_text(
                10.5,
                theme.fg_muted,
                self.data.relative_time.clone(),
            ));
        }

        if self.data.completing_remaining.is_none() {
            if self.data.status == FeedCardStatus::Working
                && let Some(on_pause) = self.on_pause.clone()
            {
                footer_right = footer_right.child(card_icon_action_btn(
                    (self.id.clone(), "compact-pause"),
                    None,
                    20.0,
                    5.0,
                    IconName::Square,
                    10.0,
                    theme.fg_muted,
                    theme.bg_control_hover,
                    tr!(cx, "feed.action_pause"),
                    move |_ev, window, cx| on_pause(window, cx),
                ));
            }

            if !is_done && let Some(on_done) = self.on_mark_done.clone() {
                footer_right = footer_right.child(card_icon_action_btn(
                    (self.id.clone(), "compact-mark-done"),
                    None,
                    20.0,
                    5.0,
                    IconName::Check,
                    11.5,
                    theme.fg_muted,
                    theme.bg_control_hover,
                    tr!(cx, "feed.action_mark_done"),
                    move |_ev, window, cx| on_done(window, cx),
                ));
            }
        }

        let footer = h_between_gap(6.0)
            .mt_auto()
            .pt(px(2.0))
            .w_full()
            .child(footer_left)
            .child(footer_right);

        let inner = v_stack(7.0)
            .flex_1()
            .w_full()
            .pad_xy(12.0, 10.5)
            .child(header)
            .child(body)
            .child(footer);

        let top_bar = self.render_top_accent_bar(theme);
        let chat_dbg = self.data.chat_id.clone();

        let mut content = v_flex().id(self.id).flex_1().w_full();

        if let Some(bar) = top_bar {
            content = content.child(bar);
        }

        content = content.child(inner);

        if let Some(on_open) = self.on_open {
            content = content
                .cursor_pointer()
                .on_click(move |_ev: &ClickEvent, window, cx| on_open(window, cx));
        }

        let shell = if is_done {
            CardShell::panel()
                .radius(px(12.0))
                .bg(theme.bg_control.opacity(0.28))
                .border_color(border_color)
                .hover_border_color(hover_border)
        } else {
            CardShell::elevated()
                .radius(px(12.0))
                .border_color(border_color)
                .hover_border_color(hover_border)
        };

        shell
            .debug_selector(move || format!("feed-task-card:{}", chat_dbg.as_str()))
            .child(content)
            .into_any_element()
    }
}

impl RenderOnce for FeedTaskCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        match self.layout {
            FeedCardLayout::Expanded => self.render_expanded(cx),
            FeedCardLayout::Compact => self.render_compact(cx),
        }
    }
}

fn render_feed_status_pill(card_id: &ElementId, status: FeedCardStatus, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let (bg, fg, label, icon_size): (_, _, SharedString, Pixels) = match status {
        FeedCardStatus::NeedsYou => (
            theme.warn_soft,
            theme.warn,
            tr!(cx, "feed.status_needs_you"),
            px(11.0),
        ),
        FeedCardStatus::Working => (
            theme.accent_soft,
            theme.accent,
            tr!(cx, "feed.status_working"),
            px(10.0),
        ),
        FeedCardStatus::Unread => (
            theme.accent_soft,
            theme.accent,
            tr!(cx, "feed.status_unread"),
            px(10.0),
        ),
        FeedCardStatus::Done => (
            theme.bg_control,
            theme.fg_muted,
            tr!(cx, "feed.status_done"),
            px(11.0),
        ),
    };

    let leading = AgentStatusIcon::new((card_id.clone(), "pill-status"), status.visual_status())
        .size(icon_size)
        .color(fg)
        .into_any_element();

    h_stack(5.0)
        .pad_xy(8.0, 3.0)
        .rounded_full()
        .bg(bg)
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .flex_shrink_0()
        .child(leading)
        .child(label)
        .into_any_element()
}
