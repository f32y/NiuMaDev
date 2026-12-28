//! Thin confirmation dialog renderer for `ShellOverlayHostView` delegating all business
//! execution to `AppActions`.

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    OperatingSystem, ParentElement, SharedString, Styled, Window, div, px,
};
use nmd_app_core::{ConfirmKind, LifecycleEffect};
use nmd_base::id::WorkspaceId;
use nmd_i18n::tr;
use nmd_protocol::chat::RewindScope;
use nmd_ui::{
    ActiveTheme, Button, ChoiceCard, ConfirmDialog, ConfirmTone, Icon, IconName, ModalDialog,
    ModalFooter, OVERLAY_PRIORITY_CONFIRM, Selectable, StyledExt, center_box, h_stack, text_el,
    v_stack,
};

use crate::app_state::AppState;
use crate::views::app_actions::{AppActions, confirm_kind_copy, map_confirm_tone};
use crate::views::overlay_host_view::ShellOverlayHostView;
use crate::views::shell_overlays::{ConfirmTarget, ShellOverlayState};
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

                            AppActions::with_workspace(&store, &overlays, &workspace_view)
                                .execute_lifecycle(
                                    LifecycleEffect::RewindTurn {
                                        chat_id: chat_id.clone(),
                                        turn: target_turn,
                                        scope,
                                    },
                                    Some(window),
                                    cx,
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

                            AppActions::with_workspace(&store, &overlays, &workspace_view)
                                .execute_lifecycle(
                                    LifecycleEffect::DeleteBot {
                                        bot_id: bot_id.clone(),
                                        remove_home_dir,
                                    },
                                    Some(window),
                                    cx,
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
                            AppActions::with_workspace(&store, &overlays, &workspace_view)
                                .execute_lifecycle(effect.clone(), Some(window), cx);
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
                        )
                        .focus_composer(Some(window), cx);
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
                            AppActions::with_workspace(&store, &overlays, &workspace_view)
                                .execute_lifecycle(effect.clone(), Some(window), cx);
                        },
                    )
                    .detail(copy.detail)
                }
            },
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
) -> ModalDialog {
    let theme = cx.theme();
    let is_windows = cx.platform_info().os == OperatingSystem::Windows;

    let store_with_data = store.clone();
    let overlays_with_data = overlays.clone();
    let workspace_with_data = workspace_view.clone();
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
                overlays_with_data.update(cx, |o, cx| o.dismiss_confirm(cx));

                AppActions::with_workspace(
                    &store_with_data,
                    &overlays_with_data,
                    &workspace_with_data,
                )
                .execute_lifecycle(
                    LifecycleEffect::DeleteWorkspace {
                        workspace_id: ws_with_data.clone(),
                        delete_data: true,
                    },
                    None,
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
                overlays_keep_data.update(cx, |o, cx| o.dismiss_confirm(cx));

                AppActions::with_workspace(&store, &overlays_keep_data, &workspace_view)
                    .execute_lifecycle(
                        LifecycleEffect::DeleteWorkspace {
                            workspace_id: workspace_id.clone(),
                            delete_data: false,
                        },
                        None,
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

    let body = text_el(
        13.0,
        theme.fg_secondary,
        tr!(cx, "confirm.delete_workspace_message"),
    )
    .line_height(px(19.0));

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
    focus_handle: Option<FocusHandle>,
    cx: &App,
) -> ModalDialog {
    let theme = cx.theme();
    let overlays_close = overlays_cancel.clone();
    let overlays_enter = overlays_cancel.clone();

    let mut body = v_stack(10.0).child(
        text_el(
            13.0,
            theme.fg_secondary,
            tr!(cx, "confirm.rewind_turn_choose_scope_message", turn = turn),
        )
        .line_height(px(19.0)),
    );

    if let Some(snippet) = preview {
        body = body.child(
            div()
                .w_full()
                .pad_xy(10.0, 8.0)
                .surface(8.0, theme.border_subtle, theme.bg_control)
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

    let cancel_slot = div()
        .debug_selector(|| "confirm-cancel:confirm-rewind-turn".to_string())
        .rounded_full()
        .p(px(1.5))
        .border_1()
        .border_color(theme.accent_border)
        .child(
            Button::new(("confirm-rewind-turn", 10usize), tr!(cx, "common.cancel"))
                .secondary()
                .on_click(move |_event, _window, cx| {
                    overlays_cancel.update(cx, |overlays, cx| {
                        overlays.dismiss_confirm(cx);
                    });
                }),
        );

    let confirm_btn = Button::new(
        ("confirm-rewind-turn", 11usize),
        tr!(cx, "confirm.rewind_confirm"),
    )
    .debug_selector(|| "confirm-ok:confirm-rewind-turn".to_string())
    .danger()
    .on_click(move |_event, window, cx| {
        run_rewind(selected_scope, window, cx);
    });

    let mut modal = ModalDialog::new("confirm-rewind-turn")
        .width(px(460.0))
        .open(is_open)
        .priority(OVERLAY_PRIORITY_CONFIRM)
        .title(tr!(cx, "confirm.rewind_turn_title", turn = turn))
        .header_icon(
            center_box()
                .debug_selector(|| "confirm-tone-icon:confirm-rewind-turn".to_string())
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
        .footer(ModalFooter::new(cancel_slot, confirm_btn))
        .on_close(move |_window, cx| {
            overlays_close.update(cx, |overlays, cx| {
                overlays.dismiss_confirm(cx);
            });
        })
        .on_enter(move |_window, cx| {
            overlays_enter.update(cx, |overlays, cx| {
                overlays.dismiss_confirm(cx);
            });
        });

    if let Some(handle) = focus_handle {
        modal = modal.focus_handle(handle);
    }

    modal
}
