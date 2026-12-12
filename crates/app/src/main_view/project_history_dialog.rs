//! Modal workspace history dialog listing open, closed, and archived local conversations
//! with search, lifecycle filtering, and one-click reopen or permanent deletion.

use gpui::{
    App, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::id::{ChatId, WorkspaceId};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::ChatRecord;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconButton, IconName, ModalDialog, Scrollbar, SegmentOption,
    SegmentedControl, TextInputEvent, TextInputView, Theme, ToastTone, UiSize, UiTone,
    tooltip_text,
};

use super::ShellOverlayState;
use crate::app_store::{AppStore, display_chat_title, format_relative_time};
use crate::runtime_bridge::now_ms;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HistoryFilter {
    #[default]
    All,
    Open,
    Closed,
    Archived,
}

impl HistoryFilter {
    const ALL: [Self; 4] = [Self::All, Self::Open, Self::Closed, Self::Archived];

    fn matches(self, lifecycle: ChatLifecycle) -> bool {
        match self {
            Self::All => true,
            Self::Open => lifecycle == ChatLifecycle::Open,
            Self::Closed => lifecycle == ChatLifecycle::Closed,
            Self::Archived => lifecycle == ChatLifecycle::Archived,
        }
    }
}

pub(crate) struct ProjectHistoryDialog {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    workspace_id: Option<WorkspaceId>,
    query: String,
    filter: HistoryFilter,
    records: Vec<ChatRecord>,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProjectHistoryDialog {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(tr!(cx, "history.search_placeholder"))
        });

        let input_sub =
            cx.subscribe(
                &search_input,
                |this, _input, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed(value) => {
                        this.query = value.to_string();

                        cx.notify();
                    }
                    TextInputEvent::Submit(_) => {
                        this.activate_first_match(cx);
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
                this.reload_records(cx);

                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let (is_open, next_ws_id) = {
                let state = overlays.read(cx);

                (
                    state.is_project_history_open(),
                    state.project_history_workspace_id().cloned(),
                )
            };

            let ws_changed = next_ws_id.is_some() && this.workspace_id != next_ws_id;

            if ws_changed {
                this.workspace_id = next_ws_id;
            }

            if is_open && (!this.was_open || ws_changed) {
                this.reload_records(cx);
            }

            if this.was_open != is_open || ws_changed {
                this.was_open = is_open;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let input_for_locale = search_input.clone();

        let locale_sub = cx.observe_global::<UiLocale>(move |_this, cx| {
            let placeholder = tr!(cx, "history.search_placeholder");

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
            query: String::new(),
            filter: HistoryFilter::All,
            records: Vec::new(),
            was_open: false,
            _subscriptions: vec![input_sub, store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn reset_and_focus(
        &mut self,
        workspace_id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace_id = Some(workspace_id);

        self.query.clear();

        self.filter = HistoryFilter::All;

        self.reload_records(cx);

        self.search_input.update(cx, |input, cx| {
            input.clear(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn visible_record_count(&self, cx: &App) -> usize {
        self.filtered_records(cx).len()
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

        self.search_input.update(cx, |input, cx| {
            input.set_text(value, window, cx);
        });

        cx.notify();
    }

    fn reload_records(&mut self, cx: &Context<Self>) {
        let Some(workspace_id) = &self.workspace_id else {
            self.records.clear();

            return;
        };

        self.records = self
            .store
            .read(cx)
            .bridge()
            .list_workspace_history_chats(workspace_id)
            .unwrap_or_default();
    }

    fn filtered_records(&self, cx: &App) -> Vec<&ChatRecord> {
        let store = self.store.read(cx);
        let needle = self.query.trim().to_lowercase();

        self.records
            .iter()
            .filter(|record| self.filter.matches(record.lifecycle))
            .filter(|record| {
                if needle.is_empty() {
                    return true;
                }

                let title = display_chat_title(record.effective_title(), cx).to_lowercase();

                if title.contains(&needle) {
                    return true;
                }

                record
                    .provider_id
                    .as_ref()
                    .and_then(|id| store.provider_by_id(id))
                    .is_some_and(|provider| provider.name.to_lowercase().contains(&needle))
            })
            .collect()
    }

    fn activate_first_match(&mut self, cx: &mut Context<Self>) {
        let first = self
            .filtered_records(cx)
            .first()
            .map(|record| (record.chat_id.clone(), record.lifecycle));

        if let Some((chat_id, lifecycle)) = first {
            self.open_or_reopen_chat(&chat_id, lifecycle, cx);
        }
    }

    fn open_or_reopen_chat(
        &mut self,
        chat_id: &ChatId,
        lifecycle: ChatLifecycle,
        cx: &mut Context<Self>,
    ) {
        let result = if lifecycle == ChatLifecycle::Open {
            self.store.update(cx, |store, cx| {
                store.select_chat(chat_id, cx);
            });

            Ok(false)
        } else {
            self.store
                .update(cx, |store, cx| store.reopen_chat_from_history(chat_id, cx))
                .map(|_| true)
        };

        match result {
            Ok(reopened) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);

                    if reopened {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "history.reopened_toast"),
                            None,
                            cx,
                        );
                    }
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Failed to open conversation",
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }
}

impl Render for ProjectHistoryDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_open = self.overlays.read(cx).is_project_history_open();
        let current_ms = now_ms();

        let workspace_name = self
            .workspace_id
            .as_ref()
            .and_then(|ws_id| {
                self.store
                    .read(cx)
                    .workspaces()
                    .iter()
                    .find(|ws| &ws.id == ws_id)
                    .map(|ws| ws.name.clone())
            })
            .unwrap_or_default();

        let filtered = self.filtered_records(cx);
        let total_count = self.records.len();

        let filter_index = HistoryFilter::ALL
            .iter()
            .position(|&candidate| candidate == self.filter)
            .unwrap_or(0);

        let filter_bar = SegmentedControl::new(
            "project-history-filter",
            vec![
                SegmentOption::text(tr!(cx, "history.filter_all")),
                SegmentOption::text(tr!(cx, "history.filter_open")),
                SegmentOption::text(tr!(cx, "history.filter_closed")),
                SegmentOption::text(tr!(cx, "history.filter_archived")),
            ],
            filter_index,
        )
        .on_select(cx.listener(|this, &index: &usize, _window, cx| {
            if let Some(&next) = HistoryFilter::ALL.get(index)
                && this.filter != next
            {
                this.filter = next;

                cx.notify();
            }
        }));

        let store_ref = self.store.read(cx);
        let row_hover_bg = theme.bg_control;

        let mut list = div().flex().flex_col().gap(px(4.0)).pb(px(4.0));

        if filtered.is_empty() {
            list = list.child(
                div()
                    .py(px(36.0))
                    .text_center()
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "history.empty")),
            );
        } else {
            for record in filtered {
                let provider = record
                    .provider_id
                    .as_ref()
                    .and_then(|id| store_ref.provider_by_id(id));

                let logo_hint = provider
                    .map(|p| p.icon.as_str())
                    .or(Some(record.provider_kind.as_str()));

                let accent = provider.and_then(|p| p.accent_color.as_deref());

                let provider_name = provider
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| record.provider_kind.as_str().to_string());

                let logo = ProviderLogo::resolve(Some(record.provider_kind), logo_hint);

                let display_title = display_chat_title(record.effective_title(), cx);
                let title_for_delete = display_title.to_string();
                let relative = format_relative_time(record.updated_at_ms, current_ms);
                let lifecycle = record.lifecycle;
                let is_fork = record.parent_chat_id.is_some();

                let (status_label, status_tone, action_label) = match lifecycle {
                    ChatLifecycle::Open => (
                        tr!(cx, "history.status_open"),
                        UiTone::Ok,
                        tr!(cx, "history.open_tab"),
                    ),
                    ChatLifecycle::Closed => (
                        tr!(cx, "history.status_closed"),
                        UiTone::Neutral,
                        tr!(cx, "history.reopen"),
                    ),
                    ChatLifecycle::Archived => (
                        tr!(cx, "history.status_archived"),
                        UiTone::Warn,
                        tr!(cx, "history.unarchive"),
                    ),
                };

                let chat_id_row = record.chat_id.clone();
                let chat_id_btn = record.chat_id.clone();
                let chat_id_del = record.chat_id.clone();
                let overlays_del = self.overlays.clone();

                let mut title_row = div().flex().items_center().gap(px(6.0)).min_w_0();

                if is_fork {
                    title_row = title_row.child(
                        Icon::new(IconName::GitFork)
                            .size(px(11.5))
                            .color(theme.fg_muted),
                    );
                }

                title_row = title_row.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(display_title),
                );

                let row = div()
                    .id(SharedString::from(format!(
                        "project-history-row-{}",
                        record.chat_id.as_str()
                    )))
                    .debug_selector({
                        let id = record.chat_id.clone();

                        move || format!("project-history-row:{}", id.as_str())
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .cursor_pointer()
                    .hover(move |style| style.bg(row_hover_bg))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.open_or_reopen_chat(&chat_id_row, lifecycle, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .flex_1()
                            .min_w_0()
                            .child(
                                ProviderIcon::new(logo)
                                    .size(px(15.0))
                                    .color(theme.fg_secondary)
                                    .accent_css(accent),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .flex_1()
                                    .min_w_0()
                                    .child(title_row)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(11.5))
                                            .text_color(theme.fg_muted)
                                            .child(provider_name)
                                            .child("·")
                                            .child(relative),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(Badge::new(status_label).tone(status_tone))
                            .child(
                                div()
                                    .debug_selector({
                                        let id = record.chat_id.clone();

                                        move || format!("project-history-open:{}", id.as_str())
                                    })
                                    .child(
                                        Button::new(
                                            SharedString::from(format!(
                                                "history-open-{}",
                                                record.chat_id.as_str()
                                            )),
                                            action_label,
                                        )
                                        .size(UiSize::Xs)
                                        .secondary()
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.open_or_reopen_chat(
                                                    &chat_id_btn,
                                                    lifecycle,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                IconButton::new(
                                    SharedString::from(format!(
                                        "history-delete-{}",
                                        record.chat_id.as_str()
                                    )),
                                    IconName::Trash,
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_text(tr!(cx, "chat.delete")))
                                .on_click(
                                    move |_event, _window, cx| {
                                        overlays_del.update(cx, |overlays, cx| {
                                            overlays.confirm_delete_chat(
                                                chat_id_del.clone(),
                                                title_for_delete.clone(),
                                                cx,
                                            );
                                        });
                                    },
                                ),
                            ),
                    );

                list = list.child(row);
            }
        }

        let import_ws_id = self.workspace_id.clone();
        let overlays_import = self.overlays.clone();

        let filter_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .child(filter_bar)
            .child(
                div()
                    .debug_selector(|| "project-history-import-external-btn".to_string())
                    .child(
                        Button::new(
                            "project-history-import-external",
                            tr!(cx, "external_sessions.import_from_history"),
                        )
                        .size(UiSize::Xs)
                        .outline()
                        .icon(IconName::History)
                        .on_click(move |_ev, _window, cx| {
                            overlays_import.update(cx, |overlays, cx| {
                                overlays.open_external_sessions_settings(import_ws_id.clone(), cx);
                            });
                        }),
                    ),
            );

        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();

                    this.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                }
            }))
            .child(self.search_input.clone())
            .child(filter_row)
            .child(
                div()
                    .relative()
                    .h(px(340.0))
                    .child(
                        div()
                            .id("project-history-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(list),
                    )
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
            );

        let overlays_close = self.overlays.clone();

        ModalDialog::new("project-history-modal")
            .open(is_open)
            .width(px(600.0))
            .title(tr!(cx, "history.title"))
            .subtitle(tr!(
                cx,
                "history.subtitle",
                workspace = workspace_name.as_str(),
                count = total_count
            ))
            .body(body)
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}
