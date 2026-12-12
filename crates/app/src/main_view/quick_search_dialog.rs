//! Modal quick-search dialog filtering workspaces and conversations with keyboard navigation.

use gpui::{
    AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, px,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::id::{ChatId, WorkspaceId};
use nmd_ui::{
    ActiveTheme, Icon, IconName, ModalDialog, Scrollbar, TextInputEvent, TextInputView, Theme,
};

use super::ShellOverlayState;
use crate::app_store::{AppStore, display_chat_title, format_relative_time};
use crate::runtime_bridge::now_ms;

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchTarget {
    Workspace(WorkspaceId),
    Chat(ChatId),
}

#[derive(Clone, Debug)]
struct SearchResultItem {
    target: SearchTarget,
    title: String,
    subtitle: String,
    trailing: Option<String>,
    provider_logo: Option<ProviderLogo>,
}

pub(crate) struct QuickSearchDialog {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    search_input: Entity<TextInputView>,
    scroll_handle: ScrollHandle,
    query: String,
    selected_index: usize,
    was_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl QuickSearchDialog {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(tr!(cx, "search.placeholder"))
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

        let store_sub = cx.observe(&store, |_this, _store, cx| cx.notify());

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let is_open = overlays.read(cx).is_quick_search_open();

            if this.was_open != is_open {
                this.was_open = is_open;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let input_for_locale = search_input.clone();

        let locale_sub = cx.observe_global::<UiLocale>(move |_this, cx| {
            let placeholder = tr!(cx, "search.placeholder");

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
            query: String::new(),
            selected_index: 0,
            was_open: false,
            _subscriptions: vec![input_sub, store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn reset_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query.clear();

        self.selected_index = 0;

        self.search_input.update(cx, |input, cx| {
            input.clear(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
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
    pub(crate) fn match_count(&self, cx: &Context<Self>) -> usize {
        self.collect_results(cx).len()
    }

    pub(crate) fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let results = self.collect_results(cx);

        let Some(item) = results.get(self.selected_index) else {
            return;
        };

        self.activate_target(&item.target, cx);
    }

    fn activate_target(&self, target: &SearchTarget, cx: &mut Context<Self>) {
        match target {
            SearchTarget::Workspace(workspace_id) => {
                self.store.update(cx, |store, cx| {
                    store.select_workspace(workspace_id, cx);
                });
            }
            SearchTarget::Chat(chat_id) => {
                self.store.update(cx, |store, cx| {
                    store.select_chat(chat_id, cx);
                });
            }
        }

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_dialogs(cx);
        });
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.collect_results(cx).len();

        if count == 0 {
            self.selected_index = 0;

            return;
        }

        let current = self.selected_index.min(count - 1) as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;

        self.selected_index = next;

        cx.notify();
    }

    fn collect_results(&self, cx: &Context<Self>) -> Vec<SearchResultItem> {
        let store = self.store.read(cx);
        let needle = self.query.trim().to_lowercase();
        let current_ms = now_ms();

        let mut results = Vec::new();

        for chat in store.chats() {
            let workspace_name = store
                .workspaces()
                .iter()
                .find(|ws| ws.id == chat.workspace_id)
                .map(|ws| ws.name.as_str())
                .unwrap_or("");

            let display_title = display_chat_title(&chat.title, cx);

            if !needle.is_empty() {
                let title_match = display_title.to_lowercase().contains(&needle);
                let ws_match = workspace_name.to_lowercase().contains(&needle);
                let cwd_match = chat.cwd.to_lowercase().contains(&needle);

                if !title_match && !ws_match && !cwd_match {
                    continue;
                }
            }

            results.push(SearchResultItem {
                target: SearchTarget::Chat(chat.chat_id.clone()),
                title: display_title.to_string(),
                subtitle: workspace_name.to_string(),
                trailing: Some(format_relative_time(chat.updated_at_ms, current_ms)),
                provider_logo: ProviderLogo::resolve(Some(chat.provider_kind), None),
            });
        }

        for workspace in store.workspaces() {
            if !needle.is_empty() {
                let name_match = workspace.name.to_lowercase().contains(&needle);
                let path_match = workspace.root_path.to_lowercase().contains(&needle);

                if !name_match && !path_match {
                    continue;
                }
            }

            results.push(SearchResultItem {
                target: SearchTarget::Workspace(workspace.id.clone()),
                title: workspace.name.clone(),
                subtitle: workspace.root_path.clone(),
                trailing: None,
                provider_logo: None,
            });
        }

        results
    }
}

impl Render for QuickSearchDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let results = self.collect_results(cx);
        let selected_index = self.selected_index.min(results.len().saturating_sub(1));
        let overlays_close = self.overlays.clone();
        let hover_bg = theme.bg_control_hover;

        let chat_count = results
            .iter()
            .filter(|item| matches!(item.target, SearchTarget::Chat(_)))
            .count();

        let mut list = div().flex().flex_col().gap(px(2.0)).pb(px(4.0));

        if results.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(160.0))
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "search.no_results")),
            );
        } else {
            for (index, item) in results.iter().enumerate() {
                if index == 0 && chat_count > 0 {
                    list = list.child(section_label(tr!(cx, "search.conversations"), theme));
                }

                if index == chat_count && results.len() > chat_count {
                    list = list.child(section_label(tr!(cx, "search.workspaces"), theme));
                }

                let is_selected = index == selected_index;
                let target = item.target.clone();

                let leading = match &item.target {
                    SearchTarget::Workspace(_) => Icon::new(IconName::Folder)
                        .size(px(15.0))
                        .color(theme.fg_muted)
                        .into_any_element(),
                    SearchTarget::Chat(_) => {
                        if let Some(logo) = item.provider_logo {
                            ProviderIcon::new(Some(logo))
                                .size(px(15.0))
                                .into_any_element()
                        } else {
                            Icon::new(IconName::Bot)
                                .size(px(15.0))
                                .color(theme.fg_muted)
                                .into_any_element()
                        }
                    }
                };

                let row_bg = if is_selected {
                    theme.bg_control
                } else {
                    theme.bg_panel
                };

                let mut row = div()
                    .id(("quick-search-row", index))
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
                            .child(leading)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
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
                                            .child(item.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(11.5))
                                            .text_color(theme.fg_muted)
                                            .child(item.subtitle.clone()),
                                    ),
                            ),
                    );

                if let Some(trailing) = &item.trailing {
                    row = row.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(trailing.clone()),
                    );
                }

                list = list.child(row);
            }
        }

        let body = div()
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
                            .id("quick-search-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(list),
                    )
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
            );

        let is_open = self.overlays.read(cx).is_quick_search_open();

        ModalDialog::new("quick-search-modal")
            .width(px(540.0))
            .open(is_open)
            .title(tr!(cx, "nav.quick_search"))
            .body(body)
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}

fn section_label(label: SharedString, theme: &Theme) -> impl IntoElement {
    div()
        .px(px(10.0))
        .pt(px(8.0))
        .pb(px(4.0))
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_muted)
        .child(label)
}
