//! Unified GPUI business action executor facade bridging pure `nmd_app_core::actions` plans
//! to `AppState`, `ShellOverlayState`, and `WorkspaceView`.

pub(crate) use self::chat_export::{copy_chat_markdown, export_chat_markdown};
pub(crate) use self::confirm_bridge::{confirm_kind_copy, map_confirm_tone};
pub(crate) use self::inline_rename::{
    InlineRenameController, apply_chat_rename, apply_terminal_rename, apply_workspace_rename,
};
pub(crate) use self::interactions::{
    cancel_turn, copy_text_with_toast, dispatch_prompt_response, execute_artifact_proceed,
    handle_common_chat_view_event, handle_invalid_url, open_bot_home_dir, open_target,
    reopen_async_question,
};
pub(crate) use self::prompt_submit::{
    PendingTrustCheck, PreparedPromptSubmit, PromptPayload, iter_prompt_batch,
    prepare_prompt_submit, push_optimistic_user_message, spawn_workspace_trust_prep,
    submit_prompt_to_runtime,
};
pub(crate) use self::tab_lifecycle::{LifecycleDispatch, TabCloseDispatch};
pub(crate) use self::toast_bridge::{
    emit_err_toast, emit_err_toast_async, emit_ok_toast, emit_toast, emit_toast_async,
    runtime_err_toast_handler,
};

mod chat_export;
mod confirm_bridge;
mod inline_rename;
mod interactions;
mod prompt_submit;
mod tab_lifecycle;
mod toast_bridge;

use gpui::{Entity, WeakEntity};

use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::workspace_view::WorkspaceView;

/// Lightweight borrowed facade for dispatching desktop UI business actions.
pub(crate) struct AppActions<'a> {
    pub(super) store: &'a Entity<AppState>,
    pub(super) overlays: &'a Entity<ShellOverlayState>,
    pub(super) workspace: Option<Entity<WorkspaceView>>,
}

impl<'a> AppActions<'a> {
    pub(crate) fn new(
        store: &'a Entity<AppState>,
        overlays: &'a Entity<ShellOverlayState>,
    ) -> Self {
        Self {
            store,
            overlays,
            workspace: None,
        }
    }

    pub(crate) fn with_workspace(
        store: &'a Entity<AppState>,
        overlays: &'a Entity<ShellOverlayState>,
        workspace: &Entity<WorkspaceView>,
    ) -> Self {
        Self {
            store,
            overlays,
            workspace: Some(workspace.clone()),
        }
    }

    pub(crate) fn with_weak_workspace(
        store: &'a Entity<AppState>,
        overlays: &'a Entity<ShellOverlayState>,
        workspace: &WeakEntity<WorkspaceView>,
    ) -> Self {
        Self {
            store,
            overlays,
            workspace: workspace.upgrade(),
        }
    }

    pub(crate) fn with_optional_weak_workspace(
        store: &'a Entity<AppState>,
        overlays: &'a Entity<ShellOverlayState>,
        workspace: Option<&WeakEntity<WorkspaceView>>,
    ) -> Self {
        Self {
            store,
            overlays,
            workspace: workspace.and_then(WeakEntity::upgrade),
        }
    }
}
