//! Independent GPUI modal dialog entity for adding a local workspace directory.

use gpui::{
    AppContext, Context, Entity, Focusable, IntoElement, ParentElement, PathPromptOptions, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_ui::{
    ActiveTheme, Button, IconName, ModalDialog, TextInputEvent, TextInputView, Theme, ToastTone,
    UiSize,
};

use super::settings_helpers::OverlayToastExt;
use super::shell_overlays::ShellOverlayState;
use crate::app_state::AppState;

pub(crate) struct AddWorkspaceDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    path_input: Entity<TextInputView>,
    name_input: Entity<TextInputView>,
    open: bool,
    _subscriptions: Vec<Subscription>,
}

impl AddWorkspaceDialog {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "workspace.path_placeholder")));
        let name_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "workspace.name_placeholder")));

        let [path_submit_sub, name_submit_sub] = [&path_input, &name_input].map(|input| {
            cx.subscribe_in(
                input,
                window,
                |this, _input, event, window, cx| match event {
                    TextInputEvent::Submit(_) => this.submit(window, cx),
                    TextInputEvent::Escape => {
                        this.overlays
                            .update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                    }
                    TextInputEvent::Changed(_) => {}
                },
            )
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.open {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let path_ph = tr!(cx, "workspace.path_placeholder");
            let name_ph = tr!(cx, "workspace.name_placeholder");
            this.path_input
                .update(cx, |i, cx| i.set_placeholder(path_ph, cx));
            this.name_input
                .update(cx, |i, cx| i.set_placeholder(name_ph, cx));

            if this.open {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            path_input,
            name_input,
            open: false,
            _subscriptions: vec![path_submit_sub, name_submit_sub, theme_sub, locale_sub],
        }
    }

    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            cx.notify();
        }
    }

    pub(crate) fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = true;
        let handle = self.path_input.focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn browse_directory(&self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = tr!(cx, "workspace.add");

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt),
            file_types: Vec::new(),
        });

        let path_input = self.path_input.clone();

        cx.spawn_in(window, async move |_this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(chosen) = paths.into_iter().next() else {
                return;
            };

            let display = chosen.to_string_lossy().into_owned();

            let _ = cx.update(|window, cx| {
                path_input.update(cx, |input, cx| {
                    input.set_text(display, window, cx);
                    let handle = input.focus_handle(cx);
                    window.focus(&handle, cx);
                });
            });
        })
        .detach();
    }

    fn submit(&mut self, window: &Window, cx: &mut Context<Self>) {
        let path = self.path_input.read(cx).text().trim().to_string();
        let name = self.name_input.read(cx).text().trim().to_string();
        let name_opt = (!name.is_empty()).then_some(name);
        let result = self
            .store
            .update(cx, |store, cx| store.add_workspace(path, name_opt, cx));

        match result {
            Ok(workspace) => {
                self.path_input
                    .update(cx, |input, cx| input.clear(window, cx));
                self.name_input
                    .update(cx, |input, cx| input.clear(window, cx));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);

                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "workspace.added_toast"),
                        Some(SharedString::from(workspace.name)),
                        cx,
                    );
                });
            }
            Err(err) => {
                let title = tr!(cx, "workspace.invalid_toast");
                self.overlays
                    .toast_err(title, Some(SharedString::from(err.to_string())), cx);
            }
        }
    }
}

impl Render for AddWorkspaceDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overlays_close = self.overlays.clone();
        let overlays_cancel = self.overlays.clone();
        let this_submit = cx.entity().clone();
        let this_browse = cx.entity().clone();

        ModalDialog::new("add-workspace-modal")
            .open(self.open)
            .width(px(480.0))
            .title(tr!(cx, "workspace.add"))
            .subtitle(tr!(cx, "workspace.add_subtitle"))
            .body(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(cx.theme().fg_secondary)
                                    .child(tr!(cx, "workspace.directory_path")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(div().flex_1().min_w_0().child(self.path_input.clone()))
                                    .child(
                                        Button::new(
                                            "add-workspace-browse",
                                            tr!(cx, "workspace.browse"),
                                        )
                                        .size(UiSize::Md)
                                        .secondary()
                                        .icon(IconName::Folder)
                                        .on_click(
                                            move |_event, window, cx| {
                                                this_browse.update(cx, |this, cx| {
                                                    this.browse_directory(window, cx);
                                                });
                                            },
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(cx.theme().fg_secondary)
                                    .child(tr!(cx, "workspace.display_name")),
                            )
                            .child(self.name_input.clone()),
                    ),
            )
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("add-workspace-cancel", tr!(cx, "common.cancel"))
                            .secondary()
                            .on_click(move |_event, _window, cx| {
                                overlays_cancel.update(cx, |overlays, cx| {
                                    overlays.dismiss_dialogs(cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("add-workspace-confirm", tr!(cx, "workspace.add"))
                            .primary()
                            .on_click(move |_event, window, cx| {
                                this_submit.update(cx, |this, cx| {
                                    this.submit(window, cx);
                                });
                            }),
                    ),
            )
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}
