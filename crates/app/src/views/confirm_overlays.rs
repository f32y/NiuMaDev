//! Confirmation dialogs (14 destructive/workflow confirmation flows) and specialized
//! workspace-removal and `RewindScope` modals rendered inside `ShellOverlayHostView`.

use std::fmt::Display;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    OperatingSystem, ParentElement, SharedString, Styled, Window, div, px,
};
use nmd_app_core::{ToastMessage, ToastSpec};
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::chat::{RewindChatOutcome, RewindScope};
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{
    ActiveTheme, Button, ChoiceCard, ConfirmDialog, ConfirmTone, Icon, IconName, ModalDialog,
    OVERLAY_PRIORITY_CONFIRM, Selectable, ToastTone, h_stack, v_stack,
};

use super::app_actions::{
    AppActions, confirm_kind_copy, emit_err_toast, emit_err_toast_async, emit_toast,
    emit_toast_async, map_confirm_tone, resolve_toast_title,
};
use super::cache_expiry::{format_cache_minutes_label, format_elapsed_cache_duration};
use super::overlay_host_view::ShellOverlayHostView;
use super::shell_overlays::{ConfirmTarget, ShellOverlayState};
use crate::app_runtime::AppRuntime;
use crate::app_state::{AppState, WorkspaceRemovalMode};

type ConfirmCallback = Box<dyn Fn(&mut Window, &mut App)>;

struct ConfirmSpec {
    id: &'static str,
    title: SharedString,
    message: SharedString,
    confirm_label: SharedString,
    tone: ConfirmTone,
    detail: Option<SharedString>,
    checkbox_label: Option<SharedString>,
    use_focus: bool,
    on_confirm: ConfirmCallback,
    on_cancel: Option<ConfirmCallback>,
}

impl ConfirmSpec {
    fn new(
        id: &'static str,
        title: SharedString,
        message: SharedString,
        confirm_label: SharedString,
        tone: ConfirmTone,
        on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id,
            title,
            message,
            confirm_label,
            tone,
            detail: None,
            checkbox_label: None,
            use_focus: true,
            on_confirm: Box::new(on_confirm),
            on_cancel: None,
        }
    }

    fn detail(mut self, detail: Option<SharedString>) -> Self {
        self.detail = detail;
        self
    }

    fn checkbox(mut self, label: SharedString) -> Self {
        self.checkbox_label = Some(label);
        self
    }

    fn dont_ask_again(self, enabled: bool, cx: &App) -> Self {
        if enabled {
            self.checkbox(tr!(cx, "confirm.dont_ask_again"))
        } else {
            self
        }
    }

    fn without_focus(mut self) -> Self {
        self.use_focus = false;
        self
    }

    fn on_cancel(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_cancel = Some(Box::new(handler));
        self
    }
}

impl ShellOverlayHostView {
    fn render_confirm_spec(
        &self,
        spec: ConfirmSpec,
        is_open: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let overlays_cancel = self.overlays.clone();
        let on_confirm = spec.on_confirm;

        let mut confirm = ConfirmDialog::new(spec.id, spec.title, spec.message)
            .open(is_open)
            .confirm_label(spec.confirm_label)
            .cancel_label(tr!(cx, "common.cancel"))
            .tone(spec.tone)
            .on_confirm(move |window, cx| on_confirm(window, cx));

        if let Some(on_cancel) = spec.on_cancel {
            confirm = confirm.on_cancel(move |window, cx| on_cancel(window, cx));
        } else {
            confirm = confirm.on_cancel(move |_window, cx| {
                overlays_cancel.update(cx, |overlays, cx| overlays.dismiss_confirm(cx));
            });
        }

        if spec.use_focus {
            confirm = confirm.focus_handle(self.confirm_focus_handle.clone());
        }
        if let Some(detail) = spec.detail {
            confirm = confirm.detail(detail);
        }

        if let Some(label) = spec.checkbox_label {
            let checked = self.overlays.read(cx).confirm_dont_ask_again();
            let overlays_check = self.overlays.clone();

            confirm = confirm.checkbox(label, checked, move |&next, _window, cx| {
                overlays_check.update(cx, |overlays, cx| {
                    overlays.set_confirm_dont_ask_again(next, cx);
                });
            });
        }

        confirm.into_any_element()
    }

    pub(super) fn render_confirm_overlay(
        &self,
        target: ConfirmTarget,
        is_open: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let store = self.store.clone();
        let overlays = self.overlays.clone();

        let workspace_view = self.workspace_view.clone();

        let spec = match target {
            ConfirmTarget::TabClose(plan) => {
                let copy = confirm_kind_copy(&plan.kind, cx);
                let tone = map_confirm_tone(plan.tone);
                let allow_skip = plan.allow_dont_ask_again;
                let effect = plan.effect;
                let this_close = cx.entity().clone();

                ConfirmSpec::new(
                    copy.id,
                    copy.title,
                    copy.message,
                    copy.confirm_label,
                    tone,
                    move |_window, cx| {
                        let skip = allow_skip && overlays.read(cx).confirm_dont_ask_again();
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                        let actions =
                            AppActions::with_workspace(&store, &overlays, &workspace_view);

                        if let Some(quit_app) = actions.execute_tab_close(effect.clone(), skip, cx)
                        {
                            this_close.update(cx, |this, cx| {
                                this.emit_confirmed_window_close(quit_app, cx);
                            });
                        }
                    },
                )
                .dont_ask_again(allow_skip, cx)
            }
            ConfirmTarget::Lifecycle(plan) => {
                let copy = confirm_kind_copy(&plan.kind, cx);
                let tone = map_confirm_tone(plan.tone);
                let effect = plan.effect;

                ConfirmSpec::new(
                    copy.id,
                    copy.title,
                    copy.message,
                    copy.confirm_label,
                    tone,
                    move |window, cx| {
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));
                        AppActions::with_workspace(&store, &overlays, &workspace_view)
                            .execute_lifecycle(effect.clone(), Some(window), cx);
                    },
                )
            }
            ConfirmTarget::DeleteWorkspace { workspace_id, name } => {
                return render_delete_workspace_modal(
                    is_open,
                    workspace_id,
                    name,
                    Some(self.confirm_focus_handle.clone()),
                    store,
                    overlays,
                    cx,
                )
                .into_any_element();
            }
            ConfirmTarget::DeleteChat { chat_id, title } => ConfirmSpec::new(
                "confirm-delete-chat",
                tr!(cx, "confirm.delete_chat_title"),
                tr!(cx, "confirm.delete_chat_message", title = title),
                tr!(cx, "common.delete"),
                ConfirmTone::Danger,
                move |_window, cx| {
                    let res = store.update(cx, |s, cx| s.delete_chat(&chat_id, cx));
                    finish_confirm_result(&overlays, res, ToastMessage::DeleteFailed, cx);
                },
            ),
            ConfirmTarget::DeleteBot { bot_id, name } => ConfirmSpec::new(
                "confirm-delete-bot",
                tr!(cx, "bot.delete_title"),
                tr!(cx, "bot.delete_message", name = name),
                tr!(cx, "bot.delete_confirm"),
                ConfirmTone::Danger,
                move |_window, cx| {
                    let remove_home_dir = overlays.read(cx).confirm_dont_ask_again();
                    let runtime = store.read(cx).runtime().clone();
                    let target_bot_id = bot_id.clone();
                    let delete_fut = runtime.delete_bot(target_bot_id.clone(), remove_home_dir, cx);
                    let store_weak = store.downgrade();
                    let overlays_weak = overlays.downgrade();
                    overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                    cx.spawn(async move |cx| match delete_fut.await {
                        Ok(deleted_chat_ids) => {
                            let _ = store_weak.update(cx, |store, cx| {
                                store.remove_deleted_bot_state(
                                    &target_bot_id,
                                    &deleted_chat_ids,
                                    cx,
                                );
                            });

                            emit_toast_async(
                                &overlays_weak,
                                ToastSpec::ok(ToastMessage::BotDeleted),
                                cx,
                            );
                        }
                        Err(err) => {
                            emit_err_toast_async(
                                &overlays_weak,
                                ToastMessage::DeleteFailed,
                                err,
                                cx,
                            );
                        }
                    })
                    .detach();
                },
            )
            .checkbox(tr!(cx, "bot.delete_remove_home_checkbox")),
            ConfirmTarget::ForkTurn {
                chat_id,
                turn,
                preview,
                is_latest_turn,
            } => ConfirmSpec::new(
                "confirm-fork-turn",
                tr!(cx, "confirm.fork_turn_title", turn = turn),
                if is_latest_turn {
                    tr!(cx, "confirm.fork_turn_latest_message", turn = turn)
                } else {
                    tr!(cx, "confirm.fork_turn_truncated_message", turn = turn)
                },
                tr!(cx, "confirm.fork_confirm"),
                ConfirmTone::Neutral,
                move |window, cx| {
                    overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                    AppActions::with_workspace(&store, &overlays, &workspace_view).fork_chat_async(
                        chat_id.clone(),
                        Some(turn),
                        false,
                        true,
                        Some(window.window_handle()),
                        cx,
                    );
                },
            )
            .detail(preview),
            ConfirmTarget::RewindTurn {
                chat_id,
                turn,
                preview,
                capabilities,
            } => {
                let selected_scope = self.overlays.read(cx).rewind_scope();
                let workspace_focus = self.workspace_view.clone();
                let overlays_cancel = self.overlays.clone();

                let run_rewind = move |scope: RewindScope, window: &mut Window, cx: &mut App| {
                    overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                    let Some((bridge, workspace_id, provider, is_side_chat)) =
                        resolve_rewind_context(&store, &chat_id, cx)
                    else {
                        let detail = resolve_toast_title(&ToastMessage::RewindProviderNotFound, cx);

                        emit_toast(
                            &overlays,
                            ToastSpec::err(ToastMessage::RewindFailed, Some(detail.to_string())),
                            cx,
                        );

                        return;
                    };

                    let window_handle = window.window_handle();
                    let overlays_done = overlays.clone();
                    let workspace_done = workspace_focus.clone();
                    let target_chat = chat_id.clone();

                    bridge.rewind_chat(
                        chat_id.clone(),
                        workspace_id,
                        provider,
                        turn,
                        scope,
                        cx,
                        move |result, cx| match result {
                            Ok(outcome) => {
                                if let Some(draft) = outcome.restored_prompt.clone() {
                                    let _ = cx.update_window(window_handle, |_, window, cx| {
                                        workspace_done.update(cx, |workspace, cx| {
                                            workspace.load_rewound_draft_for_chat(
                                                &target_chat,
                                                is_side_chat,
                                                &draft,
                                                window,
                                                cx,
                                            );
                                        });
                                    });
                                }

                                overlays_done.update(cx, |o, cx| {
                                    let msg = format_rewind_success_toast(&outcome, cx);
                                    o.push_toast(ToastTone::Success, msg, None, cx);
                                });
                            }
                            Err(err) => {
                                cx.update(|cx| {
                                    emit_err_toast(
                                        &overlays_done,
                                        ToastMessage::RewindFailed,
                                        err,
                                        cx,
                                    );
                                });
                            }
                        },
                    );
                };

                if capabilities.conversation && capabilities.files {
                    return render_rewind_scope_modal(
                        is_open,
                        turn,
                        preview,
                        selected_scope,
                        self.overlays.clone(),
                        run_rewind,
                        overlays_cancel,
                        cx,
                    )
                    .into_any_element();
                }

                let scope = capabilities
                    .default_scope()
                    .unwrap_or(RewindScope::ConversationOnly);

                ConfirmSpec::new(
                    "confirm-rewind-turn",
                    tr!(cx, "confirm.rewind_turn_title", turn = turn),
                    tr!(
                        cx,
                        "confirm.rewind_turn_conversation_only_message",
                        turn = turn
                    ),
                    tr!(cx, "confirm.rewind_confirm"),
                    ConfirmTone::Danger,
                    move |window, cx| run_rewind(scope, window, cx),
                )
                .detail(preview)
            }
            ConfirmTarget::CacheExpiredSend {
                chat_id,
                text,
                attachments,
                references,
                steer,
                elapsed_ms,
                ttl_minutes,
            } => {
                let workspace_send = self.workspace_view.clone();
                let workspace_cancel = self.workspace_view.clone();
                let overlays_cancel = self.overlays.clone();
                let elapsed = format_elapsed_cache_duration(elapsed_ms, cx);
                let ttl = format_cache_minutes_label(ttl_minutes, cx);

                ConfirmSpec::new(
                    "confirm-cache-expired-send",
                    tr!(cx, "composer.cache_expired_confirm_title"),
                    tr!(cx, "composer.cache_expired_confirm_message"),
                    tr!(cx, "composer.cache_expired_confirm_send"),
                    ConfirmTone::Warning,
                    move |window, cx| {
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                        workspace_send.update(cx, |workspace, cx| {
                            workspace.submit_prompt_for_active_chat(
                                Some(&chat_id),
                                text.clone(),
                                attachments.clone(),
                                references.clone(),
                                steer,
                                Some(window),
                                cx,
                            );
                        });
                    },
                )
                .detail(Some(tr!(
                    cx,
                    "composer.cache_expired_confirm_detail",
                    elapsed = elapsed,
                    ttl = ttl
                )))
                .without_focus()
                .on_cancel(move |window, cx| {
                    overlays_cancel.update(cx, |o, cx| o.dismiss_confirm(cx));
                    let handle = workspace_cancel.read(cx).composer_focus_handle(cx);
                    window.focus(&handle, cx);
                })
            }
        };

        self.render_confirm_spec(spec, is_open, cx)
    }
}

fn finish_confirm_result<T, E: Display>(
    overlays: &Entity<ShellOverlayState>,
    result: Result<T, E>,
    err_message: ToastMessage,
    cx: &mut App,
) {
    overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

    if let Err(err) = result {
        emit_err_toast(overlays, err_message, err, cx);
    }
}

fn resolve_rewind_context(
    store: &Entity<AppState>,
    chat_id: &ChatId,
    cx: &App,
) -> Option<(AppRuntime, WorkspaceId, ProviderConfig, bool)> {
    let state = store.read(cx);
    let (workspace_id, provider_id, is_side_chat) = state.chat_workspace_and_provider(chat_id)?;
    let provider = state.provider_by_id(&provider_id)?.clone();

    Some((
        state.runtime().clone(),
        workspace_id,
        provider,
        is_side_chat,
    ))
}

fn format_rewind_success_toast(outcome: &RewindChatOutcome, cx: &App) -> SharedString {
    let turn = outcome.target_turn;
    let file_count = outcome.files_changed.as_ref().map(Vec::len);

    match outcome.scope {
        RewindScope::ConversationOnly => tr!(cx, "chat.rewound_conversation_toast", turn = turn),
        RewindScope::FilesOnly => match file_count {
            Some(count) if count > 0 => {
                tr!(
                    cx,
                    "chat.rewound_files_count_toast",
                    count = count,
                    turn = turn
                )
            }
            _ => tr!(cx, "chat.rewound_files_toast", turn = turn),
        },
        RewindScope::ConversationAndFiles => match file_count {
            Some(count) if count > 0 => {
                tr!(
                    cx,
                    "chat.rewound_both_files_toast",
                    turn = turn,
                    count = count
                )
            }
            _ => tr!(cx, "chat.rewound_both_toast", turn = turn),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn render_delete_workspace_modal(
    is_open: bool,
    workspace_id: WorkspaceId,
    name: String,
    focus_handle: Option<FocusHandle>,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    cx: &App,
) -> ModalDialog {
    let theme = cx.theme();
    let is_windows = cx.platform_info().os == OperatingSystem::Windows;

    let store_with_data = store.clone();
    let overlays_with_data = overlays.clone();
    let ws_with_data = workspace_id.clone();

    let delete_with_data_slot = div()
        .debug_selector(|| "confirm-ok:confirm-delete-workspace".to_string())
        .child(
            Button::new(
                ("confirm-delete-workspace", 11usize),
                tr!(cx, "confirm.delete_workspace_with_data"),
            )
            .danger()
            .on_click(move |_event, _window, cx| {
                let res = store_with_data.update(cx, |s, cx| {
                    s.remove_workspace(&ws_with_data, WorkspaceRemovalMode::DeleteWithData, cx)
                });

                finish_confirm_result(
                    &overlays_with_data,
                    res,
                    ToastMessage::RemoveWorkspaceFailed,
                    cx,
                );
            }),
        );

    let overlays_keep_data = overlays.clone();

    let delete_only_slot = div()
        .debug_selector(|| "confirm-keep-data:confirm-delete-workspace".to_string())
        .child(
            Button::new(
                ("confirm-delete-workspace", 12usize),
                tr!(cx, "confirm.delete_workspace_only"),
            )
            .warning()
            .on_click(move |_event, _window, cx| {
                let res = store.update(cx, |s, cx| {
                    s.remove_workspace(&workspace_id, WorkspaceRemovalMode::RemoveOnly, cx)
                });

                finish_confirm_result(
                    &overlays_keep_data,
                    res,
                    ToastMessage::RemoveWorkspaceFailed,
                    cx,
                );
            }),
        );

    let overlays_cancel = overlays.clone();

    let cancel_slot = div()
        .debug_selector(|| "confirm-cancel:confirm-delete-workspace".to_string())
        .rounded_full()
        .p(px(1.5))
        .border_1()
        .border_color(theme.accent_border)
        .child(
            Button::new(
                ("confirm-delete-workspace", 10usize),
                tr!(cx, "common.cancel"),
            )
            .secondary()
            .on_click(move |_event, _window, cx| {
                overlays_cancel.update(cx, |o, cx| o.dismiss_confirm(cx));
            }),
        );

    let footer = if is_windows {
        h_stack(8.0)
            .child(delete_with_data_slot)
            .child(delete_only_slot)
            .child(cancel_slot)
    } else {
        h_stack(8.0)
            .child(cancel_slot)
            .child(delete_only_slot)
            .child(delete_with_data_slot)
    };

    let body = div()
        .text_size(px(13.0))
        .line_height(px(19.0))
        .text_color(theme.fg_secondary)
        .child(tr!(cx, "confirm.delete_workspace_message"));

    let overlays_close = overlays.clone();
    let overlays_enter = overlays;

    let mut modal = ModalDialog::new("confirm-delete-workspace")
        .width(px(620.0))
        .open(is_open)
        .priority(OVERLAY_PRIORITY_CONFIRM)
        .title(tr!(cx, "confirm.delete_workspace_title", name = name))
        .header_icon(
            div()
                .debug_selector(|| "confirm-tone-icon:confirm-delete-workspace".to_string())
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .size(px(32.0))
                .rounded(px(9.0))
                .bg(theme.danger_soft)
                .child(
                    Icon::new(IconName::CircleAlert)
                        .size(px(16.0))
                        .color(theme.danger),
                ),
        )
        .body(body)
        .footer(footer)
        .on_close(move |_window, cx| {
            overlays_close.update(cx, |o, cx| o.dismiss_confirm(cx));
        })
        // Destructive dialogs default Enter to Cancel so pressing Enter cannot delete data by mistake.
        .on_enter(move |_window, cx| {
            overlays_enter.update(cx, |o, cx| o.dismiss_confirm(cx));
        });

    if let Some(handle) = focus_handle {
        modal = modal.focus_handle(handle);
    }

    modal
}

#[allow(clippy::too_many_arguments)]
fn render_rewind_scope_modal(
    is_open: bool,
    turn: u32,
    preview: Option<SharedString>,
    selected_scope: RewindScope,
    overlays_scope: Entity<ShellOverlayState>,
    run_rewind: impl Fn(RewindScope, &mut Window, &mut App) + 'static,
    overlays_cancel: Entity<ShellOverlayState>,
    cx: &App,
) -> ModalDialog {
    let theme = cx.theme();
    let overlays_close = overlays_cancel.clone();

    let mut body = v_stack(10.0).child(
        div()
            .text_size(px(13.0))
            .line_height(px(19.0))
            .text_color(theme.fg_secondary)
            .child(tr!(
                cx,
                "confirm.rewind_turn_choose_scope_message",
                turn = turn
            )),
    );

    if let Some(snippet) = preview {
        body = body.child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme.fg_primary)
                .child(snippet),
        );
    }

    let options = [
        (
            RewindScope::ConversationAndFiles,
            "both",
            tr!(cx, "confirm.rewind_scope_both_title"),
            tr!(cx, "confirm.rewind_scope_both_desc", turn = turn),
        ),
        (
            RewindScope::ConversationOnly,
            "conversation",
            tr!(cx, "confirm.rewind_scope_conversation_title"),
            tr!(cx, "confirm.rewind_scope_conversation_desc", turn = turn),
        ),
        (
            RewindScope::FilesOnly,
            "files",
            tr!(cx, "confirm.rewind_scope_files_title"),
            tr!(cx, "confirm.rewind_scope_files_desc", turn = turn),
        ),
    ];

    let mut scope_list = v_stack(6.0);

    for (scope, slug, title, desc) in options {
        let overlays_click = overlays_scope.clone();

        scope_list = scope_list.child(
            ChoiceCard::new(
                SharedString::from(format!("rewind-scope-opt-{slug}")),
                title,
            )
            .description(desc)
            .selected(selected_scope == scope)
            .debug_selector(move || format!("rewind-scope:{slug}"))
            .on_click(move |_event, _window, cx| {
                overlays_click.update(cx, |overlays, cx| {
                    overlays.set_rewind_scope(scope, cx);
                });
            }),
        );
    }

    body = body.child(scope_list);

    if selected_scope.includes_files() {
        body = body.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.0))
                .pt(px(2.0))
                .child(
                    div().mt(px(1.0)).child(
                        Icon::new(IconName::Info)
                            .size(px(13.0))
                            .color(theme.fg_muted),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(11.5))
                        .line_height(px(16.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "confirm.rewind_files_bash_note")),
                ),
        );
    }

    let cancel_btn = Button::new(("confirm-rewind-turn", 10usize), tr!(cx, "common.cancel"))
        .secondary()
        .on_click(move |_event, _window, cx| {
            overlays_cancel.update(cx, |overlays, cx| {
                overlays.dismiss_confirm(cx);
            });
        });

    let confirm_btn = Button::new(
        ("confirm-rewind-turn", 11usize),
        tr!(cx, "confirm.rewind_confirm"),
    )
    .danger()
    .on_click(move |_event, window, cx| {
        run_rewind(selected_scope, window, cx);
    });

    ModalDialog::new("confirm-rewind-turn")
        .width(px(460.0))
        .open(is_open)
        .priority(OVERLAY_PRIORITY_CONFIRM)
        .title(tr!(cx, "confirm.rewind_turn_title", turn = turn))
        .body(body)
        .footer(
            h_stack(8.0)
                .child(
                    div()
                        .debug_selector(|| "confirm-cancel:confirm-rewind-turn".to_string())
                        .child(cancel_btn),
                )
                .child(
                    div()
                        .debug_selector(|| "confirm-ok:confirm-rewind-turn".to_string())
                        .child(confirm_btn),
                ),
        )
        .on_close(move |_window, cx| {
            overlays_close.update(cx, |overlays, cx| {
                overlays.dismiss_confirm(cx);
            });
        })
}
