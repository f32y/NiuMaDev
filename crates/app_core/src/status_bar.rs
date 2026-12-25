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

#[cfg(test)]
mod tests {
    use nmd_storage::preferences::create_default_status_bar_items;

    use super::*;

    #[test]
    fn status_bar_drop_reorders_within_active_lane_forward_and_backward() {
        let initial = create_default_status_bar_items();

        // Move GitBranch (index 0) after CacheHitRate (insert_index 3 -> final index 2).
        let moved_forward = apply_status_bar_drop(
            &initial,
            StatusBarItemId::GitBranch,
            StatusBarLane::Active,
            3,
        );
        let (avail, active) = partition_status_bar_items(&moved_forward);

        assert!(avail.is_empty());
        assert_eq!(
            active,
            vec![
                StatusBarItemId::Ttft,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::GitBranch,
                StatusBarItemId::TokensPerSec,
            ]
        );

        // Move TokensPerSec (index 3) before CacheHitRate (insert_index 1).
        let moved_back = apply_status_bar_drop(
            &moved_forward,
            StatusBarItemId::TokensPerSec,
            StatusBarLane::Active,
            1,
        );
        let (_, active_back) = partition_status_bar_items(&moved_back);

        assert_eq!(
            active_back,
            vec![
                StatusBarItemId::Ttft,
                StatusBarItemId::TokensPerSec,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::GitBranch,
            ]
        );
    }

    #[test]
    fn status_bar_drop_moves_between_lanes_and_handles_all_hidden() {
        let initial = create_default_status_bar_items();
        let hidden_one =
            apply_status_bar_drop(&initial, StatusBarItemId::Ttft, StatusBarLane::Available, 0);
        let (avail, active) = partition_status_bar_items(&hidden_one);

        assert_eq!(avail, vec![StatusBarItemId::Ttft]);
        assert_eq!(
            active,
            vec![
                StatusBarItemId::GitBranch,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::TokensPerSec,
            ]
        );

        // Re-enable Ttft at the end of Active lane.
        let restored = apply_status_bar_drop(
            &hidden_one,
            StatusBarItemId::Ttft,
            StatusBarLane::Active,
            usize::MAX,
        );
        let (avail, active) = partition_status_bar_items(&restored);

        assert!(avail.is_empty());
        assert_eq!(
            active,
            vec![
                StatusBarItemId::GitBranch,
                StatusBarItemId::CacheHitRate,
                StatusBarItemId::TokensPerSec,
                StatusBarItemId::Ttft,
            ]
        );

        // Hide all items; normalize_status_bar_items must retain every item as hidden.
        let mut all_hidden = initial;

        for id in [
            StatusBarItemId::GitBranch,
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ] {
            all_hidden =
                apply_status_bar_drop(&all_hidden, id, StatusBarLane::Available, usize::MAX);
        }

        let (avail, active) = partition_status_bar_items(&all_hidden);
        assert!(active.is_empty());
        assert_eq!(avail.len(), 4);

        // Reorder within Available lane.
        let reordered_avail = apply_status_bar_drop(
            &all_hidden,
            StatusBarItemId::TokensPerSec,
            StatusBarLane::Available,
            0,
        );
        let (avail_after, active_after) = partition_status_bar_items(&reordered_avail);
        assert!(active_after.is_empty());
        assert_eq!(avail_after[0], StatusBarItemId::TokensPerSec);
    }

    #[test]
    fn status_bar_drop_identifies_noop_positions() {
        assert!(is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Active,
                insert_index: 1,
            }
        ));
        assert!(is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Active,
                insert_index: 2,
            }
        ));
        assert!(!is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Active,
                insert_index: 3,
            }
        ));
        assert!(!is_noop_status_bar_drop(
            StatusBarLane::Active,
            1,
            StatusBarDropTarget {
                lane: StatusBarLane::Available,
                insert_index: 1,
            }
        ));
    }
}
