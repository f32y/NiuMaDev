//! Per-chat auxiliary right sidebar state and side-chat lifecycle management.
//!
//! Right-panel state is keyed by `parent_chat_id` (not a global singleton) so future
//! multi-pane layouts can host independent auxiliary panels per visible pane. All
//! right-panel mutations advance only `right_panel_revision` or `right_panel_width_revision`
//! so unrelated shell views (`SidebarView`, `FeedView`, `StatusBar`, main `ComposerView`)
//! incur zero redraws.

use std::cmp::Reverse;

use anyhow::{Result, anyhow};
use gpui::{Context, Task};
use nmd_base::id::{BotId, ChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::provider::ProviderType;
use nmd_storage::records::ChatRecord;

use super::AppState;
use super::models::{
    ChatSummary, DesktopUiStatePatch, RightPanelSizing, clamp_right_panel_ratio,
    right_panel_ratio_to_bps,
};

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
        self.custom_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(self.title.as_str())
    }
}

/// Per-parent-chat auxiliary right panel state.
///
/// Closing a tab removes it from `open_tabs` while keeping the underlying `SideChatEntry`
/// intact in `side_chats` and SQLite so it can be reopened later; deleting a side chat is
/// always an explicit operation.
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
    pub(super) fn remove_open_tab(&mut self, tab_id: &AuxTabId) -> bool {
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

        true
    }
}

impl AppState {
    /// Monotonic revision incremented on right-panel open/tab/side-chat mutations.
    /// Isolated from `data_revision` so right-panel interactions never redraw unrelated views.
    pub fn right_panel_revision(&self) -> u64 {
        self.right_panel_revision
    }

    /// Monotonic revision incremented on live right-panel width drags.
    pub fn right_panel_width_revision(&self) -> u64 {
        self.right_panel_width_revision
    }

    pub fn right_panel_sizing(&self) -> RightPanelSizing {
        self.right_panel_sizing
    }

    pub fn is_right_panel_open(&self, parent_chat_id: &ChatId) -> bool {
        self.right_panels
            .get(parent_chat_id)
            .is_some_and(|panel| panel.open)
    }

    pub fn is_right_panel_maximized(&self, parent_chat_id: &ChatId) -> bool {
        self.right_panels
            .get(parent_chat_id)
            .is_some_and(|panel| panel.open && panel.maximized)
    }

    pub fn right_panel_state(&self, parent_chat_id: &ChatId) -> ChatRightPanelState {
        self.right_panels
            .get(parent_chat_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_right_panel_ratio_live(&mut self, ratio: f32, cx: &mut Context<Self>) {
        let next = RightPanelSizing::Ratio(clamp_right_panel_ratio(ratio));

        if self.right_panel_sizing.approx_eq(next) {
            return;
        }

        self.right_panel_sizing = next;
        self.right_panel_width_revision = self.right_panel_width_revision.wrapping_add(1);

        self.notify_layout_only_if_visible(cx);
    }

    pub fn commit_right_panel_ratio(
        &mut self,
        ratio: f32,
        width_hint_px: Option<f32>,
        cx: &mut Context<Self>,
    ) {
        let clamped = clamp_right_panel_ratio(ratio);
        let next = RightPanelSizing::Ratio(clamped);
        let changed = !self.right_panel_sizing.approx_eq(next);

        self.right_panel_sizing = next;

        self.persist_desktop_ui(DesktopUiStatePatch {
            right_panel_width: width_hint_px
                .filter(|width| width.is_finite() && *width > 0.0)
                .map(|width| width.round() as u32),
            right_panel_width_bps: Some(right_panel_ratio_to_bps(clamped)),
            ..DesktopUiStatePatch::default()
        });

        if changed {
            self.right_panel_width_revision = self.right_panel_width_revision.wrapping_add(1);

            self.notify_layout_only_if_visible(cx);
        }
    }

    pub fn set_right_panel_open(
        &mut self,
        parent_chat_id: &ChatId,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        let panel = self.right_panels.entry(parent_chat_id.clone()).or_default();

        let next_maximized = if open { panel.maximized } else { false };

        let changed = panel.open != open || panel.maximized != next_maximized;

        panel.open = open;
        panel.maximized = next_maximized;

        if open {
            self.ensure_side_chats_loaded(parent_chat_id, cx);
        }

        if changed {
            self.notify_right_panel_only(cx);
        }
    }

    pub fn toggle_right_panel(&mut self, parent_chat_id: &ChatId, cx: &mut Context<Self>) {
        let next_open = !self.is_right_panel_open(parent_chat_id);

        if next_open {
            let needs_default_bot_tab = self
                .right_panels
                .get(parent_chat_id)
                .is_none_or(|panel| panel.open_tabs.is_empty());

            if needs_default_bot_tab && let Some(bot_id) = self.chat_bot_id(parent_chat_id) {
                self.open_bot_panel_tab(parent_chat_id, bot_id, cx);

                return;
            }
        }

        self.set_right_panel_open(parent_chat_id, next_open, cx);
    }

    /// Opens or activates a `BotPanel` tab inside `parent_chat_id`'s right panel, advancing
    /// `right_panel_revision` without emitting `cx.notify()` so compound mutations can coalesce.
    pub(super) fn open_bot_panel_tab_inner(
        &mut self,
        parent_chat_id: &ChatId,
        bot_id: BotId,
        cx: &mut Context<Self>,
    ) -> bool {
        let tab_id = AuxTabId::BotPanel(bot_id.clone());
        let panel = self.right_panels.entry(parent_chat_id.clone()).or_default();

        let mut changed = false;

        if !panel.is_tab_open(&tab_id) {
            panel.open_tabs.push(AuxTab::bot_panel(bot_id));

            changed = true;
        }

        if panel.active_tab.as_ref() != Some(&tab_id) {
            panel.active_tab = Some(tab_id);
            changed = true;
        }

        if !panel.open {
            panel.open = true;
            changed = true;
        }

        self.ensure_side_chats_loaded(parent_chat_id, cx);

        if changed {
            self.right_panel_revision = self.right_panel_revision.wrapping_add(1);
        }

        changed
    }

    /// Opens or activates a `BotPanel` tab inside `parent_chat_id`'s right panel without
    /// advancing unrelated shell revision counters.
    pub fn open_bot_panel_tab(
        &mut self,
        parent_chat_id: &ChatId,
        bot_id: BotId,
        cx: &mut Context<Self>,
    ) {
        if self.open_bot_panel_tab_inner(parent_chat_id, bot_id, cx) && self.window_visible {
            cx.notify();
        }
    }

    pub fn set_right_panel_maximized(
        &mut self,
        parent_chat_id: &ChatId,
        maximized: bool,
        cx: &mut Context<Self>,
    ) {
        let panel = self.right_panels.entry(parent_chat_id.clone()).or_default();

        let next_open = if maximized { true } else { panel.open };

        let next_maximized = next_open && maximized;
        let changed = panel.open != next_open || panel.maximized != next_maximized;

        panel.open = next_open;
        panel.maximized = next_maximized;

        if next_open {
            self.ensure_side_chats_loaded(parent_chat_id, cx);
        }

        if changed {
            self.notify_right_panel_only(cx);
        }
    }

    pub fn toggle_right_panel_maximized(
        &mut self,
        parent_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        let next_maximized = !self.is_right_panel_maximized(parent_chat_id);

        self.set_right_panel_maximized(parent_chat_id, next_maximized, cx);
    }

    /// Loads persisted `ChatType::Side` records for `parent_chat_id` once on demand.
    pub fn ensure_side_chats_loaded(&mut self, parent_chat_id: &ChatId, cx: &mut Context<Self>) {
        let panel = self.right_panels.entry(parent_chat_id.clone()).or_default();

        if panel.hydrated || panel.loading {
            return;
        }

        panel.loading = true;

        let bridge = self.runtime.clone();
        let parent_id = parent_chat_id.clone();

        cx.spawn(async move |this, cx| {
            let loaded = bridge.list_side_chats_for_parent(&parent_id).await;

            let _ = this.update(cx, |this, cx| {
                let Ok(records) = loaded else {
                    if let Some(panel) = this.right_panels.get_mut(&parent_id) {
                        panel.loading = false;
                    }

                    return;
                };

                let panel = this.right_panels.entry(parent_id.clone()).or_default();

                panel.loading = false;

                let before = panel.clone();

                for record in records {
                    if panel
                        .side_chats
                        .iter()
                        .all(|existing| existing.chat_id != record.chat_id)
                    {
                        panel
                            .side_chats
                            .push(SideChatEntry::from_record(record, &parent_id));
                    }
                }

                panel
                    .side_chats
                    .sort_by_key(|entry| Reverse(entry.updated_at_ms));

                panel.hydrated = true;

                if *panel != before {
                    this.notify_right_panel_only(cx);
                }
            });
        })
        .detach();
    }

    /// Creates a new `ChatType::Side` chat branched from `parent_chat_id`, opens it as a new
    /// active tab in the parent's right panel, and ensures the panel is open.
    pub fn create_side_chat(
        &mut self,
        parent_chat_id: &ChatId,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<SideChatEntry>> {
        self.ensure_chat_persisted(parent_chat_id);
        self.ensure_side_chats_loaded(parent_chat_id, cx);

        let parent_id = parent_chat_id.clone();
        let create_task = self.runtime.create_side_chat(&parent_id, title, cx);

        cx.spawn(async move |this, cx| {
            let record = create_task.await?;

            this.update(cx, |this, cx| {
                let entry = SideChatEntry::from_record(record, &parent_id);
                let side_id = entry.chat_id.clone();
                let tab = AuxTab::side_chat(side_id.clone());
                let panel = this.right_panels.entry(parent_id.clone()).or_default();

                panel
                    .side_chats
                    .retain(|existing| existing.chat_id != side_id);

                panel.side_chats.insert(0, entry.clone());
                panel.open_tabs.push(tab);

                panel.active_tab = Some(AuxTabId::SideChat(side_id));
                panel.open = true;

                this.notify_right_panel_only(cx);

                Ok(entry)
            })?
        })
    }

    /// Reopens a hidden persisted side chat into the right panel's open tab strip and activates it.
    pub fn open_side_chat_tab(
        &mut self,
        parent_chat_id: &ChatId,
        side_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.right_panels.get_mut(parent_chat_id) else {
            return;
        };

        if panel.side_chat(side_chat_id).is_none() {
            return;
        }

        let tab_id = AuxTabId::SideChat(side_chat_id.clone());

        let mut changed = false;

        if !panel.is_tab_open(&tab_id) {
            panel
                .open_tabs
                .push(AuxTab::side_chat(side_chat_id.clone()));

            changed = true;
        }

        if panel.active_tab.as_ref() != Some(&tab_id) {
            panel.active_tab = Some(tab_id);
            changed = true;
        }

        if !panel.open {
            panel.open = true;
            changed = true;
        }

        if changed {
            self.notify_right_panel_only(cx);
        }
    }

    pub fn select_right_panel_tab(
        &mut self,
        parent_chat_id: &ChatId,
        tab_id: AuxTabId,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.right_panels.get_mut(parent_chat_id) else {
            return;
        };

        if !panel.is_tab_open(&tab_id) || panel.active_tab.as_ref() == Some(&tab_id) {
            return;
        }

        panel.active_tab = Some(tab_id);

        self.notify_right_panel_only(cx);
    }

    /// Closes (hides) a tab from the open tab strip without deleting the underlying side chat.
    pub fn close_right_panel_tab(
        &mut self,
        parent_chat_id: &ChatId,
        tab_id: &AuxTabId,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.right_panels.get_mut(parent_chat_id) else {
            return;
        };

        if panel.remove_open_tab(tab_id) {
            self.notify_right_panel_only(cx);
        }
    }

    /// Permanently deletes a side chat from runtime, SQLite, and right-panel state.
    pub fn delete_side_chat(
        &mut self,
        parent_chat_id: &ChatId,
        side_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        self.drafts.remove(side_chat_id);

        nmd_chat_ui::release_chat_html_previews(side_chat_id, cx);

        self.runtime.delete_chat_record(side_chat_id, cx);

        let Some(panel) = self.right_panels.get_mut(parent_chat_id) else {
            return;
        };

        let tab_id = AuxTabId::SideChat(side_chat_id.clone());
        let removed_open = panel.remove_open_tab(&tab_id);
        let before_side_len = panel.side_chats.len();

        panel
            .side_chats
            .retain(|entry| &entry.chat_id != side_chat_id);

        if removed_open || panel.side_chats.len() != before_side_len {
            self.notify_right_panel_only(cx);
        }
    }

    /// Promotes a side chat into a regular main conversation, inserting it into the left
    /// sidebar and switching the active chat to it.
    pub fn promote_side_chat(
        &mut self,
        parent_chat_id: &ChatId,
        side_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Task<Result<ChatSummary>> {
        let parent_id = parent_chat_id.clone();
        let side_id = side_chat_id.clone();
        let promote_task = self.runtime.promote_side_chat(&side_id, cx);

        cx.spawn(async move |this, cx| {
            let promoted = promote_task
                .await?
                .ok_or_else(|| anyhow!("Side chat {} not found", side_id.as_str()))?;

            this.update(cx, |this, cx| {
                if let Some(panel) = this.right_panels.get_mut(&parent_id) {
                    panel.remove_open_tab(&AuxTabId::SideChat(side_id.clone()));
                    panel.side_chats.retain(|entry| entry.chat_id != side_id);

                    if panel.open_tabs.is_empty() {
                        panel.maximized = false;
                    }
                }

                this.right_panel_revision = this.right_panel_revision.wrapping_add(1);

                Ok(this.apply_forked_chat(promoted, cx))
            })?
        })
    }

    /// Updates live runtime metadata (`phase`, `title`, `updated_at_ms`) for a side chat.
    /// Strict equality guard ensures zero redundant redraws.
    pub fn update_side_chat_runtime_state(
        &mut self,
        parent_chat_id: &ChatId,
        side_chat_id: &ChatId,
        phase: Option<ChatPhase>,
        title: Option<String>,
        updated_at_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.right_panels.get_mut(parent_chat_id) else {
            return;
        };

        let Some(entry) = panel
            .side_chats
            .iter_mut()
            .find(|entry| &entry.chat_id == side_chat_id)
        else {
            return;
        };

        let mut changed = false;

        if let Some(next_phase) = phase
            && entry.phase != next_phase
        {
            entry.phase = next_phase;
            changed = true;
        }

        if let Some(next_title) = title {
            let trimmed = next_title.trim();

            if !trimmed.is_empty() && entry.title != trimmed {
                entry.title = trimmed.to_string();
                changed = true;
            }
        }

        if let Some(next_updated) = updated_at_ms
            && next_updated > entry.updated_at_ms
        {
            entry.updated_at_ms = next_updated;
        }

        if changed {
            self.notify_right_panel_only(cx);
        }
    }

    pub(super) fn cleanup_right_panel_for_chat(&mut self, parent_chat_id: &ChatId) {
        if let Some(panel) = self.right_panels.remove(parent_chat_id) {
            for side in panel.side_chats {
                self.drafts.remove(&side.chat_id);
                self.runtime.cancel_pending_draft_write(&side.chat_id);
            }
        }
    }
}
