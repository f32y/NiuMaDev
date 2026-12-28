//! Plan & Document Artifact cards matching Onyx `artifact-card` (card & bubble variants),
//! with `Proceed` primary CTA + shortcut keycap and `Open` secondary action.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{ArtifactStatus, ArtifactType};
use nmd_ui::{
    ActiveTheme, Badge, CardShell, IconBadge, IconName, Kbd, StyledExt, SurfaceRim, UiSize, UiTone,
    format_shortcut_for_os, h_between, h_between_gap, h_stack, text_el, trunc_text, v_stack,
};

use crate::utils::stop_prop_button;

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
    pub artifact_type: ArtifactType,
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
    on_proceed: Option<ArtifactActionHandler>,
    on_open: Option<ArtifactActionHandler>,
}

impl PlanArtifactCard {
    pub fn new(id: impl Into<ElementId>, data: PlanArtifactCardData) -> Self {
        Self {
            id: id.into(),
            data,
            variant: ArtifactCardVariant::Card,
            on_proceed: None,
            on_open: None,
        }
    }

    pub fn variant(mut self, variant: ArtifactCardVariant) -> Self {
        self.variant = variant;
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

pub(crate) fn clamp_artifact_card_summary(raw: &str) -> Option<SharedString> {
    let clamped = clamp_summary_lines(raw, 3, 240);
    (!clamped.is_empty()).then(|| SharedString::from(clamped))
}

fn clamp_summary_lines(raw: &str, max_lines: usize, max_chars: usize) -> String {
    const MAX_SCANNED_LINES: usize = 64;

    if max_lines == 0 || max_chars == 0 {
        return String::new();
    }

    let mut out = String::with_capacity(max_chars.min(raw.len()));
    let mut line_count = 0usize;
    let mut char_budget = max_chars;

    for line in raw.lines().take(MAX_SCANNED_LINES) {
        let trimmed = line.trim();

        if trimmed.is_empty() {
            continue;
        }
        if line_count >= max_lines || char_budget == 0 {
            break;
        }

        let mut taken_chars = 0usize;
        let mut cutoff_byte = trimmed.len();
        let mut overflowed = false;

        for (byte_idx, ch) in trimmed.char_indices() {
            if taken_chars == char_budget {
                overflowed = true;
                break;
            }

            taken_chars += 1;

            if taken_chars == char_budget.saturating_sub(1) {
                cutoff_byte = byte_idx + ch.len_utf8();
            }
        }

        if line_count > 0 {
            out.push('\n');
        }

        if !overflowed {
            out.push_str(trimmed);
            line_count += 1;
            char_budget = char_budget.saturating_sub(taken_chars + 1);
        } else {
            let prefix = if char_budget <= 1 {
                ""
            } else {
                trimmed[..cutoff_byte].trim_end()
            };

            out.push_str(prefix);
            out.push('…');

            break;
        }
    }

    out
}

fn artifact_accent_color(ty: ArtifactType, status: ArtifactStatus, cx: &App) -> (Hsla, Hsla) {
    let theme = cx.theme();

    if status == ArtifactStatus::Approved {
        (theme.ok, theme.ok_soft)
    } else if ty == ArtifactType::Plan {
        (theme.warn, theme.warn_soft)
    } else {
        (theme.accent, theme.accent_soft)
    }
}

fn render_standard_card(card: PlanArtifactCard, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (icon_fg, icon_bg) = artifact_accent_color(card.data.artifact_type, card.data.status, cx);
    let can_proceed =
        card.data.request_feedback && card.data.status == ArtifactStatus::AwaitingReview;
    let can_open = card.on_open.is_some();
    let hover_bg = theme.bg_control;

    let kind_badge = match card.data.artifact_type {
        ArtifactType::Plan => Badge::new(tr!(cx, "artifact.plan_badge")).tone(UiTone::Warn),
        ArtifactType::Document => {
            Badge::new(tr!(cx, "artifact.document_badge")).tone(UiTone::Accent)
        }
        ArtifactType::Other => Badge::new(tr!(cx, "artifact.document_badge")).tone(UiTone::Neutral),
    };

    let header_left = h_stack(8.0)
        .flex_min_w_0()
        .child(
            IconBadge::new(IconName::FileText)
                .size(px(26.0))
                .radius(px(7.0))
                .icon_size(px(14.0))
                .colors(icon_bg, icon_fg),
        )
        .child(
            text_el(13.0, theme.fg_primary, card.data.title.clone())
                .ellipsis()
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(kind_badge);

    let mut header_right = h_stack(6.0).flex_shrink_0();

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

    let mut body = v_stack(6.0)
        .w_full()
        .child(h_between_gap(8.0).child(header_left).child(header_right));

    if let Some(summary) = card
        .data
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body = body.child(
            text_el(
                12.5,
                theme.fg_secondary,
                clamp_summary_lines(summary, 3, 240),
            )
            .line_height(px(18.0)),
        );
    }

    if can_open || can_proceed {
        let mut actions = h_stack(8.0).justify_end().pt(px(2.0));

        if let Some(on_open) = card.on_open.clone() {
            actions = actions.child(
                stop_prop_button(
                    (card.id.clone(), "open"),
                    tr!(cx, "artifact.open"),
                    move |w, cx| {
                        on_open(w, cx);
                    },
                )
                .outline()
                .size(UiSize::Sm)
                .icon(IconName::ExternalLink),
            );
        }

        if can_proceed && let Some(on_proceed) = card.on_proceed {
            let shortcut = format_shortcut_for_os("secondary-enter", cx.platform_info().os)
                .unwrap_or_else(|| "Ctrl+Enter".to_string());

            actions = actions.child(
                h_stack(6.0).child(Kbd::new(shortcut)).child(
                    stop_prop_button(
                        (card.id.clone(), "proceed"),
                        tr!(cx, "artifact.proceed"),
                        move |w, cx| on_proceed(w, cx),
                    )
                    .primary()
                    .size(UiSize::Sm)
                    .icon(IconName::Play),
                ),
            );
        }

        body = body.child(actions);
    }

    let artifact_dbg = card.data.artifact_id.clone();

    let border = if can_proceed {
        theme.warn.opacity(0.38)
    } else {
        theme.border_subtle
    };

    let mut inner = div().id(card.id).w_full().p(px(12.0)).child(body);

    if let Some(on_open) = card.on_open {
        inner = inner
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev: &ClickEvent, window, cx| on_open(window, cx));
    }

    div()
        .w_full()
        .my(px(6.0))
        .child(
            CardShell::elevated()
                .radius(px(12.0))
                .border_color(border)
                .debug_selector(move || format!("plan-artifact-card:{artifact_dbg}"))
                .child(inner),
        )
        .into_any_element()
}

fn render_bubble_card(card: PlanArtifactCard, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (icon_fg, icon_bg) = artifact_accent_color(card.data.artifact_type, card.data.status, cx);
    let can_proceed =
        card.data.request_feedback && card.data.status == ArtifactStatus::AwaitingReview;

    let mut text_col = v_stack(1.0).flex_min_w_0().child(
        trunc_text(13.0, theme.fg_primary, card.data.title.clone()).font_weight(FontWeight::MEDIUM),
    );

    if let Some(summary) = card
        .data
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        text_col = text_col.child(trunc_text(
            11.5,
            theme.fg_muted,
            clamp_summary_lines(summary, 1, 110),
        ));
    }

    let mut right = h_stack(6.0).flex_shrink_0();

    if let Some(on_open) = card.on_open {
        right = right.child(
            stop_prop_button(
                (card.id.clone(), "bubble-open"),
                tr!(cx, "artifact.open"),
                move |w, cx| on_open(w, cx),
            )
            .outline()
            .size(UiSize::Xs),
        );
    }

    if can_proceed && let Some(on_proceed) = card.on_proceed {
        right = right.child(
            stop_prop_button(
                (card.id.clone(), "bubble-proceed"),
                tr!(cx, "artifact.proceed"),
                move |w, cx| on_proceed(w, cx),
            )
            .primary()
            .size(UiSize::Xs),
        );
    }

    let artifact_dbg = card.data.artifact_id.clone();

    h_between()
        .id(card.id)
        .debug_selector(move || format!("plan-artifact-bubble:{artifact_dbg}"))
        .relative()
        .gap(px(10.0))
        .w_full()
        .my(px(4.0))
        .pad_xy(14.0, 10.0)
        .surface(20.0, theme.border_subtle, theme.bg_control)
        .child(SurfaceRim::specular_top(
            px(20.0),
            theme.surface_specular_top,
        ))
        .child(
            h_stack(10.0)
                .flex_min_w_0()
                .child(
                    IconBadge::new(IconName::FileText)
                        .size(px(24.0))
                        .radius(px(8.0))
                        .icon_size(px(13.5))
                        .colors(icon_bg, icon_fg),
                )
                .child(text_col),
        )
        .child(right)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::clamp_summary_lines;

    #[test]
    fn clamp_summary_lines_bounds_lines_and_utf8_chars() {
        assert_eq!(
            clamp_summary_lines("  \n\n第一行\n第二行\n第三行\n第四行", 2, 40),
            "第一行\n第二行"
        );
        let clamped = clamp_summary_lines(&"中文字符".repeat(80), 3, 20);
        assert!(clamped.ends_with('…'));
        assert_eq!(clamped.chars().count(), 20);
    }
}
