//! App-domain desktop notification evaluation and OS notification bridge.

pub use nmd_app_core::{
    DesktopAttentionDecision, DesktopAttentionTrigger,
    DesktopNotificationKind as DesktopNotificationType,
};
#[cfg(not(test))]
pub use nmd_platform::notifications::subscribe_notification_activations;

#[cfg(test)]
use std::rc::Rc;

use gpui::App;
#[cfg(windows)]
use gpui::AppContext;
#[cfg(all(not(windows), not(test)))]
use gpui::{SharedString, SystemNotification};
use nmd_app_core::{DesktopAttentionInput, evaluate_desktop_attention};
#[cfg(not(test))]
use nmd_base::format::truncate_chars_bounded as truncate_chars;
use nmd_base::id::ChatId;
use nmd_chat::host_events::HostAttentionType;
use nmd_platform::notifications;

#[cfg(not(windows))]
use crate::app_identity::APP_NAME;
use crate::app_identity::APP_NOTIFICATION_IDENTITY;

/// Registers NiuMaDev's process notification identity before any GUI window is created.
pub fn init_os_notifications() {
    notifications::init_os_notifications(APP_NOTIFICATION_IDENTITY);
}

#[cfg(not(test))]
const MAX_TITLE_CHARS: usize = 120;

#[cfg(not(test))]
const MAX_BODY_CHARS: usize = 300;

#[cfg(not(windows))]
const FALLBACK_NOTIFICATION_TAG: &str = "niumadev-notification";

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

/// Converts a `HostAttentionType` broadcast into a [`DesktopAttentionTrigger`].
pub fn attention_trigger_from_host(ty: HostAttentionType) -> DesktopAttentionTrigger {
    match ty {
        HostAttentionType::TurnFinished => DesktopAttentionTrigger::TurnFinished,
        HostAttentionType::TurnFailed => DesktopAttentionTrigger::TurnFailed,
        HostAttentionType::ApprovalNeeded => DesktopAttentionTrigger::ApprovalNeeded,
        HostAttentionType::QuestionAsked => DesktopAttentionTrigger::QuestionAsked,
        HostAttentionType::ArtifactReviewNeeded => DesktopAttentionTrigger::ArtifactReviewNeeded,
    }
}

/// Evaluates desktop unread marking and OS notification emission for a host-level attention event.
pub fn evaluate_host_attention_notification(
    trigger: DesktopAttentionTrigger,
    is_foreground_chat: bool,
    notify_on_turn_complete: bool,
    notify_on_approval: bool,
) -> DesktopAttentionDecision {
    evaluate_desktop_attention(DesktopAttentionInput {
        trigger,
        is_foreground_chat,
        notify_on_turn_complete,
        notify_on_approval,
    })
}

/// Formats and bounds notification title/body text before OS delivery.
#[cfg(not(test))]
pub fn format_notification_payload(notification: &DesktopNotification) -> Option<(String, String)> {
    let title = truncate_chars(notification.title.trim(), MAX_TITLE_CHARS);
    if title.is_empty() {
        return None;
    }
    let body = truncate_chars(notification.body.trim(), MAX_BODY_CHARS);
    Some((title, body))
}

#[cfg(all(not(windows), not(test)))]
fn notification_tag(chat_id: Option<&ChatId>) -> SharedString {
    chat_id
        .map(|id| id.as_str().trim())
        .filter(|id| !id.is_empty())
        .map(|id| SharedString::from(id.to_string()))
        .unwrap_or_else(|| SharedString::from(FALLBACK_NOTIFICATION_TAG))
}

#[cfg(not(windows))]
fn activation_id_from_tag(tag: &str) -> Option<String> {
    let trimmed = tag.trim();

    if trimmed.is_empty() || trimmed == FALLBACK_NOTIFICATION_TAG {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(not(windows))]
fn register_gpui_notifications(cx: &App) {
    cx.set_app_identity(APP_NOTIFICATION_IDENTITY.app_id, APP_NAME);
    cx.on_system_notification_response(|response, _cx| {
        let activation_id = activation_id_from_tag(response.tag.as_ref());
        notifications::emit_notification_activation(activation_id);
    });
}

#[cfg(all(not(windows), not(test)))]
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

#[cfg(all(not(windows), not(test)))]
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
