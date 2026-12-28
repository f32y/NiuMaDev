//! Antigravity-style global search command palette across conversation titles, transcript content,
//! archived/closed history, and workspaces with scope switching, filters, and match highlighting.

mod filters;
mod rows;

use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, IntoElement, ParentElement, Render, ScrollHandle,
    Styled, Subscription, Task, Window, div, px,
};
use nmd_app_core::quick_search::{QuickSearchState, QuickSearchTarget};
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_protocol::workspace::ChatLifecycle;
#[cfg(test)]
use nmd_storage::records::GlobalSearchResponse;
use nmd_storage::records::{GlobalSearchQuery, GlobalSearchScope};
use nmd_ui::{
    ActiveTheme, PickerSectionLabel, SearchablePickerBody, Spinner, StyledExt, TextInputEvent,
    TextInputView, Theme, h_between_gap, h_stack, v_stack,
};

use self::rows::RenderedRow;
use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::picker_helpers::{
    picker_empty_state, picker_modal_dialog, reset_and_focus_search_input,
};
use crate::views::view_helpers::reopen_chat_and_dismiss;

const SEARCH_DEBOUNCE_MS: u64 = 85;

pub(crate) struct QuickSearchDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    state: QuickSearchState,
    debounce_task: Option<Task<()>>,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl QuickSearchDialog {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_placeholder = translate_in_app(cx, "search.placeholder");

        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .borderless()
                .placeholder(initial_placeholder)
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            this.sync_input_placeholder(cx);

            if this.was_open {
                cx.notify();
            }
        });

        let input_sub =
            cx.subscribe(
                &search_input,
                |this, _input, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed(value) => {
                        this.state.set_query(value.as_ref());

                        if this.state.query.trim().is_empty() {
                            this.dispatch_async_search(cx);
                        } else {
                            this.schedule_debounced_search(cx);
                        }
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
            (s.chats_catalog_revision(), s.settings_revision())
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let revs = {
                let s = store.read(cx);
                (s.chats_catalog_revision(), s.settings_revision())
            };

            if revs == last_catalog_revs {
                return;
            }

            last_catalog_revs = revs;

            if this.was_open {
                this.dispatch_async_search(cx);
                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let is_open = overlays.read(cx).is_quick_search_open();

            if this.was_open != is_open {
                this.was_open = is_open;

                if is_open {
                    this.dispatch_async_search(cx);
                } else {
                    this.debounce_task = None;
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
            state: QuickSearchState::default(),
            debounce_task: None,
            was_open: false,
            _subscriptions: vec![input_sub, store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn reset_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.was_open = true;
        self.state.clear_query();
        self.scroll_handle.scroll_to_item(0);
        reset_and_focus_search_input(&self.search_input, window, cx);
        self.dispatch_async_search(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_query_for_test(
        &mut self,
        query: impl Into<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        let value = query.into();
        self.state.set_query(value.clone());
        self.search_input.update(cx, |input, cx| {
            input.set_text(value, window, cx);
        });
        let task = self.run_search_for_test(cx);
        cx.notify();

        task
    }

    #[cfg(test)]
    pub(crate) fn set_scope_for_test(
        &mut self,
        scope: GlobalSearchScope,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        self.state.set_scope(scope);
        self.sync_input_placeholder(cx);
        let task = self.run_search_for_test(cx);
        cx.notify();
        task
    }

    #[cfg(test)]
    pub(crate) fn set_filters_for_test(
        &mut self,
        include_closed: bool,
        include_archived: bool,
        titles_only: bool,
        include_tool_outputs: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        self.state.set_filters(
            include_closed,
            include_archived,
            titles_only,
            include_tool_outputs,
        );

        let task = self.run_search_for_test(cx);
        cx.notify();

        task
    }

    #[cfg(test)]
    pub(crate) fn match_count(&self, _cx: &App) -> usize {
        self.state.total_row_count()
    }

    #[cfg(test)]
    pub(crate) fn response_for_test(&self) -> &GlobalSearchResponse {
        &self.state.response
    }

    #[cfg(test)]
    fn run_search_for_test(&mut self, cx: &mut Context<Self>) -> gpui::Task<()> {
        self.debounce_task = None;
        let generation = self.state.next_generation();
        let query = self.build_query(cx);
        let db = self.store.read(cx).runtime().db().clone();

        cx.spawn(async move |this, cx| {
            let _ = db.flush().await;
            let response = db.search_global(query).await.unwrap_or_default();

            let _ = this.update(cx, |this, cx| {
                if this.state.apply_response(generation, response) {
                    cx.notify();
                }
            });
        })
    }

    fn sync_input_placeholder(&self, cx: &mut Context<Self>) {
        let placeholder = translate_in_app(cx, self.state.placeholder_key());
        self.search_input
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    pub(super) fn set_scope(&mut self, scope: GlobalSearchScope, cx: &mut Context<Self>) {
        if !self.state.set_scope(scope) {
            return;
        }

        self.scroll_handle.scroll_to_item(0);
        self.sync_input_placeholder(cx);
        self.dispatch_async_search(cx);
        cx.notify();
    }

    fn cycle_scope(&mut self, cx: &mut Context<Self>) {
        let next = self.state.next_scope();
        self.set_scope(next, cx);
    }

    pub(super) fn reset_filters(&mut self, cx: &mut Context<Self>) {
        self.state.reset_filters();
        self.dispatch_async_search(cx);
        cx.notify();
    }

    fn build_query(&self, cx: &App) -> GlobalSearchQuery {
        let store = self.store.read(cx);
        self.state.build_query(store.active_workspace_id())
    }

    fn schedule_debounced_search(&mut self, cx: &mut Context<Self>) {
        let generation = self.state.next_generation();

        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.state.search_generation == generation {
                    this.dispatch_async_search_with_generation(generation, cx);
                }
            });
        }));
    }

    pub(super) fn dispatch_async_search(&mut self, cx: &mut Context<Self>) {
        self.debounce_task = None;
        let generation = self.state.next_generation();
        self.dispatch_async_search_with_generation(generation, cx);
    }

    fn dispatch_async_search_with_generation(&mut self, generation: u64, cx: &mut Context<Self>) {
        let query = self.build_query(cx);
        let db = self.store.read(cx).runtime().db().clone();

        cx.spawn(async move |this, cx| {
            let Ok(response) = db.search_global(query).await else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                if this.state.apply_response(generation, response) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.state.selected_target() else {
            return;
        };
        self.activate_target(&target, cx);
    }

    pub(super) fn activate_target(&self, target: &QuickSearchTarget, cx: &mut Context<Self>) {
        match target {
            QuickSearchTarget::Workspace(workspace_id) => {
                self.store.update(cx, |store, cx| {
                    store.select_workspace(workspace_id, cx);
                });
            }
            QuickSearchTarget::Chat {
                chat_id,
                lifecycle,
                matched_item_id,
                matched_seq,
                matched_turn,
            } => {
                let needs_reopen = self.store.update(cx, |store, cx| {
                    if let Some(item_id) = matched_item_id {
                        store.queue_chat_jump(
                            chat_id.clone(),
                            item_id.clone(),
                            *matched_seq,
                            *matched_turn,
                        );
                    }

                    if *lifecycle == ChatLifecycle::Open {
                        store.select_chat(chat_id, cx);
                        false
                    } else {
                        true
                    }
                });

                if needs_reopen {
                    reopen_chat_and_dismiss(
                        &self.store,
                        &self.overlays,
                        chat_id,
                        None,
                        None,
                        "resume.restore_failed",
                        cx,
                    );

                    return;
                }
            }
        }

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_dialogs(cx);
        });
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = self.state.step_selection(delta);
        self.scroll_handle.scroll_to_item(next);
        cx.notify();
    }
}

impl Render for QuickSearchDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border_subtle = cx.theme().border_subtle;
        let fg_muted = cx.theme().fg_muted;
        let current_ms = now_ms();
        let overlays_close = self.overlays.clone();

        let chat_count = self.state.response.conversations.len();
        let ws_count = self.state.response.workspaces.len();
        let total_count = chat_count + ws_count;
        let selected_index = self.state.selected_index.min(total_count.saturating_sub(1));
        let show_section_labels =
            self.state.scope == GlobalSearchScope::All && chat_count > 0 && ws_count > 0;
        let mut list = v_stack(2.0).pad_xy(8.0, 6.0);

        if total_count == 0 {
            let empty_label = translate_in_app(cx, self.state.empty_state_key());
            list = list.child(picker_empty_state(empty_label, px(200.0), None, cx.theme()));
        } else {
            let rows: Vec<RenderedRow<'_>> = self
                .state
                .response
                .conversations
                .iter()
                .map(RenderedRow::Chat)
                .chain(
                    self.state
                        .response
                        .workspaces
                        .iter()
                        .map(RenderedRow::Workspace),
                )
                .collect();
            let mut rendered_elements: Vec<AnyElement> = Vec::with_capacity(rows.len());

            for (index, row) in rows.into_iter().enumerate() {
                let el = match row {
                    RenderedRow::Chat(hit) => self.render_conversation_row(
                        index,
                        hit,
                        index == selected_index,
                        current_ms,
                        cx,
                    ),
                    RenderedRow::Workspace(ws) => {
                        self.render_workspace_row(index, ws, index == selected_index, cx)
                    }
                };

                rendered_elements.push(el);
            }

            for (index, row_el) in rendered_elements.into_iter().enumerate() {
                if show_section_labels && index == 0 {
                    list = list.child(PickerSectionLabel::new(tr!(cx, "search.conversations")));
                }
                if show_section_labels && index == chat_count {
                    list = list.child(PickerSectionLabel::new(tr!(cx, "search.workspaces")));
                }

                list = list.child(row_el);
            }
        }

        let scope_menu = self.render_scope_menu(cx);
        let filter_menu = self.render_filter_menu(cx);

        let footer_left: AnyElement = if self.state.response.indexing_in_progress {
            h_stack(5.0)
                .text_size(px(11.0))
                .text_color(fg_muted)
                .child(Spinner::new().size(px(12.0)).color(fg_muted))
                .child(tr!(cx, "search.indexing_history"))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let footer = h_between_gap(12.0)
            .w_full()
            .pad_xy(14.0, 7.0)
            .border_t_1()
            .border_color(border_subtle)
            .text_size(px(11.0))
            .text_color(fg_muted)
            .child(footer_left)
            .child(
                h_stack(10.0)
                    .child(format!("↑↓ {}", tr!(cx, "search.hint_navigate")))
                    .child(format!("↵ {}", tr!(cx, "search.hint_open")))
                    .child(format!("Tab {}", tr!(cx, "search.hint_scope"))),
            );

        let entity_move = cx.entity().downgrade();
        let entity_tab = cx.entity().downgrade();
        let overlays_escape = self.overlays.clone();

        let body = SearchablePickerBody::new(
            self.search_input.clone(),
            "quick-search-scroll",
            self.scroll_handle.clone(),
            px(380.0),
            list,
        )
        .gap(px(0.0))
        .header_leading(scope_menu)
        .header_trailing(filter_menu)
        .footer(footer)
        .on_move_selection(move |delta, _window, cx| {
            let _ = entity_move.update(cx, |this, cx| {
                this.move_selection(delta, cx);
            });
        })
        .on_tab(move |_window, cx| {
            let _ = entity_tab.update(cx, |this, cx| {
                this.cycle_scope(cx);
            });
        })
        .on_escape(move |_window, cx| {
            overlays_escape.update(cx, |overlays, cx| {
                overlays.dismiss_dialogs(cx);
            });
        });

        let is_open = self.overlays.read(cx).is_quick_search_open();

        picker_modal_dialog(
            "quick-search-modal",
            px(640.0),
            is_open,
            None,
            None,
            body,
            overlays_close,
        )
    }
}
