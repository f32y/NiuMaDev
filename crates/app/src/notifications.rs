//! App-domain desktop notification evaluation and OS notification bridge.

#[cfg(not(test))]
pub use nmd_platform::notifications::subscribe_notification_activations;

#[cfg(test)]
use std::rc::Rc;

use gpui::App;
#[cfg(windows)]
use gpui::AppContext;
#[cfg(any(not(windows), test))]
use gpui::{SharedString, SystemNotification};
use nmd_base::format::truncate_chars_bounded as truncate_chars;
use nmd_base::id::ChatId;
use nmd_platform::notifications;
use nmd_protocol::chat::ChatPhase;

#[cfg(any(not(windows), test))]
use crate::app_identity::APP_NAME;
use crate::app_identity::APP_NOTIFICATION_IDENTITY;

/// Registers NiuMaDev's process notification identity before any GUI window is created.
pub fn init_os_notifications() {
    notifications::init_os_notifications(APP_NOTIFICATION_IDENTITY);
}

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 300;

#[cfg(any(not(windows), test))]
const FALLBACK_NOTIFICATION_TAG: &str = "niumadev-notification";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopNotificationType {
    TurnComplete,
    ApprovalNeeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopNotification {
    pub ty: DesktopNotificationType,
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
) -> Option<DesktopNotificationType> {
    if input.is_foreground_chat || input.prev_phase == input.next_phase {
        return None;
    }
    if input.next_phase == ChatPhase::AwaitingPermission && input.notify_on_approval {
        return Some(DesktopNotificationType::ApprovalNeeded);
    }

    let finished_active_turn = matches!(
        input.prev_phase,
        ChatPhase::Prompting | ChatPhase::AwaitingPermission
    ) && input.next_phase == ChatPhase::Ready;

    if finished_active_turn && input.notify_on_turn_complete {
        return Some(DesktopNotificationType::TurnComplete);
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

#[cfg(any(not(windows), test))]
fn notification_tag(chat_id: Option<&ChatId>) -> SharedString {
    chat_id
        .map(|id| id.as_str().trim())
        .filter(|id| !id.is_empty())
        .map(|id| SharedString::from(id.to_string()))
        .unwrap_or_else(|| SharedString::from(FALLBACK_NOTIFICATION_TAG))
}

#[cfg(any(not(windows), test))]
fn activation_id_from_tag(tag: &str) -> Option<String> {
    let trimmed = tag.trim();

    if trimmed.is_empty() || trimmed == FALLBACK_NOTIFICATION_TAG {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(any(not(windows), test))]
fn register_gpui_notifications(cx: &App) {
    cx.set_app_identity(APP_NOTIFICATION_IDENTITY.app_id, APP_NAME);
    cx.on_system_notification_response(|response, _cx| {
        let activation_id = activation_id_from_tag(response.tag.as_ref());
        notifications::emit_notification_activation(activation_id);
    });
}

#[cfg(any(not(windows), test))]
fn show_gpui_notification(notification: &DesktopNotification, cx: &App) {
    let Some((title, body)) = format_notification_payload(notification) else {
        return;
    };

    cx.show_system_notification(SystemNotification {
        tag: notification_tag(notification.chat_id.as_ref()),
        title: SharedString::from(title),
        body: SharedString::from(body),
        actions: Vec::new(),
    });
}

#[cfg(any(not(windows), test))]
fn dismiss_gpui_notification(chat_id: &ChatId, cx: &App) {
    cx.dismiss_system_notification(chat_id.as_str()).detach();
}

/// Initializes OS notification metadata and click-response routing after GPUI starts.
pub fn warm_os_notification_identity(cx: &App) {
    #[cfg(windows)]
    {
        cx.background_spawn(async {
            notifications::ensure_os_notification_identity();
        })
        .detach();
    }

    // macOS uses UNUserNotificationCenter and Linux uses XDG notifications inside GPUI,
    // avoiding mac-notification-sys AppleScript lookups and NSBundle swizzling.
    #[cfg(not(windows))]
    register_gpui_notifications(cx);
}

/// Enqueues a native OS notification for delivery.
#[cfg(not(test))]
pub fn submit_os_notification(notification: DesktopNotification, cx: &App) {
    #[cfg(windows)]
    {
        let Some((title, body)) = format_notification_payload(&notification) else {
            return;
        };

        let os_notification = notifications::OsNotification {
            title,
            body,
            tag: notification
                .chat_id
                .as_ref()
                .map(|id| id.as_str().to_string()),
            activation_id: notification.chat_id.map(|id| id.as_str().to_string()),
        };

        let _ = cx;
        notifications::deliver_os_notification(os_notification);
    }

    #[cfg(not(windows))]
    show_gpui_notification(&notification, cx);
}

/// Dismisses any active OS notification previously posted for `chat_id`.
#[cfg(not(test))]
pub fn dismiss_os_notification(chat_id: &ChatId, cx: &App) {
    #[cfg(windows)]
    {
        let _ = cx;
        notifications::dismiss_os_notification(chat_id.as_str().to_string());
    }

    #[cfg(not(windows))]
    dismiss_gpui_notification(chat_id, cx);
}

#[cfg(test)]
mod tests {
    use gpui::{SystemNotificationResponse, TestAppContext};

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
            Some(DesktopNotificationType::TurnComplete)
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
            Some(DesktopNotificationType::ApprovalNeeded)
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
            ty: DesktopNotificationType::TurnComplete,
            chat_id: None,
            title: "   ".to_string(),
            body: "ignored".to_string(),
        };
        assert_eq!(format_notification_payload(&blank), None);
        let long_title = "测".repeat(MAX_TITLE_CHARS + 20);
        let long_body = "x".repeat(MAX_BODY_CHARS + 20);

        let (fmt_title, fmt_body) = format_notification_payload(&DesktopNotification {
            ty: DesktopNotificationType::ApprovalNeeded,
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

    #[gpui::test]
    async fn gpui_notifications_deliver_dismiss_and_route_activations(cx: &mut TestAppContext) {
        let mut activation_rx = notifications::subscribe_notification_activations();
        let chat_id = ChatId::from("chat-42");

        cx.update(|cx| {
            register_gpui_notifications(cx);

            show_gpui_notification(
                &DesktopNotification {
                    ty: DesktopNotificationType::TurnComplete,
                    chat_id: Some(chat_id.clone()),
                    title: "Response ready".to_string(),
                    body: "Background chat finished.".to_string(),
                },
                cx,
            );

            show_gpui_notification(
                &DesktopNotification {
                    ty: DesktopNotificationType::ApprovalNeeded,
                    chat_id: None,
                    title: "Approval needed".to_string(),
                    body: "Waiting for permission.".to_string(),
                },
                cx,
            );
        });

        assert_eq!(
            cx.delivered_system_notifications(),
            [
                SystemNotification {
                    tag: "chat-42".into(),
                    title: "Response ready".into(),
                    body: "Background chat finished.".into(),
                    actions: Vec::new(),
                },
                SystemNotification {
                    tag: FALLBACK_NOTIFICATION_TAG.into(),
                    title: "Approval needed".into(),
                    body: "Waiting for permission.".into(),
                    actions: Vec::new(),
                },
            ]
        );

        cx.simulate_system_notification_response(SystemNotificationResponse {
            tag: "chat-42".into(),
            action_id: None,
        });
        cx.simulate_system_notification_response(SystemNotificationResponse {
            tag: FALLBACK_NOTIFICATION_TAG.into(),
            action_id: None,
        });

        assert_eq!(
            activation_rx.recv().await,
            Some(notifications::NotificationActivation {
                activation_id: Some("chat-42".to_string()),
            })
        );
        assert_eq!(
            activation_rx.recv().await,
            Some(notifications::NotificationActivation {
                activation_id: None,
            })
        );

        cx.update(|cx| dismiss_gpui_notification(&chat_id, cx));
        assert_eq!(cx.dismissed_system_notifications(), ["chat-42"]);
        assert_eq!(cx.delivered_system_notifications().len(), 1);
    }
}
