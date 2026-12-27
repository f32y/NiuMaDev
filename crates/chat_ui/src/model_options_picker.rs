//! Independent GPUI sub-view for the merged Model + Reasoning/Extra Options picker popover.
//!
//! Isolates search typing, keyboard highlight navigation, and hover redraws inside this entity so
//! interacting with the model picker never redraws the host composer toolbar or text area.

use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, AppContext, Context, CursorStyle, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, div, point, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ConfigSelectOption};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Icon, IconName, MenuNavAction, OVERLAY_PRIORITY_SELECT,
    OverlayMotion, OverlayPlacement, ScrollArea, SegmentOption, SegmentedControl, Spinner,
    StyledExt, TextInputEvent, TextInputView, Theme, ToggleSwitch, TransientOverlayKind,
    anchored_overlay, edge_selectable_index, h_between, h_between_gap, h_stack, parse_menu_nav_key,
    register_entity_overlay, step_selectable_index, text_el, tooltip_text,
    transient_popover_surface, trunc_text, unregister_transient_overlay, v_flex, v_stack,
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

impl IndexedModelOption {
    fn from_choice(choice: &ConfigSelectOption) -> Self {
        Self {
            name_lower: choice.name.to_ascii_lowercase(),
            value_lower: choice.value.to_ascii_lowercase(),
            desc_lower: choice
                .description
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default(),
        }
    }

    fn matches_terms(&self, terms: &[String]) -> bool {
        terms.iter().all(|term| {
            self.name_lower.contains(term)
                || self.value_lower.contains(term)
                || self.desc_lower.contains(term)
        })
    }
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

        let search_sub =
            cx.subscribe_in(
                &search_input,
                window,
                |this, _, event, window, cx| match event {
                    TextInputEvent::Changed(text) => {
                        let next = text.to_string();

                        if this.search_query != next {
                            this.search_query = next;
                            this.highlight_index = 0;
                            this.recompute_filtered_models();
                            cx.notify();
                        }
                    }
                    TextInputEvent::Submit(_) => this.confirm_highlighted_model(Some(window), cx),
                    TextInputEvent::Escape => this.set_open(false, Some(window), cx),
                },
            );

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let ph = tr!(cx, "composer.model_search_placeholder");
            this.search_input
                .update(cx, |input, cx| input.set_placeholder(ph, cx));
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
            _subscriptions: vec![
                search_sub,
                cx.observe_global::<Theme>(|_, cx| cx.notify()),
                locale_sub,
            ],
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

        let options_changed = self.model.as_ref().map(|opt| opt.options.as_slice())
            != model.as_ref().map(|opt| opt.options.as_slice());
        self.model = model;
        self.extras = extras;
        self.models_refreshing = models_refreshing;

        if options_changed {
            self.indexed_models = self
                .model
                .as_ref()
                .map(|opt| {
                    opt.options
                        .iter()
                        .map(IndexedModelOption::from_choice)
                        .collect()
                })
                .unwrap_or_default();

            self.recompute_filtered_models();
        }

        cx.notify();
    }

    fn recompute_filtered_models(&mut self) {
        let total = self.indexed_models.len();

        self.filtered_indices = if total == 0 {
            Vec::new()
        } else if total <= MODEL_SEARCH_THRESHOLD || self.search_query.trim().is_empty() {
            (0..total).collect()
        } else {
            filter_indexed_model_options(&self.indexed_models, &self.search_query)
        };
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
        self.search_input
            .update(cx, |input, cx| input.set_value(query, cx));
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
        self.set_open(!self.is_open(), Some(window), cx);
        true
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search_query.clear();
        self.recompute_filtered_models();
        self.search_input
            .update(cx, |input, cx| input.set_value("", cx));
    }

    fn set_open(&mut self, open: bool, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if open {
            self.dropdown.open((), cx);
            let entity = cx.entity();

            register_entity_overlay(
                TransientOverlayKind::Dropdown,
                SharedString::new_static("composer-model-picker"),
                &entity,
                Self::is_open,
                |this, cx| this.close(None, cx),
                cx,
            );

            self.clear_search(cx);
            let model_opt = self.model.as_ref().filter(|opt| !opt.options.is_empty());
            self.highlight_index = model_opt
                .and_then(|m| m.options.iter().position(|e| e.value == m.current_value))
                .unwrap_or(0);

            if let Some(window) = window {
                if model_opt.is_some_and(|m| m.options.len() > MODEL_SEARCH_THRESHOLD) {
                    window.focus(&self.search_input.focus_handle(cx), cx);
                } else {
                    window.focus(&self.popover_focus, cx);
                }
            }

            cx.emit(ModelOptionsPickerEvent::Opened);
        } else if self.dropdown.current().is_some() {
            let restore_focus = window.is_some();
            unregister_transient_overlay(cx.entity().entity_id(), cx);

            self.dropdown.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.dropdown,
                cx,
            );

            self.highlight_index = 0;
            self.clear_search(cx);
            cx.emit(ModelOptionsPickerEvent::Closed { restore_focus });
        }
    }

    fn set_highlight(&mut self, next: usize, cx: &mut Context<Self>) {
        if self.highlight_index != next {
            self.highlight_index = next;
            cx.notify();
        }
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.filtered_indices.len();

        let Some(next) = step_selectable_index(count, Some(self.highlight_index), delta, |_| true)
        else {
            self.highlight_index = 0;
            return;
        };

        self.set_highlight(next, cx);
    }

    fn select_model_option(
        &mut self,
        config_id: String,
        value: String,
        is_selected: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !is_selected {
            cx.emit(ModelOptionsPickerEvent::SetConfigOption { config_id, value });
        }
        if self.extras.is_empty() {
            self.set_open(false, window, cx);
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

        self.select_model_option(
            model.id.clone(),
            choice.value.clone(),
            choice.value == model.current_value,
            window,
            cx,
        );
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_focused = self.search_input.focus_handle(cx).is_focused(window);

        match parse_menu_nav_key(event) {
            Some(MenuNavAction::Move(delta)) => {
                cx.stop_propagation();
                self.move_highlight(delta, cx);
            }
            Some(MenuNavAction::First) if !search_focused => {
                cx.stop_propagation();

                if let Some(first) =
                    edge_selectable_index(self.filtered_indices.len(), false, |_| true)
                {
                    self.set_highlight(first, cx);
                }
            }
            Some(MenuNavAction::Last) if !search_focused => {
                cx.stop_propagation();

                if let Some(last) =
                    edge_selectable_index(self.filtered_indices.len(), true, |_| true)
                {
                    self.set_highlight(last, cx);
                }
            }
            Some(MenuNavAction::Confirm) if !search_focused => {
                cx.stop_propagation();
                self.confirm_highlighted_model(Some(window), cx);
            }
            Some(MenuNavAction::Dismiss) if !search_focused => {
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
        let theme = cx.theme();

        let base_pill = h_stack(6.0)
            .id("composer-model-select")
            .debug_selector(|| "composer-model-select".to_string())
            .h(px(28.0))
            .max_w(px(288.0))
            .px(px(9.0))
            .rounded_full()
            .text_size(px(12.0));

        if model_opt.is_none() && self.extras.is_empty() {
            let Some(placeholder) = raw_model_opt else {
                return div().into_any_element();
            };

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

            let mut pill = base_pill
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

            pill = pill.child(div().min_w_0().truncate().child(label));

            if !is_refreshing {
                pill = pill.child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(12.0))
                        .color(theme.fg_muted),
                );
            }

            return pill.into_any_element();
        }

        let (mounted, open) = self
            .dropdown
            .current()
            .map_or((false, false), |(_, is_open)| (true, is_open));

        let primary_label = if let Some(model) = model_opt {
            SharedString::from(selected_option_label(model))
        } else {
            self.extras
                .first()
                .map(selected_option_label)
                .filter(|s| !s.is_empty())
                .map(SharedString::from)
                .unwrap_or_else(|| tr!(cx, "composer.options"))
        };

        let secondary: Vec<String> = self
            .extras
            .iter()
            .filter_map(summarize_extra_option)
            .collect();

        let hover_bg = theme.bg_control;

        let mut trigger = base_pill
            .bg(if open {
                theme.bg_control
            } else {
                Hsla::transparent_black()
            })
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
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(primary_label),
        );

        if model_opt.is_some() && !secondary.is_empty() {
            trigger = trigger.child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.fg_muted)
                    .child(secondary.join(" · ")),
            );
        }

        trigger = trigger.child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );

        if !open {
            let entity = cx.entity().clone();
            trigger = trigger.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                entity.update(cx, |this, cx| this.set_open(true, Some(window), cx));
            });
        }

        let mut root = v_flex().items_end().child(trigger);

        if !mounted {
            return root.into_any_element();
        }

        let on_dismiss = open.then(|| {
            let entity = cx.entity().clone();
            Rc::new(move |_: &mut Window, cx: &mut App| {
                entity.update(cx, |this, cx| this.set_open(false, None, cx));
            }) as Rc<dyn Fn(&mut Window, &mut App)>
        });

        let mut menu = transient_popover_surface(theme, open, false, on_dismiss)
            .flex()
            .flex_col()
            .debug_selector(|| "composer-model-popover".to_string())
            .track_focus(&self.popover_focus)
            .w(px(344.0))
            .overflow_hidden();

        if open {
            menu = menu.on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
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
            let clamped_highlight = self.highlight_index.min(filtered_len.saturating_sub(1));

            let has_favorites = !is_searching
                && self
                    .filtered_indices
                    .iter()
                    .any(|&i| model.options[i].is_favorite == Some(true));

            let mut list = ScrollArea::keyed("composer-model-list")
                .gap(px(2.0))
                .max_h(px(240.0))
                .p(px(4.0));

            if filtered_len == 0 {
                list = list.child(
                    div()
                        .debug_selector(|| "composer-model-search-empty".to_string())
                        .pad_xy(10.0, 14.0)
                        .text_center()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "composer.model_search_empty")),
                );
            } else {
                let mut seen_non_fav = false;
                let row_hover_bg = theme.bg_control_hover;

                if has_favorites {
                    list = list.child(group_heading(
                        tr!(cx, "composer.favorites_group").to_uppercase(),
                        4.0,
                        theme,
                    ));
                }

                for (idx, &opt_idx) in self.filtered_indices.iter().enumerate() {
                    let choice = &model.options[opt_idx];

                    if has_favorites && choice.is_favorite != Some(true) && !seen_non_fav {
                        seen_non_fav = true;
                        list = list.child(group_heading(
                            tr!(cx, "composer.all_models_group").to_uppercase(),
                            8.0,
                            theme,
                        ));
                    }

                    let is_selected = choice.value == model.current_value;

                    let mut title_row = h_stack(6.0).min_w_0().child(
                        trunc_text(
                            12.5,
                            if is_selected {
                                theme.accent
                            } else {
                                theme.fg_primary
                            },
                            choice.name.clone(),
                        )
                        .font_weight(if is_selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        }),
                    );

                    if choice.is_custom == Some(true) {
                        title_row = title_row.child(
                            div()
                                .flex_shrink_0()
                                .pad_xy(4.0, 1.0)
                                .rounded(px(4.0))
                                .bg(theme.accent_soft)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.accent)
                                .child(tr!(cx, "composer.custom_badge")),
                        );
                    }

                    let mut col = v_stack(2.0).flex_min_w_0().child(title_row);

                    if let Some(desc) = choice
                        .description
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let desc_val = choice.value.clone();

                        col = col.child(
                            trunc_text(11.0, theme.fg_muted, desc.to_string())
                                .debug_selector(move || format!("composer-model-desc:{desc_val}")),
                        );
                    }

                    let debug_val = choice.value.clone();

                    let mut item = h_between()
                        .id(("composer-model-opt", idx))
                        .debug_selector(move || format!("composer-model-opt:{debug_val}"))
                        .gap(px(8.0))
                        .w_full()
                        .pad_xy(10.0, 6.0)
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .child(col);

                    item = if idx == clamped_highlight {
                        item.bg(theme.bg_control_hover)
                    } else if is_selected {
                        item.bg(theme.bg_control)
                    } else {
                        item.hover(move |s| s.bg(row_hover_bg))
                    };

                    if is_selected {
                        item = item.child(
                            h_stack(0.0)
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
                        let entity_hover = cx.entity().clone();
                        let entity_sel = cx.entity().clone();
                        let config_id = model.id.clone();
                        let next_value = choice.value.clone();

                        item = item
                            .on_hover(move |hovered, _, cx| {
                                if *hovered {
                                    entity_hover.update(cx, |this, cx| this.set_highlight(idx, cx));
                                }
                            })
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                cx.stop_propagation();

                                entity_sel.update(cx, |this, cx| {
                                    this.select_model_option(
                                        config_id.clone(),
                                        next_value.clone(),
                                        is_selected,
                                        Some(window),
                                        cx,
                                    );
                                });
                            });
                    }

                    list = list.child(item);
                }
            }

            menu = menu.child(list);
        }

        if !self.extras.is_empty() {
            let mut footer = v_stack(8.0)
                .debug_selector(|| "composer-model-options-footer".to_string())
                .p(px(10.0));

            if model_opt.is_some() {
                footer = footer
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_frame.opacity(0.55));
            }

            for extra in &self.extras {
                let entity = cx.entity().clone();
                let config_id = extra.id.clone();

                let emit_option = move |value: String, cx: &mut App| {
                    entity.update(cx, |_, cx| {
                        cx.emit(ModelOptionsPickerEvent::SetConfigOption {
                            config_id: config_id.clone(),
                            value,
                        });
                    });
                };

                let (wrap, control): (bool, AnyElement) = match extra.option_type {
                    ChatConfigOptionType::Boolean => (
                        false,
                        ToggleSwitch::new(
                            SharedString::from(format!("composer-extra-bool-{}", extra.id)),
                            extra.current_value.eq_ignore_ascii_case("true"),
                        )
                        .on_toggle(move |next, _, cx| {
                            emit_option(if *next { "true" } else { "false" }.to_string(), cx);
                        })
                        .into_any_element(),
                    ),
                    ChatConfigOptionType::Select => {
                        if extra.options.is_empty() {
                            continue;
                        }

                        let selected_idx = extra
                            .options
                            .iter()
                            .position(|e| e.value == extra.current_value)
                            .unwrap_or(0);

                        let segments: Vec<SegmentOption> = extra
                            .options
                            .iter()
                            .map(|c| {
                                let seg = SegmentOption::text(c.name.clone());

                                match c.description.as_deref().filter(|d| !d.trim().is_empty()) {
                                    Some(d) => seg.tooltip(d.to_string()),
                                    None => seg,
                                }
                            })
                            .collect();

                        let values: Vec<String> =
                            extra.options.iter().map(|c| c.value.clone()).collect();

                        let mut seg = SegmentedControl::new(
                            SharedString::from(format!("composer-extra-{}", extra.id)),
                            segments,
                            selected_idx,
                        )
                        .compact(true);

                        if open {
                            seg = seg.on_select(move |idx, _, cx| {
                                if *idx != selected_idx
                                    && let Some(value) = values.get(*idx).cloned()
                                {
                                    emit_option(value, cx);
                                }
                            });
                        }

                        let group_id = extra.id.clone();

                        (
                            true,
                            div()
                                .debug_selector(move || format!("composer-effort-group:{group_id}"))
                                .child(seg)
                                .into_any_element(),
                        )
                    }
                };

                let mut row = h_between_gap(8.0)
                    .child(
                        text_el(12.0, theme.fg_muted, extra.name.clone())
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(control);

                if wrap {
                    row = row.flex_wrap();
                }

                footer = footer.child(row);
            }

            menu = menu.child(footer);
        }

        root = root.child(anchored_overlay(
            ElementId::from("composer-model-sheet"),
            OverlayPlacement::Relative {
                anchor: Anchor::BottomRight,
                offset: point(px(0.0), px(-34.0)),
            },
            open,
            OVERLAY_PRIORITY_SELECT,
            px(8.0),
            menu,
        ));

        root.into_any_element()
    }
}

fn group_heading(label: String, top_pad: f32, theme: &Theme) -> AnyElement {
    div()
        .px(px(10.0))
        .pt(px(top_pad))
        .pb(px(2.0))
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.fg_muted)
        .child(label)
        .into_any_element()
}

pub fn selected_option_label(opt: &ChatConfigOption) -> String {
    opt.options
        .iter()
        .find(|entry| entry.value == opt.current_value)
        .map(|entry| entry.name.clone())
        .unwrap_or_else(|| opt.current_value.clone())
}

pub fn summarize_extra_option(opt: &ChatConfigOption) -> Option<String> {
    if let Some(pres) = opt.presentation {
        if !pres.show_in_summary_pill {
            return None;
        }
        if pres.hide_summary_when_default && opt.current_value.eq_ignore_ascii_case("default") {
            return None;
        }
    }

    match opt.option_type {
        ChatConfigOptionType::Boolean => opt
            .current_value
            .eq_ignore_ascii_case("true")
            .then(|| opt.name.clone()),
        ChatConfigOptionType::Select => {
            let label = selected_option_label(opt);
            (!label.trim().is_empty()).then_some(label)
        }
    }
}

fn query_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect()
}

fn filter_indexed_model_options(indexed: &[IndexedModelOption], query: &str) -> Vec<usize> {
    let terms = query_terms(query);

    if terms.is_empty() {
        return (0..indexed.len()).collect();
    }

    indexed
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| item.matches_terms(&terms).then_some(idx))
        .collect()
}

pub fn filter_model_options<'a>(
    options: &'a [ConfigSelectOption],
    query: &str,
) -> Vec<&'a ConfigSelectOption> {
    let terms = query_terms(query);

    if terms.is_empty() {
        return options.iter().collect();
    }

    options
        .iter()
        .filter(|choice| IndexedModelOption::from_choice(choice).matches_terms(&terms))
        .collect()
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{
        ChatConfigOption, ChatConfigOptionCategory, ChatConfigOptionType, ConfigOptionPresentation,
        ConfigSelectOption,
    };

    use super::{
        IndexedModelOption, filter_indexed_model_options, filter_model_options,
        summarize_extra_option,
    };

    fn make_bool_option(
        id: &str,
        name: &str,
        enabled: bool,
        presentation: Option<ConfigOptionPresentation>,
    ) -> ChatConfigOption {
        ChatConfigOption {
            id: id.to_string(),
            name: name.to_string(),
            option_category: ChatConfigOptionCategory::Other,
            category: None,
            description: None,
            option_type: ChatConfigOptionType::Boolean,
            current_value: if enabled { "true" } else { "false" }.to_string(),
            options: Vec::new(),
            presentation,
        }
    }

    #[test]
    fn summarize_extra_option_follows_presentation_metadata_for_arbitrary_ids() {
        let hidden_bool = make_bool_option(
            "custom_bool",
            "Custom Flag",
            true,
            Some(ConfigOptionPresentation {
                show_in_summary_pill: false,
                hide_summary_when_default: false,
            }),
        );
        assert_eq!(summarize_extra_option(&hidden_bool), None);

        let shown_bool = make_bool_option(
            "custom_bool",
            "Custom Flag",
            true,
            Some(ConfigOptionPresentation {
                show_in_summary_pill: true,
                hide_summary_when_default: false,
            }),
        );

        assert_eq!(
            summarize_extra_option(&shown_bool).as_deref(),
            Some("Custom Flag")
        );

        let mut tier_select = ChatConfigOption::select(
            "custom_tier",
            "Tier",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("fast", "Fast"),
            ],
        );

        tier_select.presentation = Some(ConfigOptionPresentation {
            show_in_summary_pill: true,
            hide_summary_when_default: true,
        });
        assert_eq!(summarize_extra_option(&tier_select), None);

        tier_select.current_value = "fast".to_string();
        assert_eq!(
            summarize_extra_option(&tier_select).as_deref(),
            Some("Fast")
        );
    }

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
            .map(IndexedModelOption::from_choice)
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
