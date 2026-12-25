//! Modal workspace history dialog listing open, closed, and archived local conversations
//! with search, lifecycle filtering, and one-click reopen or permanent deletion.

use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, div, px,
};
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{ResolvedLocale, UiLocale, tr};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::ChatRecord;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconButton, IconName, PickerList, TextInputEvent,
    TextInputView, Theme, ToastTone, UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use super::settings_helpers::{
    OverlayToastExt, enum_segmented_control, new_search_input_with_locale, picker_modal_dialog,
    reset_and_focus_search_input, resolve_chat_provider_meta,
};
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, display_chat_title, format_relative_time};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HistoryFilter {
    #[default]
    All,
    Open,
    Closed,
    Archived,
}

impl HistoryFilter {
    fn matches(self, lifecycle: ChatLifecycle) -> bool {
        match self {
            Self::All => true,
            Self::Open => lifecycle == ChatLifecycle::Open,
            Self::Closed => lifecycle == ChatLifecycle::Closed,
            Self::Archived => lifecycle == ChatLifecycle::Archived,
        }
    }
}

struct IndexedHistoryRow {
    lifecycle: ChatLifecycle,
    display_title: SharedString,
    title_lower: String,
    provider_name: SharedString,
    provider_name_lower: String,
    provider_logo: Option<ProviderLogo>,
    provider_accent: Option<String>,
}

struct IndexedHistoryCache {
    records_rev: u64,
    providers_rev: u64,
    locale: ResolvedLocale,
    rows: Vec<IndexedHistoryRow>,
}

struct FilteredHistoryCache {
    records_rev: u64,
    providers_rev: u64,
    locale: ResolvedLocale,
    query: String,
    filter: HistoryFilter,
    indices: Vec<usize>,
}

pub(crate) struct ProjectHistoryDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    workspace_id: Option<WorkspaceId>,
    query: String,
    filter: HistoryFilter,
    records: Vec<ChatRecord>,
    records_rev: u64,
    reload_gen: u64,
    reload_task: Option<Task<()>>,
    indexed_cache: Option<IndexedHistoryCache>,
    filtered_cache: Option<FilteredHistoryCache>,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProjectHistoryDialog {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (search_input, locale_sub) = new_search_input_with_locale(
            "history.search_placeholder",
            |this: &Self| this.was_open,
            cx,
        );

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

        let mut last_catalog_revs = {
            let s = store.read(cx);
            (s.chats_catalog_revision(), s.providers_revision())
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let revs = {
                let s = store.read(cx);
                (s.chats_catalog_revision(), s.providers_revision())
            };

            if revs == last_catalog_revs {
                return;
            }

            last_catalog_revs = revs;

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
            } else if !is_open && this.was_open {
                this.reload_gen = this.reload_gen.wrapping_add(1);
                this.reload_task = None;
            }

            if this.was_open != is_open || ws_changed {
                this.was_open = is_open;
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.was_open {
                cx.notify();
            }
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
            records_rev: 0,
            reload_gen: 0,
            reload_task: None,
            indexed_cache: None,
            filtered_cache: None,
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
        reset_and_focus_search_input(&self.search_input, window, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn visible_record_count(&self, cx: &App) -> usize {
        let store = self.store.read(cx);
        let providers_rev = store.providers_revision();
        let locale = cx.global::<UiLocale>().0;

        if let Some(cache) = &self.filtered_cache
            && cache.records_rev == self.records_rev
            && cache.providers_rev == providers_rev
            && cache.locale == locale
            && cache.filter == self.filter
            && cache.query == self.query
        {
            return cache.indices.len();
        }
        if let Some(indexed) = &self.indexed_cache
            && indexed.records_rev == self.records_rev
            && indexed.providers_rev == providers_rev
            && indexed.locale == locale
        {
            return self.compute_filtered_indices(&indexed.rows).len();
        }

        let rows = self.build_indexed_rows(cx);
        self.compute_filtered_indices(&rows).len()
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

    fn reload_records(&mut self, cx: &mut Context<Self>) {
        self.reload_gen = self.reload_gen.wrapping_add(1);
        let generation = self.reload_gen;

        let Some(workspace_id) = self.workspace_id.clone() else {
            self.reload_task = None;
            self.records.clear();
            self.records_rev = self.records_rev.wrapping_add(1);
            self.indexed_cache = None;
            self.filtered_cache = None;
            return;
        };

        let bridge = self.store.read(cx).runtime().clone();

        self.reload_task = Some(cx.spawn(async move |this, cx| {
            let records = bridge
                .list_workspace_chat_history(&workspace_id)
                .await
                .unwrap_or_default();

            let _ = this.update(cx, |this, cx| {
                if this.reload_gen != generation
                    || this.workspace_id.as_ref() != Some(&workspace_id)
                {
                    return;
                }

                this.reload_task = None;
                this.records = records;
                this.records_rev = this.records_rev.wrapping_add(1);
                this.indexed_cache = None;
                this.filtered_cache = None;
                cx.notify();
            });
        }));
    }

    fn build_indexed_rows(&self, cx: &App) -> Vec<IndexedHistoryRow> {
        let store_ref = self.store.read(cx);

        self.records
            .iter()
            .map(|record| {
                let display_title = display_chat_title(record.effective_title(), cx);
                let title_lower = display_title.to_lowercase();

                let (provider_name, provider_logo, provider_accent) = resolve_chat_provider_meta(
                    store_ref,
                    record.provider_id.as_ref(),
                    record.provider_type,
                );
                let provider_name_lower = provider_name.to_lowercase();

                IndexedHistoryRow {
                    lifecycle: record.lifecycle,
                    display_title,
                    title_lower,
                    provider_name: SharedString::from(provider_name),
                    provider_name_lower,
                    provider_logo,
                    provider_accent,
                }
            })
            .collect()
    }

    fn ensure_indexed_rows(&mut self, cx: &App) {
        let providers_rev = self.store.read(cx).providers_revision();
        let locale = cx.global::<UiLocale>().0;

        let valid = self.indexed_cache.as_ref().is_some_and(|cache| {
            cache.records_rev == self.records_rev
                && cache.providers_rev == providers_rev
                && cache.locale == locale
        });

        if valid {
            return;
        }

        let rows = self.build_indexed_rows(cx);

        self.indexed_cache = Some(IndexedHistoryCache {
            records_rev: self.records_rev,
            providers_rev,
            locale,
            rows,
        });
    }

    fn compute_filtered_indices(&self, indexed_rows: &[IndexedHistoryRow]) -> Vec<usize> {
        let needle = self.query.trim().to_lowercase();

        indexed_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| self.filter.matches(row.lifecycle))
            .filter(|(_, row)| {
                needle.is_empty()
                    || row.title_lower.contains(&needle)
                    || row.provider_name_lower.contains(&needle)
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    fn ensure_filtered_indices(&mut self, cx: &App) -> &[usize] {
        self.ensure_indexed_rows(cx);
        let providers_rev = self.store.read(cx).providers_revision();
        let locale = cx.global::<UiLocale>().0;

        let valid = self.filtered_cache.as_ref().is_some_and(|cache| {
            cache.records_rev == self.records_rev
                && cache.providers_rev == providers_rev
                && cache.locale == locale
                && cache.filter == self.filter
                && cache.query == self.query
        });

        if !valid {
            let indexed_rows = &self
                .indexed_cache
                .as_ref()
                .expect("indexed cache populated above")
                .rows;
            let indices = self.compute_filtered_indices(indexed_rows);

            self.filtered_cache = Some(FilteredHistoryCache {
                records_rev: self.records_rev,
                providers_rev,
                locale,
                query: self.query.clone(),
                filter: self.filter,
                indices,
            });
        }

        &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .indices
    }

    fn activate_first_match(&mut self, cx: &mut Context<Self>) {
        let first_idx = self.ensure_filtered_indices(cx).first().copied();
        let first = first_idx
            .and_then(|idx| self.records.get(idx))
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
        if lifecycle == ChatLifecycle::Open {
            self.store.update(cx, |store, cx| {
                store.select_chat(chat_id, cx);
            });
            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_dialogs(cx);
            });

            return;
        }

        let task = self
            .store
            .update(cx, |store, cx| store.reopen_chat_from_history(chat_id, cx));

        cx.spawn(async move |this, cx| {
            let result = task.await;

            let _ = this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);

                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "history.reopened_toast"),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    this.overlays.toast_err(
                        "Failed to open conversation",
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                }
            });
        })
        .detach();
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

        self.ensure_filtered_indices(cx);

        let filtered_indices = &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .indices;

        let total_count = self.records.len();

        let entity = cx.entity().downgrade();

        let filter_bar = enum_segmented_control(
            "project-history-filter",
            &[
                (HistoryFilter::All, tr!(cx, "history.filter_all")),
                (HistoryFilter::Open, tr!(cx, "history.filter_open")),
                (HistoryFilter::Closed, tr!(cx, "history.filter_closed")),
                (HistoryFilter::Archived, tr!(cx, "history.filter_archived")),
            ],
            self.filter,
            move |next, _window, cx| {
                let _ = entity.update(cx, |this, cx| {
                    if this.filter != next {
                        this.filter = next;
                        cx.notify();
                    }
                });
            },
        );

        let indexed_rows = &self
            .indexed_cache
            .as_ref()
            .expect("indexed cache populated above")
            .rows;

        let row_hover_bg = theme.bg_control;
        let mut list = div().flex().flex_col().gap(px(4.0)).pb(px(4.0));

        if filtered_indices.is_empty() {
            list = list.child(
                div()
                    .py(px(36.0))
                    .text_center()
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "history.empty")),
            );
        } else {
            for &record_idx in filtered_indices {
                let record = &self.records[record_idx];
                let indexed = &indexed_rows[record_idx];

                let display_title = indexed.display_title.clone();
                let title_for_delete = display_title.to_string();
                let provider_name = indexed.provider_name.clone();
                let logo = indexed.provider_logo;
                let accent = indexed.provider_accent.as_deref();
                let relative = format_relative_time(record.updated_at_ms, current_ms);
                let lifecycle = indexed.lifecycle;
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
                        .truncate()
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
                                Button::new(
                                    SharedString::from(format!(
                                        "history-open-{}",
                                        record.chat_id.as_str()
                                    )),
                                    action_label,
                                )
                                .debug_selector({
                                    let id = record.chat_id.clone();
                                    move || format!("project-history-open:{}", id.as_str())
                                })
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(cx.listener(
                                    move |this, _event, _window, cx| {
                                        this.open_or_reopen_chat(&chat_id_btn, lifecycle, cx);
                                    },
                                )),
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
                Button::new(
                    "project-history-import-external",
                    tr!(cx, "external_sessions.import_from_history"),
                )
                .debug_selector(|| "project-history-import-external-btn".to_string())
                .size(UiSize::Xs)
                .outline()
                .icon(IconName::History)
                .on_click(move |_ev, _window, cx| {
                    overlays_import.update(cx, |overlays, cx| {
                        overlays.open_external_sessions_settings(import_ws_id.clone(), cx);
                    });
                }),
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
            .child(PickerList::new(
                "project-history-scroll",
                self.scroll_handle.clone(),
                px(340.0),
                list,
            ));

        let overlays_close = self.overlays.clone();

        picker_modal_dialog(
            "project-history-modal",
            px(600.0),
            is_open,
            tr!(cx, "history.title"),
            Some(tr!(
                cx,
                "history.subtitle",
                workspace = workspace_name.as_str(),
                count = total_count
            )),
            body,
            overlays_close,
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_base::id::ExternalChatId;
    use nmd_protocol::chat::ChatBackendMeta;
    use nmd_protocol::provider::ProviderType;
    use nmd_protocol::workspace::ChatType;
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    fn test_history_record(
        id: &str,
        ty: ProviderType,
        title: &str,
        lifecycle: ChatLifecycle,
    ) -> ChatRecord {
        ChatRecord {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from("w-1"),
            provider_id: None,
            provider_type: ty,
            external_chat_id: ExternalChatId::from(id),
            cwd: "/tmp".into(),
            title: title.into(),
            custom_title: None,
            lifecycle,
            hibernated: false,
            pinned: false,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 10,
            last_activity_at_ms: None,
            archived_at_ms: None,
        }
    }

    #[gpui::test]
    async fn history_dialog_reuses_indexed_rows_across_search_keystrokes(cx: &mut TestAppContext) {
        init_test_app(cx);
        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let dialog = view.read_with(cx, |v, _| v.project_history().clone());

        let (rows_ptr, initial_matches) = dialog.update(cx, |d, cx| {
            d.records = vec![
                test_history_record(
                    "c-1",
                    ProviderType::Claude,
                    "Fix Terminal Crash",
                    ChatLifecycle::Open,
                ),
                test_history_record(
                    "c-2",
                    ProviderType::Codex,
                    "Refactor Theme Picker",
                    ChatLifecycle::Closed,
                ),
            ];

            d.records_rev = d.records_rev.wrapping_add(1);
            let matches = d.ensure_filtered_indices(cx).len();
            let ptr = d.indexed_cache.as_ref().unwrap().rows.as_ptr();
            (ptr, matches)
        });
        assert_eq!(initial_matches, 2);

        // Changing query and filter keeps the pre-indexed row buffer intact without rebuilding.
        dialog.update(cx, |d, cx| {
            d.query = "CODEX".into();
            let indices = d.ensure_filtered_indices(cx).to_vec();
            assert_eq!(indices, vec![1]);
            assert_eq!(d.indexed_cache.as_ref().unwrap().rows.as_ptr(), rows_ptr);
            d.query = "terminal".into();
            d.filter = HistoryFilter::Open;
            let indices = d.ensure_filtered_indices(cx).to_vec();
            assert_eq!(indices, vec![0]);
            assert_eq!(d.indexed_cache.as_ref().unwrap().rows.as_ptr(), rows_ptr);
        });
    }
}
