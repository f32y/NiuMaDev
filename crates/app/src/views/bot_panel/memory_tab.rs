//! `Soul & Memory` sub-tab view for `BotPanelView`: async `SOUL.md` & `MEMORY.md` editing,
//! one-click Undo over memory audit history, and Home folder shortcut.

use gpui::{
    AnyWindowHandle, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use nmd_base::id::BotId;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{BotActorType, BotMemoryHistoryEntry};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, IconName, TextAreaView, Theme, UiSize, UiTone,
};

use super::{push_bot_mutation_toast, spawn_bot_mutation};
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, format_relative_time};
use crate::views::ShellOverlayState;

pub(super) struct BotMemoryTab {
    bot_id: BotId,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    window_handle: AnyWindowHandle,
    active: bool,
    soul_editor: Entity<TextAreaView>,
    memory_editor: Entity<TextAreaView>,
    history: Vec<BotMemoryHistoryEntry>,
    loaded: bool,
    loading: bool,
    saving: bool,
    load_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl BotMemoryTab {
    pub(super) fn new(
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window_handle: AnyWindowHandle,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let soul_editor = cx.new(|cx| TextAreaView::new(cx).min_lines(5).max_lines(14));
        let memory_editor = cx.new(|cx| TextAreaView::new(cx).min_lines(6).max_lines(16));

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let mut tab = Self {
            bot_id,
            store,
            overlays,
            window_handle,
            active,
            soul_editor,
            memory_editor,
            history: Vec::new(),
            loaded: false,
            loading: false,
            saving: false,
            load_error: None,
            _subscriptions: vec![theme_sub, locale_sub],
        };
        tab.load_files(cx);

        tab
    }

    pub(super) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }

        self.active = active;

        if active {
            cx.notify();
        }
    }

    fn load_files(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }

        self.loading = true;
        self.load_error = None;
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
                            this.history = history;
                            this.loaded = true;
                            this.loading = false;
                            this.load_error = None;
                            cx.notify();
                        });
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.loading = false;
                        this.load_error = Some(err.to_string());
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn save_soul(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }

        let content = self.soul_editor.read(cx).text().to_string();
        let runtime = self.store.read(cx).runtime().clone();
        self.saving = true;
        cx.notify();

        let fut = runtime.save_bot_soul(self.bot_id.clone(), content, cx);

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.soul_saved_toast")),
            |this, _res, cx| {
                this.saving = false;
                cx.notify();
            },
            cx,
        );
    }

    fn save_memory(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }

        let content = self.memory_editor.read(cx).text().to_string();
        let runtime = self.store.read(cx).runtime().clone();
        self.saving = true;
        cx.notify();

        let fut = runtime.save_bot_owner_memory(self.bot_id.clone(), content, cx);

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.memory_saved_toast")),
            |this, res, cx| {
                this.saving = false;
                if let Ok(Some(entry)) = res {
                    this.history.insert(0, entry);
                }
                cx.notify();
            },
            cx,
        );
    }

    fn undo_memory_entry(&mut self, history_id: i64, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }

        let runtime = self.store.read(cx).runtime().clone();
        self.saving = true;
        cx.notify();

        let fut = runtime.undo_bot_memory_history(self.bot_id.clone(), history_id, cx);
        let overlays = self.overlays.downgrade();
        let window_handle = self.window_handle;
        let success_title = tr!(cx, "bot.memory_undone_toast");
        let error_title = tr!(cx, "bot.save_failed");

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            match res {
                Ok(entry) => {
                    let restored_text = entry.after_text.clone();

                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.saving = false;
                            this.memory_editor.update(cx, |editor, cx| {
                                editor.set_text(&restored_text, window, cx);
                            });
                            this.history.insert(0, entry);
                            cx.notify();
                        });
                    });

                    push_bot_mutation_toast(&overlays, None, Some(success_title), error_title, cx);
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.saving = false;
                        cx.notify();
                    });

                    push_bot_mutation_toast(
                        &overlays,
                        Some(err.to_string()),
                        None,
                        error_title,
                        cx,
                    );
                }
            }
        })
        .detach();
    }
}

impl Render for BotMemoryTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                        .disabled(self.loading)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.load_files(cx);
                        })),
                ),
        );

        if self.loading && !self.loaded {
            return container.child(
                div()
                    .py(px(20.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "bot.loading_files")),
            );
        }

        if let Some(error) = &self.load_error {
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
                                .disabled(self.saving)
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
                                .disabled(self.saving)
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

        if self.history.is_empty() {
            history_box = history_box.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "bot.memory_history_empty")),
            );
        } else {
            for entry in &self.history {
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
                            .disabled(self.saving)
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
}
