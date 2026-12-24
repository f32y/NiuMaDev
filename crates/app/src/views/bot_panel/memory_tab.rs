//! `Soul & Memory` sub-tab inside `BotPanelView`: async `SOUL.md` & `MEMORY.md` editing,
//! one-click Undo over memory audit history, and Home folder shortcut.

use gpui::{Context, Div, FontWeight, ParentElement, SharedString, Styled, div, px};
use nmd_i18n::tr;
use nmd_protocol::bot::BotActorType;
use nmd_ui::{ActiveTheme, Badge, Button, Disableable, IconName, ToastTone, UiSize, UiTone};

use super::BotPanelView;
use crate::app_runtime::now_ms;
use crate::app_state::format_relative_time;

impl BotPanelView {
    pub(super) fn load_memory_files(&mut self, cx: &mut Context<Self>) {
        if self.memory_loading {
            return;
        }

        self.memory_loading = true;
        self.memory_load_error = None;

        cx.notify();

        let runtime = self.store.read(cx).runtime().clone();
        let files_fut = runtime.read_bot_home_files(self.bot_id.clone(), cx);
        let history_fut = runtime.list_bot_memory_history(self.bot_id.clone(), 25, cx);
        let window_handle = self.window_handle;

        cx.spawn(async move |this, cx| {
            let files_res = files_fut.await;
            let history_res = history_fut.await;

            match files_res {
                Ok(files) => {
                    let history = history_res.unwrap_or_default();

                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.soul_editor.update(cx, |editor, cx| {
                                editor.set_text(&files.soul, window, cx);
                            });

                            this.memory_editor.update(cx, |editor, cx| {
                                editor.set_text(&files.memory, window, cx);
                            });

                            this.memory_history = history;
                            this.memory_loaded = true;
                            this.memory_loading = false;
                            this.memory_load_error = None;

                            cx.notify();
                        });
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.memory_loading = false;
                        this.memory_load_error = Some(err.to_string());

                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(super) fn render_memory_tab(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let current_ms = now_ms();
        let store_home = self.store.clone();
        let bot_id_home = self.bot_id.clone();

        let mut container = div().flex().flex_col().gap(px(12.0)).w_full();

        container = container.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    Button::new("bot-memory-open-home", tr!(cx, "bot.open_home_folder"))
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::FolderOpen)
                        .on_click(move |_ev, _window, cx| {
                            if let Some(dir) = store_home.read(cx).bot_home_dir(&bot_id_home) {
                                cx.open_with_system(&dir);
                            }
                        }),
                )
                .child(
                    Button::new("bot-memory-reload", tr!(cx, "bot.reload_files"))
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::RefreshCw)
                        .disabled(self.memory_loading)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.load_memory_files(cx);
                        })),
                ),
        );

        if self.memory_loading && !self.memory_loaded {
            return container.child(
                div()
                    .py(px(20.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "bot.loading_files")),
            );
        }

        if let Some(error) = &self.memory_load_error {
            container = container.child(
                div()
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_panel)
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(SharedString::from(error.clone())),
            );
        }

        // SOUL.md section.
        container = container.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme.bg_panel)
                .border_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "bot.soul_title")),
                        )
                        .child(
                            Button::new("bot-soul-save", tr!(cx, "bot.soul_save"))
                                .size(UiSize::Xs)
                                .primary()
                                .disabled(self.memory_saving)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.save_soul(cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.soul_desc")),
                )
                .child(self.soul_editor.clone()),
        );

        // MEMORY.md section.
        container = container.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme.bg_panel)
                .border_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "bot.memory_title")),
                        )
                        .child(
                            Button::new("bot-memory-save", tr!(cx, "bot.memory_save"))
                                .size(UiSize::Xs)
                                .primary()
                                .disabled(self.memory_saving)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.save_memory(cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.memory_desc")),
                )
                .child(self.memory_editor.clone()),
        );

        // Audit history with one-click Undo.
        let mut history_box = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "bot.memory_history_title")),
            );

        if self.memory_history.is_empty() {
            history_box = history_box.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "bot.memory_history_empty")),
            );
        } else {
            for entry in &self.memory_history {
                let history_id = entry.id;

                let actor_label = match entry.author_type {
                    BotActorType::Owner => "Owner",
                    BotActorType::Bot => "Bot",
                    BotActorType::System => "System",
                };

                let actor_tone = match entry.author_type {
                    BotActorType::Owner => UiTone::Accent,
                    BotActorType::Bot => UiTone::Ok,
                    BotActorType::System => UiTone::Neutral,
                };

                history_box = history_box.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .py(px(4.0))
                        .border_t_1()
                        .border_color(theme.border_subtle)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(Badge::new(actor_label).tone(actor_tone))
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(theme.fg_muted)
                                                .child(format_relative_time(
                                                    entry.created_at_ms,
                                                    current_ms,
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.fg_secondary)
                                        .truncate()
                                        .child(SharedString::from(entry.summary.clone())),
                                ),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("bot-memory-undo-{history_id}")),
                                tr!(cx, "bot.memory_undo"),
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::RotateCcw)
                            .disabled(self.memory_saving)
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.undo_memory_entry(history_id, cx);
                                },
                            )),
                        ),
                );
            }
        }

        container.child(history_box)
    }

    fn save_soul(&mut self, cx: &mut Context<Self>) {
        if self.memory_saving {
            return;
        }

        let content = self.soul_editor.read(cx).text().to_string();
        let runtime = self.store.read(cx).runtime().clone();

        self.memory_saving = true;

        cx.notify();

        let fut = runtime.save_bot_soul(self.bot_id.clone(), content, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let _ = this.update(cx, |this, cx| {
                this.memory_saving = false;

                cx.notify();
            });

            match res {
                Ok(()) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "bot.soul_saved_toast"),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "bot.save_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }

    fn save_memory(&mut self, cx: &mut Context<Self>) {
        if self.memory_saving {
            return;
        }

        let content = self.memory_editor.read(cx).text().to_string();
        let runtime = self.store.read(cx).runtime().clone();

        self.memory_saving = true;

        cx.notify();

        let fut = runtime.save_bot_owner_memory(self.bot_id.clone(), content, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let _ = this.update(cx, |this, cx| {
                this.memory_saving = false;

                if let Ok(Some(entry)) = &res {
                    this.memory_history.insert(0, entry.clone());
                }

                cx.notify();
            });

            match res {
                Ok(_) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "bot.memory_saved_toast"),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "bot.save_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }

    fn undo_memory_entry(&mut self, history_id: i64, cx: &mut Context<Self>) {
        if self.memory_saving {
            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        self.memory_saving = true;

        cx.notify();

        let fut = runtime.undo_bot_memory_history(self.bot_id.clone(), history_id, cx);
        let overlays = self.overlays.downgrade();
        let window_handle = self.window_handle;

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            match res {
                Ok(entry) => {
                    let restored_text = entry.after_text.clone();

                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.memory_saving = false;

                            this.memory_editor.update(cx, |editor, cx| {
                                editor.set_text(&restored_text, window, cx);
                            });

                            this.memory_history.insert(0, entry);

                            cx.notify();
                        });
                    });

                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "bot.memory_undone_toast"),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.memory_saving = false;

                        cx.notify();
                    });

                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "bot.save_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}
