//! Plan & Document Artifact cards matching Onyx `artifact-card` (card & bubble variants),
//! with `Proceed` primary CTA + shortcut keycap and `Open` secondary action.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    Window, div, px,
};
use nmd_protocol::chat::{ArtifactKind, ArtifactStatus};
use nmd_ui::{ActiveTheme, Badge, Button, Icon, IconName, Kbd, SurfaceRim, UiSize, UiTone, tr};

pub type ArtifactActionHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Display variant for `PlanArtifactCard`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ArtifactCardVariant {
    /// Standard stacked card rendered in the transcript (`rounded-xl border p-2.5`).
    #[default]
    Card,
    /// Compact horizontal pill/bubble card (`rounded-[20px] bg-control`).
    Bubble,
}

/// Pure view model for rendering a Plan / Document Artifact card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanArtifactCardData {
    pub artifact_id: SharedString,
    pub artifact_kind: ArtifactKind,
    pub title: SharedString,
    pub summary: Option<SharedString>,
    pub path: Option<SharedString>,
    pub request_feedback: bool,
    pub status: ArtifactStatus,
}

/// Stateless Plan / Document Artifact card supporting both standard card and compact bubble variants.
#[derive(IntoElement)]
pub struct PlanArtifactCard {
    id: ElementId,
    data: PlanArtifactCardData,
    variant: ArtifactCardVariant,
    proceed_shortcut: Option<SharedString>,
    on_proceed: Option<ArtifactActionHandler>,
    on_open: Option<ArtifactActionHandler>,
}

impl PlanArtifactCard {
    pub fn new(id: impl Into<ElementId>, data: PlanArtifactCardData) -> Self {
        Self {
            id: id.into(),
            data,
            variant: ArtifactCardVariant::Card,
            proceed_shortcut: Some(default_proceed_shortcut()),
            on_proceed: None,
            on_open: None,
        }
    }

    pub fn variant(mut self, variant: ArtifactCardVariant) -> Self {
        self.variant = variant;

        self
    }

    pub fn proceed_shortcut(mut self, shortcut: Option<SharedString>) -> Self {
        self.proceed_shortcut = shortcut;

        self
    }

    pub fn on_proceed(mut self, handler: Option<ArtifactActionHandler>) -> Self {
        self.on_proceed = handler;

        self
    }

    pub fn on_open(mut self, handler: Option<ArtifactActionHandler>) -> Self {
        self.on_open = handler;

        self
    }
}

impl RenderOnce for PlanArtifactCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        match self.variant {
            ArtifactCardVariant::Card => render_standard_card(self, cx),
            ArtifactCardVariant::Bubble => render_bubble_card(self, cx),
        }
    }
}

fn default_proceed_shortcut() -> SharedString {
    #[cfg(target_os = "macos")]
    {
        SharedString::new_static("⌘↵")
    }

    #[cfg(not(target_os = "macos"))]
    {
        SharedString::new_static("Ctrl+↵")
    }
}

fn clamp_summary_lines(raw: &str, max_lines: usize, max_chars: usize) -> String {
    let mut out = Vec::new();
    let mut char_budget = max_chars;

    for line in raw.lines() {
        let trimmed = line.trim();

        if trimmed.is_empty() {
            continue;
        }

        if out.len() >= max_lines || char_budget == 0 {
            break;
        }

        let count = trimmed.chars().count();

        if count <= char_budget {
            out.push(trimmed.to_string());

            char_budget = char_budget.saturating_sub(count + 1);
        } else {
            let truncated: String = trimmed
                .chars()
                .take(char_budget.saturating_sub(1))
                .collect();

            out.push(format!("{}…", truncated.trim_end()));

            break;
        }
    }

    out.join("\n")
}

fn artifact_accent_color(
    kind: ArtifactKind,
    status: ArtifactStatus,
    cx: &App,
) -> (gpui::Hsla, gpui::Hsla) {
    let theme = cx.theme();

    if status == ArtifactStatus::Approved {
        (theme.ok, theme.ok_soft)
    } else if kind == ArtifactKind::Plan {
        (theme.warn, theme.warn_soft)
    } else {
        (theme.accent, theme.accent_soft)
    }
}

fn render_standard_card(card: PlanArtifactCard, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (icon_fg, icon_bg) = artifact_accent_color(card.data.artifact_kind, card.data.status, cx);

    let can_proceed =
        card.data.request_feedback && card.data.status == ArtifactStatus::AwaitingReview;

    let can_open = card.on_open.is_some();

    let surface = if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    };

    let hover_bg = theme.bg_control;

    let mut header_left = div()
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
                .size(px(26.0))
                .rounded(px(7.0))
                .bg(icon_bg)
                .flex_shrink_0()
                .child(Icon::new(IconName::FileText).size(px(14.0)).color(icon_fg)),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(card.data.title.clone()),
        );

    let kind_badge = match card.data.artifact_kind {
        ArtifactKind::Plan => Badge::new(tr!(cx, "artifact.plan_badge")).tone(UiTone::Warn),
        ArtifactKind::Document => {
            Badge::new(tr!(cx, "artifact.document_badge")).tone(UiTone::Accent)
        }
        ArtifactKind::Other => Badge::new(tr!(cx, "artifact.document_badge")).tone(UiTone::Neutral),
    };

    header_left = header_left.child(kind_badge);

    let mut header_right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    match card.data.status {
        ArtifactStatus::AwaitingReview => {
            header_right = header_right
                .child(Badge::new(tr!(cx, "artifact.awaiting_review")).tone(UiTone::Warn));
        }
        ArtifactStatus::Approved => {
            header_right = header_right.child(
                Badge::new(tr!(cx, "artifact.approved"))
                    .tone(UiTone::Ok)
                    .icon(IconName::Check),
            );
        }
        ArtifactStatus::Draft | ArtifactStatus::Dismissed => {}
    }

    let mut body = div().flex().flex_col().gap(px(6.0)).w_full().child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(header_left)
            .child(header_right),
    );

    if let Some(summary) = card
        .data
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clamped = clamp_summary_lines(summary, 3, 240);

        body = body.child(
            div()
                .text_size(px(12.5))
                .line_height(px(18.0))
                .text_color(theme.fg_secondary)
                .child(clamped),
        );
    }

    let mut actions = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .pt(px(2.0));

    if can_open && let Some(on_open) = card.on_open.clone() {
        actions = actions.child(
            div()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    Button::new((card.id.clone(), "open"), tr!(cx, "artifact.open"))
                        .outline()
                        .size(UiSize::Sm)
                        .icon(IconName::ExternalLink)
                        .on_click(move |_ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();

                            on_open(window, cx);
                        }),
                ),
        );
    }

    if can_proceed && let Some(on_proceed) = card.on_proceed {
        let mut proceed_wrap = div().flex().items_center().gap(px(6.0)).on_mouse_down(
            MouseButton::Left,
            |_, _, cx| {
                cx.stop_propagation();
            },
        );

        if let Some(shortcut) = card.proceed_shortcut {
            proceed_wrap = proceed_wrap.child(Kbd::new(shortcut));
        }

        proceed_wrap = proceed_wrap.child(
            Button::new((card.id.clone(), "proceed"), tr!(cx, "artifact.proceed"))
                .primary()
                .size(UiSize::Sm)
                .icon(IconName::Play)
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_proceed(window, cx);
                }),
        );

        actions = actions.child(proceed_wrap);
    }

    if can_open || can_proceed {
        body = body.child(actions);
    }

    let artifact_dbg = card.data.artifact_id.clone();

    let mut root = div()
        .id(card.id)
        .debug_selector(move || format!("plan-artifact-card:{artifact_dbg}"))
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .my(px(6.0))
        .p(px(12.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(if can_proceed {
            theme.warn.opacity(0.38)
        } else {
            theme.border_subtle
        })
        .bg(surface)
        .shadow(theme.shadow_card.clone())
        .child(SurfaceRim::inset_hairline(px(12.0), theme.surface_hairline))
        .child(body);

    if let Some(on_open) = card.on_open {
        root = root
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev: &ClickEvent, window, cx| {
                on_open(window, cx);
            });
    }

    root.into_any_element()
}

fn render_bubble_card(card: PlanArtifactCard, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (icon_fg, icon_bg) = artifact_accent_color(card.data.artifact_kind, card.data.status, cx);

    let can_proceed =
        card.data.request_feedback && card.data.status == ArtifactStatus::AwaitingReview;

    let mut text_col = div()
        .flex()
        .flex_col()
        .min_w_0()
        .flex_1()
        .gap(px(1.0))
        .child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(card.data.title.clone()),
        );

    if let Some(summary) = card
        .data
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let single_line = clamp_summary_lines(summary, 1, 110);

        text_col = text_col.child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(single_line),
        );
    }

    let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    if let Some(on_open) = card.on_open.clone() {
        right = right.child(
            Button::new((card.id.clone(), "bubble-open"), tr!(cx, "artifact.open"))
                .outline()
                .size(UiSize::Xs)
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_open(window, cx);
                }),
        );
    }

    if can_proceed && let Some(on_proceed) = card.on_proceed {
        right = right.child(
            Button::new(
                (card.id.clone(), "bubble-proceed"),
                tr!(cx, "artifact.proceed"),
            )
            .primary()
            .size(UiSize::Xs)
            .on_click(move |_ev: &ClickEvent, window, cx| {
                cx.stop_propagation();

                on_proceed(window, cx);
            }),
        );
    }

    let artifact_dbg = card.data.artifact_id.clone();

    div()
        .id(card.id)
        .debug_selector(move || format!("plan-artifact-bubble:{artifact_dbg}"))
        .relative()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .w_full()
        .my(px(4.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(20.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control)
        .child(SurfaceRim::specular_top(
            px(20.0),
            theme.surface_specular_top,
        ))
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
                        .size(px(24.0))
                        .rounded(px(8.0))
                        .bg(icon_bg)
                        .flex_shrink_0()
                        .child(Icon::new(IconName::FileText).size(px(13.5)).color(icon_fg)),
                )
                .child(text_col),
        )
        .child(right)
        .into_any_element()
}
