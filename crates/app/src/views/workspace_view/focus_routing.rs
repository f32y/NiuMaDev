//! Keyboard focus routing, quote-to-composer / side-chat dispatch, Escape/cancel handling,
//! and rewound-draft restoration for [`WorkspaceView`].

use gpui::{App, Context, FocusHandle, Focusable, KeyDownEvent, Window};
use nmd_app_core::{CancelTurnTarget, RightSidebarFocusAction, plan_cancel_turn_target};
use nmd_base::id::ChatId;
use nmd_i18n::tr;
use nmd_protocol::chat::RewoundPromptDraft;
use nmd_remote_core::protocol::RemoteCommand;

use crate::app_state::ActiveSurface;
use crate::shortcuts::is_escape_bound_to_stop_generation;
use crate::views::app_actions::cancel_turn;
use crate::views::chat_stream::extract_chat_selection_with_window;
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::workspace_view::WorkspaceView;

impl WorkspaceView {
    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).input_focus_handle(cx)
    }

    /// Opens and focuses the in-conversation `FindBar` on the foreground `ChatView`
    /// (`SubagentSheet` when open, otherwise the active main `ChatView`).
    pub fn open_active_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        if self.right_panel.open
            && self.right_panel.maximized
            && self.last_slice.active_terminal.is_none()
        {
            self.right_sidebar
                .update(cx, |p, cx| _ = p.open_active_side_find(window, cx));
            return;
        }
        if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            sheet.clone().update(cx, |s, cx| s.open_find(window, cx));
            return;
        }
        if let Some(pane) = self.active_chat_pane() {
            pane.update(cx, |p, cx| p.open_find(window, cx));
        }
    }

    /// Focuses the composer input, or quotes the current message selection into it if non-empty.
    pub fn focus_or_quote_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        self.unmaximize_right_panel(&chat_id, cx);

        if let Some(pane) = self.active_chat_pane()
            && extract_chat_selection_with_window(
                self,
                &pane,
                false,
                window,
                cx,
                |this, selected, mut window, cx| {
                    let quoted = this.composer.update(cx, |c, cx| {
                        c.insert_quote(selected.as_ref(), window.as_deref_mut(), cx)
                    });

                    if quoted {
                        let msg = tr!(cx, "chat.quoted_to_input");
                        this.overlays.toast_ok(msg, None, cx);
                    } else if let Some(window) = window {
                        window.focus(&this.composer_focus_handle(cx), cx);
                    }
                },
            )
        {
            return;
        }

        window.focus(&self.composer_focus_handle(cx), cx);
    }

    pub(crate) fn right_sidebar_and_drawer_focus(&self, window: &Window, cx: &App) -> (bool, bool) {
        let focus_in_right = self.right_sidebar.read(cx).contains_focused(window, cx);

        let focus_in_drawer = self.terminal_drawer_open
            && self
                .last_slice
                .active_chat_drawer
                .as_ref()
                .and_then(|d| self.hosted_terminals.get(&d.id))
                .is_some_and(|h| {
                    h.pane
                        .read(cx)
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                });

        (focus_in_right, focus_in_drawer)
    }

    pub(crate) fn apply_right_sidebar_focus(
        &mut self,
        focus: RightSidebarFocusAction,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match focus {
            RightSidebarFocusAction::None | RightSidebarFocusAction::PreserveDrawerFocus => {}
            RightSidebarFocusAction::FocusSideInput => {
                if let Some(window) = window {
                    self.right_sidebar
                        .update(cx, |p, cx| _ = p.focus_active_side_input(window, cx));
                } else {
                    let sidebar = self.right_sidebar.downgrade();
                    let window_handle = self.window_handle;

                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = sidebar.update(cx, |p, cx| {
                                _ = p.focus_active_side_input(window, cx);
                            });
                        });
                    });
                }
            }
            RightSidebarFocusAction::FocusComposer {
                allow_when_find_open,
            } => {
                if self.should_focus_composer(allow_when_find_open, cx) {
                    if let Some(window) = window {
                        window.focus(&self.composer_focus_handle(cx), cx);
                    } else {
                        self.schedule_focus_composer_inner(allow_when_find_open, cx);
                    }
                }
            }
        }
    }

    pub(crate) fn cleanup_deleted_side_chat(
        &mut self,
        side_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        self.chat_states.remove(side_chat_id);

        if self
            .subagent_sheet
            .current()
            .is_some_and(|((id, _, _), _)| id == side_chat_id)
        {
            self.subagent_sheet.close_immediately(cx);
        }

        if self
            .background_task_sheet
            .as_ref()
            .is_some_and(|(id, _, _)| id == side_chat_id)
        {
            self.background_task_sheet = None;
            cx.notify();
        }

        self.right_sidebar.update(cx, |p, cx| {
            p.cleanup_deleted_side_chat(side_chat_id, cx);
        });
    }

    pub(crate) fn finish_reset_chat(
        &mut self,
        chat_id: &ChatId,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.cached_views.remove(chat_id);
        self.chat_states.remove(chat_id);

        if self
            .subagent_sheet
            .current()
            .is_some_and(|((id, _, _), _)| id == chat_id)
        {
            self.subagent_sheet.close_immediately(cx);
        }

        if self
            .background_task_sheet
            .as_ref()
            .is_some_and(|(id, _, _)| id == chat_id)
        {
            self.background_task_sheet = None;
        }

        if let Some(window) = window {
            self.clear_draft_and_focus_composer(window, cx);
        } else {
            self.schedule_focus_composer_on_interaction(cx);
        }
    }

    /// Toggles the per-chat auxiliary right sidebar and synchronizes keyboard focus.
    pub fn toggle_right_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_remote_mode() {
            if self.active_remote_bot.is_some() {
                self.remote_peers.update(cx, |rp, cx| {
                    rp.toggle_remote_bot_panel_open(cx);
                });
            }

            return;
        }

        if !self.has_active_chat_surface() {
            return;
        }
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        self.actions(cx)
            .request_toggle_right_sidebar(chat_id, Some(window));
    }

    /// Expands the auxiliary right sidebar and either quotes the current transcript selection
    /// into a side chat or focuses the side chat input (creating a new side tab if none is open).
    pub fn focus_or_quote_side_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_active_chat_surface() || self.active_chat_id.is_none() {
            return;
        }

        let selection_source = match self.active_subagent_sheet() {
            Some((_, sheet, _)) => Some((sheet.read(cx).chat_view().clone(), true)),
            None => self.active_chat_pane().map(|pane| (pane, false)),
        };

        if let Some((pane, from_sheet)) = selection_source
            && extract_chat_selection_with_window(
                self,
                &pane,
                true,
                window,
                cx,
                move |this, selected, window, cx| {
                    if from_sheet {
                        this.close_subagent_sheet(true, false, cx);
                    }
                    this.open_side_chat_with_optional_quote(Some(selected.to_string()), window, cx);
                },
            )
        {
            return;
        }

        self.open_side_chat_with_optional_quote(None, Some(window), cx);
    }

    pub(super) fn open_side_chat_with_optional_quote(
        &mut self,
        quote: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.has_active_chat_surface() {
            return;
        }
        let Some(parent_chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let normalized_quote = quote.filter(|text| !text.trim().is_empty());

        let active_side_id = self
            .store
            .read(cx)
            .right_panel_state(&parent_chat_id)
            .active_side_chat_id()
            .cloned();

        if let Some(side_id) = active_side_id {
            self.store.update(cx, |s, cx| {
                s.set_right_panel_open(&parent_chat_id, true, cx)
            });

            if self.right_sidebar.update(cx, |p, cx| {
                p.queue_quote_or_focus_for_side_chat(side_id, normalized_quote, window, cx)
            }) {
                let msg = tr!(cx, "side_chat.quoted_to_input");
                self.overlays.toast_ok(msg, None, cx);
            }

            return;
        }

        if let Some(pending) = self.pending_side_chat_creates.get_mut(&parent_chat_id) {
            if let Some(text) = normalized_quote {
                pending.push(text);
            }
            return;
        }

        self.pending_side_chat_creates.insert(
            parent_chat_id.clone(),
            normalized_quote.into_iter().collect(),
        );
        let (ok_parent, err_parent) = (parent_chat_id.clone(), parent_chat_id.clone());

        self.spawn_create_side_chat(
            parent_chat_id,
            self.window_handle,
            move |this, entry, window, cx| {
                let quotes = this
                    .pending_side_chat_creates
                    .remove(&ok_parent)
                    .unwrap_or_default();

                if this.active_chat_id.as_ref() != Some(&ok_parent)
                    || !this.has_active_chat_surface()
                {
                    return;
                }

                let mut quoted_any = false;

                let items: Vec<Option<String>> = if quotes.is_empty() {
                    vec![None]
                } else {
                    quotes.into_iter().map(Some).collect()
                };

                for text in items {
                    let has_quote = text.is_some();

                    let quoted = this.right_sidebar.update(cx, |p, cx| {
                        p.queue_quote_or_focus_for_side_chat(
                            entry.chat_id.clone(),
                            text,
                            Some(window),
                            cx,
                        )
                    });
                    quoted_any |= has_quote && quoted;
                }

                if quoted_any {
                    let msg = tr!(cx, "side_chat.quoted_to_input");
                    this.overlays.toast_ok(msg, None, cx);
                }
            },
            move |this, _| {
                this.pending_side_chat_creates.remove(&err_parent);
            },
            cx,
        );
    }

    /// Toggles the composer model/options picker popover when available for the active chat.
    pub fn toggle_active_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        self.unmaximize_right_panel(&chat_id, cx);
        self.composer
            .update(cx, |c, cx| _ = c.toggle_model_picker(window, cx));
    }

    /// Cancels the active side or main chat turn (or pending trust check) when running.
    pub fn cancel_active_turn_if_running(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return false;
        }

        if let Some((host_id, chat_id)) = self.active_remote_chat_key() {
            if self.composer.read(cx).is_running() {
                self.run_remote_chat_command(host_id, RemoteCommand::TurnCancel { chat_id }, cx);
                return true;
            }
            return false;
        }

        let focus_in_right =
            window.is_some_and(|win| self.right_sidebar.read(cx).contains_focused(win, cx));
        let active_side_id = self.right_sidebar.read(cx).active_side_chat_id().cloned();
        let active_side_can_cancel = self.right_sidebar.read(cx).active_side_chat_can_cancel(cx);

        let main_can_cancel =
            self.active_chat_id.as_ref().is_some_and(|chat_id| {
                self.chat_states
                    .get(chat_id)
                    .is_some_and(|s| s.pending_trust_check.is_some())
                    || self.composer.read(cx).is_running()
                    || self.last_slice.active_chat.as_ref().is_some_and(|c| {
                        &c.chat_id == chat_id && !c.hibernated && c.phase.can_cancel()
                    })
            });

        let Some(target) = plan_cancel_turn_target(
            self.right_panel.open,
            self.right_panel.maximized,
            focus_in_right,
            active_side_id.as_ref(),
            active_side_can_cancel,
            self.active_chat_id.as_ref(),
            main_can_cancel,
        ) else {
            return false;
        };

        match target {
            CancelTurnTarget::SideChat(side_id) => self
                .right_sidebar
                .update(cx, |p, cx| p.stop_side_chat(&side_id, cx)),
            CancelTurnTarget::MainChat(chat_id) => {
                if !self.cancel_pending_trust_check(&chat_id, cx) {
                    cancel_turn(&self.store, &self.overlays, chat_id, cx);
                }
                true
            }
        }
    }

    pub(crate) fn handle_global_escape_stop(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return false;
        }
        if let Some(pane) = self.active_chat_pane()
            && pane.read(cx).is_find_open()
        {
            pane.update(cx, |p, cx| p.close_find(cx));
            return true;
        }
        if self
            .composer
            .update(cx, |c, cx| c.dismiss_transient_ui(Some(window), cx))
        {
            return true;
        }

        is_escape_bound_to_stop_generation(cx)
            && self.cancel_active_turn_if_running(Some(window), cx)
    }

    pub(super) fn should_focus_composer(&self, allow_when_find_open: bool, cx: &App) -> bool {
        let blocked_by_find = !allow_when_find_open
            && self
                .active_chat_pane()
                .is_some_and(|pane| pane.read(cx).is_find_open());

        self.has_active_chat_surface()
            && self.active_chat_id.is_some()
            && !self.right_panel.maximized
            && !blocked_by_find
            && self.active_subagent_sheet().is_none()
            && !self.trust_modal_open
            && !self.overlays.read(cx).has_blocking_modal()
    }

    pub(crate) fn focus_active_side_input_if_maximized(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.right_panel.open || !self.right_panel.maximized || !self.has_active_chat_surface()
        {
            return false;
        }
        self.right_sidebar
            .update(cx, |p, cx| p.focus_active_side_input(window, cx))
    }

    pub(crate) fn can_focus_composer_on_interaction(&self, cx: &App) -> bool {
        self.should_focus_composer(true, cx)
    }

    pub(super) fn schedule_focus_composer(&self, cx: &mut Context<Self>) {
        self.schedule_focus_composer_inner(false, cx);
    }

    pub(crate) fn schedule_focus_composer_on_interaction(&self, cx: &mut Context<Self>) {
        self.schedule_focus_composer_inner(true, cx);
    }

    fn schedule_focus_composer_inner(&self, allow_when_find_open: bool, cx: &mut Context<Self>) {
        self.defer_focus_when(
            move |view, cx| {
                view.should_focus_composer(allow_when_find_open, cx)
                    .then(|| view.composer.read(cx).input_focus_handle(cx))
            },
            |_, _| true,
            cx,
        );
    }

    pub(crate) fn has_pending_trust_modal(&self) -> bool {
        self.trust_modal_open
    }

    pub(crate) fn handle_question_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_escape = event.keystroke.key == "escape";

        if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            if is_escape && !sheet.clone().update(cx, |s, cx| s.close_find_if_open(cx)) {
                self.close_subagent_sheet(true, true, cx);
            }
            return is_escape;
        }
        if self.background_task_sheet.is_some() {
            if is_escape {
                self.background_task_sheet = None;
                cx.notify();
            }
            return is_escape;
        }
        if self.right_panel.open
            && is_escape
            && self
                .right_sidebar
                .update(cx, |p, cx| p.handle_escape_if_focused(window, cx))
        {
            return true;
        }

        self.composer
            .update(cx, |c, cx| c.handle_question_key_down(event, window, cx))
    }

    pub fn load_rewound_draft_for_chat(
        &mut self,
        chat_id: &ChatId,
        is_side_chat: bool,
        draft: &RewoundPromptDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_side_chat
            && self
                .right_sidebar
                .update(cx, |p, cx| p.load_rewound_draft(chat_id, draft, window, cx))
        {
            return;
        }

        self.composer
            .update(cx, |c, cx| c.load_rewound_draft(draft, window, cx));
        let handle = self.composer_focus_handle(cx);
        window.focus(&handle, cx);
    }
}
