use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use nmd_ui::{
    ActiveTheme, ContextMenu, ContextMenuItem, Icon, IconName, TextInputView, tooltip_text,
};

use crate::block_list::BlockChrome;
use crate::config::TerminalActionLabels;
use crate::pane::TerminalPane;

/// Action triggered from the hovered command-block floating pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockPillAction {
    CopyCommand,
    CopyOutput,
    Rerun,
    AskAgent,
}

/// Renders the hover action pill anchored to the top-right of the hovered frozen command block.
/// Every button stops mouse propagation without focusing itself so terminal keyboard focus stays intact.
pub fn render_block_action_pill(
    chrome: &BlockChrome,
    pane_top: f32,
    has_command: bool,
    labels: &TerminalActionLabels,
    cx: &mut Context<TerminalPane>,
) -> Option<AnyElement> {
    let block_id = chrome.block_id?;
    let ui_theme = cx.theme().clone();
    let pill_top = (chrome.top - pane_top + 24.0).max(8.0);

    let make_button = |id: &'static str,
                       icon: IconName,
                       label: SharedString,
                       action: BlockPillAction,
                       cx: &mut Context<TerminalPane>| {
        let hover_bg = ui_theme.bg_control;
        let fg = ui_theme.fg_primary;
        let icon_fg = ui_theme.fg_muted;

        div()
            .id((id, block_id as usize))
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .py(px(3.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .text_size(px(11.0))
            .text_color(fg)
            .hover(move |style| style.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.handle_block_pill_action(block_id, action, window, cx);
            }))
            .child(Icon::new(icon).size(px(12.0)).color(icon_fg))
            .child(label)
    };

    let mut pill = div()
        .id(("terminal-block-pill", block_id as usize))
        .absolute()
        .top(px(pill_top))
        .right(px(14.0))
        .flex()
        .items_center()
        .gap(px(2.0))
        .px(px(4.0))
        .py(px(3.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(ui_theme.border_strong)
        .bg(ui_theme.bg_popover)
        .shadow(ui_theme.shadow_popover.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        });

    for (id, icon, label, action) in block_action_specs(has_command, labels) {
        pill = pill.child(make_button(id, icon, label, action, cx));
    }

    Some(pill.into_any_element())
}

fn block_action_specs(
    has_command: bool,
    labels: &TerminalActionLabels,
) -> impl Iterator<Item = (&'static str, IconName, SharedString, BlockPillAction)> {
    [
        has_command.then(|| {
            (
                "block-copy-cmd",
                IconName::Copy,
                labels.copy_command.clone(),
                BlockPillAction::CopyCommand,
            )
        }),
        Some((
            "block-copy-out",
            IconName::FileText,
            labels.copy_output.clone(),
            BlockPillAction::CopyOutput,
        )),
        has_command.then(|| {
            (
                "block-rerun",
                IconName::RotateCcw,
                labels.rerun.clone(),
                BlockPillAction::Rerun,
            )
        }),
        Some((
            "block-ask-agent",
            IconName::Sparkles,
            labels.ask_agent.clone(),
            BlockPillAction::AskAgent,
        )),
    ]
    .into_iter()
    .flatten()
}

/// Renders the floating terminal find bar in the top-right corner.
pub fn render_find_bar(
    input: &Entity<TextInputView>,
    query_empty: bool,
    match_count: usize,
    active_index: Option<usize>,
    case_sensitive: bool,
    labels: &TerminalActionLabels,
    cx: &mut Context<TerminalPane>,
) -> AnyElement {
    let ui_theme = cx.theme().clone();
    let hover_bg = ui_theme.bg_control;
    let active_bg = ui_theme.accent_soft;
    let active_fg = ui_theme.accent;
    let muted = ui_theme.fg_muted;

    let counter_text = if query_empty {
        SharedString::new_static("")
    } else if match_count == 0 {
        labels.find_no_results.clone()
    } else {
        SharedString::from(format!(
            "{} / {}",
            active_index.map_or(1, |idx| idx + 1),
            match_count
        ))
    };

    let case_btn = div()
        .id("terminal-find-case")
        .flex()
        .items_center()
        .justify_center()
        .px(px(6.0))
        .h(px(24.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if case_sensitive { active_fg } else { muted })
        .when(case_sensitive, |el| el.bg(active_bg))
        .hover(move |s| s.bg(hover_bg))
        .tooltip(tooltip_text(labels.match_case.clone()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, window, cx| {
            cx.stop_propagation();
            this.toggle_find_case(window, cx);
        }))
        .child("Aa");

    let prev_btn = div()
        .id("terminal-find-prev")
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, window, cx| {
            cx.stop_propagation();
            this.find_prev(window, cx);
        }))
        .child(Icon::new(IconName::ChevronUp).size(px(14.0)).color(muted));

    let next_btn = div()
        .id("terminal-find-next")
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, window, cx| {
            cx.stop_propagation();
            this.find_next(window, cx);
        }))
        .child(Icon::new(IconName::ChevronDown).size(px(14.0)).color(muted));

    let close_btn = div()
        .id("terminal-find-close")
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, window, cx| {
            cx.stop_propagation();
            this.close_find(window, cx);
        }))
        .child(Icon::new(IconName::X).size(px(13.0)).color(muted));

    div()
        .id("terminal-find-bar")
        .absolute()
        .top(px(10.0))
        .right(px(14.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(ui_theme.border_strong)
        .bg(ui_theme.bg_popover)
        .shadow(ui_theme.shadow_popover.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(div().w(px(196.0)).child(input.clone()))
        .when(!counter_text.is_empty(), |el| {
            el.child(
                div()
                    .px(px(4.0))
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(counter_text),
            )
        })
        .child(case_btn)
        .child(prev_btn)
        .child(next_btn)
        .child(close_btn)
        .into_any_element()
}

/// Renders the terminal right-click context menu via `nmd_ui::ContextMenu`.
#[allow(clippy::too_many_arguments)]
pub fn render_terminal_context_menu(
    position: Point<Pixels>,
    transition_key: u64,
    has_selection: bool,
    block_id: Option<u64>,
    block_has_command: bool,
    labels: &TerminalActionLabels,
    pane: Entity<TerminalPane>,
) -> AnyElement {
    let mut items = Vec::new();

    let copy_pane = pane.clone();

    items.push(
        ContextMenuItem::action(labels.copy.clone(), move |_window, cx| {
            copy_pane.update(cx, |this, cx| {
                this.copy_selection_or_screen(cx);
            });
        })
        .with_icon(IconName::Copy),
    );

    let paste_pane = pane.clone();

    items.push(
        ContextMenuItem::action(labels.paste.clone(), move |_window, cx| {
            paste_pane.update(cx, |this, cx| {
                this.paste_from_clipboard(cx);
            });
        })
        .with_icon(IconName::FileText),
    );

    let select_pane = pane.clone();

    items.push(ContextMenuItem::action(
        labels.select_all.clone(),
        move |_window, cx| {
            select_pane.update(cx, |this, cx| {
                this.select_all(cx);
            });
        },
    ));

    let find_pane = pane.clone();

    items.push(
        ContextMenuItem::action(labels.find.clone(), move |window, cx| {
            find_pane.update(cx, |this, cx| {
                this.open_find(window, cx);
            });
        })
        .with_icon(IconName::Search),
    );

    let clear_pane = pane.clone();

    items.push(
        ContextMenuItem::action(labels.clear.clone(), move |_window, cx| {
            clear_pane.update(cx, |this, cx| {
                this.clear_terminal(cx);
            });
        })
        .with_icon(IconName::Trash),
    );

    if let Some(bid) = block_id {
        items.push(ContextMenuItem::Separator);

        for (_id, icon, label, action) in block_action_specs(block_has_command, labels) {
            let action_pane = pane.clone();

            items.push(
                ContextMenuItem::action(label, move |window, cx| {
                    action_pane.update(cx, |this, cx| {
                        this.handle_block_pill_action(bid, action, window, cx);
                    });
                })
                .with_icon(icon),
            );
        }
    } else if has_selection {
        items.push(ContextMenuItem::Separator);

        let ask_sel_pane = pane.clone();

        items.push(
            ContextMenuItem::action(labels.ask_agent.clone(), move |_window, cx| {
                ask_sel_pane.update(cx, |this, cx| {
                    this.ask_agent_from_selection(cx);
                });
            })
            .with_icon(IconName::Sparkles),
        );
    }

    let dismiss_pane = pane;

    ContextMenu::new("terminal-context-menu", position, items)
        .transition_key(transition_key)
        .on_dismiss(move |_window, cx| {
            dismiss_pane.update(cx, |this, cx| {
                this.dismiss_context_menu(cx);
            });
        })
        .into_any_element()
}
