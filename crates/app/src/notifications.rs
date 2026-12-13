//! App-domain desktop notification evaluation and GPUI bridge to `nmd_platform::notifications`.

#[cfg(test)]
use std::rc::Rc;

use gpui::App;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::format::truncate_chars_bounded as truncate_chars;
use nmd_protocol::id::ChatId;

#[cfg(not(test))]
pub use nmd_platform::notifications::subscribe_notification_activations;

use crate::app_identity::APP_NOTIFICATION_IDENTITY;

/// Registers NiuMaDev's process notification identity before any GUI window is created.
pub fn init_os_notifications() {
    nmd_platform::notifications::init_os_notifications(APP_NOTIFICATION_IDENTITY);
}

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
    pub chat_id: Option<ChatId>,
    pub title: String,
    pub body: String,
}

/// Optional test observer hook capturing desktop notifications on the foreground thread before OS
/// delivery.
#[cfg(test)]
pub type DesktopNotificationSink = Rc<dyn Fn(DesktopNotification) + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhaseNotificationInput {
    pub prev_phase: ChatPhase,
    pub next_phase: ChatPhase,
    pub is_foreground_chat: bool,
    pub notify_on_turn_complete: bool,
    pub notify_on_approval: bool,
}

/// Determines whether a chat phase transition should emit a desktop notification.
pub fn evaluate_phase_notification(
    input: PhaseNotificationInput,
) -> Option<DesktopNotificationKind> {
    if input.is_foreground_chat || input.prev_phase == input.next_phase {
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

/// Formats and bounds notification title/body text before OS delivery.
pub fn format_notification_payload(notification: &DesktopNotification) -> Option<(String, String)> {
    let title = truncate_chars(notification.title.trim(), MAX_TITLE_CHARS);

    if title.is_empty() {
        return None;
    }

    let body = truncate_chars(notification.body.trim(), MAX_BODY_CHARS);

    Some((title, body))
}

/// Indexes OS notification metadata on GPUI's background executor after the runtime starts.
pub fn warm_os_notification_identity(cx: &App) {
    #[cfg(windows)]
    {
        cx.background_executor()
            .spawn(async {
                nmd_platform::notifications::ensure_os_notification_identity();
            })
            .detach();
    }

    #[cfg(not(windows))]
    let _ = cx;
}

/// Enqueues a native OS notification for delivery.
#[cfg(not(test))]
pub fn submit_os_notification(notification: DesktopNotification, cx: &App) {
    let Some((title, body)) = format_notification_payload(&notification) else {
        return;
    };

    let os_notification = nmd_platform::notifications::OsNotification {
        title,
        body,
        tag: notification
            .chat_id
            .as_ref()
            .map(|id| id.as_str().to_string()),
        activation_id: notification.chat_id.map(|id| id.as_str().to_string()),
    };

    #[cfg(windows)]
    {
        let _ = cx;

        nmd_platform::notifications::deliver_os_notification(os_notification);
    }

    #[cfg(not(windows))]
    {
        cx.background_executor()
            .spawn(async move {
                nmd_platform::notifications::deliver_os_notification(os_notification);
            })
            .detach();
    }
}

/// Dismisses any active OS notification previously posted for `chat_id`.
#[cfg(not(test))]
pub fn dismiss_os_notification(chat_id: &ChatId) {
    nmd_platform::notifications::dismiss_os_notification(chat_id.as_str().to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_notification_respects_foreground_state_and_preferences() {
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
            chat_id: None,
            title: "   ".to_string(),
            body: "ignored".to_string(),
        };

        assert_eq!(format_notification_payload(&blank), None);

        let long_title = "测".repeat(MAX_TITLE_CHARS + 20);
        let long_body = "x".repeat(MAX_BODY_CHARS + 20);

        let (fmt_title, fmt_body) = format_notification_payload(&DesktopNotification {
            kind: DesktopNotificationKind::ApprovalNeeded,
            chat_id: Some(ChatId::from("chat-1")),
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
