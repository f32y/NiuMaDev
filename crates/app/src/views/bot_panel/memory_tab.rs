//! `Soul & Memory` sub-tab view for `BotPanelView`: async `SOUL.md` & `MEMORY.md` editing,
//! one-click Undo over memory audit history, and Home folder shortcut.

use std::fmt::Display;
use std::future::Future;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyWindowHandle, AppContext, Context, Div, Entity, FontWeight, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, px,
};
use nmd_base::id::{BotId, DeviceId};
use nmd_i18n::tr;
use nmd_protocol::bot::{BotActorType, BotMemoryHistoryEntry};
use nmd_remote_core::protocol::RemoteBotFileKind;
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Disableable, IconName, Spinner, StyledExt, TextAreaView,
    UiSize, UiTone, h_between, h_between_gap, h_stack, text_el, v_stack,
};

use crate::app_runtime::{call_tokio, now_ms};
use crate::app_state::{AppState, format_relative_time};
use crate::views::ShellOverlayState;
use crate::views::app_actions::open_bot_home_dir;
use crate::views::bot_panel::{bot_card, push_bot_mutation_toast, spawn_bot_mutation};
use crate::views::view_helpers::observe_active_theme_locale;

pub(super) struct BotMemoryTab {
    host_id: Option<DeviceId>,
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
        host_id: Option<DeviceId>,
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window_handle: AnyWindowHandle,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let soul_editor = cx.new(|cx| TextAreaView::with_lines(5, 14, "", cx));
        let memory_editor = cx.new(|cx| TextAreaView::with_lines(6, 16, "", cx));

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this: &Self| this.active);

        let mut tab = Self {
            host_id,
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

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                self.loading = false;
                return;
            };

            let bot_id = self.bot_id.clone();
            let window_handle = self.window_handle;

            let fut = call_tokio(cx, "remote read bot files failed", async move {
                let (soul, memory, history) = tokio::try_join!(
                    manager.read_bot_file(host_id.clone(), bot_id.clone(), RemoteBotFileKind::Soul),
                    manager.read_bot_file(
                        host_id.clone(),
                        bot_id.clone(),
                        RemoteBotFileKind::Memory,
                    ),
                    manager.list_bot_memory_history(host_id, bot_id, None, Some(25)),
                )
                .map_err(anyhow::Error::from)?;

                let history_entries = history
                    .entries
                    .into_iter()
                    .map(|meta| BotMemoryHistoryEntry {
                        id: meta.id,
                        bot_id: meta.bot_id,
                        author_type: meta.author_type,
                        author_chat_id: meta.author_chat_id,
                        summary: meta.summary,
                        before_text: String::new(),
                        after_text: String::new(),
                        created_at_ms: meta.created_at_ms,
                    })
                    .collect::<Vec<_>>();

                Ok((soul.content, memory.content, history_entries))
            });

            cx.spawn(async move |this, cx| match fut.await {
                Ok((soul_md, memory_md, history)) => {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.soul_editor.update(cx, |editor, cx| {
                                editor.set_text(&soul_md, window, cx);
                            });
                            this.memory_editor.update(cx, |editor, cx| {
                                editor.set_text(&memory_md, window, cx);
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
            })
            .detach();

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();
        let files_bot_id = self.bot_id.clone();
        let history_bot_id = self.bot_id.clone();
        let files_fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.read_home_files(files_bot_id).await
        });
        let history_fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.list_memory_history(history_bot_id, 25).await
        });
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
        self.saving = true;
        cx.notify();

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                self.saving = false;
                return;
            };

            let bot_id = self.bot_id.clone();

            let fut = call_tokio(cx, "remote write bot soul failed", async move {
                manager
                    .write_bot_file(host_id, bot_id, RemoteBotFileKind::Soul, content)
                    .await
                    .map_err(anyhow::Error::from)
            });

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

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        let bot_id = self.bot_id.clone();
        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.save_soul(bot_id, content).await
        });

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
        self.saving = true;
        cx.notify();

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                self.saving = false;
                return;
            };

            let bot_id = self.bot_id.clone();

            let fut = call_tokio(cx, "remote write bot memory failed", async move {
                manager
                    .write_bot_file(host_id, bot_id, RemoteBotFileKind::Memory, content)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.memory_saved_toast")),
                |this, res, cx| {
                    this.saving = false;

                    if let Ok(result) = res
                        && let Some(entry) = result.history_entry
                    {
                        this.history.insert(0, entry);
                    }

                    cx.notify();
                },
                cx,
            );

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        let bot_id = self.bot_id.clone();
        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.save_owner_memory(bot_id, content).await
        });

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

        self.saving = true;
        cx.notify();

        let bot_id = self.bot_id.clone();

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                self.saving = false;
                return;
            };

            let fut = call_tokio(cx, "remote undo bot memory history failed", async move {
                manager
                    .undo_bot_memory_history(host_id, bot_id, history_id)
                    .await
                    .map_err(anyhow::Error::from)
            });

            self.spawn_undo_memory_task(fut, cx);

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();
        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.undo_memory_history(bot_id, history_id).await
        });

        self.spawn_undo_memory_task(fut, cx);
    }

    fn spawn_undo_memory_task<E, Fut>(&self, fut: Fut, cx: &mut Context<Self>)
    where
        E: Display + 'static,
        Fut: Future<Output = Result<BotMemoryHistoryEntry, E>> + 'static,
    {
        let overlays = self.overlays.downgrade();
        let window_handle = self.window_handle;
        let success_title = tr!(cx, "bot.memory_undone_toast");
        let error_title = tr!(cx, "bot.save_failed");

        cx.spawn(async move |this, cx| match fut.await {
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

                push_bot_mutation_toast(&overlays, Some(err.to_string()), None, error_title, cx);
            }
        })
        .detach();
    }

    fn render_markdown_file_card(
        &self,
        spec: MarkdownFileCardSpec,
        editor: Entity<TextAreaView>,
        on_save: fn(&mut Self, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();

        bot_card(6.0, cx)
            .child(
                h_between()
                    .child(
                        text_el(12.5, theme.fg_primary, spec.title)
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Button::new(spec.save_id, spec.save_label)
                            .size(UiSize::Xs)
                            .primary()
                            .disabled(self.saving)
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                on_save(this, cx);
                            })),
                    ),
            )
            .child(text_el(11.0, theme.fg_muted, spec.desc))
            .child(editor)
    }
}

struct MarkdownFileCardSpec {
    title: SharedString,
    desc: SharedString,
    save_id: &'static str,
    save_label: SharedString,
}

impl Render for BotMemoryTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current_ms = now_ms();
        let store_home = self.store.clone();
        let bot_id_home = self.bot_id.clone();
        let mut container = v_stack(12.0).w_full();

        container = container.child(
            h_between_gap(8.0)
                .child(h_stack(0.0).when(self.host_id.is_none(), |el| {
                    el.child(
                        Button::new("bot-memory-open-home", tr!(cx, "bot.open_home_folder"))
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::FolderOpen)
                            .on_click(move |_ev, _window, cx| {
                                open_bot_home_dir(&store_home, &bot_id_home, cx);
                            }),
                    )
                }))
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
                h_stack(8.0)
                    .py(px(20.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(Spinner::new().size(px(13.0)).color(theme.fg_muted))
                    .child(tr!(cx, "bot.loading_files")),
            );
        }

        if let Some(error) = &self.load_error {
            container = container.child(Banner::new(UiTone::Danger, error.clone()).compact());
        }

        // SOUL.md and MEMORY.md editors.
        container = container
            .child(self.render_markdown_file_card(
                MarkdownFileCardSpec {
                    title: tr!(cx, "bot.soul_title"),
                    desc: tr!(cx, "bot.soul_desc"),
                    save_id: "bot-soul-save",
                    save_label: tr!(cx, "bot.soul_save"),
                },
                self.soul_editor.clone(),
                Self::save_soul,
                cx,
            ))
            .child(self.render_markdown_file_card(
                MarkdownFileCardSpec {
                    title: tr!(cx, "bot.memory_title"),
                    desc: tr!(cx, "bot.memory_desc"),
                    save_id: "bot-memory-save",
                    save_label: tr!(cx, "bot.memory_save"),
                },
                self.memory_editor.clone(),
                Self::save_memory,
                cx,
            ));

        // Audit history with one-click Undo.
        let mut history_box = bot_card(6.0, cx).child(
            text_el(12.0, theme.fg_primary, tr!(cx, "bot.memory_history_title"))
                .font_weight(FontWeight::SEMIBOLD),
        );

        if self.history.is_empty() {
            history_box = history_box.child(text_el(
                11.5,
                theme.fg_muted,
                tr!(cx, "bot.memory_history_empty"),
            ));
        } else {
            for entry in &self.history {
                let history_id = entry.id;

                let actor_label = match entry.author_type {
                    BotActorType::Owner => tr!(cx, "bot.actor_owner"),
                    BotActorType::Bot => tr!(cx, "bot.actor_bot"),
                    BotActorType::System => tr!(cx, "bot.actor_system"),
                };

                let actor_tone = match entry.author_type {
                    BotActorType::Owner => UiTone::Accent,
                    BotActorType::Bot => UiTone::Ok,
                    BotActorType::System => UiTone::Neutral,
                };

                history_box = history_box.child(
                    h_between_gap(6.0)
                        .py(px(4.0))
                        .border_t_1()
                        .border_color(theme.border_subtle)
                        .child(
                            v_stack(2.0)
                                .flex_min_w_0()
                                .child(
                                    h_stack(6.0)
                                        .child(Badge::new(actor_label).tone(actor_tone))
                                        .child(text_el(
                                            10.5,
                                            theme.fg_muted,
                                            format_relative_time(entry.created_at_ms, current_ms),
                                        )),
                                )
                                .child(
                                    text_el(
                                        11.5,
                                        theme.fg_secondary,
                                        SharedString::from(entry.summary.clone()),
                                    )
                                    .truncate(),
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
