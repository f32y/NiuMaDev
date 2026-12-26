//! Pure per-chat auxiliary right sidebar state and tab lifecycle helpers.

use nmd_base::id::{BotId, ChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::chat::{ChatPhase, effective_chat_title};
use nmd_protocol::provider::ProviderType;
use nmd_storage::records::ChatRecord;

/// Stable identifier for a tab hosted inside a chat's auxiliary right panel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AuxTabId {
    SideChat(ChatId),
    BotPanel(BotId),
}

/// Content discriminator for a tab hosted inside a chat's auxiliary right panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuxTabType {
    SideChat { side_chat_id: ChatId },
    BotPanel { bot_id: BotId },
}

/// One open tab entry in a chat's auxiliary right panel tab strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuxTab {
    pub id: AuxTabId,
    pub ty: AuxTabType,
}

impl AuxTab {
    pub fn side_chat(side_chat_id: ChatId) -> Self {
        Self {
            id: AuxTabId::SideChat(side_chat_id.clone()),
            ty: AuxTabType::SideChat { side_chat_id },
        }
    }

    pub fn bot_panel(bot_id: BotId) -> Self {
        Self {
            id: AuxTabId::BotPanel(bot_id.clone()),
            ty: AuxTabType::BotPanel { bot_id },
        }
    }
}

/// Lightweight metadata for a persisted `ChatType::Side` conversation bound to a parent chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideChatEntry {
    pub chat_id: ChatId,
    pub parent_chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    pub provider_type: ProviderType,
    pub cwd: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub forked_from_turn: Option<u32>,
    pub forked_from_item_id: Option<TranscriptItemId>,
    pub phase: ChatPhase,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl SideChatEntry {
    pub fn from_record(record: ChatRecord, fallback_parent_id: &ChatId) -> Self {
        let parent_chat_id = record
            .parent_chat_id
            .clone()
            .unwrap_or_else(|| fallback_parent_id.clone());
        let provider_id = record
            .provider_id
            .clone()
            .unwrap_or_else(|| ProviderId::from(record.provider_type.as_str()));
        let title = record.effective_title().to_string();

        Self {
            chat_id: record.chat_id,
            parent_chat_id,
            workspace_id: record.workspace_id,
            provider_id,
            provider_type: record.provider_type,
            cwd: record.cwd,
            title,
            custom_title: record.custom_title,
            forked_from_turn: record.forked_from_turn,
            forked_from_item_id: record.forked_from_item_id,
            phase: ChatPhase::Idle,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
        }
    }

    pub fn effective_title(&self) -> &str {
        effective_chat_title(self.custom_title.as_deref(), &self.title).unwrap_or("")
    }
}

/// Per-parent-chat auxiliary right panel state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatRightPanelState {
    pub open: bool,
    pub maximized: bool,
    pub open_tabs: Vec<AuxTab>,
    pub active_tab: Option<AuxTabId>,
    pub side_chats: Vec<SideChatEntry>,
    pub hydrated: bool,
    pub loading: bool,
}

impl ChatRightPanelState {
    pub fn side_chat(&self, side_chat_id: &ChatId) -> Option<&SideChatEntry> {
        self.side_chats
            .iter()
            .find(|entry| &entry.chat_id == side_chat_id)
    }

    pub fn active_side_chat_id(&self) -> Option<&ChatId> {
        match self.active_tab.as_ref()? {
            AuxTabId::SideChat(chat_id) => Some(chat_id),
            AuxTabId::BotPanel(_) => None,
        }
    }

    pub fn active_bot_panel_id(&self) -> Option<&BotId> {
        match self.active_tab.as_ref()? {
            AuxTabId::BotPanel(bot_id) => Some(bot_id),
            AuxTabId::SideChat(_) => None,
        }
    }

    pub fn is_tab_open(&self, tab_id: &AuxTabId) -> bool {
        self.open_tabs.iter().any(|tab| &tab.id == tab_id)
    }

    /// Returns persisted side chats that are currently closed (hidden) from the open tab strip.
    pub fn hidden_side_chats(&self) -> Vec<&SideChatEntry> {
        self.side_chats
            .iter()
            .filter(|entry| !self.is_tab_open(&AuxTabId::SideChat(entry.chat_id.clone())))
            .collect()
    }

    /// Removes `tab_id` from `open_tabs` and advances `active_tab` to an adjacent tab when needed.
    pub fn remove_open_tab(&mut self, tab_id: &AuxTabId) -> bool {
        let Some(idx) = self.open_tabs.iter().position(|tab| &tab.id == tab_id) else {
            return false;
        };

        self.open_tabs.remove(idx);

        if self.active_tab.as_ref() == Some(tab_id) {
            self.active_tab = self
                .open_tabs
                .get(idx)
                .or_else(|| idx.checked_sub(1).and_then(|prev| self.open_tabs.get(prev)))
                .map(|tab| tab.id.clone());
        }

        if self.open_tabs.is_empty() {
            self.open = false;
            self.maximized = false;
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{BotId, ChatId, ProviderId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::provider::ProviderType;

    use super::{AuxTab, AuxTabId, ChatRightPanelState, SideChatEntry};

    #[test]
    fn side_chat_effective_title_trims_and_falls_back_via_protocol_helper() {
        let mut entry = SideChatEntry {
            chat_id: ChatId::from("s1"),
            parent_chat_id: ChatId::from("c1"),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            title: "  Auto Title  ".to_string(),
            custom_title: Some("   ".to_string()),
            forked_from_turn: None,
            forked_from_item_id: None,
            phase: ChatPhase::Idle,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        assert_eq!(entry.effective_title(), "Auto Title");

        entry.custom_title = Some("  Custom Title  ".to_string());
        assert_eq!(entry.effective_title(), "Custom Title");

        entry.custom_title = None;
        entry.title = "   ".to_string();
        assert_eq!(entry.effective_title(), "");
    }

    #[test]
    fn remove_open_tab_advances_active_tab_and_collapses_when_empty() {
        let c1 = ChatId::from("side-1");
        let b1 = BotId::from("bot-1");

        let mut panel = ChatRightPanelState {
            open: true,
            maximized: true,
            open_tabs: vec![AuxTab::side_chat(c1.clone()), AuxTab::bot_panel(b1.clone())],
            active_tab: Some(AuxTabId::SideChat(c1.clone())),
            ..ChatRightPanelState::default()
        };

        assert!(panel.remove_open_tab(&AuxTabId::SideChat(c1)));
        assert_eq!(panel.active_bot_panel_id(), Some(&b1));
        assert!(panel.open);

        assert!(panel.remove_open_tab(&AuxTabId::BotPanel(b1)));
        assert!(panel.active_tab.is_none());
        assert!(!panel.open);
        assert!(!panel.maximized);
    }
}
