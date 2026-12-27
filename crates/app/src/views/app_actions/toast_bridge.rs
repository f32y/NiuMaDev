//! Translates pure `ToastSpec` values into localized GPUI `ToastQueue` notifications.

use std::fmt::Display;

use gpui::{App, AsyncApp, Entity, SharedString, WeakEntity};
use nmd_app_core::{ToastMessage, ToastSpec, ToastToneSpec};
use nmd_i18n::{tr, translate_in_app};
use nmd_ui::ToastTone;

use crate::views::ShellOverlayState;

fn map_toast_tone(tone: ToastToneSpec) -> ToastTone {
    match tone {
        ToastToneSpec::Success => ToastTone::Success,
        ToastToneSpec::Info => ToastTone::Info,
        ToastToneSpec::Warning => ToastTone::Warning,
        ToastToneSpec::Error => ToastTone::Error,
    }
}

fn static_message_key(message: &ToastMessage) -> Option<&'static str> {
    Some(match message {
        ToastMessage::DeleteFailed => "chat.delete_failed",
        ToastMessage::ArchiveFailed => "chat.archive_failed",
        ToastMessage::CloseFailed => "chat.close_failed",
        ToastMessage::RemoveWorkspaceFailed => "workspace.remove_failed",
        ToastMessage::RenameFailed => "chat.rename_failed",
        ToastMessage::PinFailed => "chat.pin_failed",
        ToastMessage::ReorderFailed => "workspace.reorder_failed",
        ToastMessage::CreateChatFailed => "chat.create_failed",
        ToastMessage::CreateTerminalFailed => "terminal.create_failed",
        ToastMessage::ToggleDrawerFailed => "terminal.spawn_failed_toast",
        ToastMessage::NoProviderConfigured => "chat.no_provider_configured",
        ToastMessage::OpenQuestionFailed => "prompt.open_question_failed",
        ToastMessage::SubmitApprovalFailed => "prompt.submit_approval_failed",
        ToastMessage::SubmitQuestionFailed => "prompt.submit_question_failed",
        ToastMessage::RespondUrlFailed => "prompt.respond_url_failed",
        ToastMessage::StopTurnFailed => "chat.stop_failed",
        ToastMessage::SendMessageFailed => "chat.send_failed",
        ToastMessage::SideChatSendFailed => "side_chat.send_failed",
        ToastMessage::SideChatCreateFailed => "side_chat.create_failed",
        ToastMessage::SideChatPromoteFailed => "side_chat.promote_failed",
        ToastMessage::LoadChatFailed => "chat.load_failed",
        ToastMessage::SwitchProviderFailed => "chat.switch_provider_failed",
        ToastMessage::RewindFailed => "chat.rewind_failed",
        ToastMessage::RewindProviderNotFound => "chat.rewind_provider_not_found",
        ToastMessage::QueueUpdateFailed => "composer.queue_update_failed",
        ToastMessage::QueueSaveFailed => "composer.queue_save_failed",
        ToastMessage::QueueSteerFailed => "composer.queue_steer_failed",
        ToastMessage::QueueResumeFailed => "composer.queue_resume_failed",
        ToastMessage::OptionUpdateFailed => "composer.option_update_failed",
        ToastMessage::ModeSwitchFailed => "composer.mode_switch_failed",
        ToastMessage::ActivateWorkspaceFailed => "workspace.activate_failed",
        ToastMessage::ForkFailed => "composer.fork_failed",
        ToastMessage::ResetFailed => "composer.reset_failed",
        ToastMessage::PromoteTerminalFailed => "terminal.promote_failed",
        ToastMessage::ChatArchived => "chat.archived_toast",
        ToastMessage::ChatCopied => "chat.copied",
        ToastMessage::ChatQuotedToInput => "chat.quoted_to_input",
        ToastMessage::SideChatQuotedToInput => "side_chat.quoted_to_input",
        ToastMessage::WorkspaceActivated => "workspace.activated",
        ToastMessage::WorkspaceAdded => "workspace.added_toast",
        ToastMessage::WorkspaceInvalid => "workspace.invalid_toast",
        ToastMessage::WorkspacePathCopied => "workspace.path_copied",
        ToastMessage::BotCreated => "bot.created_toast",
        ToastMessage::BotUpdated => "bot.updated_toast",
        ToastMessage::BotDeleted => "bot.deleted_toast",
        ToastMessage::BotSaveFailed => "bot.save_failed",
        ToastMessage::BotProviderRequired => "bot.provider_required",
        ToastMessage::AuthReconnected => "auth_required.reconnected_toast",
        ToastMessage::AuthReconnectFailed => "auth_required.reconnect_failed",
        ToastMessage::CommandCopied => "auth_required.command_copied",
        ToastMessage::ReferenceExists => "chat.reference_exists",
        ToastMessage::ReferenceNotFound => "chat.reference_not_found",
        ToastMessage::AddedReference { .. }
        | ToastMessage::HibernatedAllTabs { .. }
        | ToastMessage::ClosedAllTabs { .. }
        | ToastMessage::ForkedTurn { .. }
        | ToastMessage::Custom { .. } => return None,
    })
}

pub(crate) fn resolve_toast_title(message: &ToastMessage, cx: &App) -> SharedString {
    if let Some(key) = static_message_key(message) {
        return translate_in_app(cx, key);
    }

    match message {
        ToastMessage::AddedReference { path } => tr!(cx, "chat.added_reference", path = path),
        ToastMessage::HibernatedAllTabs { count } => {
            tr!(cx, "workspace.hibernated_all_toast", count = *count)
        }
        ToastMessage::ClosedAllTabs { count } => {
            tr!(cx, "workspace.closed_all_toast", count = *count)
        }
        ToastMessage::ForkedTurn { turn } => tr!(cx, "chat.forked_toast", turn = *turn),
        ToastMessage::Custom { title } => SharedString::from(title.clone()),
        _ => unreachable!("static_message_key handled all remaining ToastMessage variants"),
    }
}

pub(crate) fn emit_toast(overlays: &Entity<ShellOverlayState>, spec: ToastSpec, cx: &mut App) {
    let tone = map_toast_tone(spec.tone);
    let title = resolve_toast_title(&spec.message, cx);
    let detail = spec.detail.map(SharedString::from);

    overlays.update(cx, |o, cx| {
        o.push_toast(tone, title, detail, cx);
    });
}

pub(crate) fn emit_toast_async(
    overlays: &WeakEntity<ShellOverlayState>,
    spec: ToastSpec,
    cx: &mut AsyncApp,
) {
    let _ = overlays.update(cx, |o, cx| {
        let tone = map_toast_tone(spec.tone);
        let title = resolve_toast_title(&spec.message, cx);
        let detail = spec.detail.map(SharedString::from);
        o.push_toast(tone, title, detail, cx);
    });
}

pub(crate) fn emit_ok_toast(
    overlays: &Entity<ShellOverlayState>,
    message: ToastMessage,
    cx: &mut App,
) {
    emit_toast(overlays, ToastSpec::ok(message), cx);
}

pub(crate) fn emit_err_toast(
    overlays: &Entity<ShellOverlayState>,
    message: ToastMessage,
    detail: impl Display,
    cx: &mut App,
) {
    emit_toast(
        overlays,
        ToastSpec::err(message, Some(detail.to_string())),
        cx,
    );
}

pub(crate) fn emit_err_toast_async(
    overlays: &WeakEntity<ShellOverlayState>,
    message: ToastMessage,
    detail: impl Display,
    cx: &mut AsyncApp,
) {
    emit_toast_async(
        overlays,
        ToastSpec::err(message, Some(detail.to_string())),
        cx,
    );
}

pub(crate) fn runtime_err_toast_handler<T>(
    overlays: &Entity<ShellOverlayState>,
    message: ToastMessage,
) -> impl FnOnce(Result<T, String>, &mut AsyncApp) + 'static + use<T> {
    let weak = overlays.downgrade();

    move |result, async_cx| {
        if let Err(err) = result {
            emit_err_toast_async(&weak, message, err, async_cx);
        }
    }
}
