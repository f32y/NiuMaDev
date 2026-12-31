//! Workspace terminal tabs, chat-bound terminal drawers, PTY metadata sync, and tab navigation.

use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui::{App, AppContext, Context};
use nmd_base::id::{ChatId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::terminal::{
    TerminalPreferencesUpdate, TerminalProfile, normalize_terminal_custom_title,
};
use nmd_storage::CoalesceKey;
use nmd_storage::preferences::AppPreferencesUpdate;
use nmd_storage::records::{TerminalPlacement, TerminalRecord};
use nmd_terminal::resolve_effective_default_profile;
use uuid::Uuid;

use crate::app_runtime::now_ms;
use crate::app_state::models::{
    ActiveSurface, DesktopUiStateUpdate, TerminalRuntimeState, TerminalSummary, WorkspaceTabRef,
    clamp_terminal_drawer_height, terminal_tab_order_key,
};
use crate::app_state::{ActiveTarget, AppState, PersistLayout, StateChange, UnreadClear, bump};

impl AppState {
    pub fn set_detected_terminal_profiles(
        &mut self,
        profiles: Vec<TerminalProfile>,
        cx: &mut Context<Self>,
    ) {
        if self.cfg.detected_profiles != profiles {
            self.cfg.detected_profiles = profiles;
            self.notify_changed(StateChange::SETTINGS.union(StateChange::TERMINALS), cx);
        }
    }

    pub(super) fn terminal_mut(&mut self, id: &TerminalId) -> Option<&mut TerminalSummary> {
        self.terminals.iter_mut().find(|term| &term.id == id)
    }

    pub(super) fn shutdown_and_delete_terminal(&mut self, terminal_id: &TerminalId) {
        if let Some(registry) = self.runtime.terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        let id = terminal_id.clone();
        self.runtime
            .db_write_detached(move |db| db.delete_terminal(&id));
        self.pending.term_meta.remove(terminal_id);
        self.terminals.retain(|term| &term.id != terminal_id);
    }

    fn persist_terminal_hibernated(&self, terminal_id: &TerminalId, hibernated: bool) {
        let (id_write, now) = (terminal_id.clone(), now_ms());
        self.runtime.db_write_coalesced(
            CoalesceKey::TerminalHibernated(terminal_id.clone()),
            move |db| db.set_terminal_hibernated(&id_write, hibernated, now),
        );
    }

    fn resolve_terminal_profile(
        &self,
        profile_id: Option<&TerminalProfileId>,
    ) -> Option<TerminalProfile> {
        let merged = self.merged_terminal_profiles();

        profile_id
            .and_then(|id| merged.iter().find(|p| &p.id == id))
            .or_else(|| {
                resolve_effective_default_profile(
                    &merged,
                    self.cfg.prefs.terminal.default_profile_id.as_ref(),
                )
            })
            .cloned()
    }

    fn build_terminal_record(
        workspace_id: WorkspaceId,
        placement: TerminalPlacement,
        profile: Option<&TerminalProfile>,
        cwd: String,
    ) -> TerminalRecord {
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

        let profile = self.resolve_terminal_profile(profile_id.as_ref());

        // Store the raw preferred directory without synchronous `Path::is_dir()` probing;
        // `TerminalSession::spawn_local` validates and falls back to `workspace.root_path`
        // off the UI thread when launching the PTY.
        let cwd = cwd_override
            .filter(|c| !c.trim().is_empty())
            .or_else(|| {
                profile
                    .as_ref()
                    .and_then(|p| p.starting_directory.as_deref())
                    .map(str::trim)
                    .filter(|dir| !dir.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| workspace.root_path.clone());

        let record = Self::build_terminal_record(
            workspace.id.clone(),
            TerminalPlacement::WorkspaceTab,
            profile.as_ref(),
            cwd,
        );
        let record_for_db = record.clone();
        self.runtime
            .db_write_detached(move |db| db.upsert_terminal(&record_for_db));

        let summary = TerminalSummary::from(record);
        self.terminals.push(summary.clone());
        self.uncollapse_workspace(&workspace.id);
        self.append_workspace_tab_key(&workspace.id, terminal_tab_order_key(&summary.id));

        self.activate_selection(
            ActiveTarget::Terminal(workspace.id, summary.id.clone()),
            true,
            UnreadClear::None,
            Some(PersistLayout::WithSidebar),
            cx,
        );

        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);

        Ok(summary)
    }

    pub fn select_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .terminals
            .iter()
            .find(|t| &t.id == terminal_id && t.is_workspace_tab())
            .map(|t| t.workspace_id.clone())
        else {
            return;
        };

        if self.sel.surface == ActiveSurface::Workspace
            && self.sel.terminal_id.as_ref() == Some(terminal_id)
            && self.sel.chat_id.is_none()
        {
            return;
        }

        self.activate_selection(
            ActiveTarget::Terminal(workspace_id, terminal_id.clone()),
            true,
            UnreadClear::None,
            Some(PersistLayout::Selection),
            cx,
        );

        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);
    }

    pub fn rename_terminal(
        &mut self,
        terminal_id: &TerminalId,
        raw_title: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let normalized = normalize_terminal_custom_title(raw_title);

        if self
            .terminal_by_id(terminal_id)
            .is_some_and(|term| term.custom_title == normalized)
        {
            return Ok(());
        }

        let (id, custom_title, now) = (terminal_id.clone(), normalized.clone(), now_ms());
        self.runtime
            .db_write_detached(move |db| db.rename_terminal(&id, custom_title.as_deref(), now));

        if let Some(term) = self.terminal_mut(terminal_id) {
            term.custom_title = normalized;
            term.updated_at_ms = now_ms();
        }

        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(())
    }

    pub fn hibernate_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let changed = self.hibernate_terminal_inner(terminal_id);
        self.notify_if(changed, StateChange::TERMINALS, cx);
    }

    pub(super) fn hibernate_terminal_inner(&mut self, terminal_id: &TerminalId) -> bool {
        if let Some(registry) = self.runtime.terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.persist_terminal_hibernated(terminal_id, true);

        let Some(term) = self.terminal_mut(terminal_id) else {
            return false;
        };

        term.hibernated = true;
        term.busy = false;
        term.state = TerminalRuntimeState::Hibernated;
        term.updated_at_ms = now_ms();

        true
    }

    pub(super) fn hibernate_chat_drawer_inner(&mut self, chat_id: &ChatId) -> bool {
        let Some(id) = self
            .chat_drawer(chat_id)
            .filter(|t| !t.hibernated)
            .map(|t| t.id.clone())
        else {
            return false;
        };

        self.hibernate_terminal_inner(&id)
    }

    pub(super) fn resume_chat_drawer_inner(&mut self, chat_id: &ChatId) {
        let Some(id) = self
            .chat_drawer(chat_id)
            .filter(|t| t.hibernated)
            .map(|t| t.id.clone())
        else {
            return;
        };

        self.persist_terminal_hibernated(&id, false);

        if let Some(term) = self.terminal_mut(&id) {
            term.hibernated = false;
            term.state = TerminalRuntimeState::Dormant;
            term.updated_at_ms = now_ms();
        }
    }

    pub fn resume_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .terminals
            .iter()
            .find(|t| &t.id == terminal_id && t.is_workspace_tab())
            .map(|t| t.workspace_id.clone())
        else {
            return;
        };

        self.persist_terminal_hibernated(terminal_id, false);

        if let Some(term) = self.terminal_mut(terminal_id) {
            term.hibernated = false;
            term.state = TerminalRuntimeState::Dormant;
            term.busy = false;
            term.updated_at_ms = now_ms();
        }

        self.activate_selection(
            ActiveTarget::Terminal(workspace_id, terminal_id.clone()),
            false,
            UnreadClear::None,
            Some(PersistLayout::Selection),
            cx,
        );

        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);
    }

    pub fn close_terminal_tab(
        &mut self,
        terminal_id: &TerminalId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.remove_terminal_from_shell(terminal_id, cx)?;
        self.persist_active_selection(PersistLayout::WithTabOrder);
        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(())
    }

    pub(super) fn remove_terminal_from_shell(
        &mut self,
        terminal_id: &TerminalId,
        cx: &App,
    ) -> Result<()> {
        let workspace_id = self
            .terminal_by_id(terminal_id)
            .map(|t| t.workspace_id.clone());

        self.shutdown_and_delete_terminal(terminal_id);
        self.sel.nav.remove_terminal(terminal_id);

        if let Some(ws_id) = &workspace_id {
            self.sync_workspace_tab_order_for(ws_id);
        }

        if self.sel.terminal_id.as_ref() == Some(terminal_id) {
            self.select_replacement_tab_after_close(workspace_id.as_ref(), cx);
        }

        Ok(())
    }

    fn update_chat_drawer_open(
        &mut self,
        chat_id: &ChatId,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Option<TerminalSummary> {
        let existing = self.chat_drawer(chat_id)?.clone();
        let needs_wake = open && existing.hibernated;

        if existing.is_drawer_open() == open && !needs_wake {
            return Some(existing);
        }

        let (id_write, now) = (existing.id.clone(), now_ms());
        self.runtime.db_write_coalesced(
            CoalesceKey::ScopedState("terminal_drawer_open", existing.id.as_str().to_string()),
            move |db| db.set_terminal_drawer_open(&id_write, open, now),
        );

        if needs_wake {
            self.persist_terminal_hibernated(&existing.id, false);
        }

        let slot = self.terminal_mut(&existing.id)?;
        slot.placement = TerminalPlacement::ChatDrawer {
            chat_id: chat_id.clone(),
            open,
        };

        if needs_wake {
            slot.hibernated = false;
            slot.state = TerminalRuntimeState::Dormant;
        }

        slot.updated_at_ms = now_ms();
        let updated = slot.clone();
        self.notify_changed(StateChange::TERMINALS, cx);

        Some(updated)
    }

    /// Toggles the bottom terminal drawer for `chat_id`, creating it on first open.
    pub fn toggle_chat_drawer(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        if let Some(is_open) = self
            .chat_drawer(chat_id)
            .map(TerminalSummary::is_drawer_open)
            && let Some(updated) = self.update_chat_drawer_open(chat_id, !is_open, cx)
        {
            return Ok(updated);
        }

        self.open_or_create_chat_drawer(chat_id, cx)
    }

    /// Ensures `chat_id` has an open, non-hibernated bottom terminal drawer.
    pub fn open_or_create_chat_drawer(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        if let Some(existing) = self.update_chat_drawer_open(chat_id, true, cx) {
            return Ok(existing);
        }

        let chat = self
            .chat_ref(chat_id)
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

        let profile = self.resolve_terminal_profile(None);

        let record = Self::build_terminal_record(
            chat.workspace_id,
            TerminalPlacement::ChatDrawer {
                chat_id: chat.chat_id.clone(),
                open: true,
            },
            profile.as_ref(),
            cwd,
        );

        self.ensure_chat_persisted(&chat.chat_id);
        let record_for_db = record.clone();
        self.runtime
            .db_write_detached(move |db| db.upsert_terminal(&record_for_db));
        let summary = TerminalSummary::from(record);
        self.terminals.push(summary.clone());
        self.notify_changed(StateChange::TERMINALS, cx);

        Ok(summary)
    }

    /// Folds the chat drawer without terminating its running PTY.
    pub fn minimize_chat_drawer(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let _ = self.update_chat_drawer_open(chat_id, false, cx);
    }

    /// Closes and destroys the chat drawer PTY directly (no confirmation prompt).
    pub fn close_chat_drawer(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        if let Some(id) = self.chat_drawer(chat_id).map(|t| t.id.clone()) {
            self.shutdown_and_delete_terminal(&id);
            self.notify_changed(StateChange::TERMINALS, cx);
        }

        Ok(())
    }

    /// Promotes a chat bottom drawer to a standalone workspace terminal tab in place
    /// with zero PTY restart and zero lost scrollback/blocks.
    pub fn promote_terminal_drawer_to_tab(
        &mut self,
        terminal_id: &TerminalId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(pos) = self
            .terminals
            .iter()
            .position(|t| &t.id == terminal_id && !t.is_workspace_tab())
        else {
            return Ok(false);
        };

        let now = now_ms();
        let id = terminal_id.clone();
        self.runtime
            .db_write_detached(move |db| db.promote_drawer_to_tab(&id, now));
        let workspace_id = self.terminals[pos].workspace_id.clone();

        self.terminals[pos].placement = TerminalPlacement::WorkspaceTab;
        self.terminals[pos].created_at_ms = now;
        self.terminals[pos].updated_at_ms = now;
        self.uncollapse_workspace(&workspace_id);
        self.append_workspace_tab_key(&workspace_id, terminal_tab_order_key(terminal_id));

        self.activate_selection(
            ActiveTarget::Terminal(workspace_id, terminal_id.clone()),
            true,
            UnreadClear::None,
            Some(PersistLayout::WithSidebar),
            cx,
        );

        self.notify_changed(StateChange::TERMINALS.union(StateChange::FEED), cx);

        Ok(true)
    }

    pub fn set_terminal_drawer_height_live(&mut self, height_px: u32, cx: &mut Context<Self>) {
        let clamped = clamp_terminal_drawer_height(height_px);

        if self.layout.drawer_height != clamped {
            self.layout.drawer_height = clamped;
            bump(&mut self.revs.drawer_height);
            self.notify_if_visible(cx);
        }
    }

    pub fn set_terminal_drawer_height(&mut self, height_px: u32, cx: &mut Context<Self>) {
        let clamped = clamp_terminal_drawer_height(height_px);
        let changed = self.layout.drawer_height != clamped;
        self.layout.drawer_height = clamped;
        bump(&mut self.revs.drawer_height);

        self.persist_desktop_ui(DesktopUiStateUpdate {
            terminal_drawer_height: Some(clamped),
            ..DesktopUiStateUpdate::default()
        });

        if changed {
            self.notify_if_visible(cx);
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
        let Some(term) = self.terminal_mut(terminal_id) else {
            return;
        };

        let mut changed = false;

        if term.state != state {
            term.state = state;

            match &term.state {
                TerminalRuntimeState::Hibernated => {
                    term.hibernated = true;
                    term.busy = false;
                }
                TerminalRuntimeState::Spawning | TerminalRuntimeState::Running => {
                    term.hibernated = false;
                }
                TerminalRuntimeState::Exited(_)
                | TerminalRuntimeState::SpawnFailed(_)
                | TerminalRuntimeState::Dormant => {
                    term.busy = false;
                }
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

        self.notify_if(changed, StateChange::TERMINALS, cx);
    }

    pub fn set_terminal_busy(
        &mut self,
        terminal_id: &TerminalId,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(term) = self.terminal_mut(terminal_id) else {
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
        let Some(term) = self.terminal_mut(terminal_id) else {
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
        // back to their workspace root on startup reload.
        if title_changed {
            let entry = (term.title.clone(), term.cwd.clone(), term.shell.clone());
            self.pending.term_meta.insert(terminal_id.clone(), entry);
            self.schedule_terminal_meta_flush(cx);
        }

        self.notify_changed(StateChange::TERMINALS, cx);
    }

    fn schedule_terminal_meta_flush(&mut self, cx: &mut Context<Self>) {
        if self.pending.term_meta_task.is_some() {
            return;
        }

        self.pending.term_meta_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;

            let batch = this
                .update(cx, |store, _| {
                    store.pending.term_meta_task = None;

                    if store.pending.term_meta.is_empty() {
                        return None;
                    }

                    let entries: Vec<_> = store
                        .pending
                        .term_meta
                        .drain()
                        .map(|(id, (title, cwd, shell))| (id, title, cwd, shell))
                        .collect();

                    Some((store.runtime.clone(), entries))
                })
                .ok()
                .flatten();

            if let Some((bridge, entries)) = batch {
                cx.background_spawn(async move {
                    let now = now_ms();

                    for (id, title, cwd, shell) in entries {
                        let id_write = id.clone();
                        bridge.db_write_coalesced(CoalesceKey::TerminalMeta(id), move |db| {
                            db.update_terminal_meta(&id_write, &title, &cwd, &shell, now)
                        });
                    }
                })
                .await;
            }
        }));
    }

    pub fn update_terminal_preferences(
        &mut self,
        patch: TerminalPreferencesUpdate,
        cx: &mut Context<Self>,
    ) {
        self.update_preferences(
            AppPreferencesUpdate {
                terminal: Some(patch),
                ..AppPreferencesUpdate::default()
            },
            cx,
        );
    }

    fn select_workspace_tab(&mut self, tab: &WorkspaceTabRef, cx: &mut Context<Self>) {
        match tab {
            WorkspaceTabRef::Chat(chat_id) => self.select_chat(chat_id, cx),
            WorkspaceTabRef::Terminal(term_id) => self.select_terminal(term_id, cx),
        }
    }

    /// Cycles through mixed Chat + Terminal tabs in the active workspace (`delta = -1 | 1`).
    pub fn cycle_workspace_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(ws_id) = self.sel.workspace_id.clone() else {
            return;
        };

        let tabs = self.workspace_tabs(&ws_id);

        if tabs.len() < 2 {
            return;
        }

        let current = self
            .sel
            .terminal_id
            .as_ref()
            .map(|id| WorkspaceTabRef::Terminal(id.clone()))
            .or_else(|| {
                self.sel
                    .chat_id
                    .as_ref()
                    .map(|id| WorkspaceTabRef::Chat(id.clone()))
            });

        let cur_idx = current
            .as_ref()
            .and_then(|cur| tabs.iter().position(|tab| tab == cur))
            .unwrap_or(0);
        let next_idx = ((cur_idx as isize + delta).rem_euclid(tabs.len() as isize)) as usize;
        self.select_workspace_tab(&tabs[next_idx], cx);
    }

    /// Selects the 1-based tab in the active workspace (`9` jumps to the last tab).
    pub fn select_workspace_tab_index(&mut self, index_1_based: usize, cx: &mut Context<Self>) {
        let Some(ws_id) = self.sel.workspace_id.clone() else {
            return;
        };

        let tabs = self.workspace_tabs(&ws_id);

        if tabs.is_empty() || index_1_based == 0 {
            return;
        }

        let target_idx = if index_1_based >= 9 {
            tabs.len() - 1
        } else if index_1_based - 1 < tabs.len() {
            index_1_based - 1
        } else {
            return;
        };

        self.select_workspace_tab(&tabs[target_idx], cx);
    }

    /// Resolves the destination conversation for Terminal -> Agent ("Ask Agent"):
    /// 1. Bound chat (when triggered from a `ChatDrawer`)
    /// 2. Currently active non-hibernated chat
    /// 3. Most recently updated non-hibernated chat in the terminal's workspace
    /// 4. Most recently updated non-hibernated chat globally
    pub fn find_ask_agent_target_chat(&self, source_terminal_id: &TerminalId) -> Option<ChatId> {
        let source = self.terminal_by_id(source_terminal_id)?;

        if let Some(bound_id) = source.drawer_chat_id()
            && self.chat_ref(bound_id).is_some_and(|c| !c.hibernated)
        {
            return Some(bound_id.clone());
        }

        if let Some(active) = self.active_chat().filter(|c| !c.hibernated) {
            return Some(active.chat_id.clone());
        }

        self.chats
            .iter()
            .filter(|c| c.workspace_id == source.workspace_id && !c.hibernated)
            .max_by_key(|c| c.updated_at_ms)
            .or_else(|| {
                self.chats
                    .iter()
                    .filter(|c| !c.hibernated)
                    .max_by_key(|c| c.updated_at_ms)
            })
            .map(|c| c.chat_id.clone())
    }
}
