//! Workspace terminal tabs, chat-bound terminal drawers, PTY metadata sync, and tab navigation.

use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui::Context;
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::terminal::{
    TerminalPreferencesPatch, TerminalProfile, normalize_terminal_custom_title,
};
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::records::{TerminalPlacement, TerminalRecord};
use nmd_terminal::resolve_effective_default_profile;
use uuid::Uuid;

use super::models::{
    ActiveSurface, DesktopUiStatePatch, TerminalRuntimeState, TerminalSummary, WorkspaceTabRef,
    clamp_terminal_drawer_height, terminal_tab_order_key,
};
use super::{AppState, StateChange};
use crate::app_runtime::now_ms;

impl AppState {
    pub fn set_detected_terminal_profiles(
        &mut self,
        profiles: Vec<TerminalProfile>,
        cx: &mut Context<Self>,
    ) {
        if self.detected_terminal_profiles == profiles {
            return;
        }

        self.detected_terminal_profiles = profiles;

        self.notify_changed(StateChange::SETTINGS.union(StateChange::TERMINALS), cx);
    }

    pub(super) fn build_terminal_record(
        &self,
        workspace_id: WorkspaceId,
        placement: TerminalPlacement,
        profile_id: Option<&TerminalProfileId>,
        cwd: String,
    ) -> TerminalRecord {
        let merged = self.merged_terminal_profiles();

        let profile = profile_id
            .and_then(|id| merged.iter().find(|p| &p.id == id))
            .or_else(|| {
                resolve_effective_default_profile(
                    &merged,
                    self.preferences.terminal.default_profile_id.as_ref(),
                )
            });

        let shell = profile
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .unwrap_or_default();

        let now = now_ms();

        TerminalRecord {
            id: TerminalId::from(format!("term-{}", Uuid::new_v4())),
            workspace_id,
            placement,
            profile_id: profile.map(|p| p.id.clone()),
            cwd,
            shell,
            title: String::new(),
            custom_title: None,
            hibernated: false,
            created_at_ms: now,
            updated_at_ms: now,
        }
    }

    pub fn create_terminal_tab(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        profile_id: Option<TerminalProfileId>,
        cwd_override: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        let workspace = workspace_id
            .as_ref()
            .and_then(|id| self.workspaces.iter().find(|ws| &ws.id == id))
            .or_else(|| self.active_workspace())
            .or_else(|| self.workspaces.first())
            .cloned()
            .context("add a workspace before opening a terminal")?;

        let merged = self.merged_terminal_profiles();

        let profile = profile_id
            .as_ref()
            .and_then(|id| merged.iter().find(|p| &p.id == id))
            .or_else(|| {
                resolve_effective_default_profile(
                    &merged,
                    self.preferences.terminal.default_profile_id.as_ref(),
                )
            });

        // Store the raw preferred directory without synchronous `Path::is_dir()` probing;
        // `TerminalSession::spawn_local` validates and falls back to `workspace.root_path`
        // off the UI thread when launching the PTY.
        let cwd = cwd_override
            .filter(|c| !c.trim().is_empty())
            .or_else(|| {
                profile
                    .and_then(|p| p.starting_directory.as_deref())
                    .map(str::trim)
                    .filter(|dir| !dir.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| workspace.root_path.clone());

        let record = self.build_terminal_record(
            workspace.id.clone(),
            TerminalPlacement::WorkspaceTab,
            profile_id.as_ref(),
            cwd,
        );

        self.runtime.upsert_terminal(&record);

        let summary = TerminalSummary::from(record);

        self.terminals.insert(0, summary.clone());
        self.uncollapse_workspace(&workspace.id);
        self.prepend_workspace_tab_key(&workspace.id, terminal_tab_order_key(&summary.id));

        self.active_workspace_id = Some(workspace.id);
        self.active_chat_id = None;
        self.active_terminal_id = Some(summary.id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());
        self.persist_active_selection(true);
        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);

        Ok(summary)
    }

    pub fn select_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .terminals
            .iter()
            .find(|term| &term.id == terminal_id && term.is_workspace_tab())
            .map(|term| term.workspace_id.clone())
        else {
            return;
        };

        let same_target = self.active_surface == ActiveSurface::Workspace
            && self.active_terminal_id.as_ref() == Some(terminal_id)
            && self.active_chat_id.is_none();

        if same_target {
            return;
        }

        self.active_workspace_id = Some(workspace_id);
        self.active_chat_id = None;
        self.active_terminal_id = Some(terminal_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());
        self.persist_active_selection(false);
        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);
    }

    pub fn rename_terminal(
        &mut self,
        terminal_id: &TerminalId,
        raw_title: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let normalized = normalize_terminal_custom_title(raw_title);
        let terminal = self.terminals.iter_mut().find(|t| &t.id == terminal_id);

        if terminal
            .as_ref()
            .is_some_and(|term| term.custom_title == normalized)
        {
            return Ok(());
        }

        self.runtime
            .rename_terminal(terminal_id, normalized.as_deref());

        if let Some(term) = terminal {
            term.custom_title = normalized;
            term.updated_at_ms = now_ms();
        }

        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(())
    }

    pub fn hibernate_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if self.hibernate_terminal_inner(terminal_id) {
            self.notify_changed(StateChange::TERMINALS, cx);
        }
    }

    pub(super) fn hibernate_terminal_inner(&mut self, terminal_id: &TerminalId) -> bool {
        if let Some(registry) = self.runtime.terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.runtime.set_terminal_hibernated(terminal_id, true);

        if let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) {
            term.hibernated = true;
            term.busy = false;
            term.state = TerminalRuntimeState::Hibernated;
            term.updated_at_ms = now_ms();

            return true;
        }

        false
    }

    pub(super) fn hibernate_chat_drawer_inner(&mut self, chat_id: &ChatId) -> bool {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id) && !term.hibernated)
            .map(|term| term.id.clone())
        else {
            return false;
        };

        self.hibernate_terminal_inner(&drawer_id)
    }

    pub(super) fn resume_chat_drawer_inner(&mut self, chat_id: &ChatId) {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id) && term.hibernated)
            .map(|term| term.id.clone())
        else {
            return;
        };

        self.runtime.set_terminal_hibernated(&drawer_id, false);

        if let Some(term) = self.terminals.iter_mut().find(|t| t.id == drawer_id) {
            term.hibernated = false;
            term.state = TerminalRuntimeState::Dormant;
            term.updated_at_ms = now_ms();
        }
    }

    pub fn resume_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .terminals
            .iter()
            .find(|term| &term.id == terminal_id && term.is_workspace_tab())
            .map(|term| term.workspace_id.clone())
        else {
            return;
        };

        self.runtime.set_terminal_hibernated(terminal_id, false);

        if let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) {
            term.hibernated = false;
            term.state = TerminalRuntimeState::Dormant;
            term.busy = false;
            term.updated_at_ms = now_ms();
        }

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = Some(terminal_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::Set(workspace_id),
            active_chat_id: FieldPatch::Clear,
            active_terminal_id: FieldPatch::Set(terminal_id.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);
    }

    pub fn close_terminal_tab(
        &mut self,
        terminal_id: &TerminalId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.remove_terminal_from_shell(terminal_id)?;

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(())
    }

    pub(super) fn remove_terminal_from_shell(&mut self, terminal_id: &TerminalId) -> Result<()> {
        if let Some(registry) = self.runtime.terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.runtime.delete_terminal(terminal_id);
        self.pending_terminal_meta_writes.remove(terminal_id);

        let workspace_id = self
            .terminals
            .iter()
            .find(|term| &term.id == terminal_id)
            .map(|term| term.workspace_id.clone());

        self.terminals.retain(|term| &term.id != terminal_id);
        self.nav_history.remove_terminal(terminal_id);

        if let Some(ws_id) = &workspace_id {
            self.sync_workspace_tab_order_for(ws_id);
        }

        if self.active_terminal_id.as_ref() == Some(terminal_id) {
            self.select_replacement_tab_after_close(workspace_id.as_ref());
        }

        Ok(())
    }

    /// Toggles the bottom terminal drawer for `chat_id`, creating it on first open.
    pub fn toggle_chat_drawer(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        if let Some(existing) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
            .cloned()
        {
            let next_open = !existing.is_drawer_open();

            self.runtime
                .set_terminal_drawer_open(&existing.id, next_open);

            if let Some(slot) = self.terminals.iter_mut().find(|t| t.id == existing.id) {
                slot.placement = TerminalPlacement::ChatDrawer {
                    chat_id: chat_id.clone(),
                    open: next_open,
                };

                if next_open && slot.hibernated {
                    self.runtime.set_terminal_hibernated(&slot.id, false);

                    slot.hibernated = false;
                    slot.state = TerminalRuntimeState::Dormant;
                }

                slot.updated_at_ms = now_ms();

                let updated = slot.clone();

                self.notify_changed(StateChange::TERMINALS, cx);

                return Ok(updated);
            }
        }

        self.open_or_create_chat_drawer(chat_id, cx)
    }

    /// Ensures `chat_id` has an open, non-hibernated bottom terminal drawer.
    pub fn open_or_create_chat_drawer(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        if let Some(existing) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
            .cloned()
        {
            if !existing.is_drawer_open() || existing.hibernated {
                self.runtime.set_terminal_drawer_open(&existing.id, true);

                if existing.hibernated {
                    self.runtime.set_terminal_hibernated(&existing.id, false);
                }

                if let Some(slot) = self.terminals.iter_mut().find(|t| t.id == existing.id) {
                    slot.placement = TerminalPlacement::ChatDrawer {
                        chat_id: chat_id.clone(),
                        open: true,
                    };

                    if slot.hibernated {
                        slot.hibernated = false;
                        slot.state = TerminalRuntimeState::Dormant;
                    }

                    slot.updated_at_ms = now_ms();

                    let updated = slot.clone();

                    self.notify_changed(StateChange::TERMINALS, cx);

                    return Ok(updated);
                }
            }

            return Ok(existing);
        }

        let chat = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .cloned()
            .context("conversation not found")?;

        let cwd = if !chat.cwd.trim().is_empty() {
            chat.cwd
        } else {
            self.workspaces
                .iter()
                .find(|ws| ws.id == chat.workspace_id)
                .map(|ws| ws.root_path.clone())
                .unwrap_or_default()
        };

        let record = self.build_terminal_record(
            chat.workspace_id,
            TerminalPlacement::ChatDrawer {
                chat_id: chat.chat_id.clone(),
                open: true,
            },
            None,
            cwd,
        );

        self.ensure_chat_persisted(&chat.chat_id);
        self.runtime.upsert_terminal(&record);

        let summary = TerminalSummary::from(record);

        self.terminals.push(summary.clone());
        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(summary)
    }

    /// Folds the chat drawer without terminating its running PTY.
    pub fn minimize_chat_drawer(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id) && term.is_drawer_open())
            .map(|term| term.id.clone())
        else {
            return;
        };

        self.runtime.set_terminal_drawer_open(&drawer_id, false);

        if let Some(slot) = self.terminals.iter_mut().find(|t| t.id == drawer_id) {
            slot.placement = TerminalPlacement::ChatDrawer {
                chat_id: chat_id.clone(),
                open: false,
            };

            slot.updated_at_ms = now_ms();
        }

        self.notify_changed(StateChange::TERMINALS, cx);
    }

    /// Closes and destroys the chat drawer PTY directly (no confirmation prompt).
    pub fn close_chat_drawer(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
            .map(|term| term.id.clone())
        else {
            return Ok(());
        };

        if let Some(registry) = self.runtime.terminal_registry() {
            registry.remove_and_shutdown(&drawer_id);
        }

        self.runtime.delete_terminal(&drawer_id);
        self.pending_terminal_meta_writes.remove(&drawer_id);
        self.terminals.retain(|term| term.id != drawer_id);
        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(())
    }

    /// Promotes a chat bottom drawer to a standalone workspace terminal tab in place
    /// with zero PTY restart and zero lost scrollback/blocks.
    pub fn promote_terminal_drawer_to_tab(
        &mut self,
        terminal_id: &TerminalId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let now = now_ms();

        let Some(pos) = self
            .terminals
            .iter()
            .position(|term| &term.id == terminal_id && !term.is_workspace_tab())
        else {
            return Ok(false);
        };

        self.runtime.promote_drawer_to_tab(terminal_id, now);

        let workspace_id = self.terminals[pos].workspace_id.clone();

        self.terminals[pos].placement = TerminalPlacement::WorkspaceTab;
        self.terminals[pos].created_at_ms = now;
        self.terminals[pos].updated_at_ms = now;

        self.uncollapse_workspace(&workspace_id);
        self.prepend_workspace_tab_key(&workspace_id, terminal_tab_order_key(terminal_id));

        self.active_workspace_id = Some(workspace_id);
        self.active_chat_id = None;
        self.active_terminal_id = Some(terminal_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());
        self.persist_active_selection(true);
        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);

        Ok(true)
    }

    pub fn set_terminal_drawer_height_live(&mut self, height_px: u32, cx: &mut Context<Self>) {
        let clamped = clamp_terminal_drawer_height(height_px);

        if self.terminal_drawer_height == clamped {
            return;
        }

        self.terminal_drawer_height = clamped;
        self.drawer_height_revision = self.drawer_height_revision.wrapping_add(1);

        self.notify_layout_only_if_visible(cx);
    }

    pub fn set_terminal_drawer_height(&mut self, height_px: u32, cx: &mut Context<Self>) {
        let clamped = clamp_terminal_drawer_height(height_px);

        let changed = self.terminal_drawer_height != clamped;

        self.terminal_drawer_height = clamped;
        self.drawer_height_revision = self.drawer_height_revision.wrapping_add(1);

        self.persist_desktop_ui(DesktopUiStatePatch {
            terminal_drawer_height: Some(clamped),
            ..DesktopUiStatePatch::default()
        });

        if changed {
            self.notify_layout_only_if_visible(cx);
        }
    }

    /// Updates runtime lifecycle fields for one terminal, skipping notifications on no-op updates.
    pub fn set_terminal_runtime_state(
        &mut self,
        terminal_id: &TerminalId,
        state: TerminalRuntimeState,
        uses_conpty: Option<bool>,
        grid: Option<(u16, u16)>,
        cx: &mut Context<Self>,
    ) {
        let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) else {
            return;
        };

        let mut changed = false;

        if term.state != state {
            term.state = state;

            if matches!(
                state,
                TerminalRuntimeState::Exited(_)
                    | TerminalRuntimeState::Hibernated
                    | TerminalRuntimeState::Dormant
            ) {
                term.busy = false;
            }

            changed = true;
        }

        if let Some(conpty) = uses_conpty
            && term.uses_conpty != conpty
        {
            term.uses_conpty = conpty;
            changed = true;
        }

        if let Some((cols, rows)) = grid
            && (term.cols != cols || term.rows != rows)
        {
            term.cols = cols;
            term.rows = rows;
            changed = true;
        }

        if changed {
            self.notify_changed(StateChange::TERMINALS, cx);
        }
    }

    pub fn set_terminal_busy(
        &mut self,
        terminal_id: &TerminalId,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) else {
            return false;
        };

        let was_busy = term.busy;

        if was_busy == busy {
            return false;
        }

        term.busy = busy;

        self.notify_changed(StateChange::TERMINALS, cx);

        was_busy && !busy
    }

    pub fn update_terminal_osc_meta(
        &mut self,
        terminal_id: &TerminalId,
        title: Option<String>,
        cwd: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) else {
            return;
        };

        let mut title_changed = false;
        let mut cwd_changed = false;

        if let Some(next_title) = title
            && term.title != next_title
        {
            term.title = next_title;
            title_changed = true;
        }

        if let Some(next_cwd) = cwd
            && !next_cwd.trim().is_empty()
            && term.cwd != next_cwd
        {
            term.cwd = next_cwd;
            cwd_changed = true;
        }

        if !title_changed && !cwd_changed {
            return;
        }

        term.updated_at_ms = now_ms();

        // Keep runtime CWD updates in memory only; app restarts reset terminals
        // back to their workspace root during hydrate.
        if title_changed {
            let pending_entry = (term.title.clone(), term.cwd.clone(), term.shell.clone());

            self.pending_terminal_meta_writes
                .insert(terminal_id.clone(), pending_entry);

            self.schedule_terminal_meta_flush(cx);
        }

        self.notify_changed(StateChange::TERMINALS, cx);
    }

    pub(super) fn schedule_terminal_meta_flush(&mut self, cx: &mut Context<Self>) {
        if self.terminal_meta_flush_task.is_some() {
            return;
        }

        self.terminal_meta_flush_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;

            let batch = this
                .update(cx, |store, _cx| {
                    store.terminal_meta_flush_task = None;

                    if store.pending_terminal_meta_writes.is_empty() {
                        return None;
                    }

                    let entries: Vec<(TerminalId, String, String, String)> = store
                        .pending_terminal_meta_writes
                        .drain()
                        .map(|(id, (title, cwd, shell))| (id, title, cwd, shell))
                        .collect();

                    Some((store.runtime.clone(), entries))
                })
                .ok()
                .flatten();

            if let Some((bridge, entries)) = batch {
                cx.background_executor()
                    .spawn(async move {
                        for (id, title, cwd, shell) in entries {
                            bridge.update_terminal_meta(&id, &title, &cwd, &shell);
                        }
                    })
                    .await;
            }
        }));
    }

    pub fn patch_terminal_preferences(
        &mut self,
        patch: TerminalPreferencesPatch,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.preferences.terminal.clone();

        next.apply_patch(patch.clone());

        if next == self.preferences.terminal {
            return;
        }

        self.preferences.terminal = next;
        self.terminal_prefs_revision = self.terminal_prefs_revision.wrapping_add(1);

        self.persist_preferences(AppPreferencesPatch {
            terminal: Some(patch),
            ..AppPreferencesPatch::default()
        });

        self.notify_changed(StateChange::SETTINGS.union(StateChange::TERMINALS), cx);
    }

    /// Cycles through mixed Chat + Terminal tabs in the active workspace (`delta = -1 | 1`).
    pub fn cycle_workspace_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace_id.clone() else {
            return;
        };

        let tabs = self.workspace_tabs(&ws_id);

        if tabs.len() < 2 {
            return;
        }

        let current = self
            .active_terminal_id
            .as_ref()
            .map(|id| WorkspaceTabRef::Terminal(id.clone()))
            .or_else(|| {
                self.active_chat_id
                    .as_ref()
                    .map(|id| WorkspaceTabRef::Chat(id.clone()))
            });

        let cur_idx = current
            .as_ref()
            .and_then(|cur| tabs.iter().position(|tab| tab == cur))
            .unwrap_or(0);

        let len = tabs.len() as isize;
        let next_idx = ((cur_idx as isize + delta).rem_euclid(len)) as usize;

        match &tabs[next_idx] {
            WorkspaceTabRef::Chat(chat_id) => self.select_chat(chat_id, cx),
            WorkspaceTabRef::Terminal(term_id) => self.select_terminal(term_id, cx),
        }
    }

    /// Selects the 1-based tab in the active workspace (`9` jumps to the last tab).
    pub fn select_workspace_tab_index(&mut self, index_1_based: usize, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace_id.clone() else {
            return;
        };

        let tabs = self.workspace_tabs(&ws_id);

        if tabs.is_empty() || index_1_based == 0 {
            return;
        }

        let target_idx = if index_1_based >= 9 {
            tabs.len() - 1
        } else {
            match index_1_based - 1 {
                idx if idx < tabs.len() => idx,
                _ => return,
            }
        };

        match &tabs[target_idx] {
            WorkspaceTabRef::Chat(chat_id) => self.select_chat(chat_id, cx),
            WorkspaceTabRef::Terminal(term_id) => self.select_terminal(term_id, cx),
        }
    }

    /// Resolves the destination conversation for Terminal -> Agent ("Ask Agent"):
    /// 1. Bound chat (when triggered from a `ChatDrawer`)
    /// 2. Currently active non-hibernated chat
    /// 3. Most recently updated non-hibernated chat in the terminal's workspace
    /// 4. Most recently updated non-hibernated chat globally
    pub fn find_ask_agent_target_chat(&self, source_terminal_id: &TerminalId) -> Option<ChatId> {
        let source = self.terminal_by_id(source_terminal_id)?;

        if let Some(bound_chat_id) = source.drawer_chat_id()
            && self
                .chats
                .iter()
                .any(|chat| &chat.chat_id == bound_chat_id && !chat.hibernated)
        {
            return Some(bound_chat_id.clone());
        }

        if let Some(active) = self.active_chat()
            && !active.hibernated
        {
            return Some(active.chat_id.clone());
        }

        if let Some(ws_chat) = self
            .chats
            .iter()
            .filter(|chat| chat.workspace_id == source.workspace_id && !chat.hibernated)
            .max_by_key(|chat| chat.updated_at_ms)
        {
            return Some(ws_chat.chat_id.clone());
        }

        self.chats
            .iter()
            .filter(|chat| !chat.hibernated)
            .max_by_key(|chat| chat.updated_at_ms)
            .map(|chat| chat.chat_id.clone())
    }
}
