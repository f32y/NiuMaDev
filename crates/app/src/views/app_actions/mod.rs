//! Unified GPUI business action executor facade bridging pure `nmd_app_core::actions` plans
//! to `AppState`, `ShellOverlayState`, and `WorkspaceView`.

pub(crate) use self::confirm_bridge::{confirm_kind_copy, map_confirm_tone};
pub(crate) use self::interactions::{
    cancel_turn, copy_text_with_toast, dispatch_prompt_response, handle_common_chat_view_event,
    handle_invalid_url, open_target, reopen_async_question,
};
pub(crate) use self::prompt_submit::{
    PromptPayload, rollback_optimistic_and_plan_failure, spawn_workspace_trust_prep,
};
pub(crate) use self::tab_lifecycle::{LifecycleDispatch, TabCloseDispatch};
pub(crate) use self::toast_bridge::{
    emit_err_toast, emit_err_toast_async, emit_ok_toast, emit_toast, emit_toast_async,
    resolve_toast_title, runtime_err_toast_handler,
};

mod confirm_bridge;
mod interactions;
mod prompt_submit;
mod tab_lifecycle;
mod toast_bridge;

use gpui::{Entity, WeakEntity};

use super::ShellOverlayState;
use super::workspace_view::WorkspaceView;
use crate::app_state::AppState;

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
}
