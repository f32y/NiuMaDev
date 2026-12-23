//! Independent GPUI sub-view for the merged Model + Reasoning/Extra Options picker popover.
//!
//! Isolates search typing, keyboard highlight navigation, and hover redraws inside this entity so
//! interacting with the model picker never redraws the host composer toolbar or text area.

use gpui::{
    Anchor, AppContext, Context, CursorStyle, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    anchored, deferred, div, point, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ConfigSelectOption};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Icon, IconName, OVERLAY_PRIORITY_SELECT, OverlayMotion,
    ScrollArea, SegmentOption, SegmentedControl, Spinner, TextInputEvent, TextInputView, Theme,
    ToggleSwitch, overlay_surface_transition, tooltip_text,
};

pub const MODEL_SEARCH_THRESHOLD: usize = 5;

#[derive(Clone, Debug)]
pub enum ModelOptionsPickerEvent {
    SetConfigOption { config_id: String, value: String },
    Opened,
    Closed { restore_focus: bool },
}

#[derive(Clone, Debug)]
struct IndexedModelOption {
    name_lower: String,
    value_lower: String,
    desc_lower: String,
}

pub struct ModelOptionsPicker {
    model: Option<ChatConfigOption>,
    indexed_models: Vec<IndexedModelOption>,
    filtered_indices: Vec<usize>,
    extras: Vec<ChatConfigOption>,
    models_refreshing: bool,
    dropdown: AnimatedPresence<()>,
    search_input: Entity<TextInputView>,
    search_query: String,
    highlight_index: usize,
    popover_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ModelOptionsPickerEvent> for ModelOptionsPicker {}

impl ModelOptionsPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = tr!(cx, "composer.model_search_placeholder");

        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .height(px(28.0))
                .placeholder(placeholder)
        });

        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this, _input, event, window, cx| match event {
                TextInputEvent::Changed(text) => {
                    let next_query = text.to_string();

                    if this.search_query != next_query {
                        this.search_query = next_query;
                        this.highlight_index = 0;

                        this.recompute_filtered_models();

                        cx.notify();
                    }
                }
                TextInputEvent::Submit(_) => {
                    this.confirm_highlighted_model(Some(window), cx);
                }
                TextInputEvent::Escape => {
                    this.set_open(false, Some(window), cx);
                }
            },
        );

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let ph = tr!(cx, "composer.model_search_placeholder");

            this.search_input.update(cx, |input, cx| {
                input.set_placeholder(ph, cx);
            });

            cx.notify();
        });

        Self {
            model: None,
            indexed_models: Vec::new(),
            filtered_indices: Vec::new(),
            extras: Vec::new(),
            models_refreshing: false,
            dropdown: AnimatedPresence::closed(),
            search_input,
            search_query: String::new(),
            highlight_index: 0,
            popover_focus: cx.focus_handle(),
            _subscriptions: vec![search_sub, theme_sub, locale_sub],
        }
    }

    pub fn sync(
        &mut self,
        model: Option<ChatConfigOption>,
        extras: Vec<ChatConfigOption>,
        models_refreshing: bool,
        cx: &mut Context<Self>,
    ) {
        if self.model == model
            && self.extras == extras
            && self.models_refreshing == models_refreshing
        {
            return;
        }

        let model_options_changed = self.model.as_ref().map(|opt| opt.options.as_slice())
            != model.as_ref().map(|opt| opt.options.as_slice());

        self.model = model;
        self.extras = extras;
        self.models_refreshing = models_refreshing;

        if model_options_changed {
            self.rebuild_model_index();
        }

        cx.notify();
    }

    fn rebuild_model_index(&mut self) {
        self.indexed_models = self
            .model
            .as_ref()
            .map(|opt| {
                opt.options
                    .iter()
                    .map(|choice| IndexedModelOption {
                        name_lower: choice.name.to_ascii_lowercase(),
                        value_lower: choice.value.to_ascii_lowercase(),
                        desc_lower: choice
                            .description
                            .as_deref()
                            .map(str::to_ascii_lowercase)
                            .unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        self.recompute_filtered_models();
    }

    fn recompute_filtered_models(&mut self) {
        let total = self.indexed_models.len();

        if total == 0 {
            self.filtered_indices.clear();

            return;
        }

        if total <= MODEL_SEARCH_THRESHOLD || self.search_query.trim().is_empty() {
            self.filtered_indices = (0..total).collect();

            return;
        }

        self.filtered_indices =
            filter_indexed_model_options(&self.indexed_models, &self.search_query);
    }

    pub fn is_visible(&self) -> bool {
        self.model.is_some() || !self.extras.is_empty()
    }

    pub fn is_open(&self) -> bool {
        self.dropdown.is_open()
    }

    pub fn highlight_index(&self) -> usize {
        self.highlight_index
    }

    pub fn set_search_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.search_query = query.to_string();
        self.highlight_index = 0;

        self.recompute_filtered_models();

        self.search_input.update(cx, |input, cx| {
            input.set_value(query, cx);
        });

        cx.notify();
    }

    pub fn close(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.dropdown.current().is_some() {
            self.set_open(false, window, cx);
        }
    }

    pub fn toggle_open(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.is_visible() {
            return false;
        }

        let next_open = !self.is_open();

        self.set_open(next_open, Some(window), cx);

        true
    }

    fn set_open(&mut self, open: bool, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if open {
            self.dropdown.open((), cx);
            self.reset_state(window, cx);

            cx.emit(ModelOptionsPickerEvent::Opened);
        } else if self.dropdown.current().is_some() {
            let restore_focus = window.is_some();

            self.dropdown.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.dropdown,
                cx,
            );

            self.search_query.clear();

            self.highlight_index = 0;

            self.recompute_filtered_models();

            self.search_input.update(cx, |input, cx| {
                input.set_value("", cx);
            });

            cx.emit(ModelOptionsPickerEvent::Closed { restore_focus });
        }
    }

    fn reset_state(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.search_query.clear();

        self.recompute_filtered_models();

        self.search_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        let model_opt = self.model.as_ref().filter(|opt| !opt.options.is_empty());

        self.highlight_index = model_opt
            .and_then(|model| {
                model
                    .options
                    .iter()
                    .position(|entry| entry.value == model.current_value)
            })
            .unwrap_or(0);

        if let Some(window) = window {
            let show_search = model_opt.is_some_and(|m| m.options.len() > MODEL_SEARCH_THRESHOLD);

            if show_search {
                window.focus(&self.search_input.focus_handle(cx), cx);
            } else {
                window.focus(&self.popover_focus, cx);
            }
        }
    }

    fn filtered_model_count(&self) -> usize {
        self.filtered_indices.len()
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.filtered_model_count();

        if count == 0 {
            self.highlight_index = 0;

            return;
        }

        let current = self.highlight_index.min(count - 1);

        let next = if delta < 0 {
            if current == 0 { count - 1 } else { current - 1 }
        } else {
            (current + 1) % count
        };

        if self.highlight_index != next {
            self.highlight_index = next;

            cx.notify();
        }
    }

    fn confirm_highlighted_model(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some(model) = self.model.as_ref().filter(|opt| !opt.options.is_empty()) else {
            return;
        };

        if self.filtered_indices.is_empty() {
            return;
        }

        let idx = self.highlight_index.min(self.filtered_indices.len() - 1);
        let choice = &model.options[self.filtered_indices[idx]];
        let config_id = model.id.clone();
        let next_value = choice.value.clone();
        let is_selected = choice.value == model.current_value;
        let has_extras = !self.extras.is_empty();

        if !is_selected {
            cx.emit(ModelOptionsPickerEvent::SetConfigOption {
                config_id,
                value: next_value,
            });
        }

        if !has_extras {
            self.set_open(false, window, cx);
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_focused = self.search_input.focus_handle(cx).is_focused(window);

        match event.keystroke.key.as_str() {
            "down" => {
                cx.stop_propagation();
                self.move_highlight(1, cx);
            }
            "up" => {
                cx.stop_propagation();
                self.move_highlight(-1, cx);
            }
            "home" if !search_focused => {
                cx.stop_propagation();

                if self.highlight_index != 0 {
                    self.highlight_index = 0;

                    cx.notify();
                }
            }
            "end" if !search_focused => {
                cx.stop_propagation();

                let count = self.filtered_model_count();

                if count > 0 {
                    let last = count - 1;

                    if self.highlight_index != last {
                        self.highlight_index = last;

                        cx.notify();
                    }
                }
            }
            "enter" if !search_focused => {
                cx.stop_propagation();
                self.confirm_highlighted_model(Some(window), cx);
            }
            "escape" if !search_focused => {
                cx.stop_propagation();
                self.set_open(false, Some(window), cx);
            }
            _ => {}
        }
    }
}

impl Render for ModelOptionsPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let raw_model_opt = self.model.as_ref();
        let model_opt = raw_model_opt.filter(|opt| !opt.options.is_empty());

        if model_opt.is_none() && self.extras.is_empty() {
            let Some(placeholder) = raw_model_opt else {
                return div().into_any_element();
            };

            let theme = cx.theme();
            let is_refreshing = self.models_refreshing;

            let label = if is_refreshing {
                tr!(cx, "composer.model_refreshing")
            } else if placeholder.current_value.trim().is_empty() {
                tr!(cx, "composer.model")
            } else {
                SharedString::from(placeholder.current_value.clone())
            };

            let hint = if is_refreshing {
                tr!(cx, "composer.model_refreshing_hint")
            } else {
                tr!(cx, "composer.model_loading_hint")
            };

            let mut pill = div()
                .id("composer-model-select")
                .debug_selector(|| "composer-model-select".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .h(px(28.0))
                .max_w(px(288.0))
                .px(px(9.0))
                .rounded_full()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .opacity(if is_refreshing { 0.8 } else { 0.55 })
                .cursor(if is_refreshing {
                    CursorStyle::Arrow
                } else {
                    CursorStyle::OperationNotAllowed
                })
                .tooltip(tooltip_text(hint));

            if is_refreshing {
                pill = pill.child(Spinner::new().size(px(12.0)));
            }

            pill = pill.child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label),
            );

            if !is_refreshing {
                pill = pill.child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(12.0))
                        .color(theme.fg_muted),
                );
            }

            return pill.into_any_element();
        }

        let theme = cx.theme();

        let (mounted, open) = match self.dropdown.current() {
            Some((_, is_open)) => (true, is_open),
            None => (false, false),
        };

        let primary_label = if let Some(model) = model_opt {
            SharedString::from(selected_option_label(model))
        } else if let Some(first_extra) = self.extras.first() {
            let label = selected_option_label(first_extra);

            if label.is_empty() {
                tr!(cx, "composer.options")
            } else {
                SharedString::from(label)
            }
        } else {
            tr!(cx, "composer.options")
        };

        let secondary_parts: Vec<String> = self
            .extras
            .iter()
            .filter_map(summarize_extra_option)
            .collect();

        let secondary_summary = (!secondary_parts.is_empty()).then(|| secondary_parts.join(" · "));

        let hover_bg = theme.bg_control;

        let trigger_bg = if open {
            theme.bg_control
        } else {
            Hsla::transparent_black()
        };

        let mut trigger = div()
            .id("composer-model-select")
            .debug_selector(|| "composer-model-select".to_string())
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(28.0))
            .max_w(px(288.0))
            .px(px(9.0))
            .rounded_full()
            .bg(trigger_bg)
            .text_size(px(12.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg));

        if model_opt.is_none() {
            trigger = trigger.child(
                Icon::new(IconName::SlidersHorizontal)
                    .size(px(13.0))
                    .color(theme.fg_muted),
            );
        }

        trigger = trigger.child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(primary_label),
        );

        if model_opt.is_some()
            && let Some(summary) = secondary_summary
        {
            trigger = trigger.child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.fg_muted)
                    .child(summary),
            );
        }

        trigger = trigger.child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );

        if !open {
            let this_open = cx.entity().clone();

            trigger = trigger.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                cx.stop_propagation();

                this_open.update(cx, |this, cx| {
                    this.set_open(true, Some(window), cx);
                });
            });
        }

        let mut root = div().flex().flex_col().items_end().child(trigger);

        if mounted {
            let mut menu = div()
                .debug_selector(|| "composer-model-popover".to_string())
                .track_focus(&self.popover_focus)
                .flex()
                .flex_col()
                .w(px(344.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.bg_popover)
                .shadow(theme.shadow_popover.clone())
                .overflow_hidden();

            if open {
                let this_dismiss = cx.entity().clone();

                menu = menu
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down_out(move |_event, _window, cx| {
                        this_dismiss.update(cx, |this, cx| {
                            this.set_open(false, None, cx);
                        });
                    })
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.handle_key_down(event, window, cx);
                    }));
            }

            if let Some(model) = model_opt {
                let header_label = if model.name.trim().is_empty() {
                    tr!(cx, "composer.model").to_uppercase()
                } else {
                    model.name.to_uppercase()
                };

                menu = menu.child(
                    div()
                        .px(px(12.0))
                        .pt(px(9.0))
                        .pb(px(4.0))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(header_label),
                );

                let show_search = model.options.len() > MODEL_SEARCH_THRESHOLD;

                if show_search {
                    menu = menu.child(
                        div()
                            .debug_selector(|| "composer-model-search".to_string())
                            .px(px(8.0))
                            .pb(px(6.0))
                            .child(self.search_input.clone()),
                    );
                }

                let is_searching = show_search && !self.search_query.trim().is_empty();
                let filtered_len = self.filtered_indices.len();

                let clamped_highlight = if filtered_len == 0 {
                    0
                } else {
                    self.highlight_index.min(filtered_len - 1)
                };

                let has_favorites = !is_searching
                    && self
                        .filtered_indices
                        .iter()
                        .any(|&i| model.options[i].is_favorite == Some(true));

                let mut seen_non_favorite = false;

                let row_hover_bg = theme.bg_control_hover;
                let has_extras = !self.extras.is_empty();

                let mut list = ScrollArea::keyed("composer-model-list")
                    .gap(px(2.0))
                    .max_h(px(240.0))
                    .p(px(4.0));

                if filtered_len == 0 {
                    list = list.child(
                        div()
                            .debug_selector(|| "composer-model-search-empty".to_string())
                            .px(px(10.0))
                            .py(px(14.0))
                            .text_center()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "composer.model_search_empty")),
                    );
                } else {
                    if has_favorites {
                        list = list.child(
                            div()
                                .px(px(10.0))
                                .pt(px(4.0))
                                .pb(px(2.0))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "composer.favorites_group").to_uppercase()),
                        );
                    }

                    for (idx, &option_idx) in self.filtered_indices.iter().enumerate() {
                        let choice = &model.options[option_idx];
                        let is_favorite = choice.is_favorite == Some(true);

                        if has_favorites && !is_favorite && !seen_non_favorite {
                            seen_non_favorite = true;

                            list = list.child(
                                div()
                                    .px(px(10.0))
                                    .pt(px(8.0))
                                    .pb(px(2.0))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "composer.all_models_group").to_uppercase()),
                            );
                        }

                        let is_selected = choice.value == model.current_value;
                        let is_highlighted = idx == clamped_highlight;

                        let mut title_row =
                            div().flex().items_center().gap(px(6.0)).min_w_0().child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(12.5))
                                    .font_weight(if is_selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if is_selected {
                                        theme.accent
                                    } else {
                                        theme.fg_primary
                                    })
                                    .child(choice.name.clone()),
                            );

                        if choice.is_custom == Some(true) {
                            title_row = title_row.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(4.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(theme.accent_soft)
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.accent)
                                    .child(tr!(cx, "composer.custom_badge")),
                            );
                        }

                        let mut content_col = div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .flex_1()
                            .child(title_row);

                        if let Some(desc) = choice
                            .description
                            .as_deref()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                        {
                            let desc_val = choice.value.clone();

                            content_col = content_col.child(
                                div()
                                    .debug_selector(move || {
                                        format!("composer-model-desc:{desc_val}")
                                    })
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(desc.to_string()),
                            );
                        }

                        let debug_val = choice.value.clone();

                        let mut item = div()
                            .id(("composer-model-opt", idx))
                            .debug_selector(move || format!("composer-model-opt:{debug_val}"))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .w_full()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .child(content_col);

                        if is_highlighted {
                            item = item.bg(theme.bg_control_hover);
                        } else if is_selected {
                            item = item.bg(theme.bg_control);
                        } else {
                            item = item.hover(move |s| s.bg(row_hover_bg));
                        }

                        if is_selected {
                            item = item.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(16.0))
                                    .flex_shrink_0()
                                    .child(
                                        Icon::new(IconName::Check)
                                            .size(px(14.0))
                                            .color(theme.accent),
                                    ),
                            );
                        }

                        if open {
                            let this_hover = cx.entity().clone();
                            let this_select = cx.entity().clone();
                            let config_id = model.id.clone();
                            let next_value = choice.value.clone();

                            item = item
                                .on_hover(move |hovered, _window, cx| {
                                    if *hovered {
                                        this_hover.update(cx, |this, cx| {
                                            if this.highlight_index != idx {
                                                this.highlight_index = idx;

                                                cx.notify();
                                            }
                                        });
                                    }
                                })
                                .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                                    cx.stop_propagation();

                                    this_select.update(cx, |this, cx| {
                                        if !is_selected {
                                            cx.emit(ModelOptionsPickerEvent::SetConfigOption {
                                                config_id: config_id.clone(),
                                                value: next_value.clone(),
                                            });
                                        }

                                        if !has_extras {
                                            this.set_open(false, Some(window), cx);
                                        }
                                    });
                                });
                        }

                        list = list.child(item);
                    }
                }

                menu = menu.child(list);
            }

            if !self.extras.is_empty() {
                let mut footer = div()
                    .debug_selector(|| "composer-model-options-footer".to_string())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(10.0));

                if model_opt.is_some() {
                    footer = footer
                        .border_t_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_frame.opacity(0.55));
                }

                for extra in &self.extras {
                    match extra.option_type {
                        ChatConfigOptionType::Boolean => {
                            let is_on = extra.current_value.eq_ignore_ascii_case("true");
                            let this_toggle = cx.entity().clone();
                            let config_id = extra.id.clone();

                            let toggle_row = div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_muted)
                                        .child(extra.name.clone()),
                                )
                                .child(
                                    ToggleSwitch::new(
                                        SharedString::from(format!(
                                            "composer-extra-bool-{}",
                                            extra.id
                                        )),
                                        is_on,
                                    )
                                    .on_toggle(
                                        move |next, _window, cx| {
                                            let value = if *next { "true" } else { "false" };

                                            this_toggle.update(cx, |_this, cx| {
                                                cx.emit(ModelOptionsPickerEvent::SetConfigOption {
                                                    config_id: config_id.clone(),
                                                    value: value.to_string(),
                                                });
                                            });
                                        },
                                    ),
                                );

                            footer = footer.child(toggle_row);
                        }
                        ChatConfigOptionType::Select => {
                            if extra.options.is_empty() {
                                continue;
                            }

                            let selected_idx = extra
                                .options
                                .iter()
                                .position(|entry| entry.value == extra.current_value)
                                .unwrap_or(0);

                            let segments: Vec<SegmentOption> = extra
                                .options
                                .iter()
                                .map(|choice| {
                                    let mut seg = SegmentOption::text(choice.name.clone());

                                    if let Some(desc) = &choice.description
                                        && !desc.trim().is_empty()
                                    {
                                        seg = seg.tooltip(desc.clone());
                                    }

                                    seg
                                })
                                .collect();

                            let values: Vec<String> =
                                extra.options.iter().map(|c| c.value.clone()).collect();

                            let mut segmented = SegmentedControl::new(
                                SharedString::from(format!("composer-extra-{}", extra.id)),
                                segments,
                                selected_idx,
                            )
                            .compact(true);

                            if open {
                                let this_select = cx.entity().clone();
                                let config_id = extra.id.clone();

                                segmented = segmented.on_select(move |idx, _window, cx| {
                                    if *idx != selected_idx
                                        && let Some(next_value) = values.get(*idx).cloned()
                                    {
                                        this_select.update(cx, |_this, cx| {
                                            cx.emit(ModelOptionsPickerEvent::SetConfigOption {
                                                config_id: config_id.clone(),
                                                value: next_value,
                                            });
                                        });
                                    }
                                });
                            }

                            let group_id_for_debug = extra.id.clone();

                            let row = div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_muted)
                                        .child(extra.name.clone()),
                                )
                                .child(
                                    div()
                                        .debug_selector(move || {
                                            format!("composer-effort-group:{group_id_for_debug}")
                                        })
                                        .child(segmented),
                                );

                            footer = footer.child(row);
                        }
                    }
                }

                menu = menu.child(footer);
            }

            let animated_menu = overlay_surface_transition(
                ElementId::from("composer-model-sheet"),
                open,
                OverlayMotion::popover(point(1.0, 1.0), px(4.0)),
                menu,
            );

            root = root.child(
                div().relative().size_0().child(
                    deferred(
                        anchored()
                            .anchor(Anchor::BottomRight)
                            .offset(point(px(0.0), px(-34.0)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(animated_menu),
                    )
                    .with_priority(OVERLAY_PRIORITY_SELECT),
                ),
            );
        }

        root.into_any_element()
    }
}

pub fn selected_option_label(opt: &ChatConfigOption) -> String {
    opt.options
        .iter()
        .find(|entry| entry.value == opt.current_value)
        .map(|entry| entry.name.clone())
        .unwrap_or_else(|| opt.current_value.clone())
}

pub fn summarize_extra_option(opt: &ChatConfigOption) -> Option<String> {
    match opt.option_type {
        ChatConfigOptionType::Boolean => {
            if opt.id.eq_ignore_ascii_case("thinking") {
                return None;
            }

            if opt.current_value.eq_ignore_ascii_case("true") {
                Some(opt.name.clone())
            } else {
                None
            }
        }
        ChatConfigOptionType::Select => {
            let is_service_tier = opt.id.eq_ignore_ascii_case("service_tier")
                || opt.id.eq_ignore_ascii_case("servicetier");

            if is_service_tier && opt.current_value.eq_ignore_ascii_case("default") {
                return None;
            }

            let label = selected_option_label(opt);

            (!label.trim().is_empty()).then_some(label)
        }
    }
}

fn filter_indexed_model_options(indexed: &[IndexedModelOption], query: &str) -> Vec<usize> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();

    if terms.is_empty() {
        return (0..indexed.len()).collect();
    }

    indexed
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            terms
                .iter()
                .all(|term| {
                    item.name_lower.contains(term)
                        || item.value_lower.contains(term)
                        || item.desc_lower.contains(term)
                })
                .then_some(idx)
        })
        .collect()
}

pub fn filter_model_options<'a>(
    options: &'a [ConfigSelectOption],
    query: &str,
) -> Vec<&'a ConfigSelectOption> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();

    if terms.is_empty() {
        return options.iter().collect();
    }

    options
        .iter()
        .filter(|choice| {
            let name = choice.name.to_ascii_lowercase();
            let value = choice.value.to_ascii_lowercase();

            let desc = choice
                .description
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();

            terms
                .iter()
                .all(|term| name.contains(term) || value.contains(term) || desc.contains(term))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::ConfigSelectOption;

    use super::{IndexedModelOption, filter_indexed_model_options, filter_model_options};

    #[test]
    fn indexed_model_filter_matches_direct_filter_results() {
        let options = vec![
            ConfigSelectOption {
                value: "claude-sonnet-4".to_string(),
                name: "Claude Sonnet 4".to_string(),
                description: Some("Fast reasoning".to_string()),
                is_favorite: Some(true),
                is_custom: None,
                is_elevated_permission: false,
            },
            ConfigSelectOption {
                value: "gpt-5.4".to_string(),
                name: "GPT 5.4".to_string(),
                description: Some("Deep coding".to_string()),
                is_favorite: None,
                is_custom: None,
                is_elevated_permission: false,
            },
        ];

        let indexed: Vec<IndexedModelOption> = options
            .iter()
            .map(|choice| IndexedModelOption {
                name_lower: choice.name.to_ascii_lowercase(),
                value_lower: choice.value.to_ascii_lowercase(),
                desc_lower: choice
                    .description
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default(),
            })
            .collect();

        for query in ["", "SONNET", "deep 5.4", "missing"] {
            let expected: Vec<&str> = filter_model_options(&options, query)
                .into_iter()
                .map(|c| c.value.as_str())
                .collect();

            let actual: Vec<&str> = filter_indexed_model_options(&indexed, query)
                .into_iter()
                .map(|i| options[i].value.as_str())
                .collect();

            assert_eq!(actual, expected);
        }
    }
}
