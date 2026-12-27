//! Shared transcript, prompt-card, link/path, and cancellation executors across desktop surfaces.

use gpui::{App, AsyncApp, ClipboardItem, Entity};
use nmd_app_core::{
    ArtifactProceedPlan, InteractionSurface, OpenTargetPlan, ToastMessage, ToastSpec,
    plan_artifact_proceed, plan_invalid_url, plan_open_target,
};
use nmd_base::id::{BotId, ChatId};
use nmd_chat_ui::ChatViewEvent;
use nmd_protocol::chat::ArtifactStatus;

use crate::app_state::AppState;
use crate::utils::local_path_to_native_path_buf;
use crate::views::ShellOverlayState;
use crate::views::app_actions::toast_bridge::{
    emit_err_toast_async, emit_toast, runtime_err_toast_handler,
};
use crate::views::settings_helpers::OverlayToastExt;
use crate::views::workspace_view::chat_session_host::{
    PromptResponsePayload, reopen_async_question_in_runtime,
};

/// Handles transcript events shared verbatim by main and side chat hosts.
/// Returns `true` when `event` was handled.
pub(crate) fn handle_common_chat_view_event(
    overlays: &Entity<ShellOverlayState>,
    event: &ChatViewEvent,
    chat_cwd: Option<&str>,
    workspace_root: Option<&str>,
    cx: &mut App,
) -> bool {
    match event {
        ChatViewEvent::CopyText(text) => {
            copy_text_with_toast(overlays, text.as_ref(), ToastMessage::ChatCopied, None, cx);
        }
        ChatViewEvent::OpenUrl(raw) | ChatViewEvent::OpenFile(raw) => {
            open_target(raw.as_ref(), false, chat_cwd, workspace_root, cx);
        }
        ChatViewEvent::RevealFile(raw) => {
            open_target(raw.as_ref(), true, chat_cwd, workspace_root, cx);
        }
        ChatViewEvent::OpenArtifact { path, .. } => {
            if let Some(raw) = path {
                open_target(raw.as_ref(), false, chat_cwd, workspace_root, cx);
            }
        }
        ChatViewEvent::OpenImageLightbox(req) => {
            overlays.update(cx, |o, cx| o.open_image_lightbox(req.clone(), cx));
        }
        ChatViewEvent::ImageActionNotice(notice) => {
            overlays.toast_image_action(notice, cx);
        }
        ChatViewEvent::OpenMermaidLightbox(req) => {
            overlays.update(cx, |o, cx| o.open_mermaid_lightbox(req.clone(), cx));
        }
        _ => return false,
    }

    true
}

/// Resolves and opens a URL, `file://` URI, or local path (absolute or relative) without
/// performing any main-thread filesystem probes.
pub(crate) fn open_target(
    raw: &str,
    reveal: bool,
    chat_cwd: Option<&str>,
    workspace_root: Option<&str>,
    cx: &mut App,
) {
    let Some(plan) = plan_open_target(raw, reveal, chat_cwd, workspace_root) else {
        return;
    };

    match plan {
        OpenTargetPlan::ExternalUrl(url) => cx.open_url(&url),
        OpenTargetPlan::LocalPath { path, reveal: true } => {
            cx.reveal_path(&local_path_to_native_path_buf(&path));
        }
        OpenTargetPlan::LocalPath {
            path,
            reveal: false,
        } => {
            cx.open_with_system(&local_path_to_native_path_buf(&path));
        }
    }
}

/// Copies `text` to the system clipboard and emits a localized success toast.
pub(crate) fn copy_text_with_toast(
    overlays: &Entity<ShellOverlayState>,
    text: impl Into<String>,
    message: ToastMessage,
    detail: Option<String>,
    cx: &mut App,
) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));

    let mut spec = ToastSpec::ok(message);
    spec.detail = detail;
    emit_toast(overlays, spec, cx);
}

/// Emits a uniform warning toast for blocked or malformed prompt-card URLs.
pub(crate) fn handle_invalid_url(
    overlays: &Entity<ShellOverlayState>,
    surface: InteractionSurface,
    title: impl Into<String>,
    detail: impl Into<String>,
    cx: &mut App,
) {
    emit_toast(
        overlays,
        plan_invalid_url(surface, title.into(), detail.into()),
        cx,
    );
}

/// Cancels an active turn in the runtime and reports failures with a localized error toast.
pub(crate) fn cancel_turn(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: ChatId,
    cx: &mut App,
) {
    let runtime = store.read(cx).runtime().clone();
    runtime.cancel_turn(
        chat_id,
        cx,
        runtime_err_toast_handler(overlays, ToastMessage::StopTurnFailed),
    );
}

/// Reopens an async question card and reports failures with a localized error toast.
pub(crate) fn reopen_async_question(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: ChatId,
    message_id: &str,
    cx: &mut App,
    on_ok: impl FnOnce(String, &mut AsyncApp) + 'static,
) {
    let overlays_weak = overlays.downgrade();

    reopen_async_question_in_runtime(store, chat_id, message_id, cx, move |result, async_cx| {
        match result {
            Ok(request_id) => on_ok(request_id, async_cx),
            Err(err) => emit_err_toast_async(
                &overlays_weak,
                ToastMessage::OpenQuestionFailed,
                err,
                async_cx,
            ),
        }
    });
}

/// Dispatches a permission, question, or URL elicitation response with uniform error cleanup
/// and localized error toast reporting.
pub(crate) fn dispatch_prompt_response(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: ChatId,
    request_id: String,
    payload: PromptResponsePayload,
    cx: &mut App,
    on_done: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
) {
    let kind = payload.kind();
    let bridge = store.read(cx).runtime().clone();
    let overlays_weak = overlays.downgrade();

    payload.dispatch_in_runtime(&bridge, chat_id, request_id, cx, move |result, async_cx| {
        if let Err(ref err) = result {
            emit_err_toast_async(&overlays_weak, kind.error_toast_message(), err, async_cx);
        }
        on_done(result, async_cx);
    });
}

/// Approves an artifact in the runtime and invokes `on_submit` with the follow-up prompt text.
pub(crate) fn execute_artifact_proceed(
    store: &Entity<AppState>,
    surface: InteractionSurface,
    chat_id: ChatId,
    artifact_id: &str,
    title: &str,
    cx: &mut App,
    on_submit: impl FnOnce(ChatId, String, &mut App),
) {
    if let ArtifactProceedPlan::ApproveAndSubmit {
        chat_id,
        artifact_id,
        prompt_text,
        ..
    } = plan_artifact_proceed(surface, chat_id, Some(artifact_id.to_string()), Some(title))
    {
        store.read(cx).runtime().set_artifact_status(
            &chat_id,
            &artifact_id,
            ArtifactStatus::Approved,
            cx,
        );

        on_submit(chat_id, prompt_text, cx);
    }
}

/// Opens a bot's home directory in the system file manager via `open_target`.
pub(crate) fn open_bot_home_dir(store: &Entity<AppState>, bot_id: &BotId, cx: &mut App) {
    let Some(dir) = store.read(cx).bot_home_dir(bot_id) else {
        return;
    };
    let raw = dir.to_string_lossy();
    open_target(raw.as_ref(), false, None, None, cx);
}
