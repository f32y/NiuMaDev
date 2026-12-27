//! Shared inline rename controller and rename persistence helpers reused by `TopbarView`
//! and `SidebarView`.

use std::rc::Rc;

use gpui::{App, AppContext, Context, Entity, Focusable, SharedString, Subscription, Window};
use nmd_app_core::ToastMessage;
use nmd_base::id::{ChatId, TerminalId, WorkspaceId};
use nmd_ui::{TextInputEvent, TextInputView};

use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::app_actions::toast_bridge::emit_err_toast;

/// Reusable inline rename controller managing target selection, `TextInputView` focus,
/// and submit/escape/blur subscriptions.
pub(crate) struct InlineRenameController<T> {
    target: Option<T>,
    input: Entity<TextInputView>,
}

impl<T: PartialEq> InlineRenameController<T> {
    pub(crate) fn new<V: 'static>(
        initial_placeholder: SharedString,
        window: &mut Window,
        cx: &mut Context<V>,
        on_submit: impl Fn(&mut V, String, &Window, &mut Context<V>) + 'static,
        on_cancel: impl Fn(&mut V, &Window, &mut Context<V>) + 'static,
    ) -> (Self, [Subscription; 2]) {
        let input = cx.new(|cx| {
            TextInputView::new(cx)
                .inline()
                .placeholder(initial_placeholder)
        });
        let focus = input.read(cx).focus_handle(cx);
        let on_cancel = Rc::new(on_cancel);
        let on_cancel_blur = Rc::clone(&on_cancel);

        let input_sub =
            cx.subscribe_in(
                &input,
                window,
                move |this, input, event, window, cx| match event {
                    TextInputEvent::Submit(_) => {
                        let value = input.read(cx).text().to_string();
                        on_submit(this, value, window, cx);
                    }
                    TextInputEvent::Escape => {
                        on_cancel(this, window, cx);
                    }
                    TextInputEvent::Changed(_) => {}
                },
            );

        let blur_sub = cx.on_blur(&focus, window, move |this, window, cx| {
            on_cancel_blur(this, window, cx);
        });

        (
            Self {
                target: None,
                input,
            },
            [input_sub, blur_sub],
        )
    }

    pub(crate) fn begin(
        &mut self,
        target: T,
        current_title: &str,
        placeholder: Option<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.target = Some(target);
        let value = current_title.to_string();

        self.input.update(cx, |input, cx| {
            if let Some(placeholder) = placeholder {
                input.set_placeholder(placeholder, cx);
            }

            input.set_text(value, window, cx);
            input.select_all_text(window, cx);
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        });
    }

    /// Takes the active rename target and reports whether the rename input held focus.
    pub(crate) fn take_target(&mut self, window: &Window, cx: &App) -> Option<(T, bool)> {
        let target = self.target.take()?;
        let was_focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        Some((target, was_focused))
    }

    /// Cancels an active rename and returns `Some(was_focused)` when a target was cleared.
    pub(crate) fn cancel(&mut self, window: &Window, cx: &App) -> Option<bool> {
        self.target.take()?;
        Some(self.input.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(crate) fn clear_if(&mut self, should_clear: impl FnOnce(&T) -> bool) -> bool {
        if self.target.as_ref().is_some_and(should_clear) {
            self.target = None;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn target(&self) -> Option<&T> {
        self.target.as_ref()
    }

    pub(crate) fn is_editing_target(&self, candidate: &T) -> bool {
        self.target.as_ref() == Some(candidate)
    }

    pub(crate) fn is_editing(&self) -> bool {
        self.target.is_some()
    }

    pub(crate) fn input(&self) -> &Entity<TextInputView> {
        &self.input
    }
}

/// Applies a trimmed custom chat title (or restores automatic titles when empty) and reports errors.
pub(crate) fn apply_chat_rename(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    value: &str,
    cx: &mut App,
) {
    let trimmed = value.trim();
    let raw = (!trimmed.is_empty()).then_some(trimmed);

    if let Err(err) = store.update(cx, |store, cx| store.rename_chat(chat_id, raw, cx)) {
        emit_err_toast(overlays, ToastMessage::RenameFailed, err, cx);
    }
}

/// Applies a trimmed custom terminal title (or restores automatic OSC titles when empty)
/// and reports errors.
pub(crate) fn apply_terminal_rename(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    terminal_id: &TerminalId,
    value: &str,
    cx: &mut App,
) {
    let trimmed = value.trim();
    let raw = (!trimmed.is_empty()).then_some(trimmed);

    if let Err(err) = store.update(cx, |store, cx| store.rename_terminal(terminal_id, raw, cx)) {
        emit_err_toast(overlays, ToastMessage::RenameFailed, err, cx);
    }
}

/// Applies a non-empty workspace display name update and reports errors.
pub(crate) fn apply_workspace_rename(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    workspace_id: &WorkspaceId,
    value: &str,
    cx: &mut App,
) {
    let trimmed = value.trim();

    if trimmed.is_empty() {
        return;
    }

    let existing = store
        .read(cx)
        .workspaces()
        .iter()
        .find(|ws| &ws.id == workspace_id)
        .cloned();

    if let Some(mut workspace) = existing {
        workspace.name = trimmed.to_string();

        if let Err(err) = store.update(cx, |store, cx| store.update_workspace(workspace, cx)) {
            emit_err_toast(overlays, ToastMessage::RenameFailed, err, cx);
        }
    }
}
