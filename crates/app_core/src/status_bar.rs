//! Pure status bar item lane partitioning and drag-and-drop reordering helpers.

use nmd_storage::preferences::{StatusBarItemConfig, StatusBarItemId, normalize_status_bar_items};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusBarLane {
    Available,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusBarDropTarget {
    pub lane: StatusBarLane,
    pub insert_index: usize,
}

pub fn partition_status_bar_items(
    raw: &[StatusBarItemConfig],
) -> (Vec<StatusBarItemId>, Vec<StatusBarItemId>) {
    let normalized = normalize_status_bar_items(raw);
    let mut available = Vec::with_capacity(normalized.len());
    let mut active = Vec::with_capacity(normalized.len());

    for item in normalized {
        if item.visible {
            active.push(item.id);
        } else {
            available.push(item.id);
        }
    }

    (available, active)
}

pub fn is_noop_status_bar_drop(
    source_lane: StatusBarLane,
    source_index: usize,
    target: StatusBarDropTarget,
) -> bool {
    source_lane == target.lane
        && (target.insert_index == source_index || target.insert_index == source_index + 1)
}

pub fn apply_status_bar_drop(
    raw: &[StatusBarItemConfig],
    dragged_id: StatusBarItemId,
    target_lane: StatusBarLane,
    insert_index: usize,
) -> Vec<StatusBarItemConfig> {
    let (mut available, mut active) = partition_status_bar_items(raw);

    let source = if let Some(idx) = active.iter().position(|&id| id == dragged_id) {
        active.remove(idx);
        Some((StatusBarLane::Active, idx))
    } else if let Some(idx) = available.iter().position(|&id| id == dragged_id) {
        available.remove(idx);
        Some((StatusBarLane::Available, idx))
    } else {
        None
    };

    let Some((source_lane, source_index)) = source else {
        return normalize_status_bar_items(raw);
    };

    let adjusted_index = if source_lane == target_lane && source_index < insert_index {
        insert_index.saturating_sub(1)
    } else {
        insert_index
    };

    let target_list = match target_lane {
        StatusBarLane::Available => &mut available,
        StatusBarLane::Active => &mut active,
    };

    let clamped = adjusted_index.min(target_list.len());
    target_list.insert(clamped, dragged_id);
    let mut next = Vec::with_capacity(active.len() + available.len());

    for id in active {
        next.push(StatusBarItemConfig { id, visible: true });
    }

    for id in available {
        next.push(StatusBarItemConfig { id, visible: false });
    }

    normalize_status_bar_items(&next)
}
