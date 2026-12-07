//! Native OS desktop notification evaluation and background delivery.

use std::sync::Arc;

use nmt_protocol::chat::ChatPhase;

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopNotificationKind {
    TurnComplete,
    ApprovalNeeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopNotification {
    pub kind: DesktopNotificationKind,
    pub title: String,
    pub body: String,
}

pub type DesktopNotificationSink = Arc<dyn Fn(DesktopNotification) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct PhaseNotificationInput {
    pub prev_phase: ChatPhase,
    pub next_phase: ChatPhase,
    pub is_foreground_chat: bool,
    pub notify_on_turn_complete: bool,
    pub notify_on_approval: bool,
}

/// Decides whether a conversation status transition should emit a native desktop notification.
pub fn evaluate_phase_notification(
    input: PhaseNotificationInput,
) -> Option<DesktopNotificationKind> {
    if input.prev_phase == input.next_phase || input.is_foreground_chat {
        return None;
    }

    if input.next_phase == ChatPhase::AwaitingPermission && input.notify_on_approval {
        return Some(DesktopNotificationKind::ApprovalNeeded);
    }

    let finished_active_turn = matches!(
        input.prev_phase,
        ChatPhase::Prompting | ChatPhase::AwaitingPermission
    ) && input.next_phase == ChatPhase::Ready;

    if finished_active_turn && input.notify_on_turn_complete {
        return Some(DesktopNotificationKind::TurnComplete);
    }

    None
}

/// Sanitizes and truncates title/body for OS delivery; returns `None` if title is blank.
pub fn format_notification_payload(notification: &DesktopNotification) -> Option<(String, String)> {
    let title = truncate_chars(notification.title.trim(), MAX_TITLE_CHARS);

    if title.is_empty() {
        return None;
    }

    let body = truncate_chars(notification.body.trim(), MAX_BODY_CHARS);

    Some((title, body))
}

/// Sends a native OS notification through `notify-rust`. Intended to run on a background worker.
pub fn deliver_os_notification(notification: &DesktopNotification) {
    let Some((title, body)) = format_notification_payload(notification) else {
        return;
    };

    if let Err(err) = notify_rust::Notification::new()
        .appname("NiumaTerm")
        .summary(&title)
        .body(&body)
        .show()
    {
        tracing::debug!(error = %err, "desktop notification delivery skipped");
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();

    out.push('…');

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_notification_respects_foreground_state_and_preferences() {
        // Foreground active chat stays silent even when preferences are enabled.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: true,
                notify_on_turn_complete: true,
                notify_on_approval: true,
            }),
            None
        );

        // Background turn completion emits TurnComplete when enabled.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: false,
            }),
            Some(DesktopNotificationKind::TurnComplete)
        );

        // Initial connect Starting -> Ready must not fire turn completion alert.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Starting,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: true,
            }),
            None
        );

        // User cancellation Cancelling -> Ready must not fire turn completion alert.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Cancelling,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: true,
            }),
            None
        );

        // Entering AwaitingPermission in background or unfocused window emits ApprovalNeeded.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::AwaitingPermission,
                is_foreground_chat: false,
                notify_on_turn_complete: false,
                notify_on_approval: true,
            }),
            Some(DesktopNotificationKind::ApprovalNeeded)
        );

        // Disabled preference suppresses notifications.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::AwaitingPermission,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: false,
            }),
            None
        );

        let blank = DesktopNotification {
            kind: DesktopNotificationKind::TurnComplete,
            title: "   ".to_string(),
            body: "ignored".to_string(),
        };

        assert_eq!(format_notification_payload(&blank), None);

        let long_title = "测".repeat(MAX_TITLE_CHARS + 20);
        let long_body = "x".repeat(MAX_BODY_CHARS + 20);

        let (fmt_title, fmt_body) = format_notification_payload(&DesktopNotification {
            kind: DesktopNotificationKind::ApprovalNeeded,
            title: long_title,
            body: long_body,
        })
        .expect("formatted payload");

        assert_eq!(fmt_title.chars().count(), MAX_TITLE_CHARS);
        assert!(fmt_title.ends_with('…'));
        assert_eq!(fmt_body.chars().count(), MAX_BODY_CHARS);
        assert!(fmt_body.ends_with('…'));
    }
}
