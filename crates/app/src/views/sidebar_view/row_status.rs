//! Trailing status badges and indicators for sidebar chat and terminal rows.

use gpui::{AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString, px};
use nmd_chat_ui::{AgentStatusIcon, AgentVisualStatus};
use nmd_protocol::chat::{ChatFeedBucket, ChatPhase};
use nmd_ui::{
    ActiveTheme, Icon, IconName, PromptCaretIndicator, StatusDot, UiTone, h_stack, text_el,
};

use crate::app_state::{ChatSummary, TerminalRuntimeState, TerminalSummary, is_chat_busy};
use crate::views::sidebar_view::SidebarView;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatTrailingStatus {
    Hibernated,
    Agent(AgentVisualStatus),
    AuthRequired,
    RelativeTime,
}

fn resolve_chat_trailing_status(chat: &ChatSummary) -> ChatTrailingStatus {
    let has_explicit_blocker = chat.phase == ChatPhase::AwaitingPermission
        || chat.activity.pending_blocker_title.is_some();

    match chat.feed_bucket() {
        ChatFeedBucket::NeedsYou if has_explicit_blocker => ChatTrailingStatus::Agent(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::NeedsYou, false),
        ),
        ChatFeedBucket::Working => {
            let main_loading = is_chat_busy(chat) || chat.activity.active_subagent_count > 0;
            let bg_working_only = !main_loading && chat.activity.active_background_task_count > 0;

            ChatTrailingStatus::Agent(AgentVisualStatus::from_feed_bucket(
                ChatFeedBucket::Working,
                bg_working_only,
            ))
        }
        _ if chat.hibernated => ChatTrailingStatus::Hibernated,
        ChatFeedBucket::Unread => ChatTrailingStatus::Agent(AgentVisualStatus::from_feed_bucket(
            ChatFeedBucket::Unread,
            false,
        )),
        ChatFeedBucket::NeedsYou if chat.activity.has_unread => ChatTrailingStatus::Agent(
            AgentVisualStatus::from_feed_bucket(ChatFeedBucket::Unread, false),
        ),
        ChatFeedBucket::NeedsYou | ChatFeedBucket::Earlier => match chat.phase {
            ChatPhase::AuthRequired => ChatTrailingStatus::AuthRequired,
            _ => ChatTrailingStatus::RelativeTime,
        },
    }
}

pub(super) fn render_chat_trailing_status(
    chat: &ChatSummary,
    relative_time: Option<String>,
    cx: &Context<SidebarView>,
) -> Option<AnyElement> {
    let theme = cx.theme();

    match resolve_chat_trailing_status(chat) {
        ChatTrailingStatus::Hibernated => Some(
            Icon::new(IconName::Moon)
                .size(px(13.0))
                .color(theme.fg_muted.opacity(0.70))
                .into_any_element(),
        ),
        ChatTrailingStatus::Agent(resolved) => {
            let icon_color = match resolved {
                AgentVisualStatus::PendingInteraction { .. } => Some(theme.warn),
                AgentVisualStatus::BackgroundWorking => Some(theme.accent),
                AgentVisualStatus::Loading => Some(theme.fg_secondary),
                AgentVisualStatus::Unread => Some(theme.accent),
                _ => None,
            };

            let mut icon = AgentStatusIcon::new(
                SharedString::from(format!("sidebar-chat-status-{}", chat.chat_id.as_str())),
                resolved,
            )
            .size(px(14.0));

            if let Some(color) = icon_color {
                icon = icon.color(color);
            }

            Some(icon.into_any_element())
        }
        ChatTrailingStatus::AuthRequired => Some(
            Icon::new(IconName::Lock)
                .size(px(14.0))
                .color(theme.warn)
                .into_any_element(),
        ),
        ChatTrailingStatus::RelativeTime => relative_time.map(|relative_time| {
            text_el(11.5, theme.fg_muted.opacity(0.75), relative_time)
                .debug_selector({
                    let chat_id = chat.chat_id.clone();
                    move || format!("chat-row-time:{}", chat_id.as_str())
                })
                .into_any_element()
        }),
    }
}

pub(super) fn render_terminal_trailing_status(
    term: &TerminalSummary,
    cx: &Context<SidebarView>,
) -> Option<AnyElement> {
    let theme = cx.theme();

    // Status priority: SpawnFailed/Exited > Spawning/Busy > Hibernated; idle terminals omit timestamps.
    if matches!(&term.state, TerminalRuntimeState::SpawnFailed(_)) {
        return Some(StatusDot::new(UiTone::Danger).size(6.0).into_any_element());
    }
    if let TerminalRuntimeState::Exited(code) = &term.state {
        let label = match code {
            Some(c) => format!("{c}"),
            None => "×".to_string(),
        };

        return Some(
            h_stack(4.0)
                .child(StatusDot::new(UiTone::Warn).size(6.0))
                .child(text_el(11.0, theme.warn, label))
                .into_any_element(),
        );
    }
    if term.state == TerminalRuntimeState::Spawning || term.busy {
        return Some(
            PromptCaretIndicator::new(SharedString::from(format!(
                "sidebar-term-caret-{}",
                term.id.as_str()
            )))
            .size(px(14.0))
            .color(theme.accent)
            .into_any_element(),
        );
    }
    if term.is_hibernated() {
        return Some(
            Icon::new(IconName::Moon)
                .size(px(13.0))
                .color(theme.fg_muted.opacity(0.70))
                .into_any_element(),
        );
    }

    None
}
