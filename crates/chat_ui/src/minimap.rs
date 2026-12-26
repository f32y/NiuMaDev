//! Left-edge horizontal-bar conversation minimap with spring-animated hover expansion,
//! continuous fisheye bar stretching, accurate single-turn position tracking, and
//! floating turn preview cards.

use std::cell::Cell;
use std::f32::consts::PI;
use std::panic::Location;
use std::ptr;
use std::rc::{Rc, Weak};
use std::time::Instant;

use gpui::{
    Anchor, App, Bounds, Context, Corners, Element, ElementId, EventEmitter, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Render,
    ScrollDelta, ScrollEvent, SharedString, Size, SpringConfig, SpringState,
    StatefulInteractiveElement, Style, Styled, Subscription, Window, anchored, deferred, div, fill,
    point, px,
};
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::{OUTLINE_PREVIEW_MAX_CHARS, format_user_message_preview};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::OutlineEntry;
use nmd_ui::{
    ActiveTheme, OVERLAY_PRIORITY_POPOVER, RenderCounter, Spinner, Theme, blend_hsla, h_between,
    h_flex, h_stack, v_stack,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::grouper::PreparedRow;

pub const MINIMAP_MIN_TURNS: usize = 2;
pub const MINIMAP_RESTING_MAX_BARS: usize = 15;
pub const MINIMAP_EXPANDED_MAX_BARS: usize = 60;
pub const MINIMAP_OVERLAY_WIDTH_PX: f32 = 44.0;

const RESTING_PITCH_PX: f32 = 10.0;
const EXPANDED_PITCH_PX: f32 = 8.0;
const MIN_EXPANDED_PITCH_PX: f32 = 6.0;
const VIEWPORT_VERTICAL_MARGIN_PX: f32 = 120.0;

const NORMAL_GUTTER_THRESHOLD_PX: f32 = 42.0;
const NORMAL_RAIL_LEFT_PX: f32 = 14.0;
const COMPACT_RAIL_LEFT_PX: f32 = 6.0;

const BAR_REST_INACTIVE_WIDTH_PX: f32 = 10.0;
const BAR_REST_ACTIVE_WIDTH_PX: f32 = 16.0;
const BAR_HOVER_PEAK_WIDTH_PX: f32 = 26.0;

const COMPACT_REST_INACTIVE_WIDTH_PX: f32 = 8.0;
const COMPACT_REST_ACTIVE_WIDTH_PX: f32 = 12.0;
const COMPACT_HOVER_PEAK_WIDTH_PX: f32 = 22.0;

const BAR_INACTIVE_HEIGHT_PX: f32 = 2.0;
const BAR_ACTIVE_HEIGHT_PX: f32 = 2.5;
const BAR_HOVER_PEAK_HEIGHT_PX: f32 = 3.0;

const FISHEYE_RADIUS_PITCHES: f32 = 2.8;
const ACTIVE_SLOT_SWITCH_THRESHOLD: f32 = 0.35;

const EXPAND_SPRING: SpringConfig = SpringConfig::new(360.0, 30.0, 1.0);
const HOVER_WAVE_SPRING: SpringConfig = SpringConfig::new(420.0, 32.0, 1.0);
const POINTER_SPRING: SpringConfig = SpringConfig::new(560.0, 38.0, 1.0);

const UNIT_SPRING_EPSILON: f32 = 0.002;
const POINTER_EPSILON_PX: f32 = 0.25;

/// One conversation turn entry displayed on the minimap rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinimapTurn {
    pub item_id: TranscriptItemId,
    pub seq: Option<usize>,
    pub turn: u32,
    pub row_index: Option<usize>,
    pub user_preview: SharedString,
    pub assistant_preview: Option<SharedString>,
}

/// Diff-guarded snapshot pushed from `ChatView` to `MinimapView`.
#[derive(Clone, Debug, PartialEq)]
pub struct MinimapSyncState {
    pub turns: Rc<[MinimapTurn]>,
    pub active_turn_index: Option<usize>,
    pub left_gutter_px: f32,
    pub viewport_height_px: f32,
}

impl Default for MinimapSyncState {
    fn default() -> Self {
        Self {
            turns: Rc::from([]),
            active_turn_index: None,
            left_gutter_px: 80.0,
            viewport_height_px: 640.0,
        }
    }
}

/// Navigation and scroll events emitted by `MinimapView`.
#[derive(Clone, Debug)]
pub enum MinimapEvent {
    JumpToTurn {
        turn_index: usize,
        item_id: TranscriptItemId,
        seq: Option<usize>,
        row_index: Option<usize>,
    },
    ScrollWheel(ScrollDelta),
}

/// Pure computed bar layout entry for one slot on the minimap rail.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ComputedMinimapBar {
    pub is_major: bool,
    pub is_active: bool,
    pub is_hovered: bool,
    pub center_y: f32,
    pub width: f32,
    pub height: f32,
    pub opacity: f32,
    pub wave: f32,
    pub unloaded: bool,
}

/// Layout geometry for a rendered minimap rail frame.
#[derive(Clone, Debug, PartialEq)]
pub struct MinimapRailLayout {
    pub resting_count: usize,
    pub expanded_count: usize,
    pub rail_top: f32,
    pub rail_height: f32,
    pub bars: Vec<ComputedMinimapBar>,
}

/// Read-only inspection snapshot of the last painted minimap state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MinimapDebugSnapshot {
    pub turn_count: usize,
    pub active_turn_index: Option<usize>,
    pub hovered: bool,
    pub hovered_turn_index: Option<usize>,
    pub expand_progress: f32,
    pub hover_wave_progress: f32,
    pub visible_bar_count: usize,
    pub active_bar_count: usize,
    pub bars: Vec<ComputedMinimapBar>,
}

/// Weak-pointer cache reusing formatted minimap turn previews for untouched `PreparedRow`s.
#[derive(Default)]
pub(crate) struct MinimapPreviewCache {
    user_previews: FxHashMap<TranscriptItemId, (Weak<PreparedRow>, SharedString)>,
}

impl MinimapPreviewCache {
    pub(crate) fn clear(&mut self) {
        self.user_previews.clear();
    }

    fn user_preview(&mut self, row: &Rc<PreparedRow>, item_id: &TranscriptItemId) -> SharedString {
        if let Some((weak, preview)) = self.user_previews.get(item_id)
            && weak.strong_count() > 0
            && ptr::eq(weak.as_ptr(), Rc::as_ptr(row))
        {
            return preview.clone();
        }
        let PreparedRow::UserMessage(user) = row.as_ref() else {
            return SharedString::default();
        };

        let preview = SharedString::from(format_user_message_preview(
            user.text.as_ref(),
            user.attachments.len(),
            &user.references,
            OUTLINE_PREVIEW_MAX_CHARS,
        ));
        self.user_previews
            .insert(item_id.clone(), (Rc::downgrade(row), preview.clone()));

        preview
    }

    fn prune_dead(&mut self) {
        if self.user_previews.len() > 256 {
            self.user_previews
                .retain(|_, (weak, _)| weak.strong_count() > 0);
        }
    }
}

/// Derives loaded minimap turns while reusing cached user/assistant previews for untouched rows.
pub(crate) fn derive_loaded_minimap_turns_cached(
    rows: &[Rc<PreparedRow>],
    user_seq_by_id: &FxHashMap<TranscriptItemId, usize>,
    cache: &mut MinimapPreviewCache,
) -> Vec<MinimapTurn> {
    cache.prune_dead();

    let user_row_indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(ix, row)| matches!(row.as_ref(), PreparedRow::UserMessage(_)).then_some(ix))
        .collect();

    let mut turns = Vec::with_capacity(user_row_indices.len());

    for (turn_pos, &user_row_ix) in user_row_indices.iter().enumerate() {
        let user_row = &rows[user_row_ix];

        let PreparedRow::UserMessage(user) = user_row.as_ref() else {
            continue;
        };

        let next_user_row_ix = user_row_indices
            .get(turn_pos + 1)
            .copied()
            .unwrap_or(rows.len());

        let assistant_preview = rows[user_row_ix + 1..next_user_row_ix]
            .iter()
            .rev()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(assistant) => assistant.preview_text.clone(),
                _ => None,
            });

        turns.push(MinimapTurn {
            item_id: user.item_id.clone(),
            seq: user_seq_by_id.get(&user.item_id).copied(),
            turn: user.turn,
            row_index: Some(user_row_ix),
            user_preview: cache.user_preview(user_row, &user.item_id),
            assistant_preview,
        });
    }

    turns
}

/// Prepends unloaded conversation outline entries that sit strictly before the loaded window.
pub fn merge_outline_with_loaded_turns(
    outline: &[OutlineEntry],
    loaded: &[MinimapTurn],
    loaded_start_index: usize,
) -> Vec<MinimapTurn> {
    if outline.is_empty() || loaded_start_index == 0 {
        return loaded.to_vec();
    }

    let loaded_ids: FxHashSet<&TranscriptItemId> = loaded.iter().map(|t| &t.item_id).collect();
    let mut merged = Vec::with_capacity(outline.len().max(loaded.len()));

    for entry in outline {
        if entry.seq >= loaded_start_index || loaded_ids.contains(&entry.item_id) {
            continue;
        }

        merged.push(MinimapTurn {
            item_id: entry.item_id.clone(),
            seq: Some(entry.seq),
            turn: entry.turn,
            row_index: None,
            user_preview: SharedString::from(entry.user_preview.clone()),
            assistant_preview: entry.assistant_preview.clone().map(SharedString::from),
        });
    }

    merged.extend(loaded.iter().cloned());

    merged
}

/// Inputs for single-turn viewport position resolution.
pub struct ActiveTurnQuery<'a> {
    pub turns: &'a [MinimapTurn],
    pub prepainted_rows: &'a [(usize, f32, f32)],
    pub viewport_top: f32,
    pub viewport_bottom: f32,
    pub scroll_top_px: f32,
    pub max_scroll_px: f32,
    pub is_following_tail: bool,
    pub has_more_history: bool,
    pub pinned_jump_turn: Option<usize>,
}

/// Resolves the single active turn index matching the current viewport position.
///
/// Guarantees:
/// - Always returns `Some(idx)` (`0 <= idx < turns.len()`) whenever `!turns.is_empty()`.
/// - Strictly single-valued (never highlights multiple turns or zero turns).
/// - Monotonic across scroll positions from top (`0`) to bottom (`turns.len() - 1`).
pub fn resolve_active_turn_index(query: &ActiveTurnQuery<'_>) -> Option<usize> {
    let total = query.turns.len();

    if total <= 1 {
        return (total == 1).then_some(0);
    }

    let first_loaded = query
        .turns
        .iter()
        .position(|turn| turn.row_index.is_some())?;
    let viewport_height = (query.viewport_bottom - query.viewport_top).max(1.0);

    // Build per-turn rendered vertical spans from the exact prepainted row bounds.
    let mut turn_spans: SmallVec<[(usize, f32, f32); 16]> = SmallVec::new();
    let mut sorted = true;

    for &(row_ix, top, bottom) in query.prepainted_rows {
        let turn_idx = turn_index_for_row(query.turns, first_loaded, row_ix);

        let existing = if turn_spans.last().is_some_and(|last| last.0 == turn_idx) {
            Some(turn_spans.len() - 1)
        } else {
            turn_spans.iter().position(|(idx, _, _)| *idx == turn_idx)
        };

        if let Some(pos) = existing {
            turn_spans[pos].1 = turn_spans[pos].1.min(top);
            turn_spans[pos].2 = turn_spans[pos].2.max(bottom);
        } else {
            if turn_spans.last().is_some_and(|last| turn_idx < last.0) {
                sorted = false;
            }
            turn_spans.push((turn_idx, top, bottom));
        }
    }

    if !sorted {
        turn_spans.sort_unstable_by_key(|(idx, _, _)| *idx);
    }

    // Keep a clicked minimap bar highlighted while its turn stays visible in the viewport.
    if let Some(pinned) = query.pinned_jump_turn
        && pinned < total
        && turn_spans.iter().any(|&(idx, top, bottom)| {
            idx == pinned && bottom > query.viewport_top && top < query.viewport_bottom
        })
    {
        return Some(pinned);
    }
    if query.max_scroll_px <= 1.0 {
        return Some(total - 1);
    }

    let scroll_top = query.scroll_top_px.clamp(0.0, query.max_scroll_px);
    let dist_to_bottom = (query.max_scroll_px - scroll_top).max(0.0);

    if query.is_following_tail || dist_to_bottom <= 1.5 {
        return Some(total - 1);
    }
    if !query.has_more_history && scroll_top <= 1.5 {
        return Some(first_loaded);
    }
    if turn_spans.is_empty() {
        return Some(total - 1);
    }

    // Continuous monotonic focal line inside the viewport:
    // - At scroll_top == 0 (!has_more_history): sits at viewport_top -> Turn 0.
    // - In the middle of a long conversation: sits ~40px below viewport_top (squarely inside a
    //   scrolled-to user bubble while ignoring small trailing slivers of the preceding turn).
    // - Approaching the bottom: smoothly glides to viewport_bottom - 1 -> Turn N-1.
    let base_offset = (viewport_height * 0.10).clamp(28.0, 48.0);

    let top_ramp = if query.has_more_history {
        0.0
    } else {
        base_offset
    };

    let bottom_ramp = (viewport_height - 1.0 - base_offset).max(0.0);

    let anchor_y = if query.max_scroll_px <= top_ramp + bottom_ramp {
        (scroll_top / query.max_scroll_px) * (viewport_height - 1.0)
    } else if top_ramp > 0.0 && scroll_top < top_ramp {
        (scroll_top / top_ramp) * base_offset
    } else if bottom_ramp > 0.0 && dist_to_bottom < bottom_ramp {
        let progress = 1.0 - (dist_to_bottom / bottom_ramp);
        base_offset + progress * (viewport_height - 1.0 - base_offset)
    } else {
        base_offset
    };

    let focus_y = query.viewport_top + anchor_y;

    if focus_y < turn_spans[0].1 {
        return Some(turn_spans[0].0);
    }

    let pos = turn_spans
        .windows(2)
        .position(|pair| focus_y < pair[1].1)
        .unwrap_or(turn_spans.len() - 1);

    Some(turn_spans[pos].0)
}

fn turn_index_for_row(turns: &[MinimapTurn], first_loaded: usize, row_ix: usize) -> usize {
    let partition = turns[first_loaded..]
        .partition_point(|turn| turn.row_index.unwrap_or(usize::MAX) <= row_ix);

    if partition == 0 {
        first_loaded.saturating_sub(1)
    } else {
        first_loaded + partition - 1
    }
}

/// Maps a turn index in `0..turn_count` to its slot index in `0..slot_count`.
pub fn map_turn_to_slot(turn_index: usize, turn_count: usize, slot_count: usize) -> usize {
    if turn_count <= 1 || slot_count <= 1 {
        return 0;
    }

    let clamped = turn_index.min(turn_count - 1);

    if turn_count == slot_count {
        return clamped;
    }

    ((clamped * (slot_count - 1) + (turn_count - 1) / 2) / (turn_count - 1)).min(slot_count - 1)
}

/// Resolves the turn index pointed to by a vertical pointer position on the rail.
pub fn resolve_turn_from_pointer(
    pointer_y: f32,
    rail_top: f32,
    rail_height: f32,
    turn_count: usize,
) -> Option<usize> {
    if turn_count == 0 {
        return None;
    }
    if turn_count == 1 || rail_height <= 0.0 {
        return Some(0);
    }

    let progress = ((pointer_y - rail_top) / rail_height).clamp(0.0, 1.0);
    let idx = (progress * (turn_count - 1) as f32).round() as usize;
    Some(idx.min(turn_count - 1))
}

/// Computes the maximum expanded bar count that fits comfortably inside the viewport.
pub fn resolve_expanded_bar_count(turn_count: usize, viewport_height: f32) -> usize {
    if turn_count <= MINIMAP_RESTING_MAX_BARS {
        return turn_count;
    }

    let max_rail_h = (viewport_height - VIEWPORT_VERTICAL_MARGIN_PX).max(140.0);
    let fit_cap = ((max_rail_h / MIN_EXPANDED_PITCH_PX).floor() as usize + 1)
        .clamp(MINIMAP_RESTING_MAX_BARS, MINIMAP_EXPANDED_MAX_BARS);
    turn_count.min(fit_cap)
}

/// Computes resting and expanded rail heights for a given turn count and viewport height.
pub fn resolve_rail_heights(turn_count: usize, viewport_height: f32) -> (f32, f32, usize, usize) {
    let resting_count = turn_count.min(MINIMAP_RESTING_MAX_BARS);
    let expanded_count = resolve_expanded_bar_count(turn_count, viewport_height);
    let max_rail_h = (viewport_height - VIEWPORT_VERTICAL_MARGIN_PX).max(96.0);

    let resting_height = if resting_count <= 1 {
        0.0
    } else {
        ((resting_count - 1) as f32 * RESTING_PITCH_PX).min(max_rail_h)
    };

    let expanded_height = if expanded_count <= 1 {
        0.0
    } else if expanded_count == resting_count {
        resting_height
    } else {
        ((expanded_count - 1) as f32 * EXPANDED_PITCH_PX)
            .min(max_rail_h)
            .max(resting_height)
    };

    (
        resting_height,
        expanded_height,
        resting_count,
        expanded_count,
    )
}

/// Computes every bar's exact vertical position, width, thickness, opacity, and active state.
#[allow(clippy::too_many_arguments)]
pub fn compute_minimap_bars(
    turns: &[MinimapTurn],
    active_turn_index: Option<usize>,
    viewport_height: f32,
    center_y: f32,
    expand_progress: f32,
    hover_wave_progress: f32,
    pointer_y: Option<f32>,
    compact_gutter: bool,
) -> MinimapRailLayout {
    let turn_count = turns.len();
    let (resting_height, expanded_height, resting_count, expanded_count) =
        resolve_rail_heights(turn_count, viewport_height);
    let expand_t = expand_progress.clamp(0.0, 1.0);
    let wave_t = hover_wave_progress.clamp(0.0, 1.0);

    let rail_height = lerp(resting_height, expanded_height, expand_t);
    let rail_top = center_y - rail_height * 0.5;

    if expanded_count == 0 {
        return MinimapRailLayout {
            resting_count: 0,
            expanded_count: 0,
            rail_top,
            rail_height: 0.0,
            bars: Vec::new(),
        };
    }

    // Pick `resting_count` evenly distributed major slots inside `0..expanded_count`.
    let major_slots: SmallVec<[usize; MINIMAP_RESTING_MAX_BARS]> = (0..resting_count)
        .map(|rank| map_turn_to_slot(rank, resting_count, expanded_count))
        .collect();

    let active_turn = active_turn_index
        .unwrap_or(turn_count.saturating_sub(1))
        .min(turn_count.saturating_sub(1));
    let active_expanded_slot = map_turn_to_slot(active_turn, turn_count, expanded_count);
    let active_resting_slot = major_slots
        .get(map_turn_to_slot(active_turn, turn_count, resting_count))
        .copied()
        .unwrap_or(active_expanded_slot);

    let active_slot = if expanded_count > resting_count && expand_t < ACTIVE_SLOT_SWITCH_THRESHOLD {
        active_resting_slot
    } else {
        active_expanded_slot
    };

    let (base_inactive_w, base_active_w, peak_hover_w) = if compact_gutter {
        (
            COMPACT_REST_INACTIVE_WIDTH_PX,
            COMPACT_REST_ACTIVE_WIDTH_PX,
            COMPACT_HOVER_PEAK_WIDTH_PX,
        )
    } else {
        (
            BAR_REST_INACTIVE_WIDTH_PX,
            BAR_REST_ACTIVE_WIDTH_PX,
            BAR_HOVER_PEAK_WIDTH_PX,
        )
    };

    let effective_pitch = if expanded_count <= 1 {
        RESTING_PITCH_PX
    } else {
        (rail_height / (expanded_count - 1) as f32).max(MIN_EXPANDED_PITCH_PX)
    };

    type BarCoord = (usize, bool, f32, f32, bool);

    // First compute every bar's exact Y coordinate so we can identify the single closest hovered bar.
    let mut bar_coords: SmallVec<[BarCoord; MINIMAP_EXPANDED_MAX_BARS]> =
        SmallVec::with_capacity(expanded_count);
    let mut major_cursor = 0usize;

    for slot_index in 0..expanded_count {
        while major_cursor + 1 < major_slots.len() && major_slots[major_cursor + 1] <= slot_index {
            major_cursor += 1;
        }

        let is_major = major_slots.get(major_cursor) == Some(&slot_index);

        let u_exp = if expanded_count <= 1 {
            0.5
        } else {
            slot_index as f32 / (expanded_count - 1) as f32
        };

        let u_rest = if expanded_count <= resting_count || resting_count <= 1 {
            u_exp
        } else if is_major {
            major_cursor as f32 / (resting_count - 1) as f32
        } else {
            let prev_major = major_slots[major_cursor];
            let next_major = major_slots
                .get(major_cursor + 1)
                .copied()
                .unwrap_or(expanded_count - 1);
            let frac = (slot_index - prev_major) as f32
                / next_major.saturating_sub(prev_major).max(1) as f32;
            (major_cursor as f32 + frac) / (resting_count - 1) as f32
        };

        let y = rail_top + lerp(u_rest, u_exp, expand_t) * rail_height;
        let opacity = if is_major { 1.0 } else { expand_t };
        let turn_for_slot = map_turn_to_slot(slot_index, expanded_count, turn_count);
        let unloaded = turns
            .get(turn_for_slot)
            .is_some_and(|turn| turn.row_index.is_none());
        bar_coords.push((slot_index, is_major, y, opacity, unloaded));
    }

    let hovered_slot = pointer_y.filter(|_| wave_t > 0.01).and_then(|py| {
        bar_coords
            .iter()
            .filter(|(_, _, _, opacity, _)| *opacity > 0.05)
            .min_by(|a, b| (a.2 - py).abs().total_cmp(&(b.2 - py).abs()))
            .map(|(slot_index, _, _, _, _)| *slot_index)
    });

    let bars = bar_coords
        .into_iter()
        .map(|(slot_index, is_major, y, opacity, unloaded)| {
            let is_active = slot_index == active_slot;

            let wave = pointer_y.map_or(0.0, |py| {
                let dist_pitches = (y - py).abs() / effective_pitch;

                if dist_pitches >= FISHEYE_RADIUS_PITCHES {
                    0.0
                } else {
                    0.5 * (1.0 + (PI * (dist_pitches / FISHEYE_RADIUS_PITCHES)).cos()) * wave_t
                }
            });

            let base_w = if is_active {
                base_active_w
            } else {
                base_inactive_w
            };

            let base_h = if is_active {
                BAR_ACTIVE_HEIGHT_PX
            } else {
                BAR_INACTIVE_HEIGHT_PX
            };

            ComputedMinimapBar {
                is_major,
                is_active,
                is_hovered: hovered_slot == Some(slot_index),
                center_y: y,
                width: lerp(base_w, peak_hover_w, wave),
                height: lerp(base_h, BAR_HOVER_PEAK_HEIGHT_PX, wave),
                opacity,
                wave,
                unloaded,
            }
        })
        .collect();

    MinimapRailLayout {
        resting_count,
        expanded_count,
        rail_top,
        rail_height,
        bars,
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn settled_spring(position: f32) -> SpringState {
    SpringState {
        position,
        velocity: 0.0,
    }
}

#[derive(Clone, Copy, Debug)]
struct RailGeometry {
    rail_left_x: f32,
    rail_top: f32,
    rail_height: f32,
    view_top: f32,
}

#[derive(Clone, Copy, Debug)]
struct MinimapLastFrameParams {
    center_y: f32,
    expand_progress: f32,
    hover_wave_progress: f32,
    animated_pointer_y: Option<f32>,
    compact_gutter: bool,
    hovered: bool,
    hovered_turn_index: Option<usize>,
}

/// Independent leaf GPUI view rendering the floating horizontal-bar minimap and hover preview card.
pub struct MinimapView {
    sync: MinimapSyncState,
    hovered: bool,
    pointer_y: Option<f32>,
    hovered_turn_index: Option<usize>,
    dragging: bool,
    pending_jump_item_id: Option<TranscriptItemId>,
    last_rail_geometry: Rc<Cell<Option<RailGeometry>>>,
    last_frame_params: Rc<Cell<Option<MinimapLastFrameParams>>>,
    render_count: RenderCounter,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<MinimapEvent> for MinimapView {}

impl MinimapView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            sync: MinimapSyncState::default(),
            hovered: false,
            pointer_y: None,
            hovered_turn_index: None,
            dragging: false,
            pending_jump_item_id: None,
            last_rail_geometry: Rc::new(Cell::new(None)),
            last_frame_params: Rc::new(Cell::new(None)),
            render_count: RenderCounter::new(),
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub fn sync_state(&mut self, next: MinimapSyncState, cx: &mut Context<Self>) {
        if self.sync == next {
            return;
        }

        let turns_changed = self.sync.turns != next.turns;
        self.sync = next;

        if turns_changed {
            if let Some(hovered_idx) = self.hovered_turn_index
                && hovered_idx >= self.sync.turns.len()
            {
                self.hovered_turn_index = self.sync.turns.len().checked_sub(1);
            }

            if let Some(pending_id) = &self.pending_jump_item_id
                && self
                    .sync
                    .turns
                    .iter()
                    .any(|t| &t.item_id == pending_id && t.row_index.is_some())
            {
                self.pending_jump_item_id = None;
            }
        }

        cx.notify();
    }

    pub fn set_pending_jump(&mut self, item_id: Option<TranscriptItemId>, cx: &mut Context<Self>) {
        if self.pending_jump_item_id != item_id {
            self.pending_jump_item_id = item_id;
            cx.notify();
        }
    }

    fn reset_pointer_state(&mut self) {
        self.hovered = false;
        self.pointer_y = None;
        self.hovered_turn_index = None;
        self.dragging = false;
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.sync.turns.is_empty() && !self.hovered && self.pending_jump_item_id.is_none() {
            return;
        }

        self.sync = MinimapSyncState::default();
        self.reset_pointer_state();
        self.pending_jump_item_id = None;
        self.last_rail_geometry.set(None);
        self.last_frame_params.set(None);
        cx.notify();
    }

    pub fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub fn reset_render_count(&self) {
        self.render_count.reset();
    }

    pub fn debug_snapshot(&self) -> MinimapDebugSnapshot {
        let Some(frame) = self.last_frame_params.get() else {
            return MinimapDebugSnapshot::default();
        };

        let layout = compute_minimap_bars(
            &self.sync.turns,
            self.sync.active_turn_index,
            self.sync.viewport_height_px,
            frame.center_y,
            frame.expand_progress,
            frame.hover_wave_progress,
            frame.animated_pointer_y,
            frame.compact_gutter,
        );
        let visible_bar_count = layout.bars.iter().filter(|bar| bar.opacity > 0.02).count();

        let active_bar_count = layout
            .bars
            .iter()
            .filter(|bar| bar.is_active && bar.opacity > 0.02)
            .count();

        MinimapDebugSnapshot {
            turn_count: self.sync.turns.len(),
            active_turn_index: self.sync.active_turn_index,
            hovered: frame.hovered,
            hovered_turn_index: frame.hovered_turn_index,
            expand_progress: frame.expand_progress,
            hover_wave_progress: frame.hover_wave_progress,
            visible_bar_count,
            active_bar_count,
            bars: layout.bars,
        }
    }

    fn resolve_turn_for_window_y(&self, window_y: f32) -> Option<usize> {
        let geom = self.last_rail_geometry.get()?;

        resolve_turn_from_pointer(
            window_y,
            geom.rail_top,
            geom.rail_height,
            self.sync.turns.len(),
        )
    }

    fn update_hover(&mut self, is_hovered: bool, cx: &mut Context<Self>) {
        if self.hovered == is_hovered {
            return;
        }

        if is_hovered {
            self.hovered = true;
        } else {
            self.reset_pointer_state();
        }

        cx.notify();
    }

    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let window_y = f32::from(event.position.y);
        let next_turn = self.resolve_turn_for_window_y(window_y);

        if event.pressed_button != Some(MouseButton::Left) {
            self.dragging = false;
        }

        let was_hovered = self.hovered;
        let pointer_changed = self
            .pointer_y
            .is_none_or(|prev| (prev - window_y).abs() >= 2.0);
        let turn_changed = self.hovered_turn_index != next_turn;

        self.hovered = true;

        if pointer_changed || !was_hovered || turn_changed {
            self.pointer_y = Some(window_y);
        }

        self.hovered_turn_index = next_turn;

        if self.dragging
            && turn_changed
            && let Some(turn_index) = next_turn
        {
            self.emit_jump(turn_index, cx);
        }

        if !was_hovered || pointer_changed || turn_changed {
            cx.notify();
        }
    }

    fn handle_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let window_y = f32::from(event.position.y);
        let next_turn = self.resolve_turn_for_window_y(window_y);
        self.hovered = true;
        self.dragging = true;
        self.pointer_y = Some(window_y);
        self.hovered_turn_index = next_turn;

        if let Some(turn_index) = next_turn {
            self.emit_jump(turn_index, cx);
        }

        cx.notify();
    }

    fn handle_mouse_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.dragging {
            self.dragging = false;
            cx.notify();
        }
    }

    fn handle_scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        cx.emit(MinimapEvent::ScrollWheel(event.delta));
    }

    fn emit_jump(&mut self, turn_index: usize, cx: &mut Context<Self>) {
        let Some(turn) = self.sync.turns.get(turn_index) else {
            return;
        };
        if turn.row_index.is_none() {
            self.pending_jump_item_id = Some(turn.item_id.clone());
        }

        cx.emit(MinimapEvent::JumpToTurn {
            turn_index,
            item_id: turn.item_id.clone(),
            seq: turn.seq,
            row_index: turn.row_index,
        });
    }

    fn render_preview_card(
        &self,
        hovered_idx: usize,
        compact_gutter: bool,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let turn = self.sync.turns.get(hovered_idx)?;
        let theme = cx.theme();
        let total = self.sync.turns.len();
        let is_active = self.sync.active_turn_index == Some(hovered_idx);
        let is_loading = self.pending_jump_item_id.as_ref() == Some(&turn.item_id);
        let geom = self.last_rail_geometry.get()?;

        let progress = if total <= 1 {
            0.5
        } else {
            hovered_idx as f32 / (total - 1) as f32
        };

        let bar_window_y = geom.rail_top + progress * geom.rail_height;

        let est_card_h = if turn.assistant_preview.is_some() {
            76.0
        } else {
            52.0
        };

        let min_y = geom.view_top + 12.0;
        let max_y = (geom.view_top + self.sync.viewport_height_px - est_card_h - 12.0).max(min_y);
        let card_window_y = (bar_window_y - est_card_h * 0.5).clamp(min_y, max_y);

        let bar_peak_w = if compact_gutter {
            COMPACT_HOVER_PEAK_WIDTH_PX
        } else {
            BAR_HOVER_PEAK_WIDTH_PX
        };

        let card_window_x = geom.rail_left_x + bar_peak_w + 12.0;

        let mut header = h_between().gap(px(8.0)).child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_active {
                    theme.accent
                } else {
                    theme.fg_muted
                })
                .child(tr!(
                    cx,
                    "chat.minimap_turn_counter",
                    index = hovered_idx + 1,
                    total = total
                )),
        );

        if is_loading {
            header = header.child(
                h_stack(5.0)
                    .text_size(px(11.0))
                    .text_color(theme.accent)
                    .child(Spinner::new().size(px(11.0)).color(theme.accent))
                    .child(tr!(cx, "chat.minimap_loading")),
            );
        } else if is_active {
            header = header.child(div().size(px(6.0)).rounded_full().bg(theme.accent));
        }

        let mut card = v_stack(4.0)
            .debug_selector(|| "transcript-minimap-preview".to_string())
            .w(px(300.0))
            .px(px(12.0))
            .py(px(9.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.elevated_surface())
            .shadow(theme.shadow_card.clone())
            .child(header)
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(turn.user_preview.clone()),
            );

        if let Some(reply) = &turn.assistant_preview {
            card = card.child(
                div()
                    .w_full()
                    .truncate()
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.fg_secondary)
                    .child(reply.clone()),
            );
        }

        Some(
            deferred(
                anchored()
                    .position(point(px(card_window_x), px(card_window_y)))
                    .anchor(Anchor::TopLeft)
                    .snap_to_window_with_margin(px(12.0))
                    .child(card),
            )
            .with_priority(OVERLAY_PRIORITY_POPOVER),
        )
    }
}

impl Render for MinimapView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();

        if self.sync.turns.len() < MINIMAP_MIN_TURNS {
            self.last_rail_geometry.set(None);
            self.last_frame_params.set(None);
            return div().size_0().into_any_element();
        }

        let theme = cx.theme();
        let compact_gutter = self.sync.left_gutter_px < NORMAL_GUTTER_THRESHOLD_PX;
        let (resting_h, expanded_h, _, _) =
            resolve_rail_heights(self.sync.turns.len(), self.sync.viewport_height_px);

        let hit_height = if self.hovered {
            (expanded_h + 28.0).min((self.sync.viewport_height_px - 24.0).max(64.0))
        } else {
            (resting_h + 24.0).min((self.sync.viewport_height_px - 24.0).max(56.0))
        };

        let (hit_left, hit_width, rail_left_in_hit) = if compact_gutter {
            (
                0.0,
                if self.hovered { 36.0 } else { 22.0 },
                COMPACT_RAIL_LEFT_PX,
            )
        } else {
            (4.0, 38.0, NORMAL_RAIL_LEFT_PX - 4.0)
        };

        let effective_hovered_turn = self
            .hovered
            .then(|| {
                self.pointer_y
                    .and_then(|py| self.resolve_turn_for_window_y(py))
                    .or(self.hovered_turn_index)
            })
            .flatten();

        let track = MinimapTrackElement {
            id: ElementId::Name(SharedString::from("transcript-minimap-track")),
            turns: Rc::clone(&self.sync.turns),
            active_turn_index: self.sync.active_turn_index,
            hovered: self.hovered,
            pointer_y: self.pointer_y,
            viewport_height: self.sync.viewport_height_px,
            compact_gutter,
            rail_left_in_hit,
            active_color: theme.accent,
            hover_color: theme.fg_primary,
            wave_color: theme.fg_secondary,
            inactive_color: theme.fg_muted,
            last_rail_geometry: Rc::clone(&self.last_rail_geometry),
            last_frame_params: Rc::clone(&self.last_frame_params),
            hovered_turn_index: effective_hovered_turn,
        };

        let hit_strip = div()
            .id("transcript-minimap-rail")
            .debug_selector(|| "transcript-minimap".to_string())
            .ml(px(hit_left))
            .w(px(hit_width))
            .h(px(hit_height))
            .flex_shrink_0()
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| this.update_hover(*hovered, cx)))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.handle_mouse_move(event, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.handle_mouse_down(event, cx)
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| this.handle_mouse_up(event, cx)),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                this.handle_scroll_wheel(event, cx);
            }))
            .child(track);

        let mut root = h_flex().relative().size_full().child(hit_strip);

        if let Some(hovered_idx) = effective_hovered_turn
            && let Some(preview) = self.render_preview_card(hovered_idx, compact_gutter, cx)
        {
            root = root.child(preview);
        }

        root.into_any_element()
    }
}

struct MinimapSpringState {
    expand_spring: SpringState,
    hover_wave_spring: SpringState,
    pointer_y_spring: SpringState,
    has_pointer_spring: bool,
    target_hovered: bool,
    animating: bool,
    updated_at: Instant,
}

impl MinimapSpringState {
    fn snap_pointer(&mut self, py: f32) {
        self.pointer_y_spring = settled_spring(py);
        self.has_pointer_spring = true;
    }

    fn snap_to(
        &mut self,
        target_expand: f32,
        target_wave: f32,
        pointer_target: Option<f32>,
        hovered: bool,
    ) {
        self.expand_spring = settled_spring(target_expand);
        self.hover_wave_spring = settled_spring(target_wave);

        if let Some(py) = pointer_target {
            self.snap_pointer(py);
        } else if !hovered {
            self.has_pointer_spring = false;
        }

        self.animating = false;
    }
}

struct MinimapTrackPrepaint {
    layout: MinimapRailLayout,
    rail_left_window_x: f32,
}

struct MinimapTrackElement {
    id: ElementId,
    turns: Rc<[MinimapTurn]>,
    active_turn_index: Option<usize>,
    hovered: bool,
    pointer_y: Option<f32>,
    viewport_height: f32,
    compact_gutter: bool,
    rail_left_in_hit: f32,
    active_color: Hsla,
    hover_color: Hsla,
    wave_color: Hsla,
    inactive_color: Hsla,
    last_rail_geometry: Rc<Cell<Option<RailGeometry>>>,
    last_frame_params: Rc<Cell<Option<MinimapLastFrameParams>>>,
    hovered_turn_index: Option<usize>,
}

impl Element for MinimapTrackElement {
    type RequestLayoutState = ();

    type PrepaintState = MinimapTrackPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = Style {
            size: Size::full(),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let pointer_target = self.pointer_y;
        let target_expand = if self.hovered { 1.0 } else { 0.0 };

        let target_wave = if self.hovered && pointer_target.is_some() {
            1.0
        } else {
            0.0
        };

        let center_y = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;

        let (expand_progress, hover_wave_progress, animated_pointer_y) = window.with_element_state(
            global_id.expect("MinimapTrackElement requires an ElementId"),
            |prev: Option<MinimapSpringState>, window| {
                let now = cx.background_executor().now();

                let mut state = prev.unwrap_or(MinimapSpringState {
                    expand_spring: settled_spring(target_expand),
                    hover_wave_spring: settled_spring(target_wave),
                    pointer_y_spring: settled_spring(pointer_target.unwrap_or(center_y)),
                    has_pointer_spring: pointer_target.is_some(),
                    target_hovered: self.hovered,
                    animating: false,
                    updated_at: now,
                });

                if state.target_hovered != self.hovered {
                    state.target_hovered = self.hovered;
                    state.animating = true;

                    if self.hovered
                        && let Some(py) = pointer_target
                    {
                        state.snap_pointer(py);
                    }
                }

                if let Some(py) = pointer_target {
                    if !state.has_pointer_spring {
                        state.snap_pointer(py);
                    } else if (state.pointer_y_spring.position - py).abs() > POINTER_EPSILON_PX {
                        state.animating = true;
                    }
                }

                if (state.expand_spring.position - target_expand).abs() > UNIT_SPRING_EPSILON
                    || (state.hover_wave_spring.position - target_wave).abs() > UNIT_SPRING_EPSILON
                {
                    state.animating = true;
                }

                if cx.reduce_motion() || !state.animating {
                    state.snap_to(target_expand, target_wave, pointer_target, self.hovered);
                } else {
                    let elapsed = now.duration_since(state.updated_at).as_secs_f32();
                    state.expand_spring =
                        EXPAND_SPRING.step(state.expand_spring, target_expand, elapsed);
                    state.hover_wave_spring =
                        HOVER_WAVE_SPRING.step(state.hover_wave_spring, target_wave, elapsed);

                    let pointer_settled = pointer_target.is_none_or(|py| {
                        state.pointer_y_spring =
                            POINTER_SPRING.step(state.pointer_y_spring, py, elapsed);
                        POINTER_SPRING.is_settled(state.pointer_y_spring, py, POINTER_EPSILON_PX)
                    });

                    let settled = pointer_settled
                        && EXPAND_SPRING.is_settled(
                            state.expand_spring,
                            target_expand,
                            UNIT_SPRING_EPSILON,
                        )
                        && HOVER_WAVE_SPRING.is_settled(
                            state.hover_wave_spring,
                            target_wave,
                            UNIT_SPRING_EPSILON,
                        );

                    if settled {
                        state.snap_to(target_expand, target_wave, pointer_target, self.hovered);
                    } else {
                        window.request_animation_frame();
                    }
                }

                state.updated_at = now;

                let animated_pointer = (state.has_pointer_spring
                    && state.hover_wave_spring.position > UNIT_SPRING_EPSILON)
                    .then_some(state.pointer_y_spring.position);

                let values = (
                    state.expand_spring.position.clamp(0.0, 1.0),
                    state.hover_wave_spring.position.clamp(0.0, 1.0),
                    animated_pointer,
                );

                (values, state)
            },
        );

        let layout = compute_minimap_bars(
            &self.turns,
            self.active_turn_index,
            self.viewport_height,
            center_y,
            expand_progress,
            hover_wave_progress,
            animated_pointer_y,
            self.compact_gutter,
        );

        let rail_left_window_x = f32::from(bounds.origin.x) + self.rail_left_in_hit;

        self.last_rail_geometry.set(Some(RailGeometry {
            rail_left_x: rail_left_window_x,
            rail_top: layout.rail_top,
            rail_height: layout.rail_height,
            view_top: center_y - self.viewport_height * 0.5,
        }));

        self.last_frame_params.set(Some(MinimapLastFrameParams {
            center_y,
            expand_progress,
            hover_wave_progress,
            animated_pointer_y,
            compact_gutter: self.compact_gutter,
            hovered: self.hovered,
            hovered_turn_index: self.hovered_turn_index,
        }));

        MinimapTrackPrepaint {
            layout,
            rail_left_window_x,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _layout_state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        for bar in &prepaint.layout.bars {
            if bar.opacity <= 0.01 {
                continue;
            }

            let base_color = if bar.is_active {
                self.active_color
            } else if bar.is_hovered {
                self.hover_color
            } else {
                let rest = self
                    .inactive_color
                    .opacity(if bar.unloaded { 0.22 } else { 0.34 });

                if bar.wave > 0.01 {
                    blend_hsla(rest, self.wave_color.opacity(0.80), bar.wave)
                } else {
                    rest
                }
            };

            let rect = Bounds::new(
                point(
                    px(prepaint.rail_left_window_x),
                    px(bar.center_y - bar.height * 0.5),
                ),
                Size::new(px(bar.width), px(bar.height)),
            );

            window.paint_quad(
                fill(rect, base_color.opacity(bar.opacity))
                    .corner_radii(Corners::all(px(bar.height * 0.5))),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{Modifiers, TestAppContext, WindowAppearance};
    use nmd_i18n::ResolvedLocale;

    use super::*;

    fn sample_turns(count: usize, unloaded_prefix: usize) -> Vec<MinimapTurn> {
        (0..count)
            .map(|i| MinimapTurn {
                item_id: TranscriptItemId::from(format!("u-{i}")),
                seq: Some(i * 3),
                turn: (i + 1) as u32,
                row_index: (i >= unloaded_prefix).then(|| (i - unloaded_prefix) * 3),
                user_preview: SharedString::from(format!("Prompt {i}")),
                assistant_preview: Some(SharedString::from(format!("Reply {i}"))),
            })
            .collect()
    }

    fn turn_query<'a>(
        turns: &'a [MinimapTurn],
        prepainted_rows: &'a [(usize, f32, f32)],
        viewport_bottom: f32,
        scroll_top_px: f32,
        max_scroll_px: f32,
        is_following_tail: bool,
        has_more_history: bool,
    ) -> ActiveTurnQuery<'a> {
        ActiveTurnQuery {
            turns,
            prepainted_rows,
            viewport_top: 0.0,
            viewport_bottom,
            scroll_top_px,
            max_scroll_px,
            is_following_tail,
            has_more_history,
            pinned_jump_turn: None,
        }
    }

    #[test]
    fn active_turn_is_monotonic_single_valued_and_hits_both_endpoints() {
        let turns = sample_turns(10, 0);
        // Each turn spans 3 rows, total 30 rows, 100px each -> 3000px content, 600px viewport.
        let viewport_h = 600.0_f32;
        let max_scroll = 3000.0_f32 - viewport_h;
        let mut prev_active = 0usize;

        for step in 0..=100 {
            let scroll_top = max_scroll * (step as f32 / 100.0);

            let prepainted: Vec<_> = (0..30)
                .filter_map(|row_ix| {
                    let top = row_ix as f32 * 100.0 - scroll_top;
                    let bottom = top + 100.0;
                    (bottom > -200.0 && top < viewport_h + 200.0).then_some((row_ix, top, bottom))
                })
                .collect();

            let active = resolve_active_turn_index(&turn_query(
                &turns,
                &prepainted,
                viewport_h,
                scroll_top,
                max_scroll,
                step == 100,
                false,
            ))
            .expect("active turn must never be None");

            assert!(
                active >= prev_active,
                "active turn regressed at step {step}: prev={prev_active}, active={active}"
            );

            if step == 0 {
                assert_eq!(active, 0, "top of chat must highlight turn 0");
            }
            if step == 100 {
                assert_eq!(active, 9, "bottom of chat must highlight final turn");
            }

            prev_active = active;
        }
    }

    #[test]
    fn active_turn_edge_cases_cover_unscrolled_slivers_and_unloaded_history() {
        let unscrolled: &[(usize, f32, f32)] = &[
            (0, 100.0, 150.0),
            (1, 150.0, 210.0),
            (3, 220.0, 270.0),
            (4, 270.0, 330.0),
            (6, 340.0, 390.0),
            (9, 400.0, 480.0),
        ];

        let sliver: &[(usize, f32, f32)] = &[
            (5, -80.0, 20.0),
            (6, 20.0, 75.0),
            (7, 75.0, 320.0),
            (9, 330.0, 580.0),
        ];

        let unloaded: &[(usize, f32, f32)] =
            &[(0, -100.0, 15.0), (3, 15.0, 120.0), (4, 120.0, 400.0)];

        for (count, prefix, rows, vp_h, scroll, max_s, tail, more, expected) in [
            (4, 0, unscrolled, 700.0, 0.0, 0.0, true, false, 3),
            (6, 0, sliver, 600.0, 480.0, 1500.0, false, false, 2),
            (10, 5, unloaded, 600.0, 200.0, 1200.0, false, true, 6),
        ] {
            let turns = sample_turns(count, prefix);

            assert_eq!(
                resolve_active_turn_index(&turn_query(
                    &turns, rows, vp_h, scroll, max_s, tail, more
                )),
                Some(expected)
            );
        }
    }

    #[test]
    fn minimap_caps_resting_bars_at_15_and_fades_in_more_on_hover() {
        let turns = sample_turns(30, 0);
        let resting = compute_minimap_bars(&turns, Some(14), 700.0, 350.0, 0.0, 0.0, None, false);
        let visible_at_rest: Vec<&ComputedMinimapBar> =
            resting.bars.iter().filter(|b| b.opacity > 0.01).collect();
        assert_eq!(visible_at_rest.len(), MINIMAP_RESTING_MAX_BARS);
        assert_eq!(
            visible_at_rest.iter().filter(|b| b.is_active).count(),
            1,
            "strictly one bar must be active at rest"
        );

        let first_gap = visible_at_rest[1].center_y - visible_at_rest[0].center_y;

        for pair in visible_at_rest.windows(2) {
            let gap = pair[1].center_y - pair[0].center_y;
            assert!(
                (gap - first_gap).abs() < 0.05,
                "resting bar spacing must be uniform: expected {first_gap}, got {gap}"
            );
        }

        let mid =
            compute_minimap_bars(&turns, Some(14), 700.0, 350.0, 0.5, 0.5, Some(350.0), false);

        assert!(
            mid.bars
                .iter()
                .any(|b| !b.is_major && (b.opacity - 0.5).abs() < 0.01)
        );
        assert_eq!(mid.bars.iter().filter(|b| b.is_active).count(), 1);

        let expanded =
            compute_minimap_bars(&turns, Some(14), 700.0, 350.0, 1.0, 1.0, Some(350.0), false);
        assert_eq!(expanded.bars.len(), 30);
        assert!(
            expanded
                .bars
                .iter()
                .all(|b| (b.opacity - 1.0).abs() < 0.001)
        );
        assert_eq!(expanded.bars.iter().filter(|b| b.is_active).count(), 1);
        assert!(expanded.rail_height > resting.rail_height);
    }

    #[test]
    fn fisheye_hover_stretches_pointed_bar_and_tapers_neighbors() {
        let turns = sample_turns(12, 0);
        let baseline = compute_minimap_bars(&turns, Some(0), 700.0, 350.0, 0.0, 0.0, None, false);

        let hovered = compute_minimap_bars(
            &turns,
            Some(0),
            700.0,
            350.0,
            1.0,
            1.0,
            Some(baseline.bars[6].center_y),
            false,
        );

        assert!(hovered.bars[6].is_hovered);
        assert!(hovered.bars[6].width > hovered.bars[5].width);
        assert!(hovered.bars[5].width > hovered.bars[4].width);
        assert!(hovered.bars[4].width > hovered.bars[1].width);
        assert!((hovered.bars[6].width - BAR_HOVER_PEAK_WIDTH_PX).abs() < 0.1);
        assert!((hovered.bars[1].width - BAR_REST_INACTIVE_WIDTH_PX).abs() < 0.1);
    }

    #[gpui::test]
    async fn hovering_and_moving_pointer_within_same_turn_does_not_panic(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
        });
        let (minimap, visual_cx) = cx.add_window_view(|_, cx| MinimapView::new(cx));

        minimap.update(visual_cx, |view, cx| {
            view.sync_state(
                MinimapSyncState {
                    turns: Rc::from(sample_turns(4, 0)),
                    active_turn_index: Some(3),
                    left_gutter_px: 120.0,
                    viewport_height_px: 600.0,
                },
                cx,
            );
        });

        visual_cx.run_until_parked();
        let start = visual_cx
            .debug_bounds("transcript-minimap")
            .expect("minimap rail bounds must render for >= 2 turns")
            .center();

        visual_cx.simulate_mouse_move(start, None, Modifiers::none());
        visual_cx.run_until_parked();
        let initial_turn = minimap.read_with(visual_cx, |view, _| view.hovered_turn_index);

        let nudged = point(start.x, start.y + px(3.0));
        visual_cx.simulate_mouse_move(nudged, None, Modifiers::none());
        visual_cx.run_until_parked();
        assert_eq!(
            minimap.read_with(visual_cx, |view, _| view.hovered_turn_index),
            initial_turn
        );

        for _ in 0..20 {
            visual_cx
                .background_executor
                .advance_clock(Duration::from_millis(16));
            let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
            visual_cx.run_until_parked();

            if ran == 0 {
                break;
            }
        }

        let pointer_y = minimap
            .read_with(visual_cx, |view, _| view.last_frame_params.get())
            .and_then(|frame| frame.animated_pointer_y)
            .expect("animated pointer_y must remain active while hovered");

        assert!(
            (pointer_y - f32::from(nudged.y)).abs() < 1.0,
            "pointer spring must settle onto the nudged y coordinate: expected {}, got {pointer_y}",
            f32::from(nudged.y)
        );
    }
}
