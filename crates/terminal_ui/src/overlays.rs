use gpui::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, Point, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_ui::{ActiveTheme, ContextMenu, ContextMenuItem, FindBar, Icon, IconName, TextInputView};

use crate::config::TerminalActionLabels;
use crate::pane::TerminalPane;
use crate::viewport::BlockChrome;

/// Action triggered from the active command-block floating pill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockPillAction {
    CopyCommand,
    CopyOutput,
    Rerun,
    CustomAction(SharedString),
}

/// Renders the quick-action pill anchored to the top-right of the clicked frozen command block.
/// Every button stops mouse propagation without focusing itself so terminal keyboard focus stays intact.
pub fn render_block_action_pill(
    chrome: &BlockChrome,
    pane_top: f32,
    has_command: bool,
    labels: &TerminalActionLabels,
    cx: &mut Context<TerminalPane>,
) -> Option<AnyElement> {
    let block_id = chrome.block_id?;
    let t = cx.theme();

    let (hover_bg, fg, icon_fg, border_strong, bg_popover, shadow_popover) = (
        t.bg_control,
        t.fg_primary,
        t.fg_muted,
        t.border_strong,
        t.bg_popover,
        t.shadow_popover.clone(),
    );

    let mut pill = div()
        .id(("terminal-block-pill", block_id as usize))
        .absolute()
        .top(px((chrome.top - pane_top + 24.0).max(8.0)))
        .right(px(14.0))
        .flex()
        .items_center()
        .gap(px(2.0))
        .px(px(4.0))
        .py(px(3.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(border_strong)
        .bg(bg_popover)
        .shadow(shadow_popover)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    for (id, icon, label, action) in block_action_specs(has_command, labels) {
        pill = pill.child(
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _window, cx| {
                    cx.stop_propagation();
                    this.handle_block_pill_action(block_id, action.clone(), cx);
                }))
                .child(Icon::new(icon).size(px(12.0)).color(icon_fg))
                .child(label),
        );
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
        labels.custom_action.as_ref().map(|a| {
            (
                "block-custom-action",
                IconName::Sparkles,
                a.label.clone(),
                BlockPillAction::CustomAction(a.id.clone()),
            )
        }),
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

    FindBar::new("terminal-find-bar", input.clone())
        .counter_text(counter_text)
        .case_sensitive(case_sensitive)
        .match_case_tooltip(labels.match_case.clone())
        .on_toggle_case(cx.listener(|this, _, _, cx| this.toggle_find_case(cx)))
        .on_prev(cx.listener(|this, _, _, cx| this.find_prev(cx)))
        .on_next(cx.listener(|this, _, _, cx| this.find_next(cx)))
        .on_close(cx.listener(|this, _, window, cx| this.close_find(window, cx)))
        .into_any_element()
}

fn pane_menu_item(
    pane: &Entity<TerminalPane>,
    label: SharedString,
    icon: Option<IconName>,
    on_click: impl Fn(&mut TerminalPane, &mut Window, &mut Context<TerminalPane>) + 'static,
) -> ContextMenuItem {
    let target = pane.clone();

    let item = ContextMenuItem::action(label, move |window, cx| {
        target.update(cx, |this, cx| on_click(this, window, cx));
    });

    match icon {
        Some(icon) => item.with_icon(icon),
        None => item,
    }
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
    let mut items = vec![
        pane_menu_item(
            &pane,
            labels.copy.clone(),
            Some(IconName::Copy),
            |this, _, cx| {
                this.copy_selection_or_screen(cx);
            },
        ),
        pane_menu_item(
            &pane,
            labels.paste.clone(),
            Some(IconName::FileText),
            |this, _, cx| this.paste_from_clipboard(cx),
        ),
        pane_menu_item(&pane, labels.select_all.clone(), None, |this, _, cx| {
            this.select_all(cx);
        }),
        pane_menu_item(
            &pane,
            labels.find.clone(),
            Some(IconName::Search),
            |this, window, cx| this.open_find(window, cx),
        ),
        pane_menu_item(
            &pane,
            labels.clear.clone(),
            Some(IconName::Trash),
            |this, _, cx| this.clear_terminal(cx),
        ),
    ];

    if let Some(bid) = block_id {
        items.push(ContextMenuItem::Separator);

        for (_id, icon, label, action) in block_action_specs(block_has_command, labels) {
            items.push(pane_menu_item(
                &pane,
                label,
                Some(icon),
                move |this, _, cx| {
                    this.handle_block_pill_action(bid, action.clone(), cx);
                },
            ));
        }
    } else if has_selection && let Some(custom_action) = labels.custom_action.as_ref() {
        items.push(ContextMenuItem::Separator);
        let action_id = custom_action.id.clone();

        items.push(pane_menu_item(
            &pane,
            custom_action.label.clone(),
            Some(IconName::Sparkles),
            move |this, _, cx| this.trigger_custom_action_from_selection(action_id.clone(), cx),
        ));
    }

    ContextMenu::new("terminal-context-menu", position, items)
        .transition_key(transition_key)
        .on_dismiss(move |_window, cx| {
            pane.update(cx, |this, cx| this.dismiss_context_menu(cx));
        })
        .into_any_element()
}
