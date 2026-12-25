//! Modal dialog opened by `/resume` to browse and restore saved conversations in a workspace.

use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, div, px,
};
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat_ui::{
    ProviderLogo, chat_lifecycle_badge_label, chat_lifecycle_badge_tone, chat_lifecycle_sort_rank,
};
use nmd_i18n::{ResolvedLocale, UiLocale, tr};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_ui::{ActiveTheme, Badge, PickerList, TextInputEvent, TextInputView, Theme};

use super::ShellOverlayState;
use super::settings_helpers::{
    OverlayToastExt, new_search_input_with_locale, picker_empty_state, picker_modal_dialog,
    provider_leading_icon, reset_and_focus_search_input, resolve_chat_provider_meta,
    wrap_selection_index,
};
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, display_chat_title, format_relative_time};

#[derive(Clone, Debug)]
struct ResumeSessionRow {
    chat_id: ChatId,
    title: String,
    title_lower: String,
    provider_name: String,
    provider_name_lower: String,
    provider_logo: Option<ProviderLogo>,
    lifecycle: ChatLifecycle,
    is_active: bool,
    updated_at_ms: u64,
}

struct FilteredResumeCache {
    entries_rev: u64,
    locale: ResolvedLocale,
    query: String,
    indices: Vec<usize>,
}

pub(crate) struct ResumeSessionDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    workspace_id: Option<WorkspaceId>,
    source_chat_id: Option<ChatId>,
    entries: Vec<ResumeSessionRow>,
    entries_rev: u64,
    reload_gen: u64,
    reload_task: Option<Task<()>>,
    filtered_cache: Option<FilteredResumeCache>,
    query: String,
    selected_index: usize,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl ResumeSessionDialog {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (search_input, locale_sub) =
            new_search_input_with_locale("resume.placeholder", |this: &Self| this.was_open, cx);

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
                this.reload_entries(cx);
                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let state = overlays.read(cx);
            let is_open = state.is_resume_session_open();
            let next_workspace = state.resume_session_workspace_id().cloned();
            let next_source_chat = state.resume_session_source_chat_id().cloned();

            if this.was_open != is_open
                || (is_open
                    && (this.workspace_id != next_workspace
                        || this.source_chat_id != next_source_chat))
            {
                this.was_open = is_open;
                this.workspace_id = next_workspace;
                this.source_chat_id = next_source_chat;

                if is_open {
                    this.reload_entries(cx);
                } else {
                    this.reload_gen = this.reload_gen.wrapping_add(1);
                    this.reload_task = None;
                }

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
            source_chat_id: None,
            entries: Vec::new(),
            entries_rev: 0,
            reload_gen: 0,
            reload_task: None,
            filtered_cache: None,
            query: String::new(),
            selected_index: 0,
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
        let already_loaded_for_target = self.was_open
            && self.workspace_id.as_ref() == Some(&workspace_id)
            && self.source_chat_id == source_chat_id;
        self.was_open = true;
        self.workspace_id = Some(workspace_id);
        self.source_chat_id = source_chat_id;
        self.query.clear();
        self.selected_index = 0;

        if !already_loaded_for_target {
            self.reload_entries(cx);
        }

        reset_and_focus_search_input(&self.search_input, window, cx);
        cx.notify();
    }

    fn reload_entries(&mut self, cx: &mut Context<Self>) {
        self.reload_gen = self.reload_gen.wrapping_add(1);
        let generation = self.reload_gen;

        let Some(workspace_id) = self.workspace_id.clone() else {
            self.reload_task = None;
            self.entries.clear();
            self.entries_rev = self.entries_rev.wrapping_add(1);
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
                let store = this.store.read(cx);
                let active_chat_id = store.active_chat_id().cloned();

                let mut rows: Vec<ResumeSessionRow> = records
                    .into_iter()
                    .map(|record| {
                        let (provider_name, provider_logo, _) = resolve_chat_provider_meta(
                            store,
                            record.provider_id.as_ref(),
                            record.provider_type,
                        );

                        let is_active = active_chat_id.as_ref() == Some(&record.chat_id);
                        let title = display_chat_title(record.effective_title(), cx).to_string();
                        let title_lower = title.to_ascii_lowercase();
                        let provider_name_lower = provider_name.to_ascii_lowercase();

                        ResumeSessionRow {
                            chat_id: record.chat_id,
                            title,
                            title_lower,
                            provider_name,
                            provider_name_lower,
                            provider_logo,
                            lifecycle: record.lifecycle,
                            is_active,
                            updated_at_ms: record.updated_at_ms,
                        }
                    })
                    .collect();

                rows.sort_by(|left, right| {
                    chat_lifecycle_sort_rank(left.lifecycle, left.is_active)
                        .cmp(&chat_lifecycle_sort_rank(right.lifecycle, right.is_active))
                        .then_with(|| right.updated_at_ms.cmp(&left.updated_at_ms))
                });

                this.entries = rows;
                this.entries_rev = this.entries_rev.wrapping_add(1);
                this.filtered_cache = None;

                if this.selected_index >= this.entries.len() {
                    this.selected_index = 0;
                }

                cx.notify();
            });
        }));
    }

    fn compute_filtered_indices(&self, cx: &App) -> Vec<usize> {
        let terms: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();

        if terms.is_empty() {
            return (0..self.entries.len()).collect();
        }

        // Precompute the 4 possible lifecycle status badge strings once per query change.
        let active_lower =
            chat_lifecycle_badge_label(ChatLifecycle::Open, true, cx).to_ascii_lowercase();
        let open_lower =
            chat_lifecycle_badge_label(ChatLifecycle::Open, false, cx).to_ascii_lowercase();
        let closed_lower =
            chat_lifecycle_badge_label(ChatLifecycle::Closed, false, cx).to_ascii_lowercase();
        let archived_lower =
            chat_lifecycle_badge_label(ChatLifecycle::Archived, false, cx).to_ascii_lowercase();

        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                let status = match (entry.lifecycle, entry.is_active) {
                    (_, true) => active_lower.as_str(),
                    (ChatLifecycle::Open, false) => open_lower.as_str(),
                    (ChatLifecycle::Closed, false) => closed_lower.as_str(),
                    (ChatLifecycle::Archived, false) => archived_lower.as_str(),
                };

                terms.iter().all(|term| {
                    entry.title_lower.contains(term)
                        || entry.provider_name_lower.contains(term)
                        || status.contains(term)
                })
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    fn ensure_filtered_indices(&mut self, cx: &App) -> &[usize] {
        let locale = cx.global::<UiLocale>().0;

        let valid = self.filtered_cache.as_ref().is_some_and(|cache| {
            cache.entries_rev == self.entries_rev
                && cache.locale == locale
                && cache.query == self.query
        });

        if !valid {
            let indices = self.compute_filtered_indices(cx);

            self.filtered_cache = Some(FilteredResumeCache {
                entries_rev: self.entries_rev,
                locale,
                query: self.query.clone(),
                indices,
            });
        }

        &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .indices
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
        let locale = cx.global::<UiLocale>().0;

        if let Some(cache) = &self.filtered_cache
            && cache.entries_rev == self.entries_rev
            && cache.locale == locale
            && cache.query == self.query
        {
            return cache.indices.len();
        }

        self.compute_filtered_indices(cx).len()
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let selected_index = self.selected_index;
        let entry_idx = self
            .ensure_filtered_indices(cx)
            .get(selected_index)
            .copied();

        let Some(entry) = entry_idx.and_then(|idx| self.entries.get(idx)) else {
            return;
        };

        let target_id = entry.chat_id.clone();
        self.activate_chat(&target_id, cx);
    }

    fn activate_chat(&self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let replace_chat_id = self.source_chat_id.clone();
        let task = self.store.update(cx, |store, cx| {
            store.reopen_chat_from_history_replacing_empty(chat_id, replace_chat_id.as_ref(), cx)
        });

        cx.spawn(async move |this, cx| {
            let result = task.await;

            let _ = this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                }
                Err(err) => {
                    let title = tr!(cx, "resume.restore_failed");
                    this.overlays
                        .toast_err(title, Some(SharedString::from(err.to_string())), cx);
                }
            });
        })
        .detach();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.ensure_filtered_indices(cx).len();

        let next = wrap_selection_index(self.selected_index, count, delta);
        if next != self.selected_index {
            self.selected_index = next;
            cx.notify();
        }
    }
}

impl Render for ResumeSessionDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        self.ensure_filtered_indices(cx);

        let filtered_indices = &self
            .filtered_cache
            .as_ref()
            .expect("filtered cache populated above")
            .indices;

        let selected_index = self
            .selected_index
            .min(filtered_indices.len().saturating_sub(1));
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

        if filtered_indices.is_empty() {
            list = list.child(picker_empty_state(
                tr!(cx, "resume.empty"),
                px(160.0),
                Some("resume-session-empty"),
                theme,
            ));
        } else {
            for (index, &entry_idx) in filtered_indices.iter().enumerate() {
                let entry = &self.entries[entry_idx];
                let is_selected = index == selected_index;
                let chat_id = entry.chat_id.clone();
                let status_label = chat_lifecycle_badge_label(entry.lifecycle, entry.is_active, cx);
                let status_tone = chat_lifecycle_badge_tone(entry.lifecycle, entry.is_active);
                let relative = format_relative_time(entry.updated_at_ms, current_ms);
                let leading = provider_leading_icon(entry.provider_logo, theme.fg_muted, None);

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
                                                    .truncate()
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
                                            .truncate()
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
            .child(PickerList::new(
                "resume-session-scroll",
                self.scroll_handle.clone(),
                px(300.0),
                list,
            ));

        let is_open = self.overlays.read(cx).is_resume_session_open();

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
