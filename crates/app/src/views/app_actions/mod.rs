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

use gpui::{App, Context, Entity, WeakEntity};

use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::workspace_view::WorkspaceView;

enum WorkspaceTarget<'a, 'cx> {
    Detached {
        workspace: Option<Entity<WorkspaceView>>,
        cx: &'a mut App,
    },
    Active {
        workspace: &'a mut WorkspaceView,
        cx: &'a mut Context<'cx, WorkspaceView>,
    },
}

impl WorkspaceTarget<'_, '_> {
    fn app(&self) -> &App {
        match self {
            Self::Detached { cx, .. } => cx,
            Self::Active { cx, .. } => cx,
        }
    }

    fn app_mut(&mut self) -> &mut App {
        match self {
            Self::Detached { cx, .. } => cx,
            Self::Active { cx, .. } => cx,
        }
    }

    fn weak_workspace(&self) -> Option<WeakEntity<WorkspaceView>> {
        match self {
            Self::Detached { workspace, .. } => workspace.as_ref().map(Entity::downgrade),
            Self::Active { cx, .. } => Some(cx.weak_entity()),
        }
    }

    fn read_workspace<R>(&self, f: impl FnOnce(&WorkspaceView, &App) -> R) -> Option<R> {
        match self {
            Self::Detached { workspace, cx } => workspace.as_ref().map(|ws| f(ws.read(cx), cx)),
            Self::Active { workspace, cx } => Some(f(workspace, cx)),
        }
    }

    fn update_workspace<R>(
        &mut self,
        f: impl FnOnce(&mut WorkspaceView, &mut Context<WorkspaceView>) -> R,
    ) -> Option<R> {
        match self {
            Self::Detached { workspace, cx } => workspace.as_ref().map(|ws| ws.update(*cx, f)),
            Self::Active { workspace, cx } => Some(f(workspace, cx)),
        }
    }
}

/// Unified facade for dispatching desktop UI business actions.
///
/// External surfaces construct `AppActions` via [`Self::new`] / [`Self::with_workspace`] /
/// [`Self::with_weak_workspace`]. Code running inside an active `WorkspaceView` update must use
/// [`Self::in_workspace`] (via `WorkspaceView::actions(cx)`) so synchronous workspace hooks run
/// directly against `(&mut WorkspaceView, &mut Context<WorkspaceView>)` without re-entrantly
/// leasing `WorkspaceView` in GPUI.
pub(crate) struct AppActions<'a, 'cx> {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    target: WorkspaceTarget<'a, 'cx>,
}

impl<'a> AppActions<'a, 'static> {
    pub(crate) fn new(
        store: &Entity<AppState>,
        overlays: &Entity<ShellOverlayState>,
        cx: &'a mut App,
    ) -> Self {
        Self {
            store: store.clone(),
            overlays: overlays.clone(),
            target: WorkspaceTarget::Detached {
                workspace: None,
                cx,
            },
        }
    }

    pub(crate) fn with_workspace(
        store: &Entity<AppState>,
        overlays: &Entity<ShellOverlayState>,
        workspace: &Entity<WorkspaceView>,
        cx: &'a mut App,
    ) -> Self {
        Self {
            store: store.clone(),
            overlays: overlays.clone(),
            target: WorkspaceTarget::Detached {
                workspace: Some(workspace.clone()),
                cx,
            },
        }
    }

    pub(crate) fn with_weak_workspace(
        store: &Entity<AppState>,
        overlays: &Entity<ShellOverlayState>,
        workspace: &WeakEntity<WorkspaceView>,
        cx: &'a mut App,
    ) -> Self {
        Self {
            store: store.clone(),
            overlays: overlays.clone(),
            target: WorkspaceTarget::Detached {
                workspace: workspace.upgrade(),
                cx,
            },
        }
    }

    pub(crate) fn with_optional_weak_workspace(
        store: &Entity<AppState>,
        overlays: &Entity<ShellOverlayState>,
        workspace: Option<&WeakEntity<WorkspaceView>>,
        cx: &'a mut App,
    ) -> Self {
        Self {
            store: store.clone(),
            overlays: overlays.clone(),
            target: WorkspaceTarget::Detached {
                workspace: workspace.and_then(WeakEntity::upgrade),
                cx,
            },
        }
    }
}

impl<'a, 'cx> AppActions<'a, 'cx> {
    pub(crate) fn in_workspace(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        workspace: &'a mut WorkspaceView,
        cx: &'a mut Context<'cx, WorkspaceView>,
    ) -> Self {
        Self {
            store,
            overlays,
            target: WorkspaceTarget::Active { workspace, cx },
        }
    }
}
