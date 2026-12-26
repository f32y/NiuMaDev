//! Agent/session visual status state machine, canonical status glyph, and LLM context usage ring.

use gpui::{
    App, ElementId, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, Styled, Window, div, px,
};
use nmd_protocol::chat::ChatFeedBucket;
use nmd_ui::{
    ActiveTheme, DotPulseSpinner, Icon, IconName, ProgressRing, PromptCaretIndicator, UiTone,
    UnreadPingDot, center_box, render_status_dot_ring,
};

pub const CONTEXT_USAGE_WARN_THRESHOLD: f32 = 0.65;
pub const CONTEXT_USAGE_DANGER_THRESHOLD: f32 = 0.85;

/// Maps a normalized context usage ratio (`0.0..=1.0`) to its semantic warning/danger tone.
pub fn context_usage_tone(ratio: f32) -> UiTone {
    if ratio >= CONTEXT_USAGE_DANGER_THRESHOLD {
        UiTone::Danger
    } else if ratio >= CONTEXT_USAGE_WARN_THRESHOLD {
        UiTone::Warn
    } else {
        UiTone::Accent
    }
}

/// Unified visual state for sessions, subagents, and background tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentVisualStatus {
    /// Highest priority: awaiting user approval, question response, or URL confirmation.
    PendingInteraction { icon: IconName },
    /// Running background shell / workflow / monitor work (`>_` blinking caret).
    BackgroundWorking,
    /// Active LLM generation or subagent execution (2x2 dot-grid chase).
    Loading,
    /// Completed in background with unread output (layered accent dot).
    Unread,
    /// Settled successfully.
    Completed,
    /// Settled with error.
    Failed,
    /// Stopped by user.
    Stopped,
    /// Cancelled before completion.
    Cancelled,
    /// Idle fallback with optional glyph.
    Idle { icon: Option<IconName> },
}

impl AgentVisualStatus {
    /// Maps a canonical [`ChatFeedBucket`] onto its visual status glyph.
    pub fn from_feed_bucket(bucket: ChatFeedBucket, background_working_only: bool) -> Self {
        match bucket {
            ChatFeedBucket::NeedsYou => Self::PendingInteraction {
                icon: IconName::Bell,
            },
            ChatFeedBucket::Working if background_working_only => Self::BackgroundWorking,
            ChatFeedBucket::Working => Self::Loading,
            ChatFeedBucket::Unread => Self::Unread,
            ChatFeedBucket::Earlier => Self::Completed,
        }
    }
}

/// Resolves `AgentVisualStatus` using the strict WebUI precedence order:
/// `PendingInteraction > BackgroundWorking > Loading > Unread > terminal/idle`.
pub fn resolve_agent_visual_status(
    pending_interaction_icon: Option<IconName>,
    is_background_working: bool,
    is_loading: bool,
    is_unread: bool,
    idle_fallback: AgentVisualStatus,
) -> AgentVisualStatus {
    if let Some(icon) = pending_interaction_icon {
        return AgentVisualStatus::PendingInteraction { icon };
    }
    if is_background_working {
        return AgentVisualStatus::BackgroundWorking;
    }
    if is_loading {
        return AgentVisualStatus::Loading;
    }
    if is_unread {
        return AgentVisualStatus::Unread;
    }

    idle_fallback
}

/// Renders the canonical status glyph for an `AgentVisualStatus`.
#[derive(IntoElement)]
pub struct AgentStatusIcon {
    id: ElementId,
    status: AgentVisualStatus,
    size: Pixels,
    color: Option<Hsla>,
    active: bool,
}

impl AgentStatusIcon {
    pub fn new(id: impl Into<ElementId>, status: AgentVisualStatus) -> Self {
        Self {
            id: id.into(),
            status,
            size: px(14.0),
            color: None,
            active: true,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
}

impl RenderOnce for AgentStatusIcon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let size_px = f32::from(self.size).max(10.0);

        match self.status {
            AgentVisualStatus::PendingInteraction { icon } => {
                let icon_color = self.color.unwrap_or(theme.warn);
                let ping_size = (size_px * 0.36).clamp(4.0, 6.0);

                center_box()
                    .relative()
                    .size(px(size_px))
                    .flex_shrink_0()
                    .child(Icon::new(icon).size(px(size_px)).color(icon_color))
                    .child(
                        div()
                            .absolute()
                            .top(px(-ping_size * 0.65))
                            .right(px(-ping_size * 0.65))
                            .child(
                                UnreadPingDot::new((self.id, "ping"))
                                    .size(px(ping_size))
                                    .color(theme.warn)
                                    .animate(self.active),
                            ),
                    )
                    .into_any_element()
            }
            AgentVisualStatus::BackgroundWorking => PromptCaretIndicator::new(self.id)
                .size(self.size)
                .color(self.color.unwrap_or(theme.accent))
                .active(self.active)
                .into_any_element(),
            AgentVisualStatus::Loading => DotPulseSpinner::new(self.id)
                .size(self.size)
                .color(self.color.unwrap_or(theme.accent))
                .active(self.active)
                .into_any_element(),
            AgentVisualStatus::Unread => {
                let accent = self.color.unwrap_or(theme.accent);
                let core = (size_px * 0.44).clamp(5.0, 7.5);
                let ring = (core * 1.9).min(size_px);

                center_box()
                    .size(px(size_px))
                    .flex_shrink_0()
                    .child(render_status_dot_ring(accent, px(ring)))
                    .into_any_element()
            }
            AgentVisualStatus::Completed => Icon::new(IconName::CircleCheck)
                .size(self.size)
                .color(self.color.unwrap_or(theme.ok))
                .into_any_element(),
            AgentVisualStatus::Failed => Icon::new(IconName::CircleAlert)
                .size(self.size)
                .color(self.color.unwrap_or(theme.danger))
                .into_any_element(),
            AgentVisualStatus::Stopped => Icon::new(IconName::Square)
                .size(self.size)
                .color(self.color.unwrap_or(theme.fg_muted))
                .into_any_element(),
            AgentVisualStatus::Cancelled => Icon::new(IconName::X)
                .size(self.size)
                .color(self.color.unwrap_or(theme.fg_muted))
                .into_any_element(),
            AgentVisualStatus::Idle { icon } => match icon {
                Some(name) => Icon::new(name)
                    .size(self.size)
                    .color(self.color.unwrap_or(theme.fg_muted))
                    .into_any_element(),
                None => div().size(self.size).flex_shrink_0().into_any_element(),
            },
        }
    }
}

/// 18px circular vector progress ring for LLM context window usage.
/// Shifts to `warn` at >= 65% and `danger` at >= 85%.
#[derive(IntoElement)]
pub struct ContextUsageRing {
    ratio: f32,
    size: f32,
    stroke_width: f32,
}

impl ContextUsageRing {
    pub fn new(ratio: f32) -> Self {
        Self {
            ratio: ratio.clamp(0.0, 1.0),
            size: 18.0,
            stroke_width: 2.0,
        }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size.max(10.0);
        self
    }
}

impl RenderOnce for ContextUsageRing {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        ProgressRing::new(self.ratio)
            .size(self.size)
            .stroke_width(self.stroke_width)
            .threshold_tones(CONTEXT_USAGE_WARN_THRESHOLD, CONTEXT_USAGE_DANGER_THRESHOLD)
            .track_color(cx.theme().border_strong)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_visual_status_enforces_strict_precedence() {
        let idle = AgentVisualStatus::Completed;

        assert_eq!(
            resolve_agent_visual_status(Some(IconName::Shield), true, true, true, idle),
            AgentVisualStatus::PendingInteraction {
                icon: IconName::Shield
            }
        );
        assert_eq!(
            resolve_agent_visual_status(None, true, true, true, idle),
            AgentVisualStatus::BackgroundWorking
        );
        assert_eq!(
            resolve_agent_visual_status(None, false, true, true, idle),
            AgentVisualStatus::Loading
        );
        assert_eq!(
            resolve_agent_visual_status(None, false, false, true, idle),
            AgentVisualStatus::Unread
        );
        assert_eq!(
            resolve_agent_visual_status(None, false, false, false, idle),
            AgentVisualStatus::Completed
        );
    }

    #[test]
    fn from_feed_bucket_maps_all_buckets_consistently() {
        assert_eq!(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::NeedsYou, false),
            AgentVisualStatus::PendingInteraction {
                icon: IconName::Bell,
            }
        );
        assert_eq!(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::Working, false),
            AgentVisualStatus::Loading
        );
        assert_eq!(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::Working, true),
            AgentVisualStatus::BackgroundWorking
        );
        assert_eq!(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::Unread, false),
            AgentVisualStatus::Unread
        );
        assert_eq!(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::Earlier, false),
            AgentVisualStatus::Completed
        );
    }
}
