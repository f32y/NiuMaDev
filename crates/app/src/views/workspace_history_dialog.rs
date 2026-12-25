//! Unified workspace history and `/resume` picker modal backed by `WorkspaceHistoryLoader`
//! with cached row indexing, lifecycle filtering, and keyboard selection.

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat_ui::{
    ProviderIcon, ProviderLogo, chat_lifecycle_badge_label, chat_lifecycle_badge_tone,
    chat_lifecycle_sort_rank,
};
use nmd_i18n::{ResolvedLocale, UiLocale, tr};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::ChatRecord;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconButton, IconName, SearchablePickerBody, TextInputEvent,
    TextInputView, Theme, UiSize, UiTone, h_between, h_stack, tooltip_text, v_flex, v_stack,
};

use super::ShellOverlayState;
use super::settings_helpers::{
    WorkspaceHistoryLoader, enum_segmented_control, new_search_input_with_locale,
    picker_empty_state, picker_modal_dialog, provider_leading_icon, reopen_chat_and_dismiss,
    reset_and_focus_search_input, resolve_chat_provider_meta, resolve_workspace_name,
    wrap_selection_index,
};
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, display_chat_title, format_relative_time};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryDialogMode {
    ProjectHistory,
    ResumeSession,
}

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
    is_active: bool,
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
    filtered_cache: Option<FilteredHistoryCache>,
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
            filtered_cache: None,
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
            return self.compute_filtered_indices(&indexed.rows, cx).len();
        }

        let rows = self.build_indexed_rows(cx);
        self.compute_filtered_indices(&rows, cx).len()
    }

    #[cfg(test)]
    pub(crate) fn match_count(&self, cx: &App) -> usize {
        self.visible_record_count(cx)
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
            self.filtered_cache = None;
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
                this.filtered_cache = None;

                if this.selected_index >= this.records.len() {
                    this.selected_index = 0;
                }

                cx.notify();
            },
        );
    }

    fn build_indexed_rows(&self, cx: &App) -> Vec<IndexedHistoryRow> {
        let store_ref = self.store.read(cx);
        let active_chat_id = store_ref.active_chat_id();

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
                    is_active: active_chat_id == Some(&record.chat_id),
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

    fn compute_filtered_indices(&self, indexed_rows: &[IndexedHistoryRow], cx: &App) -> Vec<usize> {
        match self.mode {
            HistoryDialogMode::ProjectHistory => {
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
            HistoryDialogMode::ResumeSession => {
                let terms: Vec<String> = self
                    .query
                    .split_whitespace()
                    .map(str::to_lowercase)
                    .collect();

                if terms.is_empty() {
                    return (0..indexed_rows.len()).collect();
                }

                // Precompute the 4 lifecycle status badge strings once per query change.
                let active_lower =
                    chat_lifecycle_badge_label(ChatLifecycle::Open, true, cx).to_lowercase();
                let open_lower =
                    chat_lifecycle_badge_label(ChatLifecycle::Open, false, cx).to_lowercase();
                let closed_lower =
                    chat_lifecycle_badge_label(ChatLifecycle::Closed, false, cx).to_lowercase();
                let archived_lower =
                    chat_lifecycle_badge_label(ChatLifecycle::Archived, false, cx).to_lowercase();

                indexed_rows
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| {
                        let status = match (row.lifecycle, row.is_active) {
                            (_, true) => active_lower.as_str(),
                            (ChatLifecycle::Open, false) => open_lower.as_str(),
                            (ChatLifecycle::Closed, false) => closed_lower.as_str(),
                            (ChatLifecycle::Archived, false) => archived_lower.as_str(),
                        };

                        terms.iter().all(|term| {
                            row.title_lower.contains(term)
                                || row.provider_name_lower.contains(term)
                                || status.contains(term)
                        })
                    })
                    .map(|(idx, _)| idx)
                    .collect()
            }
        }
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
            let indices = self.compute_filtered_indices(indexed_rows, cx);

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

    fn activate_chat(&self, chat_id: &ChatId, lifecycle: ChatLifecycle, cx: &mut Context<Self>) {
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
        let next = wrap_selection_index(self.selected_index, count, delta);

        if next != self.selected_index {
            self.selected_index = next;
            cx.notify();
        }
    }

    fn render_project_history_row(
        &self,
        record: &ChatRecord,
        indexed: &IndexedHistoryRow,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let row_hover_bg = theme.bg_control;
        let display_title = indexed.display_title.clone();
        let title_for_delete = display_title.to_string();
        let relative = format_relative_time(record.updated_at_ms, current_ms);
        let lifecycle = indexed.lifecycle;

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
        let mut title_row = h_stack(6.0).min_w_0();

        if record.parent_chat_id.is_some() {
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

        h_between()
            .id(SharedString::from(format!(
                "project-history-row-{}",
                record.chat_id.as_str()
            )))
            .debug_selector({
                let id = record.chat_id.clone();
                move || format!("project-history-row:{}", id.as_str())
            })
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
                this.activate_chat(&chat_id_row, lifecycle, cx);
            }))
            .child(
                h_stack(9.0)
                    .flex_1()
                    .min_w_0()
                    .child(
                        ProviderIcon::new(indexed.provider_logo)
                            .size(px(15.0))
                            .color(theme.fg_secondary)
                            .accent_css(indexed.provider_accent.as_deref()),
                    )
                    .child(
                        v_stack(2.0).flex_1().min_w_0().child(title_row).child(
                            h_stack(6.0)
                                .text_size(px(11.5))
                                .text_color(theme.fg_muted)
                                .child(indexed.provider_name.clone())
                                .child("·")
                                .child(relative),
                        ),
                    ),
            )
            .child(
                h_stack(6.0)
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(Badge::new(status_label).tone(status_tone))
                    .child(
                        Button::new(
                            SharedString::from(format!("history-open-{}", record.chat_id.as_str())),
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
                                this.activate_chat(&chat_id_btn, lifecycle, cx);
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
                        .on_click(move |_event, _window, cx| {
                            overlays_del.update(cx, |overlays, cx| {
                                overlays.confirm_delete_chat(
                                    chat_id_del.clone(),
                                    title_for_delete.clone(),
                                    cx,
                                );
                            });
                        }),
                    ),
            )
            .into_any_element()
    }

    fn render_resume_session_row(
        &self,
        index: usize,
        is_selected: bool,
        record: &ChatRecord,
        indexed: &IndexedHistoryRow,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let chat_id = record.chat_id.clone();
        let lifecycle = indexed.lifecycle;
        let status_label = chat_lifecycle_badge_label(lifecycle, indexed.is_active, cx);
        let status_tone = chat_lifecycle_badge_tone(lifecycle, indexed.is_active);
        let relative = format_relative_time(record.updated_at_ms, current_ms);
        let leading = provider_leading_icon(indexed.provider_logo, theme.fg_muted, None);

        let row_bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        h_between()
            .id(("resume-session-row", index))
            .debug_selector(move || format!("resume-session-row:{index}"))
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
                this.activate_chat(&chat_id, lifecycle, cx);
            }))
            .child(
                h_stack(10.0).flex_1().min_w_0().child(leading).child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            h_stack(6.0)
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .child(indexed.display_title.clone()),
                                )
                                .child(Badge::new(status_label).tone(status_tone)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(theme.fg_muted)
                                .child(indexed.provider_name.clone()),
                        ),
                ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(relative),
            )
            .into_any_element()
    }
}

impl Render for WorkspaceHistoryDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current_ms = now_ms();
        let workspace_name =
            resolve_workspace_name(self.store.read(cx), self.workspace_id.as_ref());

        self.ensure_filtered_indices(cx);

        let filtered_indices = &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .indices;

        let indexed_rows = &self
            .indexed_cache
            .as_ref()
            .expect("indexed cache populated above")
            .rows;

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
                    HistoryDialogMode::ProjectHistory => {
                        self.render_project_history_row(record, indexed, current_ms, cx)
                    }
                    HistoryDialogMode::ResumeSession => self.render_resume_session_row(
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

                let import_ws_id = self.workspace_id.clone();
                let overlays_import = self.overlays.clone();

                let filter_row = h_between().gap(px(8.0)).w_full().child(filter_bar).child(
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

        let dialog = view.update(cx, |v, cx| v.project_history(cx));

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
