//! Modal dialog opened by `/resume` to browse and restore saved conversations in a workspace.

use gpui::{
    App, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, px,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::id::{ChatId, WorkspaceId};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_ui::{
    ActiveTheme, Badge, Icon, IconName, ModalDialog, Scrollbar, TextInputEvent, TextInputView,
    Theme, ToastTone, UiTone,
};

use super::ShellOverlayState;
use crate::app_store::{AppStore, display_chat_title, format_relative_time};
use crate::runtime_bridge::now_ms;

#[derive(Clone, Debug)]
struct ResumeSessionRow {
    chat_id: ChatId,
    title: String,
    provider_name: String,
    provider_logo: Option<ProviderLogo>,
    lifecycle: ChatLifecycle,
    is_active: bool,
    updated_at_ms: u64,
}

pub(crate) struct ResumeSessionDialog {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    workspace_id: Option<WorkspaceId>,
    entries: Vec<ResumeSessionRow>,
    query: String,
    selected_index: usize,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl ResumeSessionDialog {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(tr!(cx, "resume.placeholder"))
        });

        let input_sub =
            cx.subscribe(
                &search_input,
                |this, _input, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed(value) => {
                        this.query = value.to_string();
                        this.selected_index = 0;

                        cx.notify();
                    }
                    TextInputEvent::Submit(_) => {
                        this.activate_selected(cx);
                    }
                    TextInputEvent::Escape => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    }
                },
            );

        let store_sub = cx.observe(&store, |this, _store, cx| {
            if this.was_open {
                this.reload_entries(cx);

                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let state = overlays.read(cx);
            let is_open = state.is_resume_session_open();
            let next_workspace = state.resume_session_workspace_id().cloned();

            if this.was_open != is_open || (is_open && this.workspace_id != next_workspace) {
                this.was_open = is_open;
                this.workspace_id = next_workspace;

                if is_open {
                    this.reload_entries(cx);
                }

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let input_for_locale = search_input.clone();

        let locale_sub = cx.observe_global::<UiLocale>(move |_this, cx| {
            let placeholder = tr!(cx, "resume.placeholder");

            input_for_locale.update(cx, |input, cx| {
                input.set_placeholder(placeholder, cx);
            });

            cx.notify();
        });

        Self {
            store,
            overlays,
            search_input,
            scroll_handle: ScrollHandle::new(),
            workspace_id: None,
            entries: Vec::new(),
            query: String::new(),
            selected_index: 0,
            was_open: false,
            _subscriptions: vec![input_sub, store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn open_and_focus(
        &mut self,
        workspace_id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace_id = Some(workspace_id);

        self.query.clear();

        self.selected_index = 0;

        self.reload_entries(cx);

        self.search_input.update(cx, |input, cx| {
            input.clear(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn reload_entries(&mut self, cx: &Context<Self>) {
        let Some(workspace_id) = self.workspace_id.as_ref() else {
            self.entries.clear();

            return;
        };

        let store = self.store.read(cx);
        let active_chat_id = store.active_chat_id().cloned();

        let records = store
            .bridge()
            .list_workspace_chat_history(workspace_id)
            .unwrap_or_default();

        let mut rows: Vec<ResumeSessionRow> = records
            .into_iter()
            .map(|record| {
                let provider = record
                    .provider_id
                    .as_ref()
                    .and_then(|id| store.provider_by_id(id));

                let provider_name = provider
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| record.provider_kind.as_str().to_string());

                let provider_logo = provider
                    .and_then(|p| {
                        ProviderLogo::resolve(Some(p.kind()), Some(&p.icon))
                            .or_else(|| ProviderLogo::resolve(Some(p.kind()), Some(&p.name)))
                    })
                    .or_else(|| ProviderLogo::resolve(Some(record.provider_kind), None));

                let is_active = active_chat_id.as_ref() == Some(&record.chat_id);
                let title = display_chat_title(record.effective_title(), cx).to_string();

                ResumeSessionRow {
                    chat_id: record.chat_id,
                    title,
                    provider_name,
                    provider_logo,
                    lifecycle: record.lifecycle,
                    is_active,
                    updated_at_ms: record.updated_at_ms,
                }
            })
            .collect();

        rows.sort_by(|left, right| {
            lifecycle_sort_rank(left)
                .cmp(&lifecycle_sort_rank(right))
                .then_with(|| right.updated_at_ms.cmp(&left.updated_at_ms))
        });

        self.entries = rows;

        if self.selected_index >= self.entries.len() {
            self.selected_index = 0;
        }
    }

    fn filtered_entries(&self, cx: &App) -> Vec<&ResumeSessionRow> {
        let terms: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();

        if terms.is_empty() {
            return self.entries.iter().collect();
        }

        self.entries
            .iter()
            .filter(|entry| {
                let title = entry.title.to_ascii_lowercase();
                let provider = entry.provider_name.to_ascii_lowercase();
                let status = status_badge_label(entry, cx).to_ascii_lowercase();

                terms.iter().all(|term| {
                    title.contains(term) || provider.contains(term) || status.contains(term)
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn set_query_for_test(
        &mut self,
        query: impl Into<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let value = query.into();

        self.query = value.clone();
        self.selected_index = 0;

        self.search_input.update(cx, |input, cx| {
            input.set_text(value, window, cx);
        });

        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn match_count(&self, cx: &App) -> usize {
        self.filtered_entries(cx).len()
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let filtered = self.filtered_entries(cx);

        let Some(entry) = filtered.get(self.selected_index) else {
            return;
        };

        let target_id = entry.chat_id.clone();

        self.activate_chat(&target_id, cx);
    }

    fn activate_chat(&self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let result = self
            .store
            .update(cx, |store, cx| store.resume_saved_chat(chat_id, cx));

        match result {
            Ok(_) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "resume.restore_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.filtered_entries(cx).len();

        if count == 0 {
            self.selected_index = 0;

            return;
        }

        let current = self.selected_index.min(count - 1) as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;

        self.selected_index = next;

        cx.notify();
    }
}

impl Render for ResumeSessionDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let filtered = self.filtered_entries(cx);
        let selected_index = self.selected_index.min(filtered.len().saturating_sub(1));
        let overlays_close = self.overlays.clone();
        let hover_bg = theme.bg_control_hover;
        let current_ms = now_ms();

        let workspace_name = self.workspace_id.as_ref().and_then(|ws_id| {
            self.store
                .read(cx)
                .workspaces()
                .iter()
                .find(|ws| &ws.id == ws_id)
                .map(|ws| ws.name.clone())
        });

        let title = match workspace_name {
            Some(name) if !name.trim().is_empty() => {
                tr!(cx, "resume.title_workspace", workspace = name)
            }
            _ => tr!(cx, "resume.title"),
        };

        let mut list = div().flex().flex_col().gap(px(2.0)).pb(px(4.0));

        if filtered.is_empty() {
            list = list.child(
                div()
                    .debug_selector(|| "resume-session-empty".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(160.0))
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "resume.empty")),
            );
        } else {
            for (index, entry) in filtered.iter().enumerate() {
                let is_selected = index == selected_index;
                let chat_id = entry.chat_id.clone();
                let status_label = status_badge_label(entry, cx);
                let status_tone = status_badge_tone(entry);
                let relative = format_relative_time(entry.updated_at_ms, current_ms);

                let leading = if let Some(logo) = entry.provider_logo {
                    ProviderIcon::new(Some(logo))
                        .size(px(15.0))
                        .into_any_element()
                } else {
                    Icon::new(IconName::Bot)
                        .size(px(15.0))
                        .color(theme.fg_muted)
                        .into_any_element()
                };

                let row_bg = if is_selected {
                    theme.bg_control
                } else {
                    theme.bg_panel
                };

                let row = div()
                    .id(("resume-session-row", index))
                    .debug_selector(move || format!("resume-session-row:{index}"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(row_bg)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                        if *hovered && this.selected_index != index {
                            this.selected_index = index;

                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.activate_chat(&chat_id, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .flex_1()
                            .min_w_0()
                            .child(leading)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .text_ellipsis()
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.fg_primary)
                                                    .child(entry.title.clone()),
                                            )
                                            .child(Badge::new(status_label).tone(status_tone)),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(11.5))
                                            .text_color(theme.fg_muted)
                                            .child(entry.provider_name.clone()),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(relative),
                    );

                list = list.child(row);
            }
        }

        let body = div()
            .debug_selector(|| "resume-session-modal".to_string())
            .flex()
            .flex_col()
            .gap(px(12.0))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                match event.keystroke.key.as_str() {
                    "down" => {
                        cx.stop_propagation();

                        this.move_selection(1, cx);
                    }
                    "up" => {
                        cx.stop_propagation();

                        this.move_selection(-1, cx);
                    }
                    "escape" => {
                        cx.stop_propagation();

                        this.overlays.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    }
                    _ => {}
                }
            }))
            .child(self.search_input.clone())
            .child(
                div()
                    .relative()
                    .h(px(300.0))
                    .child(
                        div()
                            .id("resume-session-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(list),
                    )
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
            );

        let is_open = self.overlays.read(cx).is_resume_session_open();

        ModalDialog::new("resume-session-modal")
            .width(px(540.0))
            .open(is_open)
            .title(title)
            .body(body)
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}

fn lifecycle_sort_rank(row: &ResumeSessionRow) -> u8 {
    match row.lifecycle {
        ChatLifecycle::Closed => 0,
        ChatLifecycle::Open if !row.is_active => 1,
        ChatLifecycle::Open => 2,
        ChatLifecycle::Archived => 3,
    }
}

fn status_badge_label(row: &ResumeSessionRow, cx: &App) -> SharedString {
    if row.is_active {
        tr!(cx, "resume.status_current")
    } else {
        match row.lifecycle {
            ChatLifecycle::Open => tr!(cx, "resume.status_open"),
            ChatLifecycle::Closed => tr!(cx, "resume.status_closed"),
            ChatLifecycle::Archived => tr!(cx, "resume.status_archived"),
        }
    }
}

fn status_badge_tone(row: &ResumeSessionRow) -> UiTone {
    if row.is_active {
        UiTone::Accent
    } else {
        match row.lifecycle {
            ChatLifecycle::Open => UiTone::Ok,
            ChatLifecycle::Closed => UiTone::Neutral,
            ChatLifecycle::Archived => UiTone::Warn,
        }
    }
}
