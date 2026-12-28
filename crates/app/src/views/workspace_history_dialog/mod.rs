//! Unified workspace history and `/resume` picker modal backed by `WorkspaceHistoryLoader`
//! with cached row indexing, lifecycle filtering, and keyboard selection.

mod index;
mod rows;

use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, ScrollHandle, Styled, Subscription,
    Window, div, px,
};
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat_ui::chat_lifecycle_sort_rank;
#[cfg(test)]
use nmd_i18n::UiLocale;
use nmd_i18n::tr;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::ChatRecord;
#[cfg(test)]
use nmd_ui::tokenize_search_query;
use nmd_ui::{
    ActiveTheme, Button, IconName, IndexedFilterCache, SearchablePickerBody, SegmentedControl,
    TextInputEvent, TextInputView, Theme, UiSize, h_between_gap, step_selectable_index, v_stack,
};

use self::index::{HistoryFilter, HistoryFilterKey, IndexedHistoryCache, filter_history_rows};
use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::picker_helpers::{
    WorkspaceHistoryLoader, new_search_input_with_locale, picker_empty_state, picker_modal_dialog,
    reset_and_focus_search_input, resolve_workspace_name,
};
use crate::views::view_helpers::reopen_chat_and_dismiss;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryDialogMode {
    ProjectHistory,
    ResumeSession,
}

pub(crate) struct WorkspaceHistoryDialog {
    mode: HistoryDialogMode,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    workspace_id: Option<WorkspaceId>,
    source_chat_id: Option<ChatId>,
    query: String,
    filter: HistoryFilter,
    selected_index: usize,
    records: Vec<ChatRecord>,
    records_rev: u64,
    loader: WorkspaceHistoryLoader,
    indexed_cache: Option<IndexedHistoryCache>,
    filtered_cache: IndexedFilterCache<HistoryFilterKey>,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceHistoryDialog {
    pub fn new(
        mode: HistoryDialogMode,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder_key = match mode {
            HistoryDialogMode::ProjectHistory => "history.search_placeholder",
            HistoryDialogMode::ResumeSession => "resume.placeholder",
        };

        let (search_input, locale_sub) =
            new_search_input_with_locale(placeholder_key, |this: &Self| this.was_open, cx);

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
            let (is_open, next_ws, next_source) = {
                let state = overlays.read(cx);

                match this.mode {
                    HistoryDialogMode::ProjectHistory => (
                        state.is_project_history_open(),
                        state.project_history_workspace_id().cloned(),
                        None,
                    ),
                    HistoryDialogMode::ResumeSession => (
                        state.is_resume_session_open(),
                        state.resume_session_workspace_id().cloned(),
                        state.resume_session_source_chat_id().cloned(),
                    ),
                }
            };

            let target_changed = match this.mode {
                HistoryDialogMode::ProjectHistory => {
                    next_ws.is_some() && this.workspace_id != next_ws
                }
                HistoryDialogMode::ResumeSession => {
                    is_open && (this.workspace_id != next_ws || this.source_chat_id != next_source)
                }
            };

            if this.was_open != is_open || target_changed {
                if target_changed || this.mode == HistoryDialogMode::ResumeSession {
                    this.workspace_id = next_ws;
                    this.source_chat_id = next_source;
                }

                if is_open && (!this.was_open || target_changed) {
                    this.reload_records(cx);
                } else if !is_open && this.was_open {
                    this.loader.cancel();
                }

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
            mode,
            store,
            overlays,
            search_input,
            scroll_handle: ScrollHandle::new(),
            workspace_id: None,
            source_chat_id: None,
            query: String::new(),
            filter: HistoryFilter::All,
            selected_index: 0,
            records: Vec::new(),
            records_rev: 0,
            loader: WorkspaceHistoryLoader::default(),
            indexed_cache: None,
            filtered_cache: IndexedFilterCache::default(),
            was_open: false,
            _subscriptions: vec![input_sub, store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn open_and_focus(
        &mut self,
        workspace_id: WorkspaceId,
        source_chat_id: Option<ChatId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_loaded = self.mode == HistoryDialogMode::ResumeSession
            && self.was_open
            && self.workspace_id.as_ref() == Some(&workspace_id)
            && self.source_chat_id == source_chat_id;

        self.was_open = true;
        self.workspace_id = Some(workspace_id);
        self.source_chat_id = source_chat_id;
        self.query.clear();
        self.filter = HistoryFilter::All;
        self.selected_index = 0;

        if !already_loaded {
            self.reload_records(cx);
        }

        reset_and_focus_search_input(&self.search_input, window, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn visible_record_count(&self, cx: &gpui::App) -> usize {
        let providers_rev = self.store.read(cx).providers_revision();
        let locale = cx.global::<UiLocale>().0;
        let tokens = tokenize_search_query(&self.query);

        if let Some(indexed) = &self.indexed_cache
            && indexed.records_rev == self.records_rev
            && indexed.providers_rev == providers_rev
            && indexed.locale == locale
        {
            return filter_history_rows(self.mode, self.filter, &indexed.rows, &tokens, cx).len();
        }

        let rows = self.build_indexed_rows(cx);
        filter_history_rows(self.mode, self.filter, &rows, &tokens, cx).len()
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

    fn reload_records(&mut self, cx: &mut Context<Self>) {
        let Some(workspace_id) = self.workspace_id.clone() else {
            self.loader.cancel();
            self.records.clear();
            self.records_rev = self.records_rev.wrapping_add(1);
            self.indexed_cache = None;
            self.filtered_cache.invalidate();
            return;
        };

        let store = self.store.clone();

        self.loader.reload(
            &store,
            workspace_id,
            cx,
            |this, generation, ws_id, mut records, cx| {
                if !this.loader.accept(generation) || this.workspace_id.as_ref() != Some(&ws_id) {
                    return;
                }

                if this.mode == HistoryDialogMode::ResumeSession {
                    let active_chat_id = this.store.read(cx).active_chat_id().cloned();

                    records.sort_by(|left, right| {
                        let left_active = active_chat_id.as_ref() == Some(&left.chat_id);
                        let right_active = active_chat_id.as_ref() == Some(&right.chat_id);
                        chat_lifecycle_sort_rank(left.lifecycle, left_active)
                            .cmp(&chat_lifecycle_sort_rank(right.lifecycle, right_active))
                            .then_with(|| right.updated_at_ms.cmp(&left.updated_at_ms))
                    });
                }

                this.records = records;
                this.records_rev = this.records_rev.wrapping_add(1);
                this.indexed_cache = None;
                this.filtered_cache.invalidate();

                if this.selected_index >= this.records.len() {
                    this.selected_index = 0;
                }

                cx.notify();
            },
        );
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let target_pos = match self.mode {
            HistoryDialogMode::ProjectHistory => 0,
            HistoryDialogMode::ResumeSession => self.selected_index,
        };

        let target = self
            .ensure_filtered_indices(cx)
            .get(target_pos)
            .copied()
            .and_then(|idx| self.records.get(idx))
            .map(|record| (record.chat_id.clone(), record.lifecycle));

        if let Some((chat_id, lifecycle)) = target {
            self.activate_chat(&chat_id, lifecycle, cx);
        }
    }

    pub(super) fn activate_chat(
        &self,
        chat_id: &ChatId,
        lifecycle: ChatLifecycle,
        cx: &mut Context<Self>,
    ) {
        match self.mode {
            HistoryDialogMode::ProjectHistory => {
                if lifecycle == ChatLifecycle::Open {
                    self.store.update(cx, |store, cx| {
                        store.select_chat(chat_id, cx);
                    });
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });

                    return;
                }

                reopen_chat_and_dismiss(
                    &self.store,
                    &self.overlays,
                    chat_id,
                    None,
                    Some("history.reopened_toast"),
                    "resume.restore_failed",
                    cx,
                );
            }
            HistoryDialogMode::ResumeSession => {
                reopen_chat_and_dismiss(
                    &self.store,
                    &self.overlays,
                    chat_id,
                    self.source_chat_id.as_ref(),
                    None,
                    "resume.restore_failed",
                    cx,
                );
            }
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.ensure_filtered_indices(cx).len();
        let next =
            step_selectable_index(count, Some(self.selected_index), delta, |_| true).unwrap_or(0);

        if next != self.selected_index {
            self.selected_index = next;
            cx.notify();
        }
    }
}

impl Render for WorkspaceHistoryDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current_ms = now_ms();
        let workspace_name =
            resolve_workspace_name(self.store.read(cx), self.workspace_id.as_ref());

        let filter_key = self.ensure_indexed_rows(cx);

        let indexed_rows = &self
            .indexed_cache
            .as_ref()
            .expect("indexed cache populated above")
            .rows;

        let mode = self.mode;
        let filter = self.filter;

        let (filtered_indices, ()) =
            self.filtered_cache
                .get_or_compute(filter_key, &self.query, |tokens| {
                    (
                        filter_history_rows(mode, filter, indexed_rows, tokens, cx),
                        (),
                    )
                });

        let selected_index = self
            .selected_index
            .min(filtered_indices.len().saturating_sub(1));

        let row_gap = match self.mode {
            HistoryDialogMode::ProjectHistory => 4.0,
            HistoryDialogMode::ResumeSession => 2.0,
        };

        let mut list = v_stack(row_gap).pb(px(4.0));

        if filtered_indices.is_empty() {
            list = list.child(match self.mode {
                HistoryDialogMode::ProjectHistory => div()
                    .py(px(36.0))
                    .text_center()
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "history.empty"))
                    .into_any_element(),
                HistoryDialogMode::ResumeSession => picker_empty_state(
                    tr!(cx, "resume.empty"),
                    px(160.0),
                    Some("resume-session-empty"),
                    theme,
                ),
            });
        } else {
            for (index, &record_idx) in filtered_indices.iter().enumerate() {
                let record = &self.records[record_idx];
                let indexed = &indexed_rows[record_idx];

                let row = match self.mode {
                    HistoryDialogMode::ProjectHistory => Self::render_project_history_row(
                        &self.overlays,
                        record,
                        indexed,
                        current_ms,
                        cx,
                    ),
                    HistoryDialogMode::ResumeSession => Self::render_resume_session_row(
                        index,
                        index == selected_index,
                        record,
                        indexed,
                        current_ms,
                        cx,
                    ),
                };

                list = list.child(row);
            }
        }

        let overlays_escape = self.overlays.clone();
        let overlays_close = self.overlays.clone();

        match self.mode {
            HistoryDialogMode::ProjectHistory => {
                let is_open = self.overlays.read(cx).is_project_history_open();
                let entity = cx.entity().downgrade();

                let filter_bar = SegmentedControl::for_value(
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

                let import_ws_id = self.workspace_id.clone();
                let overlays_import = self.overlays.clone();

                let filter_row = h_between_gap(8.0).w_full().child(filter_bar).child(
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

                let body = SearchablePickerBody::new(
                    self.search_input.clone(),
                    "project-history-scroll",
                    self.scroll_handle.clone(),
                    px(340.0),
                    list,
                )
                .toolbar(filter_row)
                .on_escape(move |_window, cx| {
                    overlays_escape.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                });

                let ws_label = workspace_name.unwrap_or_default();

                picker_modal_dialog(
                    "project-history-modal",
                    px(600.0),
                    is_open,
                    tr!(cx, "history.title"),
                    Some(tr!(
                        cx,
                        "history.subtitle",
                        workspace = ws_label.as_str(),
                        count = self.records.len()
                    )),
                    body,
                    overlays_close,
                )
            }
            HistoryDialogMode::ResumeSession => {
                let is_open = self.overlays.read(cx).is_resume_session_open();
                let entity_move = cx.entity().downgrade();

                let title = match workspace_name {
                    Some(name) if !name.trim().is_empty() => {
                        tr!(cx, "resume.title_workspace", workspace = name)
                    }
                    _ => tr!(cx, "resume.title"),
                };

                let body = SearchablePickerBody::new(
                    self.search_input.clone(),
                    "resume-session-scroll",
                    self.scroll_handle.clone(),
                    px(300.0),
                    list,
                )
                .gap(px(12.0))
                .debug_selector("resume-session-modal")
                .on_move_selection(move |delta, _window, cx| {
                    let _ = entity_move.update(cx, |this, cx| {
                        this.move_selection(delta, cx);
                    });
                })
                .on_escape(move |_window, cx| {
                    overlays_escape.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                });

                picker_modal_dialog(
                    "resume-session-modal",
                    px(540.0),
                    is_open,
                    title,
                    None,
                    body,
                    overlays_close,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_protocol::provider::ProviderType;

    use super::*;
    use crate::views::test_support::{AppTestHarness, test_chat_record};

    fn test_history_record(
        id: &str,
        ty: ProviderType,
        title: &str,
        lifecycle: ChatLifecycle,
    ) -> ChatRecord {
        ChatRecord {
            lifecycle,
            created_at_ms: 1,
            updated_at_ms: 10,
            ..test_chat_record(id, &WorkspaceId::from("w-1"), ty, "/tmp", title, 10)
        }
    }

    #[gpui::test]
    async fn history_dialog_reuses_indexed_rows_across_search_keystrokes(cx: &mut TestAppContext) {
        let h = AppTestHarness::new(cx);
        let dialog = h.view.update(h.visual_cx, |v, cx| v.project_history(cx));

        let (rows_ptr, initial_matches) = dialog.update(h.visual_cx, |d, cx| {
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
        dialog.update(h.visual_cx, |d, cx| {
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
