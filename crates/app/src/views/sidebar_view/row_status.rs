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

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
    use nmd_protocol::provider::ProviderType;

    use super::*;
    use crate::app_state::ChatActivitySummary;

    fn sample_chat() -> ChatSummary {
        ChatSummary {
            chat_id: ChatId::from("chat-1"),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("antigravity"),
            provider_type: ProviderType::Antigravity,
            cwd: "/tmp/ws".to_string(),
            auto_title: "Chat".to_string(),
            title: "Chat".to_string(),
            has_custom_title: false,
            phase: ChatPhase::Ready,
            hibernated: false,
            pinned: false,
            has_external_update: false,
            activity: ChatActivitySummary::default(),
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_at_ms: Some(1),
            bot_id: None,
            persisted: true,
        }
    }

    #[test]
    fn plan_artifact_and_error_use_unread_dot_without_special_icons() {
        let mut plan_chat = sample_chat();
        plan_chat.activity.plan_artifact_awaiting_review = true;
        plan_chat.activity.has_unread = true;
        assert_eq!(
            resolve_chat_trailing_status(&plan_chat),
            ChatTrailingStatus::Agent(AgentVisualStatus::Unread)
        );
        plan_chat.activity.has_unread = false;
        assert_eq!(
            resolve_chat_trailing_status(&plan_chat),
            ChatTrailingStatus::RelativeTime
        );

        let mut error_chat = sample_chat();
        error_chat.phase = ChatPhase::Error;
        error_chat.activity.has_unread = true;
        assert_eq!(
            resolve_chat_trailing_status(&error_chat),
            ChatTrailingStatus::Agent(AgentVisualStatus::Unread)
        );
        error_chat.activity.has_unread = false;
        assert_eq!(
            resolve_chat_trailing_status(&error_chat),
            ChatTrailingStatus::RelativeTime
        );
    }

    #[test]
    fn permission_blocker_auth_and_hibernated_icons_remain_intact() {
        let mut awaiting = sample_chat();
        awaiting.phase = ChatPhase::AwaitingPermission;

        assert_eq!(
            resolve_chat_trailing_status(&awaiting),
            ChatTrailingStatus::Agent(AgentVisualStatus::PendingInteraction {
                icon: IconName::Bell
            })
        );

        let mut blocker = sample_chat();
        blocker.activity.pending_blocker_title = Some("Confirm action".to_string());

        assert_eq!(
            resolve_chat_trailing_status(&blocker),
            ChatTrailingStatus::Agent(AgentVisualStatus::PendingInteraction {
                icon: IconName::Bell
            })
        );

        let mut auth = sample_chat();
        auth.phase = ChatPhase::AuthRequired;
        assert_eq!(
            resolve_chat_trailing_status(&auth),
            ChatTrailingStatus::AuthRequired
        );

        let mut hibernated = sample_chat();
        hibernated.hibernated = true;
        hibernated.activity.has_unread = true;
        assert_eq!(
            resolve_chat_trailing_status(&hibernated),
            ChatTrailingStatus::Hibernated
        );

        let mut hibernated_blocker = sample_chat();
        hibernated_blocker.hibernated = true;
        hibernated_blocker.activity.pending_blocker_title = Some("Approve command".to_string());

        assert_eq!(
            resolve_chat_trailing_status(&hibernated_blocker),
            ChatTrailingStatus::Agent(AgentVisualStatus::PendingInteraction {
                icon: IconName::Bell
            })
        );

        let mut hibernated_bg = sample_chat();
        hibernated_bg.hibernated = true;
        hibernated_bg.activity.active_background_task_count = 1;
        assert_eq!(
            resolve_chat_trailing_status(&hibernated_bg),
            ChatTrailingStatus::Agent(AgentVisualStatus::BackgroundWorking)
        );
    }
}
