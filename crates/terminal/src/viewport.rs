//! Pure headless terminal viewport mode, live-row counting, bottom-slack positioning,
//! and hovered link geometry descriptors.

use nmd_protocol::terminal::TerminalPromptPosition;

use crate::{LinkTarget, PublishedFrame};

/// Active rendering mode of a terminal viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewportMode {
    #[default]
    ClassicGrid,
    BlockList,
}

/// Chooses between `BlockList` (primary screen with blocks enabled or frozen history)
/// and `ClassicGrid` (alternate screen or block mode disabled with no frozen blocks).
pub fn resolve_viewport_mode(
    alt_screen: bool,
    command_blocks: bool,
    frozen_block_count: usize,
) -> ViewportMode {
    if alt_screen {
        ViewportMode::ClassicGrid
    } else if command_blocks || frozen_block_count > 0 {
        ViewportMode::BlockList
    } else {
        ViewportMode::ClassicGrid
    }
}

/// Counts live rows in `frame` from row 0 through the last occupied or cursor row.
pub fn used_live_rows(frame: &PublishedFrame) -> usize {
    if frame.rows_data.is_empty() {
        return 1;
    }

    let cursor_row = if frame.cursor.in_viewport {
        (frame.cursor.row as usize).min(frame.rows_data.len() - 1)
    } else {
        0
    };

    let mut last_non_empty = cursor_row;

    for index in (cursor_row..frame.rows_data.len()).rev() {
        let has_content = frame.rows_data[index]
            .cells
            .iter()
            .any(|cell| !cell.text.is_empty() && cell.text.as_str() != " ");

        if has_content {
            last_non_empty = index;

            break;
        }
    }

    (last_non_empty + 1).min(frame.rows_data.len()).max(1)
}

/// Computes the vertical offset pushing sparse live rows to the bottom edge when
/// Warp bottom-anchored prompt positioning is active without scrollback overflow.
pub fn bottom_slack(
    prompt_position: TerminalPromptPosition,
    has_scrollback: bool,
    visible_rows: usize,
    used_rows: usize,
    cell_h: f32,
    viewport_h: f32,
) -> f32 {
    if prompt_position == TerminalPromptPosition::Top
        || has_scrollback
        || cell_h <= 0.0
        || viewport_h <= 0.0
    {
        return 0.0;
    }

    if used_rows >= visible_rows {
        return 0.0;
    }

    let content_h = used_rows.max(1) as f32 * cell_h;

    (viewport_h - content_h).max(0.0)
}

/// Resolved hovered link with row-absolute highlight spans in unified line coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoveredLink {
    pub target: LinkTarget,

    /// `(unified_line, start_col, col_count)` highlight segments.
    pub segments: Vec<(usize, u16, u16)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_slack_anchors_sparse_prompts_and_collapses_on_scrollback_or_top_mode() {
        // Bottom mode with 2 used rows out of 20 rows in a 320px viewport (16px cells).
        let slack = bottom_slack(TerminalPromptPosition::Bottom, false, 20, 2, 16.0, 320.0);

        assert!((slack - 288.0).abs() < 1e-3);

        // Top mode always yields zero slack.
        assert_eq!(
            bottom_slack(TerminalPromptPosition::Top, false, 20, 2, 16.0, 320.0),
            0.0
        );

        // Scrollback disables bottom slack so history stays flush with the top edge.
        assert_eq!(
            bottom_slack(TerminalPromptPosition::Bottom, true, 20, 2, 16.0, 320.0),
            0.0
        );

        // Full screen collapses slack to zero.
        assert_eq!(
            bottom_slack(TerminalPromptPosition::Bottom, false, 20, 20, 16.0, 320.0),
            0.0
        );
    }
}
