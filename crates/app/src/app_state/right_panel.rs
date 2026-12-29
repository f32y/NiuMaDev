//! Per-chat auxiliary right sidebar state and side-chat lifecycle management.
//!
//! Right-panel state is keyed by `parent_chat_id` so multi-pane layouts can host independent
//! auxiliary panels per visible pane. All right-panel mutations advance only
//! `right_panel_revision` or `right_panel_width_revision` so unrelated shell views incur zero redraws.

pub use nmd_app_core::right_panel::{
    AuxTab, AuxTabId, AuxTabType, ChatRightPanelState, SideChatEntry,
};

use std::cmp::Reverse;

use anyhow::{Result, anyhow};
use gpui::{Context, Task};
use nmd_base::id::{BotId, ChatId};
use nmd_chat_ui::release_chat_html_previews;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::workspace::ChatType;
use nmd_storage::records::ChatListFilter;

use crate::app_state::models::{
    ChatSummary, DesktopUiStatePatch, RightPanelSizing, clamp_right_panel_ratio,
    right_panel_ratio_to_bps,
};
use crate::app_state::{AppState, bump};

fn open_or_activate_tab(panel: &mut ChatRightPanelState, tab: AuxTab) -> bool {
    let id = tab.id.clone();
    let mut changed = false;

    if !panel.is_tab_open(&id) {
        panel.open_tabs.push(tab);
        changed = true;
    }

    if panel.active_tab.as_ref() != Some(&id) {
        panel.active_tab = Some(id);
        changed = true;
    }

    if !panel.open {
        panel.open = true;
        changed = true;
    }

    changed
}

impl AppState {
    pub fn right_panel_revision(&self) -> u64 {
        self.revs.right_panel
    }

    pub fn right_panel_width_revision(&self) -> u64 {
        self.revs.right_panel_width
    }

    pub fn right_panel_sizing(&self) -> RightPanelSizing {
        self.rp.sizing
    }

    pub fn is_right_panel_open(&self, parent_chat_id: &ChatId) -> bool {
        self.rp.panels.get(parent_chat_id).is_some_and(|p| p.open)
    }

    pub fn is_right_panel_maximized(&self, parent_chat_id: &ChatId) -> bool {
        self.rp
            .panels
            .get(parent_chat_id)
            .is_some_and(|p| p.open && p.maximized)
    }

    pub fn right_panel_state(&self, parent_chat_id: &ChatId) -> ChatRightPanelState {
        self.rp
            .panels
            .get(parent_chat_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn side_chats_for_parent(&self, parent_chat_id: &ChatId) -> &[SideChatEntry] {
        self.rp
            .panels
            .get(parent_chat_id)
            .map_or(&[], |panel| panel.side_chats.as_slice())
    }

    pub fn find_side_chat(&self, side_chat_id: &ChatId) -> Option<&SideChatEntry> {
        self.rp
            .panels
            .values()
            .find_map(|panel| panel.side_chat(side_chat_id))
    }

    pub fn set_right_panel_ratio_live(&mut self, ratio: f32, cx: &mut Context<Self>) {
        let next = RightPanelSizing::Ratio(clamp_right_panel_ratio(ratio));

        if !self.rp.sizing.approx_eq(next) {
            self.rp.sizing = next;
            bump(&mut self.revs.right_panel_width);
            self.notify_if_visible(cx);
        }
    }

    pub fn commit_right_panel_ratio(
        &mut self,
        ratio: f32,
        width_hint_px: Option<f32>,
        cx: &mut Context<Self>,
    ) {
        let clamped = clamp_right_panel_ratio(ratio);

        self.persist_desktop_ui(DesktopUiStatePatch {
            right_panel_width: width_hint_px
                .filter(|w| w.is_finite() && *w > 0.0)
                .map(|w| w.round() as u32),
            right_panel_width_bps: Some(right_panel_ratio_to_bps(clamped)),
            ..DesktopUiStatePatch::default()
        });

        self.set_right_panel_ratio_live(clamped, cx);
    }

    fn update_right_panel_flags(
        &mut self,
        parent_chat_id: &ChatId,
        open: bool,
        maximized: bool,
        cx: &mut Context<Self>,
    ) {
        let panel = self.rp.panels.entry(parent_chat_id.clone()).or_default();
        let changed = panel.open != open || panel.maximized != maximized;
        panel.open = open;
        panel.maximized = maximized;

        if open {
            self.ensure_side_chats_loaded(parent_chat_id, cx);
        }

        if changed {
            self.notify_right_panel_only(cx);
        }
    }

    pub fn set_right_panel_open(
        &mut self,
        parent_chat_id: &ChatId,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        let max = open
            && self
                .rp
                .panels
                .get(parent_chat_id)
                .is_some_and(|p| p.maximized);
        self.update_right_panel_flags(parent_chat_id, open, max, cx);
    }

    #[cfg(test)]
    pub fn toggle_right_panel(&mut self, parent_chat_id: &ChatId, cx: &mut Context<Self>) {
        let next_open = !self.is_right_panel_open(parent_chat_id);

        if next_open
            && self
                .rp
                .panels
                .get(parent_chat_id)
                .is_none_or(|p| p.open_tabs.is_empty())
            && let Some(bot_id) = self.chat_bot_id(parent_chat_id)
        {
            self.open_bot_panel_tab(parent_chat_id, bot_id, cx);
            return;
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
        if !self.cfg.prefs.bots_enabled {
            return false;
        }

        let panel = self.rp.panels.entry(parent_chat_id.clone()).or_default();
        let changed = open_or_activate_tab(panel, AuxTab::bot_panel(bot_id));
        self.ensure_side_chats_loaded(parent_chat_id, cx);

        if changed {
            bump(&mut self.revs.right_panel);
        }

        changed
    }

    pub fn open_bot_panel_tab(
        &mut self,
        parent_chat_id: &ChatId,
        bot_id: BotId,
        cx: &mut Context<Self>,
    ) {
        if self.open_bot_panel_tab_inner(parent_chat_id, bot_id, cx) {
            self.notify_if_visible(cx);
        }
    }

    pub fn set_right_panel_maximized(
        &mut self,
        parent_chat_id: &ChatId,
        maximized: bool,
        cx: &mut Context<Self>,
    ) {
        let open = maximized || self.is_right_panel_open(parent_chat_id);
        self.update_right_panel_flags(parent_chat_id, open, open && maximized, cx);
    }

    pub fn toggle_right_panel_maximized(
        &mut self,
        parent_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        self.set_right_panel_maximized(
            parent_chat_id,
            !self.is_right_panel_maximized(parent_chat_id),
            cx,
        );
    }

    /// Loads persisted `ChatType::Side` records for `parent_chat_id` once on demand.
    pub fn ensure_side_chats_loaded(&mut self, parent_chat_id: &ChatId, cx: &mut Context<Self>) {
        let panel = self.rp.panels.entry(parent_chat_id.clone()).or_default();

        if panel.hydrated || panel.loading {
            return;
        }

        panel.loading = true;
        let db = self.runtime.db().clone();
        let parent_id = parent_chat_id.clone();

        cx.spawn(async move |this, cx| {
            let _ = db.flush().await;
            let query_id = parent_id.clone();

            let loaded = db
                .read(move |db| {
                    db.list_chats(&ChatListFilter {
                        workspace_id: None,
                        include_archived: false,
                        chat_type: Some(ChatType::Side),
                        parent_chat_id: Some(query_id),
                        ..ChatListFilter::default()
                    })
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Ok(records) = loaded else {
                    if let Some(panel) = this.rp.panels.get_mut(&parent_id) {
                        panel.loading = false;
                    }
                    return;
                };

                let panel = this.rp.panels.entry(parent_id.clone()).or_default();
                panel.loading = false;
                let before = panel.clone();

                for record in records {
                    if panel.side_chats.iter().all(|e| e.chat_id != record.chat_id) {
                        panel
                            .side_chats
                            .push(SideChatEntry::from_record(record, &parent_id));
                    }
                }

                panel.side_chats.sort_by_key(|e| Reverse(e.updated_at_ms));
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
                let panel = this.rp.panels.entry(parent_id.clone()).or_default();
                panel.side_chats.retain(|e| e.chat_id != side_id);
                panel.side_chats.insert(0, entry.clone());
                open_or_activate_tab(panel, AuxTab::side_chat(side_id));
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
        let Some(panel) = self.rp.panels.get_mut(parent_chat_id) else {
            return;
        };

        if panel.side_chat(side_chat_id).is_some()
            && open_or_activate_tab(panel, AuxTab::side_chat(side_chat_id.clone()))
        {
            self.notify_right_panel_only(cx);
        }
    }

    pub fn select_right_panel_tab(
        &mut self,
        parent_chat_id: &ChatId,
        tab_id: AuxTabId,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.rp.panels.get_mut(parent_chat_id) else {
            return;
        };

        if panel.is_tab_open(&tab_id) && panel.active_tab.as_ref() != Some(&tab_id) {
            panel.active_tab = Some(tab_id);
            self.notify_right_panel_only(cx);
        }
    }

    /// Closes (hides) a tab from the open tab strip without deleting the underlying side chat.
    pub fn close_right_panel_tab(
        &mut self,
        parent_chat_id: &ChatId,
        tab_id: &AuxTabId,
        cx: &mut Context<Self>,
    ) {
        if self
            .rp
            .panels
            .get_mut(parent_chat_id)
            .is_some_and(|p| p.remove_open_tab(tab_id))
        {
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
        release_chat_html_previews(side_chat_id, cx);
        self.runtime.delete_chat_record(side_chat_id, cx);

        let Some(panel) = self.rp.panels.get_mut(parent_chat_id) else {
            return;
        };

        let removed_open = panel.remove_open_tab(&AuxTabId::SideChat(side_chat_id.clone()));
        let before = panel.side_chats.len();
        panel.side_chats.retain(|e| &e.chat_id != side_chat_id);

        if removed_open || panel.side_chats.len() != before {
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
                if let Some(panel) = this.rp.panels.get_mut(&parent_id) {
                    panel.remove_open_tab(&AuxTabId::SideChat(side_id.clone()));
                    panel.side_chats.retain(|e| e.chat_id != side_id);

                    if panel.open_tabs.is_empty() {
                        panel.maximized = false;
                    }
                }

                bump(&mut this.revs.right_panel);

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
        let Some(entry) = self
            .rp
            .panels
            .get_mut(parent_chat_id)
            .and_then(|p| p.side_chats.iter_mut().find(|e| &e.chat_id == side_chat_id))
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

        if let Some(next_title) = title.as_deref().map(str::trim).filter(|t| !t.is_empty())
            && entry.title != next_title
        {
            entry.title = next_title.to_string();
            changed = true;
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

    pub(super) fn cleanup_right_panel_for_chat(
        &mut self,
        parent_chat_id: &ChatId,
        cancel_side_draft_writes: bool,
    ) {
        if let Some(panel) = self.rp.panels.remove(parent_chat_id) {
            for side in panel.side_chats {
                self.drafts.remove(&side.chat_id);

                if cancel_side_draft_writes {
                    self.runtime.cancel_pending_draft_write(&side.chat_id);
                }
            }
        }
    }
}
