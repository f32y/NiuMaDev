//! Minimal breadcrumb topbar (`Workspace / Chat Title`) with back/forward history,
//! sidebar toggle, inline title rename, and overflow menu.

use std::cell::Cell;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};

use anyhow::{Context as _, Result};
use gpui::{
    AnimationExt, AnyView, App, AppContext, ClipboardItem, Context, Entity, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement,
    Pixels, Point, Render, SharedString, SpringAnimation, SpringPlayback,
    StatefulInteractiveElement, Styled, Subscription, Window, WindowControlArea, div, point, px,
};
use nmt_protocol::id::ChatId;
use nmt_protocol::state::ResolvedLocale;
use nmt_ui::{
    ActiveTheme, AnimatedPresence, Button, ContextMenu, ContextMenuItem, Disableable, IconButton,
    IconName, OverlayMotion, TextInputEvent, TextInputView, Theme, ToastTone, TooltipView,
    UiLocale, UiSize, tooltip_text, tr,
};

use super::{SIDEBAR_SPRING, ShellOverlayState};
use crate::app_store::{ActiveSurface, AppStore, TopbarSlice};
use crate::markdown_export::{
    ChatExportMetadata, format_chat_as_markdown, sanitize_export_filename,
};
use crate::shortcuts::{
    ACTION_NAV_BACK, ACTION_NAV_FORWARD, ACTION_NAV_QUICK_SEARCH, ACTION_NAV_TOGGLE_SIDEBAR,
    shortcut_display_label,
};
use crate::window::{MACOS_TITLEBAR_LEFT_INSET, TITLEBAR_HEIGHT};

pub(crate) struct TopbarView {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    last_slice: TopbarSlice,
    rename_chat_id: Option<ChatId>,
    rename_input: Entity<TextInputView>,
    more_menu: AnimatedPresence<Point<Pixels>>,
    animate_left_zone: bool,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl TopbarView {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_slice = store.read(cx).topbar_slice(cx);

        let rename_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "chat.title_placeholder")));

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).topbar_slice(cx);

            if this.last_slice != next {
                if next.sidebar_open != this.last_slice.sidebar_open {
                    this.animate_left_zone = true;
                } else if next.sidebar_width_px != this.last_slice.sidebar_width_px {
                    this.animate_left_zone = false;
                }

                if this.rename_chat_id.as_ref() != next.chat_id.as_ref() {
                    this.rename_chat_id = None;
                }

                this.last_slice = next;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            this.last_slice = this.store.read(cx).topbar_slice(cx);

            cx.notify();
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            this.last_slice = this.store.read(cx).topbar_slice(cx);

            cx.notify();
        });

        let rename_sub = cx.subscribe(&rename_input, |this, input, event, cx| {
            if matches!(event, TextInputEvent::Submit(_)) {
                let value = input.read(cx).text().to_string();

                this.commit_inline_rename(value, cx);
            }
        });

        Self {
            store,
            overlays,
            last_slice,
            rename_chat_id: None,
            rename_input,
            more_menu: AnimatedPresence::closed(),
            animate_left_zone: false,
            render_count: Cell::new(0),
            _subscriptions: vec![store_sub, theme_sub, locale_sub, rename_sub],
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    fn begin_inline_rename(
        &mut self,
        chat_id: ChatId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rename_chat_id = Some(chat_id);

        let title = current_title.to_string();

        self.rename_input.update(cx, |input, cx| {
            input.set_text(title, window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn commit_inline_rename(&mut self, value: String, cx: &mut Context<Self>) {
        let Some(chat_id) = self.rename_chat_id.take() else {
            return;
        };

        let trimmed = value.trim().to_string();

        if !trimmed.is_empty() {
            let result = self
                .store
                .update(cx, |store, cx| store.rename_chat(&chat_id, trimmed, cx));

            if let Err(err) = result {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Rename failed",
                        Some(err.to_string().into()),
                        cx,
                    );
                });
            }
        }

        cx.notify();
    }

    fn cancel_inline_rename(&mut self, cx: &mut Context<Self>) {
        if self.rename_chat_id.take().is_some() {
            cx.notify();
        }
    }

    fn close_more_menu(&mut self, cx: &mut Context<Self>) {
        if self.more_menu.is_open() {
            self.more_menu.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.more_menu,
                cx,
            );
        }
    }

    fn build_chat_markdown_export(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> Result<(String, String, PathBuf)> {
        let store = self.store.read(cx);

        let chat = store
            .chats()
            .iter()
            .find(|entry| &entry.chat_id == chat_id)
            .cloned()
            .context("Conversation not found")?;

        let workspace = store
            .workspaces()
            .iter()
            .find(|ws| ws.id == chat.workspace_id);

        let provider_name = store
            .provider_by_id(&chat.provider_id)
            .map(|provider| provider.name.clone());

        let items = store.bridge().load_full_transcript(chat_id)?;

        let meta = ChatExportMetadata {
            title: chat.title.clone(),
            workspace_name: workspace.map(|ws| ws.name.clone()),
            cwd: (!chat.cwd.trim().is_empty()).then(|| chat.cwd.clone()),
            provider_name,
            exported_at_ms: now_ms(),
        };

        let markdown = format_chat_as_markdown(&meta, &items);
        let filename = sanitize_export_filename(&meta.title);

        let default_dir = resolve_export_directory(
            workspace.map(|ws| ws.root_path.as_str()),
            meta.cwd.as_deref(),
        );

        Ok((markdown, filename, default_dir))
    }

    fn copy_chat_markdown(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        match self.build_chat_markdown_export(chat_id, cx) {
            Ok((markdown, _, _)) => {
                cx.write_to_clipboard(ClipboardItem::new_string(markdown));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "chat.copied_markdown_toast"),
                        None,
                        cx,
                    );
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "chat.export_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    fn export_chat_markdown(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let (markdown, suggested_name, default_dir) =
            match self.build_chat_markdown_export(chat_id, cx) {
                Ok(bundle) => bundle,
                Err(err) => {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "chat.export_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });

                    return;
                }
            };

        let path_rx = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |_this, cx| {
            let Ok(prompt_result) = path_rx.await else {
                return;
            };

            let target_path = match prompt_result {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "chat.export_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });

                    return;
                }
            };

            let write_path = target_path.clone();

            let write_result = cx
                .background_executor()
                .spawn(async move { fs::write(&write_path, markdown) })
                .await;

            match write_result {
                Ok(()) => {
                    let filename = target_path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&suggested_name)
                        .to_string();

                    let _ = overlays.update(cx, |overlays, cx| {
                        let title = tr!(cx, "chat.exported_markdown_toast", filename = filename);

                        overlays.push_toast(ToastTone::Success, title, None, cx);
                    });
                }
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "chat.export_failed"),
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

impl Render for TopbarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let slice = self.last_slice.clone();
        let is_dark = theme.is_dark();

        let left_inset = if cfg!(target_os = "macos") {
            px(MACOS_TITLEBAR_LEFT_INSET + 6.0)
        } else {
            px(12.0)
        };

        let left_zone_width = if slice.sidebar_open {
            px(slice.sidebar_width_px as f32)
        } else if cfg!(target_os = "macos") {
            px(MACOS_TITLEBAR_LEFT_INSET + 120.0)
        } else {
            px(128.0)
        };

        let locale_label = match slice.locale {
            ResolvedLocale::En => "中文",
            ResolvedLocale::ZhCn => "EN",
        };

        let appearance_icon = if is_dark {
            IconName::Sun
        } else {
            IconName::Moon
        };

        let store_sidebar = self.store.clone();
        let store_back = self.store.clone();
        let store_forward = self.store.clone();
        let store_theme = self.store.clone();
        let store_locale = self.store.clone();
        let overlays_search = self.overlays.clone();

        let breadcrumb = self.render_breadcrumb(&slice, cx);

        let left_zone_playback = if self.animate_left_zone {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let left_zone = div()
            .flex_shrink_0()
            .pl(left_inset)
            .pr(px(8.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(
                IconButton::new("topbar-toggle-sidebar", IconName::PanelLeft)
                    .size(UiSize::Sm)
                    .ghost()
                    .tooltip(tooltip_for_action(
                        tr!(cx, "nav.toggle_sidebar"),
                        ACTION_NAV_TOGGLE_SIDEBAR,
                        cx,
                    ))
                    .on_click(move |_event, _window, cx| {
                        store_sidebar.update(cx, |store, cx| {
                            store.toggle_sidebar(cx);
                        });
                    }),
            )
            .child(
                IconButton::new("topbar-nav-back", IconName::ArrowLeft)
                    .size(UiSize::Sm)
                    .ghost()
                    .disabled(!slice.can_go_back)
                    .tooltip(tooltip_for_action(tr!(cx, "nav.back"), ACTION_NAV_BACK, cx))
                    .on_click(move |_event, _window, cx| {
                        store_back.update(cx, |store, cx| {
                            store.go_back(cx);
                        });
                    }),
            )
            .child(
                IconButton::new("topbar-nav-forward", IconName::ArrowRight)
                    .size(UiSize::Sm)
                    .ghost()
                    .disabled(!slice.can_go_forward)
                    .tooltip(tooltip_for_action(
                        tr!(cx, "nav.forward"),
                        ACTION_NAV_FORWARD,
                        cx,
                    ))
                    .on_click(move |_event, _window, cx| {
                        store_forward.update(cx, |store, cx| {
                            store.go_forward(cx);
                        });
                    }),
            )
            .child(
                IconButton::new("topbar-quick-search", IconName::Search)
                    .size(UiSize::Sm)
                    .ghost()
                    .tooltip(tooltip_for_action(
                        tr!(cx, "nav.quick_search"),
                        ACTION_NAV_QUICK_SEARCH,
                        cx,
                    ))
                    .on_click(move |_event, _window, cx| {
                        overlays_search.update(cx, |overlays, cx| {
                            overlays.open_quick_search(cx);
                        });
                    }),
            )
            .with_spring(
                "topbar-left-zone-spring",
                SpringAnimation::new(SIDEBAR_SPRING)
                    .to(left_zone_width)
                    .with_epsilon(0.5)
                    .playback(left_zone_playback),
                |zone, current_width: Pixels| zone.w(current_width.max(px(0.0))),
            );

        let mut root = div()
            .flex()
            .items_center()
            .size_full()
            .bg(theme.bg_frame)
            .window_control_area(WindowControlArea::Drag)
            .child(left_zone)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .pl(px(8.0))
                    .pr(px(12.0))
                    .child(breadcrumb)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .child(
                                Button::new("topbar-toggle-locale", locale_label)
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .pill()
                                    .on_click(move |_event, _window, cx| {
                                        store_locale.update(cx, |store, cx| {
                                            store.toggle_locale(cx);
                                        });
                                    }),
                            )
                            .child(
                                IconButton::new("topbar-toggle-theme", appearance_icon)
                                    .size(UiSize::Sm)
                                    .ghost()
                                    .tooltip(tooltip_text(tr!(cx, "nav.toggle_appearance")))
                                    .on_click(move |_event, _window, cx| {
                                        store_theme.update(cx, |store, cx| {
                                            store.toggle_quick_appearance(cx);
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id("topbar-more-menu-trigger")
                                    .debug_selector(|| "topbar-more-menu-trigger".to_string())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();

                                            if this.more_menu.is_open() {
                                                this.close_more_menu(cx);
                                            } else {
                                                this.more_menu.open(
                                                    point(
                                                        event.position.x,
                                                        px(TITLEBAR_HEIGHT - 2.0),
                                                    ),
                                                    cx,
                                                );
                                            }
                                        }),
                                    )
                                    .child(
                                        IconButton::new(
                                            "topbar-more-menu-btn",
                                            IconName::EllipsisVertical,
                                        )
                                        .size(UiSize::Sm)
                                        .ghost()
                                        .tooltip(tooltip_text(tr!(cx, "nav.more_options"))),
                                    ),
                            ),
                    ),
            );

        if let Some((&position, is_open)) = self.more_menu.current() {
            let store_gallery = self.store.clone();
            let overlays_add_ws = self.overlays.clone();
            let overlays_settings = self.overlays.clone();
            let this_for_dismiss = cx.entity().clone();

            let mut items = Vec::new();

            if slice.active_surface == ActiveSurface::Workspace
                && let Some(chat_id) = slice.chat_id.clone()
            {
                let this_export = cx.entity().clone();
                let chat_for_export = chat_id.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "chat.export_markdown"), move |_window, cx| {
                        this_export.update(cx, |this, cx| {
                            this.export_chat_markdown(&chat_for_export, cx);
                        });
                    })
                    .with_icon(IconName::FileText)
                    .with_debug_selector("topbar-export-md"),
                );

                let this_copy = cx.entity().clone();
                let chat_for_copy = chat_id.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "chat.copy_markdown"), move |_window, cx| {
                        this_copy.update(cx, |this, cx| {
                            this.copy_chat_markdown(&chat_for_copy, cx);
                        });
                    })
                    .with_icon(IconName::Copy)
                    .with_debug_selector("topbar-copy-md"),
                );

                let this_rename = cx.entity().clone();

                let title_for_rename = slice
                    .chat_title
                    .clone()
                    .unwrap_or_else(|| "New Chat".to_string());

                items.push(
                    ContextMenuItem::action(tr!(cx, "chat.rename"), move |window, cx| {
                        this_rename.update(cx, |this, cx| {
                            this.begin_inline_rename(
                                chat_id.clone(),
                                &title_for_rename,
                                window,
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::Pencil)
                    .with_debug_selector("topbar-rename-chat"),
                );

                items.push(ContextMenuItem::Separator);
            }

            items.push(
                ContextMenuItem::action(tr!(cx, "workspace.add"), move |_window, cx| {
                    overlays_add_ws.update(cx, |overlays, cx| {
                        overlays.open_add_workspace(cx);
                    });
                })
                .with_icon(IconName::Folder),
            );

            items.push(ContextMenuItem::Separator);

            items.push(
                ContextMenuItem::action(tr!(cx, "nav.gallery"), move |_window, cx| {
                    store_gallery.update(cx, |store, cx| {
                        store.set_surface(ActiveSurface::Gallery, cx);
                    });
                })
                .with_icon(IconName::Palette),
            );

            items.push(
                ContextMenuItem::action(tr!(cx, "nav.settings"), move |_window, cx| {
                    overlays_settings.update(cx, |overlays, cx| {
                        overlays.open_settings(cx);
                    });
                })
                .with_icon(IconName::Settings),
            );

            root = root.child(
                ContextMenu::new("topbar-more-menu", position, items)
                    .open(is_open)
                    .on_dismiss(move |_window, cx| {
                        this_for_dismiss.update(cx, |this, cx| {
                            this.close_more_menu(cx);
                        });
                    }),
            );
        }

        root
    }
}

impl TopbarView {
    fn render_breadcrumb(&self, slice: &TopbarSlice, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let mut container = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .text_size(px(13.0));

        if slice.active_surface != ActiveSurface::Workspace {
            let section_label = match slice.active_surface {
                ActiveSurface::Workspace => SharedString::new_static(""),
                ActiveSurface::Gallery => tr!(cx, "nav.gallery"),
            };

            let store_home = self.store.clone();
            let fg_primary = theme.fg_primary;

            return container
                .child(
                    div()
                        .id("breadcrumb-root-app")
                        .cursor_pointer()
                        .text_color(theme.fg_muted)
                        .hover(move |style| style.text_color(fg_primary))
                        .on_click(move |_event, _window, cx| {
                            store_home.update(cx, |store, cx| {
                                store.set_surface(ActiveSurface::Workspace, cx);
                            });
                        })
                        .child("NiumaTerm"),
                )
                .child(div().text_color(theme.fg_muted).child("/"))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(section_label),
                );
        }

        let Some(ws_name) = slice.workspace_name.clone() else {
            return container.child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child("NiumaTerm"),
            );
        };

        let store_ws = self.store.clone();
        let ws_id = slice.workspace_id.clone();
        let fg_primary = theme.fg_primary;

        container = container.child(
            div()
                .id("breadcrumb-workspace")
                .cursor_pointer()
                .text_color(if slice.chat_title.is_some() {
                    theme.fg_muted
                } else {
                    theme.fg_primary
                })
                .font_weight(if slice.chat_title.is_some() {
                    FontWeight::NORMAL
                } else {
                    FontWeight::MEDIUM
                })
                .hover(move |style| style.text_color(fg_primary))
                .on_click(move |_event, _window, cx| {
                    if let Some(id) = &ws_id {
                        store_ws.update(cx, |store, cx| {
                            store.select_workspace(id, cx);
                        });
                    }
                })
                .child(ws_name),
        );

        let Some(chat_id) = slice.chat_id.clone() else {
            return container;
        };

        let chat_title = slice
            .chat_title
            .clone()
            .unwrap_or_else(|| "New Chat".to_string());

        container = container.child(div().text_color(theme.fg_muted).child("/"));

        if self.rename_chat_id.as_ref() == Some(&chat_id) {
            let input = self.rename_input.clone();

            return container.child(
                div()
                    .w(px(260.0))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();

                            this.cancel_inline_rename(cx);
                        }
                    }))
                    .child(input),
            );
        }

        let title_for_rename = chat_title.clone();
        let chat_id_for_rename = chat_id.clone();

        container.child(
            div()
                .id("breadcrumb-chat-title")
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        if event.click_count >= 2 {
                            cx.stop_propagation();

                            this.begin_inline_rename(
                                chat_id_for_rename.clone(),
                                &title_for_rename,
                                window,
                                cx,
                            );
                        }
                    }),
                )
                .child(chat_title),
        )
    }
}

fn resolve_export_directory(workspace_root: Option<&str>, cwd: Option<&str>) -> PathBuf {
    for candidate in [workspace_root, cwd].into_iter().flatten() {
        let path = PathBuf::from(candidate);

        if path.is_dir() {
            return path;
        }
    }

    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let desktop = home.join("Desktop");

        if desktop.is_dir() {
            return desktop;
        }

        if home.is_dir() {
            return home;
        }
    }

    env::temp_dir()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn tooltip_for_action(
    label: SharedString,
    action_id: &str,
    cx: &App,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let shortcut = shortcut_display_label(action_id, cx);

    move |_window, cx| {
        let mut view = TooltipView::new(label.clone());

        if let Some(key) = &shortcut {
            view = view.shortcut(key.clone());
        }

        cx.new(|_| view).into()
    }
}
