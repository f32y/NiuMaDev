//! Thin confirmation dialog renderer for `ShellOverlayHostView` delegating all business
//! execution to `AppActions`.

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, IntoElement, ParentElement, SharedString,
    Styled, Window, div, px,
};
use nmd_app_core::{ConfirmKind, LifecycleEffect};
use nmd_base::id::WorkspaceId;
use nmd_i18n::tr;
use nmd_protocol::chat::RewindScope;
use nmd_remote_core::protocol::RemoteCommand;
use nmd_ui::{
    ActiveTheme, ButtonVariant, ChoiceCard, ConfirmDialog, ConfirmTone, Icon, IconName, Selectable,
    text_el, v_stack,
};

use crate::app_state::AppState;
use crate::views::app_actions::{AppActions, confirm_kind_copy, map_confirm_tone};
use crate::views::overlay_host_view::ShellOverlayHostView;
use crate::views::shell_overlays::{ConfirmTarget, ShellOverlayState};
use crate::views::view_helpers::spawn_remote_command_with_toast;
use crate::views::workspace_view::WorkspaceView;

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
            let checked = self.overlays.read(cx).confirm_checkbox_checked();
            let overlays_check = self.overlays.clone();

            confirm = confirm.checkbox(label, checked, move |&next, _window, cx| {
                overlays_check.update(cx, |overlays, cx| {
                    overlays.set_confirm_checkbox_checked(next, cx);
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
                        let skip = allow_skip && overlays.read(cx).confirm_checkbox_checked();
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                        let quit_app =
                            AppActions::with_workspace(&store, &overlays, &workspace_view, cx)
                                .execute_tab_close(effect.clone(), skip);

                        if let Some(quit_app) = quit_app {
                            this_close.update(cx, |this, cx| {
                                this.emit_confirmed_window_close(quit_app, cx);
                            });
                        }
                    },
                )
                .detail(copy.detail)
                .dont_ask_again(allow_skip, cx)
            }
            ConfirmTarget::Lifecycle(plan) => match (&plan.kind, &plan.effect) {
                (
                    ConfirmKind::DeleteWorkspace { name },
                    LifecycleEffect::DeleteWorkspace { workspace_id, .. },
                ) => {
                    return render_delete_workspace_modal(
                        is_open,
                        workspace_id.clone(),
                        name.clone(),
                        Some(self.confirm_focus_handle.clone()),
                        store,
                        overlays,
                        workspace_view,
                        cx,
                    )
                    .into_any_element();
                }
                (
                    ConfirmKind::RewindTurn {
                        turn,
                        preview,
                        capabilities,
                    },
                    LifecycleEffect::RewindTurn { chat_id, .. },
                ) if capabilities.conversation && capabilities.files => {
                    let selected_scope = self.overlays.read(cx).rewind_scope();
                    let overlays_cancel = self.overlays.clone();
                    let chat_id = chat_id.clone();
                    let target_turn = *turn;

                    return render_rewind_scope_modal(
                        is_open,
                        target_turn,
                        preview.as_ref().map(|p| SharedString::from(p.clone())),
                        selected_scope,
                        self.overlays.clone(),
                        move |scope, window, cx| {
                            overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                            AppActions::with_workspace(&store, &overlays, &workspace_view, cx)
                                .execute_lifecycle(
                                    LifecycleEffect::RewindTurn {
                                        chat_id: chat_id.clone(),
                                        turn: target_turn,
                                        scope,
                                    },
                                    Some(window),
                                );
                        },
                        overlays_cancel,
                        Some(self.confirm_focus_handle.clone()),
                        cx,
                    )
                    .into_any_element();
                }
                (ConfirmKind::DeleteBot { .. }, LifecycleEffect::DeleteBot { bot_id, .. }) => {
                    let copy = confirm_kind_copy(&plan.kind, cx);
                    let tone = map_confirm_tone(plan.tone);
                    let bot_id = bot_id.clone();

                    ConfirmSpec::new(
                        copy.id,
                        copy.title,
                        copy.message,
                        copy.confirm_label,
                        tone,
                        move |window, cx| {
                            let remove_home_dir = overlays.read(cx).confirm_checkbox_checked();
                            overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                            AppActions::with_workspace(&store, &overlays, &workspace_view, cx)
                                .execute_lifecycle(
                                    LifecycleEffect::DeleteBot {
                                        bot_id: bot_id.clone(),
                                        remove_home_dir,
                                    },
                                    Some(window),
                                );
                        },
                    )
                    .detail(copy.detail)
                    .checkbox(tr!(cx, "bot.delete_remove_home_checkbox"))
                }
                (ConfirmKind::CacheExpiredSend { .. }, _) => {
                    let copy = confirm_kind_copy(&plan.kind, cx);
                    let tone = map_confirm_tone(plan.tone);
                    let effect = plan.effect;
                    let store_cancel = self.store.clone();
                    let overlays_cancel = self.overlays.clone();
                    let workspace_cancel = self.workspace_view.clone();

                    ConfirmSpec::new(
                        copy.id,
                        copy.title,
                        copy.message,
                        copy.confirm_label,
                        tone,
                        move |window, cx| {
                            overlays.update(cx, |o, cx| o.dismiss_confirm(cx));
                            AppActions::with_workspace(&store, &overlays, &workspace_view, cx)
                                .execute_lifecycle(effect.clone(), Some(window));
                        },
                    )
                    .detail(copy.detail)
                    .without_focus()
                    .on_cancel(move |window, cx| {
                        overlays_cancel.update(cx, |o, cx| o.dismiss_confirm(cx));

                        AppActions::with_workspace(
                            &store_cancel,
                            &overlays_cancel,
                            &workspace_cancel,
                            cx,
                        )
                        .focus_composer(Some(window));
                    })
                }
                _ => {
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
                            AppActions::with_workspace(&store, &overlays, &workspace_view, cx)
                                .execute_lifecycle(effect.clone(), Some(window));
                        },
                    )
                    .detail(copy.detail)
                }
            },
            ConfirmTarget::RemoteDeleteChat {
                host_id,
                chat_id,
                title,
            } => {
                let copy = confirm_kind_copy(
                    &ConfirmKind::DeleteChat {
                        title,
                        is_busy: false,
                        has_busy_drawer: false,
                    },
                    cx,
                );

                ConfirmSpec::new(
                    copy.id,
                    copy.title,
                    copy.message,
                    copy.confirm_label,
                    ConfirmTone::Danger,
                    move |_window, cx| {
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                        spawn_remote_command_with_toast(
                            &store,
                            &overlays,
                            host_id.clone(),
                            RemoteCommand::ChatDelete {
                                chat_id: chat_id.clone(),
                            },
                            cx,
                        );
                    },
                )
                .detail(copy.detail)
            }
            ConfirmTarget::RemoteDeleteWorkspace {
                host_id,
                workspace_id,
                name,
            } => {
                let copy = confirm_kind_copy(&ConfirmKind::DeleteWorkspace { name }, cx);

                ConfirmSpec::new(
                    copy.id,
                    copy.title,
                    copy.message,
                    copy.confirm_label,
                    ConfirmTone::Danger,
                    move |_window, cx| {
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                        spawn_remote_command_with_toast(
                            &store,
                            &overlays,
                            host_id.clone(),
                            RemoteCommand::WorkspaceRemove {
                                workspace_id: workspace_id.clone(),
                                keep_data: Some(true),
                            },
                            cx,
                        );
                    },
                )
                .detail(copy.detail)
            }
            ConfirmTarget::RemoteDeleteBot {
                host_id,
                bot_id,
                name,
            } => {
                let copy = confirm_kind_copy(&ConfirmKind::DeleteBot { name }, cx);

                ConfirmSpec::new(
                    copy.id,
                    copy.title,
                    copy.message,
                    copy.confirm_label,
                    ConfirmTone::Danger,
                    move |_window, cx| {
                        let remove_home_dir = overlays.read(cx).confirm_checkbox_checked();
                        overlays.update(cx, |o, cx| o.dismiss_confirm(cx));

                        spawn_remote_command_with_toast(
                            &store,
                            &overlays,
                            host_id.clone(),
                            RemoteCommand::BotDelete {
                                bot_id: bot_id.clone(),
                                remove_home_dir: Some(remove_home_dir),
                            },
                            cx,
                        );
                    },
                )
                .detail(copy.detail)
                .checkbox(tr!(cx, "bot.delete_remove_home_checkbox"))
            }
        };

        self.render_confirm_spec(spec, is_open, cx)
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
    workspace_view: Entity<WorkspaceView>,
    cx: &App,
) -> ConfirmDialog {
    let store_with_data = store.clone();
    let overlays_with_data = overlays.clone();
    let workspace_with_data = workspace_view.clone();
    let ws_with_data = workspace_id.clone();

    let overlays_keep_data = overlays.clone();
    let overlays_cancel = overlays;

    let mut confirm = ConfirmDialog::new(
        "confirm-delete-workspace",
        tr!(cx, "confirm.delete_workspace_title", name = name),
        tr!(cx, "confirm.delete_workspace_message"),
    )
    .width(px(620.0))
    .tone(ConfirmTone::Danger)
    .open(is_open)
    .cancel_label(tr!(cx, "common.cancel"))
    .confirm_label(tr!(cx, "confirm.delete_workspace_with_data"))
    .extra_action(
        tr!(cx, "confirm.delete_workspace_only"),
        ButtonVariant::Warning,
        Some(SharedString::new_static(
            "confirm-keep-data:confirm-delete-workspace",
        )),
        move |_window, cx| {
            overlays_keep_data.update(cx, |o, cx| o.dismiss_confirm(cx));

            AppActions::with_workspace(&store, &overlays_keep_data, &workspace_view, cx)
                .execute_lifecycle(
                    LifecycleEffect::DeleteWorkspace {
                        workspace_id: workspace_id.clone(),
                        delete_data: false,
                    },
                    None,
                );
        },
    )
    .on_confirm(move |_window, cx| {
        overlays_with_data.update(cx, |o, cx| o.dismiss_confirm(cx));

        AppActions::with_workspace(
            &store_with_data,
            &overlays_with_data,
            &workspace_with_data,
            cx,
        )
        .execute_lifecycle(
            LifecycleEffect::DeleteWorkspace {
                workspace_id: ws_with_data.clone(),
                delete_data: true,
            },
            None,
        );
    })
    .on_cancel(move |_window, cx| {
        overlays_cancel.update(cx, |o, cx| o.dismiss_confirm(cx));
    });

    if let Some(handle) = focus_handle {
        confirm = confirm.focus_handle(handle);
    }

    confirm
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
    focus_handle: Option<FocusHandle>,
    cx: &App,
) -> ConfirmDialog {
    let theme = cx.theme();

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

    let mut custom_body = v_stack(10.0).child(scope_list);

    if selected_scope.includes_files() {
        custom_body = custom_body.child(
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
                    text_el(
                        11.5,
                        theme.fg_muted,
                        tr!(cx, "confirm.rewind_files_bash_note"),
                    )
                    .flex_1()
                    .line_height(px(16.0)),
                ),
        );
    }

    let mut confirm = ConfirmDialog::new(
        "confirm-rewind-turn",
        tr!(cx, "confirm.rewind_turn_title", turn = turn),
        tr!(cx, "confirm.rewind_turn_choose_scope_message", turn = turn),
    )
    .width(px(460.0))
    .tone(ConfirmTone::Danger)
    .open(is_open)
    .cancel_label(tr!(cx, "common.cancel"))
    .confirm_label(tr!(cx, "confirm.rewind_confirm"))
    .custom_body(custom_body)
    .on_confirm(move |window, cx| {
        run_rewind(selected_scope, window, cx);
    })
    .on_cancel(move |_window, cx| {
        overlays_cancel.update(cx, |overlays, cx| {
            overlays.dismiss_confirm(cx);
        });
    });

    if let Some(snippet) = preview {
        confirm = confirm.detail(snippet);
    }

    if let Some(handle) = focus_handle {
        confirm = confirm.focus_handle(handle);
    }

    confirm
}
