//! Scope selector and multi-section filter popover menus for `QuickSearchDialog`.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, Context, FontWeight, InteractiveElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use nmd_app_core::quick_search::QuickSearchWorkspaceFilter;
use nmd_i18n::tr;
use nmd_storage::records::GlobalSearchScope;
use nmd_ui::{
    ActiveTheme, Button, Checkbox, ContextMenuItem, Divider, Icon, IconName,
    OVERLAY_PRIORITY_DIALOG_SELECT, PopoverMenu, ScrollArea, StyledExt, UiSize, center_box,
    h_between_gap, h_stack, text_el, tooltip_text, trunc_text, v_stack,
};

use crate::views::quick_search_dialog::QuickSearchDialog;

impl QuickSearchDialog {
    pub(super) fn render_scope_menu(&self, cx: &mut Context<Self>) -> PopoverMenu {
        let theme = cx.theme();
        let current_scope = self.state.scope;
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
            .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
            .trigger_with_open(move |open, _window, _cx| {
                h_stack(5.0)
                    .id("quick-search-scope-trigger")
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded_full()
                    .bg(if open { bg_hover } else { bg_control })
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_hover))
                    .child(
                        text_el(12.5, fg_primary, scope_label.clone())
                            .font_weight(FontWeight::MEDIUM),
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

    pub(super) fn render_filter_menu(&self, cx: &mut Context<Self>) -> PopoverMenu {
        let theme = cx.theme();
        let has_filters = self.state.has_active_filters();
        let entity = cx.entity().downgrade();
        let store_ref = self.store.clone();

        let workspace_filter = self.state.workspace_filter.clone();
        let include_closed = self.state.include_closed;
        let include_archived = self.state.include_archived;
        let titles_only = self.state.titles_only;
        let include_tool_outputs = self.state.include_tool_outputs;

        let hover_bg = theme.bg_control_hover;
        let active_bg = theme.accent_soft;
        let fg_muted = theme.fg_muted;
        let accent = theme.accent;
        let filter_tooltip = tr!(cx, "search.filter_tooltip");

        PopoverMenu::new("quick-search-filter-menu")
            .attach(Anchor::BottomRight)
            .anchor(Anchor::TopRight)
            .min_width(px(260.0))
            .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
            .trigger_with_open(move |open, _window, _cx| {
                center_box()
                    .id("quick-search-filter-trigger")
                    .relative()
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

                let mut panel = v_stack(10.0)
                    .w(px(268.0))
                    .p(px(12.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

                let mut ws_section = v_stack(4.0).child(
                    text_el(11.0, theme.fg_muted, tr!(cx, "search.filter_workspace"))
                        .font_weight(FontWeight::SEMIBOLD),
                );

                let ws_options = {
                    let mut opts = vec![(
                        QuickSearchWorkspaceFilter::All,
                        tr!(cx, "search.filter_all_workspaces"),
                    )];

                    if let Some(current_name) = &active_workspace_name {
                        opts.push((
                            QuickSearchWorkspaceFilter::Current,
                            SharedString::from(format!(
                                "{} ({current_name})",
                                tr!(cx, "search.filter_current_workspace")
                            )),
                        ));
                    }

                    if workspaces.len() > 1 {
                        for ws in &workspaces {
                            opts.push((
                                QuickSearchWorkspaceFilter::Specific(ws.id.clone()),
                                SharedString::from(ws.name.clone()),
                            ));
                        }
                    }

                    opts
                };

                let mut ws_list = ScrollArea::bounded("quick-search-filter-ws-scroll", px(132.0))
                    .debug_selector(|| "quick-search-filter-ws-scroll".to_string())
                    .gap(px(2.0));
                let row_hover = theme.bg_control_hover;
                let row_active = theme.bg_control;

                for (idx, (opt, label)) in ws_options.into_iter().enumerate() {
                    let is_selected = opt == workspace_filter;
                    let entity_ws = entity.clone();

                    ws_list = ws_list.child(
                        h_between_gap(6.0)
                            .id(("quick-search-filter-ws", idx))
                            .pad_xy(8.0, 5.0)
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .when(is_selected, |el| el.bg(row_active))
                            .hover(move |s| s.bg(row_hover))
                            .on_click(move |_ev, _window, cx| {
                                let next = opt.clone();

                                let _ = entity_ws.update(cx, |this, cx| {
                                    if this.state.set_workspace_filter(next) {
                                        this.dispatch_async_search(cx);
                                        cx.notify();
                                    }
                                });
                            })
                            .child(trunc_text(
                                12.0,
                                if is_selected {
                                    theme.fg_primary
                                } else {
                                    theme.fg_secondary
                                },
                                label,
                            ))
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
                panel = panel.child(Divider::horizontal());

                let entity_closed = entity.clone();
                let entity_archived = entity.clone();

                let status_section = v_stack(6.0)
                    .child(
                        text_el(11.0, theme.fg_muted, tr!(cx, "search.filter_status"))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Checkbox::new("quick-search-filter-closed", include_closed)
                            .label(tr!(cx, "search.filter_include_closed"))
                            .on_toggle(move |&checked, _window, cx| {
                                let _ = entity_closed.update(cx, |this, cx| {
                                    this.state.include_closed = checked;
                                    this.state.selected_index = 0;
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
                                    this.state.include_archived = checked;
                                    this.state.selected_index = 0;
                                    this.dispatch_async_search(cx);
                                    cx.notify();
                                });
                            }),
                    );
                panel = panel.child(status_section);
                panel = panel.child(Divider::horizontal());

                let entity_titles = entity.clone();
                let entity_tools = entity.clone();

                let options_section = v_stack(6.0)
                    .child(
                        text_el(11.0, theme.fg_muted, tr!(cx, "search.filter_options"))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Checkbox::new("quick-search-filter-titles-only", titles_only)
                            .label(tr!(cx, "search.filter_titles_only"))
                            .on_toggle(move |&checked, _window, cx| {
                                let _ = entity_titles.update(cx, |this, cx| {
                                    this.state.titles_only = checked;
                                    this.state.selected_index = 0;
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
                                    this.state.include_tool_outputs = checked;
                                    this.state.selected_index = 0;
                                    this.dispatch_async_search(cx);
                                    cx.notify();
                                });
                            }),
                    );
                panel = panel.child(options_section);

                if has_filters {
                    let entity_reset = entity.clone();

                    panel = panel.child(Divider::horizontal()).child(
                        div().flex().justify_end().child(
                            Button::new(
                                "quick-search-filter-reset",
                                tr!(cx, "search.filter_reset"),
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_ev, _window, cx| {
                                let _ = entity_reset.update(cx, |this, cx| {
                                    this.reset_filters(cx);
                                });
                            }),
                        ),
                    );
                }

                panel
            })
    }
}
