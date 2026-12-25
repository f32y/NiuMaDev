//! Antigravity-style global search command palette across conversation titles, transcript content,
//! archived/closed history, and workspaces with scope switching, filters, and match highlighting.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, AppContext, Context, Entity, FontWeight, HighlightStyle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, StyledText, Subscription, Task,
    Window, div, px,
};
use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::{
    ConversationSearchHit, GlobalSearchQuery, GlobalSearchResponse, GlobalSearchScope,
    HighlightedText, WorkspaceSearchHit,
};
use nmd_ui::{
    ActiveTheme, Button, Checkbox, ContextMenuItem, Icon, IconName, ModalDialog, PickerList,
    PickerSectionLabel, PopoverMenu, TextInputEvent, TextInputView, Theme, UiSize, tooltip_text,
};

use super::ShellOverlayState;
use super::settings_helpers::{
    OverlayToastExt, picker_empty_state, provider_leading_icon, reset_and_focus_search_input,
    resolve_chat_provider_meta, wrap_selection_index,
};
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, display_chat_title, format_relative_time};

const SEARCH_DEBOUNCE_MS: u64 = 85;
const SEARCH_RESULT_LIMIT: usize = 50;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum WorkspaceFilter {
    #[default]
    All,
    Current,
    Specific(WorkspaceId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchTarget {
    Workspace(WorkspaceId),
    Chat {
        chat_id: ChatId,
        lifecycle: ChatLifecycle,
        matched_item_id: Option<TranscriptItemId>,
        matched_seq: Option<i64>,
        matched_turn: Option<u32>,
    },
}

enum RenderedRow<'a> {
    Chat(&'a ConversationSearchHit),
    Workspace(&'a WorkspaceSearchHit),
}

pub(crate) struct QuickSearchDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    query: String,
    scope: GlobalSearchScope,
    workspace_filter: WorkspaceFilter,
    include_closed: bool,
    include_archived: bool,
    titles_only: bool,
    include_tool_outputs: bool,
    response: GlobalSearchResponse,
    search_generation: u64,
    debounce_task: Option<Task<()>>,
    selected_index: usize,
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
                        this.query = value.to_string();
                        this.selected_index = 0;

                        if this.query.trim().is_empty() {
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
            query: String::new(),
            scope: GlobalSearchScope::Conversations,
            workspace_filter: WorkspaceFilter::All,
            include_closed: true,
            include_archived: true,
            titles_only: false,
            include_tool_outputs: false,
            response: GlobalSearchResponse::default(),
            search_generation: 0,
            debounce_task: None,
            selected_index: 0,
            was_open: false,
            _subscriptions: vec![input_sub, store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn reset_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query.clear();
        self.selected_index = 0;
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
        self.query = value.clone();
        self.selected_index = 0;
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
        self.scope = scope;
        self.selected_index = 0;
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
        self.include_closed = include_closed;
        self.include_archived = include_archived;
        self.titles_only = titles_only;
        self.include_tool_outputs = include_tool_outputs;
        self.selected_index = 0;
        let task = self.run_search_for_test(cx);
        cx.notify();

        task
    }

    #[cfg(test)]
    pub(crate) fn match_count(&self, _cx: &App) -> usize {
        self.total_row_count()
    }

    #[cfg(test)]
    pub(crate) fn response_for_test(&self) -> &GlobalSearchResponse {
        &self.response
    }

    #[cfg(test)]
    fn run_search_for_test(&mut self, cx: &mut Context<Self>) -> gpui::Task<()> {
        self.debounce_task = None;
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        let query = self.build_query(cx);
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let response = bridge
                .global_search_for_test(query)
                .await
                .unwrap_or_default();

            let _ = this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.response = response;
                this.clamp_selection();
                cx.notify();
            });
        })
    }

    fn sync_input_placeholder(&self, cx: &mut Context<Self>) {
        let key = match self.scope {
            GlobalSearchScope::Conversations => "search.placeholder",
            GlobalSearchScope::All => "search.placeholder_all",
            GlobalSearchScope::Workspaces => "search.placeholder_workspaces",
        };

        let placeholder = translate_in_app(cx, key);
        self.search_input
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    fn set_scope(&mut self, scope: GlobalSearchScope, cx: &mut Context<Self>) {
        if self.scope == scope {
            return;
        }

        self.scope = scope;
        self.selected_index = 0;
        self.scroll_handle.scroll_to_item(0);
        self.sync_input_placeholder(cx);
        self.dispatch_async_search(cx);
        cx.notify();
    }

    fn cycle_scope(&mut self, cx: &mut Context<Self>) {
        let next = match self.scope {
            GlobalSearchScope::Conversations => GlobalSearchScope::All,
            GlobalSearchScope::All => GlobalSearchScope::Workspaces,
            GlobalSearchScope::Workspaces => GlobalSearchScope::Conversations,
        };

        self.set_scope(next, cx);
    }

    fn has_active_filters(&self) -> bool {
        self.workspace_filter != WorkspaceFilter::All
            || !self.include_closed
            || !self.include_archived
            || self.titles_only
            || self.include_tool_outputs
    }

    fn reset_filters(&mut self, cx: &mut Context<Self>) {
        self.workspace_filter = WorkspaceFilter::All;
        self.include_closed = true;
        self.include_archived = true;
        self.titles_only = false;
        self.include_tool_outputs = false;
        self.selected_index = 0;
        self.dispatch_async_search(cx);
        cx.notify();
    }

    fn build_query(&self, cx: &App) -> GlobalSearchQuery {
        let store = self.store.read(cx);

        let workspace_id = match &self.workspace_filter {
            WorkspaceFilter::All => None,
            WorkspaceFilter::Current => store.active_workspace_id().cloned(),
            WorkspaceFilter::Specific(id) => Some(id.clone()),
        };

        GlobalSearchQuery {
            raw_query: self.query.clone(),
            scope: self.scope,
            workspace_id,
            provider_id: None,
            include_closed: self.include_closed,
            include_archived: self.include_archived,
            include_tool_outputs: self.include_tool_outputs,
            titles_only: self.titles_only,
            limit: SEARCH_RESULT_LIMIT,
        }
    }

    fn schedule_debounced_search(&mut self, cx: &mut Context<Self>) {
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;

        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.search_generation == generation {
                    this.dispatch_async_search_with_generation(generation, cx);
                }
            });
        }));
    }

    fn dispatch_async_search(&mut self, cx: &mut Context<Self>) {
        self.debounce_task = None;
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        self.dispatch_async_search_with_generation(generation, cx);
    }

    fn dispatch_async_search_with_generation(&mut self, generation: u64, cx: &mut Context<Self>) {
        let query = self.build_query(cx);
        let bridge = self.store.read(cx).runtime().clone();
        let entity = cx.entity().downgrade();

        bridge.global_search(query, cx, move |outcome, async_cx| {
            let Ok(response) = outcome else {
                return;
            };

            let _ = entity.update(async_cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.response = response;
                this.clamp_selection();
                cx.notify();
            });
        });
    }

    fn total_row_count(&self) -> usize {
        self.response.conversations.len() + self.response.workspaces.len()
    }

    fn clamp_selection(&mut self) {
        let count = self.total_row_count();
        self.selected_index = self.selected_index.min(count.saturating_sub(1));
    }

    fn target_at(&self, index: usize) -> Option<SearchTarget> {
        let chat_count = self.response.conversations.len();

        if let Some(hit) = self.response.conversations.get(index) {
            return Some(SearchTarget::Chat {
                chat_id: hit.chat_id.clone(),
                lifecycle: hit.lifecycle,
                matched_item_id: hit.matched_item_id.clone(),
                matched_seq: hit.matched_seq,
                matched_turn: hit.matched_turn,
            });
        }

        self.response
            .workspaces
            .get(index.saturating_sub(chat_count))
            .map(|ws| SearchTarget::Workspace(ws.workspace_id.clone()))
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target_at(self.selected_index) else {
            return;
        };
        self.activate_target(&target, cx);
    }

    fn activate_target(&self, target: &SearchTarget, cx: &mut Context<Self>) {
        match target {
            SearchTarget::Workspace(workspace_id) => {
                self.store.update(cx, |store, cx| {
                    store.select_workspace(workspace_id, cx);
                });
            }
            SearchTarget::Chat {
                chat_id,
                lifecycle,
                matched_item_id,
                matched_seq,
                matched_turn,
            } => {
                let reopen_task = self.store.update(cx, |store, cx| {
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
                        None
                    } else {
                        Some(store.reopen_chat_from_history(chat_id, cx))
                    }
                });

                if let Some(task) = reopen_task {
                    cx.spawn(async move |this, cx| {
                        let res = task.await;

                        let _ = this.update(cx, |this, cx| match res {
                            Ok(_) => {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.dismiss_dialogs(cx);
                                });
                            }
                            Err(err) => {
                                this.overlays.toast_err(
                                    tr!(cx, "resume.restore_failed"),
                                    Some(SharedString::from(err.to_string())),
                                    cx,
                                );
                            }
                        });
                    })
                    .detach();

                    return;
                }
            }
        }

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_dialogs(cx);
        });
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.total_row_count();
        self.selected_index = wrap_selection_index(self.selected_index, count, delta);
        self.scroll_handle.scroll_to_item(self.selected_index);
        cx.notify();
    }

    fn render_scope_menu(&self, cx: &mut Context<Self>) -> PopoverMenu {
        let theme = cx.theme();
        let current_scope = self.scope;
        let entity = cx.entity().downgrade();

        let scope_label = match current_scope {
            GlobalSearchScope::Conversations => tr!(cx, "search.scope_conversations"),
            GlobalSearchScope::All => tr!(cx, "search.scope_all"),
            GlobalSearchScope::Workspaces => tr!(cx, "search.scope_workspaces"),
        };

        let bg_control = theme.bg_control;
        let bg_hover = theme.bg_control_hover;
        let fg_primary = theme.fg_primary;
        let fg_muted = theme.fg_muted;

        let conv_label = tr!(cx, "search.scope_conversations");
        let all_label = tr!(cx, "search.scope_all");
        let ws_label = tr!(cx, "search.scope_workspaces");

        PopoverMenu::new("quick-search-scope-menu")
            .attach(Anchor::BottomLeft)
            .anchor(Anchor::TopLeft)
            .min_width(px(164.0))
            .trigger_with_open(move |open, _window, _cx| {
                div()
                    .id("quick-search-scope-trigger")
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded_full()
                    .bg(if open { bg_hover } else { bg_control })
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_hover))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg_primary)
                            .child(scope_label.clone()),
                    )
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .size(px(12.0))
                            .color(fg_muted),
                    )
            })
            .items(move |_window, _cx| {
                let scopes = [
                    (GlobalSearchScope::Conversations, conv_label.clone()),
                    (GlobalSearchScope::All, all_label.clone()),
                    (GlobalSearchScope::Workspaces, ws_label.clone()),
                ];

                scopes
                    .into_iter()
                    .map(|(scope, label)| {
                        let entity = entity.clone();

                        let mut item = ContextMenuItem::action(label, move |_window, cx| {
                            let _ = entity.update(cx, |this, cx| {
                                this.set_scope(scope, cx);
                            });
                        });

                        if scope == current_scope {
                            item = item.with_icon(IconName::Check);
                        }

                        item
                    })
                    .collect()
            })
    }

    fn render_filter_menu(&self, cx: &mut Context<Self>) -> PopoverMenu {
        let theme = cx.theme();
        let has_filters = self.has_active_filters();
        let entity = cx.entity().downgrade();
        let store_ref = self.store.clone();

        let workspace_filter = self.workspace_filter.clone();
        let include_closed = self.include_closed;
        let include_archived = self.include_archived;
        let titles_only = self.titles_only;
        let include_tool_outputs = self.include_tool_outputs;

        let hover_bg = theme.bg_control_hover;
        let active_bg = theme.accent_soft;
        let fg_muted = theme.fg_muted;
        let accent = theme.accent;
        let filter_tooltip = tr!(cx, "search.filter_tooltip");

        PopoverMenu::new("quick-search-filter-menu")
            .attach(Anchor::BottomRight)
            .anchor(Anchor::TopRight)
            .min_width(px(260.0))
            .trigger_with_open(move |open, _window, _cx| {
                div()
                    .id("quick-search-filter-trigger")
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(28.0))
                    .h(px(28.0))
                    .rounded(px(7.0))
                    .cursor_pointer()
                    .when(open || has_filters, |el| el.bg(active_bg))
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(filter_tooltip.clone()))
                    .child(Icon::new(IconName::SlidersHorizontal).size(px(14.0)).color(
                        if has_filters || open {
                            accent
                        } else {
                            fg_muted
                        },
                    ))
                    .when(has_filters, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top(px(4.0))
                                .right(px(4.0))
                                .w(px(6.0))
                                .h(px(6.0))
                                .rounded_full()
                                .bg(accent),
                        )
                    })
            })
            .content(move |_window, cx| {
                let theme = cx.theme();
                let store = store_ref.read(cx);
                let workspaces = store.workspaces().to_vec();
                let active_workspace_name = store.active_workspace().map(|ws| ws.name.clone());

                let mut panel = div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .w(px(268.0))
                    .p(px(12.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

                // Section 1: Workspace filter
                let mut ws_section = div().flex().flex_col().gap(px(4.0)).child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "search.filter_workspace")),
                );

                let ws_options = {
                    let mut opts = vec![(
                        WorkspaceFilter::All,
                        tr!(cx, "search.filter_all_workspaces"),
                    )];

                    if let Some(current_name) = &active_workspace_name {
                        opts.push((
                            WorkspaceFilter::Current,
                            SharedString::from(format!(
                                "{} ({current_name})",
                                tr!(cx, "search.filter_current_workspace")
                            )),
                        ));
                    }

                    if workspaces.len() > 1 {
                        for ws in &workspaces {
                            opts.push((
                                WorkspaceFilter::Specific(ws.id.clone()),
                                SharedString::from(ws.name.clone()),
                            ));
                        }
                    }

                    opts
                };

                let mut ws_list = div().flex().flex_col().gap(px(2.0)).max_h(px(132.0));
                let row_hover = theme.bg_control_hover;
                let row_active = theme.bg_control;

                for (idx, (opt, label)) in ws_options.into_iter().enumerate() {
                    let is_selected = opt == workspace_filter;
                    let entity_ws = entity.clone();

                    ws_list = ws_list.child(
                        div()
                            .id(("quick-search-filter-ws", idx))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .when(is_selected, |el| el.bg(row_active))
                            .hover(move |s| s.bg(row_hover))
                            .on_click(move |_ev, _window, cx| {
                                let next = opt.clone();

                                let _ = entity_ws.update(cx, |this, cx| {
                                    if this.workspace_filter != next {
                                        this.workspace_filter = next;
                                        this.selected_index = 0;
                                        this.dispatch_async_search(cx);
                                        cx.notify();
                                    }
                                });
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.0))
                                    .text_color(if is_selected {
                                        theme.fg_primary
                                    } else {
                                        theme.fg_secondary
                                    })
                                    .child(label),
                            )
                            .when(is_selected, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .size(px(12.0))
                                        .color(theme.accent),
                                )
                            }),
                    );
                }

                ws_section = ws_section.child(ws_list);
                panel = panel.child(ws_section);

                // Divider
                panel = panel.child(div().h(px(1.0)).w_full().bg(theme.border_subtle));

                // Section 2: Lifecycle toggles
                let entity_closed = entity.clone();
                let entity_archived = entity.clone();

                let status_section = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "search.filter_status")),
                    )
                    .child(
                        Checkbox::new("quick-search-filter-closed", include_closed)
                            .label(tr!(cx, "search.filter_include_closed"))
                            .on_toggle(move |&checked, _window, cx| {
                                let _ = entity_closed.update(cx, |this, cx| {
                                    this.include_closed = checked;
                                    this.selected_index = 0;
                                    this.dispatch_async_search(cx);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Checkbox::new("quick-search-filter-archived", include_archived)
                            .label(tr!(cx, "search.filter_include_archived"))
                            .on_toggle(move |&checked, _window, cx| {
                                let _ = entity_archived.update(cx, |this, cx| {
                                    this.include_archived = checked;
                                    this.selected_index = 0;
                                    this.dispatch_async_search(cx);
                                    cx.notify();
                                });
                            }),
                    );
                panel = panel.child(status_section);

                // Divider
                panel = panel.child(div().h(px(1.0)).w_full().bg(theme.border_subtle));

                // Section 3: Search depth options
                let entity_titles = entity.clone();
                let entity_tools = entity.clone();

                let options_section = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "search.filter_options")),
                    )
                    .child(
                        Checkbox::new("quick-search-filter-titles-only", titles_only)
                            .label(tr!(cx, "search.filter_titles_only"))
                            .on_toggle(move |&checked, _window, cx| {
                                let _ = entity_titles.update(cx, |this, cx| {
                                    this.titles_only = checked;
                                    this.selected_index = 0;
                                    this.dispatch_async_search(cx);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Checkbox::new("quick-search-filter-tools", include_tool_outputs)
                            .label(tr!(cx, "search.filter_include_tools"))
                            .on_toggle(move |&checked, _window, cx| {
                                let _ = entity_tools.update(cx, |this, cx| {
                                    this.include_tool_outputs = checked;
                                    this.selected_index = 0;
                                    this.dispatch_async_search(cx);
                                    cx.notify();
                                });
                            }),
                    );
                panel = panel.child(options_section);

                if has_filters {
                    let entity_reset = entity.clone();

                    panel = panel
                        .child(div().h(px(1.0)).w_full().bg(theme.border_subtle))
                        .child(
                            div().flex().justify_end().child(
                                Button::new(
                                    "quick-search-filter-reset",
                                    tr!(cx, "search.filter_reset"),
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(
                                    move |_ev, _window, cx| {
                                        let _ = entity_reset.update(cx, |this, cx| {
                                            this.reset_filters(cx);
                                        });
                                    },
                                ),
                            ),
                        );
                }

                panel
            })
    }

    fn render_conversation_row(
        &self,
        index: usize,
        hit: &ConversationSearchHit,
        is_selected: bool,
        current_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let row_bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let (_, provider_logo, provider_accent) = {
            let store = self.store.read(cx);
            resolve_chat_provider_meta(store, hit.provider_id.as_ref(), hit.provider_type)
        };

        let leading =
            provider_leading_icon(provider_logo, theme.fg_muted, provider_accent.as_deref());

        let target = SearchTarget::Chat {
            chat_id: hit.chat_id.clone(),
            lifecycle: hit.lifecycle,
            matched_item_id: hit.matched_item_id.clone(),
            matched_seq: hit.matched_seq,
            matched_turn: hit.matched_turn,
        };

        let title_el: AnyElement = if hit.title.text.trim().is_empty() {
            div()
                .min_w_0()
                .truncate()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(display_chat_title("", cx))
                .into_any_element()
        } else {
            render_highlighted_line(
                &hit.title,
                px(13.0),
                FontWeight::MEDIUM,
                theme.fg_primary,
                theme.accent,
                FontWeight::SEMIBOLD,
            )
        };

        let workspace_tag = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .text_size(px(12.0))
            .text_color(theme.fg_muted)
            .child(
                Icon::new(IconName::Folder)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            )
            .child(hit.workspace_name.clone());

        let mut content_col = div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(title_el)
                    .child(workspace_tag),
            );

        if let Some(snippet) = &hit.snippet {
            content_col = content_col.child(render_highlighted_line(
                snippet,
                px(12.0),
                FontWeight::NORMAL,
                theme.fg_muted,
                theme.accent,
                FontWeight::MEDIUM,
            ));
        }

        let mut trailing = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        match hit.lifecycle {
            ChatLifecycle::Archived => {
                trailing = trailing.child(
                    div()
                        .id(("quick-search-archived-badge", index))
                        .flex()
                        .items_center()
                        .tooltip(tooltip_text(tr!(cx, "search.archived_tooltip")))
                        .child(
                            Icon::new(IconName::Archive)
                                .size(px(13.0))
                                .color(theme.fg_muted),
                        ),
                );
            }
            ChatLifecycle::Closed => {
                trailing = trailing.child(
                    div()
                        .id(("quick-search-closed-badge", index))
                        .flex()
                        .items_center()
                        .tooltip(tooltip_text(tr!(cx, "search.closed_tooltip")))
                        .child(
                            Icon::new(IconName::History)
                                .size(px(13.0))
                                .color(theme.fg_muted),
                        ),
                );
            }
            ChatLifecycle::Open => {}
        }

        trailing = trailing.child(
            div()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(format_relative_time(hit.updated_at_ms, current_ms)),
        );

        div()
            .id(("quick-search-row", index))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.activate_target(&target, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w_0()
                    .child(div().flex_shrink_0().child(leading))
                    .child(content_col),
            )
            .child(trailing)
            .into_any_element()
    }

    fn render_workspace_row(
        &self,
        index: usize,
        ws: &WorkspaceSearchHit,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let row_bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let target = SearchTarget::Workspace(ws.workspace_id.clone());

        div()
            .id(("quick-search-row", index))
            .flex()
            .items_center()
            .gap(px(10.0))
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.activate_target(&target, cx);
            }))
            .child(
                Icon::new(IconName::Folder)
                    .size(px(15.0))
                    .color(theme.fg_muted),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_1()
                    .min_w_0()
                    .child(render_highlighted_line(
                        &ws.name,
                        px(13.0),
                        FontWeight::MEDIUM,
                        theme.fg_primary,
                        theme.accent,
                        FontWeight::SEMIBOLD,
                    ))
                    .child(render_highlighted_line(
                        &ws.root_path,
                        px(11.5),
                        FontWeight::NORMAL,
                        theme.fg_muted,
                        theme.accent,
                        FontWeight::MEDIUM,
                    )),
            )
            .into_any_element()
    }
}

fn render_highlighted_line(
    highlighted: &HighlightedText,
    font_size: gpui::Pixels,
    base_weight: FontWeight,
    base_color: gpui::Hsla,
    match_color: gpui::Hsla,
    match_weight: FontWeight,
) -> AnyElement {
    let text = SharedString::from(highlighted.text.clone());

    let styled = if highlighted.match_ranges.is_empty() {
        StyledText::new(text)
    } else {
        let highlight_style = HighlightStyle {
            color: Some(match_color),
            font_weight: Some(match_weight),
            ..HighlightStyle::default()
        };

        let runs: Vec<_> = highlighted
            .match_ranges
            .iter()
            .cloned()
            .map(|range| (range, highlight_style))
            .collect();

        StyledText::new(text).with_highlights(runs)
    };

    div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_size(font_size)
        .font_weight(base_weight)
        .text_color(base_color)
        .child(styled)
        .into_any_element()
}

impl Render for QuickSearchDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border_subtle = cx.theme().border_subtle;
        let fg_muted = cx.theme().fg_muted;
        let current_ms = now_ms();
        let overlays_close = self.overlays.clone();

        let chat_count = self.response.conversations.len();
        let ws_count = self.response.workspaces.len();
        let total_count = chat_count + ws_count;
        let selected_index = self.selected_index.min(total_count.saturating_sub(1));
        let show_section_labels =
            self.scope == GlobalSearchScope::All && chat_count > 0 && ws_count > 0;
        let mut list = div().flex().flex_col().gap(px(2.0)).px(px(8.0)).py(px(6.0));

        if total_count == 0 {
            let empty_key = match self.scope {
                GlobalSearchScope::Conversations => "search.no_results",
                GlobalSearchScope::All => "search.no_results_all",
                GlobalSearchScope::Workspaces => "search.no_results_workspaces",
            };

            let empty_label = translate_in_app(cx, empty_key);
            list = list.child(picker_empty_state(empty_label, px(200.0), None, cx.theme()));
        } else {
            let rows: Vec<RenderedRow<'_>> = self
                .response
                .conversations
                .iter()
                .map(RenderedRow::Chat)
                .chain(self.response.workspaces.iter().map(RenderedRow::Workspace))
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

        let header = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(9.0))
            .border_b_1()
            .border_color(border_subtle)
            .child(scope_menu)
            .child(div().flex_1().min_w_0().child(self.search_input.clone()))
            .child(filter_menu);

        let footer_left: AnyElement = if self.response.indexing_in_progress {
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(px(11.0))
                .text_color(fg_muted)
                .child(
                    Icon::new(IconName::LoaderCircle)
                        .size(px(12.0))
                        .color(fg_muted),
                )
                .child(tr!(cx, "search.indexing_history"))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .w_full()
            .px(px(14.0))
            .py(px(7.0))
            .border_t_1()
            .border_color(border_subtle)
            .text_size(px(11.0))
            .text_color(fg_muted)
            .child(footer_left)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(format!("↑↓ {}", tr!(cx, "search.hint_navigate")))
                    .child(format!("↵ {}", tr!(cx, "search.hint_open")))
                    .child(format!("Tab {}", tr!(cx, "search.hint_scope"))),
            );

        let body = div()
            .flex()
            .flex_col()
            .w_full()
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
                    "tab" => {
                        cx.stop_propagation();
                        this.cycle_scope(cx);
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
            .child(header)
            .child(PickerList::new(
                "quick-search-scroll",
                self.scroll_handle.clone(),
                px(380.0),
                list,
            ))
            .child(footer);

        let is_open = self.overlays.read(cx).is_quick_search_open();

        ModalDialog::new("quick-search-modal")
            .width(px(640.0))
            .open(is_open)
            .show_close_button(false)
            .bleed_body()
            .body(body)
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
            })
    }
}
