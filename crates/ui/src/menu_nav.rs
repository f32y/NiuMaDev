//! Keyboard navigation helpers shared by select dropdowns, pickers, and context menus.

use gpui::KeyDownEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuNavAction {
    Move(isize),
    First,
    Last,
    Confirm,
    Dismiss,
}

pub(crate) fn is_unmodified_enter(event: &KeyDownEvent) -> bool {
    let m = event.keystroke.modifiers;
    event.keystroke.key == "enter" && !m.shift && !m.control && !m.alt && !m.platform
}

pub fn parse_menu_nav_key(event: &KeyDownEvent) -> Option<MenuNavAction> {
    let m = event.keystroke.modifiers;

    if m.control || m.alt || m.platform {
        return None;
    }

    match event.keystroke.key.as_str() {
        "down" => Some(MenuNavAction::Move(1)),
        "up" => Some(MenuNavAction::Move(-1)),
        "home" => Some(MenuNavAction::First),
        "end" => Some(MenuNavAction::Last),
        "enter" if !m.shift => Some(MenuNavAction::Confirm),
        "escape" => Some(MenuNavAction::Dismiss),
        _ => None,
    }
}

pub fn step_selectable_index(
    len: usize,
    current: Option<usize>,
    delta: isize,
    is_selectable: impl Fn(usize) -> bool,
) -> Option<usize> {
    if len == 0 {
        return None;
    }

    let step = if delta >= 0 { 1isize } else { -1 };

    let mut cursor = match current {
        Some(cur) if cur < len => cur,
        _ if step > 0 => len - 1,
        _ => 0,
    };

    for _ in 0..delta.unsigned_abs().max(1) {
        cursor = (0..len).find_map(|_| {
            cursor = (cursor as isize + step).rem_euclid(len as isize) as usize;
            is_selectable(cursor).then_some(cursor)
        })?;
    }

    Some(cursor)
}

pub fn edge_selectable_index(
    len: usize,
    from_end: bool,
    is_selectable: impl Fn(usize) -> bool,
) -> Option<usize> {
    if from_end {
        (0..len).rev().find(|&i| is_selectable(i))
    } else {
        (0..len).find(|&i| is_selectable(i))
    }
}
