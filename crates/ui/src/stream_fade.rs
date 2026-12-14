//! Incremental streaming text fade-in state machine, burst wave splitter, and highlight merger.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{HighlightStyle, SharedString};
use rustc_hash::FxHashMap;

pub const MAX_STREAM_FADE_CHUNKS: usize = 32;
pub const INITIAL_FADE_MAX_BYTES: usize = 512;
pub const WAVE_SPLIT_THRESHOLD_BYTES: usize = 24;
pub const WAVE_SLICE_TARGET_BYTES: usize = 18;
pub const MAX_WAVE_SLICES: usize = 6;
pub const WAVE_STAGGER_MS: u64 = 18;
pub const MAX_WAVE_STAGGER_MS: u64 = 90;
pub const STREAM_FADE_SETTLE_GRACE_MS: u64 = MAX_WAVE_STAGGER_MS + 80;

/// Per-item streaming fade lifecycle tracked by a streaming text surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamFadeItemState {
    Streaming {
        animate_initial: bool,
        last_update_at: Option<Instant>,
    },
    SettlingUntil(Instant),
}

/// Identifies one selectable text segment within a streaming item.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StreamFadeSegmentKey {
    Auto(u32),
    Keyed(SharedString),
}

/// Persistent per-item, per-segment streaming fade state owned by the view so virtualized
/// list scroll-out and remount never discard progress or replay settled fade-in animations.
#[derive(Debug)]
pub struct StreamFadeStateStore<K> {
    items: FxHashMap<K, FxHashMap<StreamFadeSegmentKey, StreamFadeElementState>>,
}

impl<K> Default for StreamFadeStateStore<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> StreamFadeStateStore<K> {
    pub fn new() -> Self {
        Self {
            items: FxHashMap::default(),
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    #[cfg(test)]
    pub fn item_count(&self) -> usize {
        self.items.len()
    }
}

impl<K: Eq + Hash> StreamFadeStateStore<K> {
    pub fn remove_item<Q>(&mut self, item_id: &Q)
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.items.remove(item_id);
    }

    pub fn retain_items(&mut self, mut predicate: impl FnMut(&K) -> bool) {
        self.items.retain(|item_id, _| predicate(item_id));
    }

    pub fn advance(
        &mut self,
        item_id: &K,
        segment: &StreamFadeSegmentKey,
        text: &str,
        now: Instant,
        params: StreamFadeParams,
    ) -> StreamFadeFrame
    where
        K: Clone,
    {
        if params.duration_ms == 0 {
            return StreamFadeFrame::default();
        }

        if let Some(segments) = self.items.get_mut(item_id)
            && let Some(state) = segments.get_mut(segment)
        {
            return state.advance_with_policy(
                text,
                now,
                params.duration_ms,
                params.allow_delta_fade,
            );
        }

        let mut state =
            StreamFadeElementState::new(text, now, params.animate_initial, params.duration_ms);

        let frame =
            state.advance_with_policy(text, now, params.duration_ms, params.allow_delta_fade);

        self.items
            .entry(item_id.clone())
            .or_default()
            .insert(segment.clone(), state);

        frame
    }
}

/// Read-only view into an active streaming fade table keyed by `K` for a render pass.
pub struct StreamFadeLookup<'a, K> {
    pub items: &'a HashMap<K, StreamFadeItemState>,
    pub states: &'a Rc<RefCell<StreamFadeStateStore<K>>>,
    pub now: Instant,
    pub duration_ms: u64,
    pub frame_interval: Option<Duration>,
}

impl<K> Clone for StreamFadeLookup<'_, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for StreamFadeLookup<'_, K> {}

impl<'a, K: Eq + Hash> StreamFadeLookup<'a, K> {
    pub fn params_for<Q>(&self, item_id: &Q) -> Option<StreamFadeParams>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.duration_ms == 0 {
            return None;
        }

        let stale_window = Duration::from_millis(self.duration_ms + STREAM_FADE_SETTLE_GRACE_MS);

        match self.items.get(item_id)? {
            StreamFadeItemState::Streaming {
                animate_initial,
                last_update_at,
            } => {
                let is_fresh = last_update_at.is_some_and(|updated_at| {
                    self.now.saturating_duration_since(updated_at) < stale_window
                });

                Some(StreamFadeParams {
                    animate_initial: *animate_initial && is_fresh,
                    allow_delta_fade: is_fresh,
                    duration_ms: self.duration_ms,
                    frame_interval: self.frame_interval,
                })
            }
            StreamFadeItemState::SettlingUntil(deadline) if self.now < *deadline => {
                Some(StreamFadeParams {
                    animate_initial: false,
                    allow_delta_fade: true,
                    duration_ms: self.duration_ms,
                    frame_interval: self.frame_interval,
                })
            }
            StreamFadeItemState::SettlingUntil(_) => None,
        }
    }

    pub fn binding_for<'b>(&self, item_id: &'b K) -> Option<StreamFadeBinding<'b, K>>
    where
        'a: 'b,
    {
        let params = self.params_for(item_id)?;

        Some(StreamFadeBinding {
            item_id,
            params,
            states: self.states,
        })
    }
}

/// Borrowed per-item streaming fade context bound to the view's persistent segment store.
pub struct StreamFadeBinding<'a, K> {
    pub item_id: &'a K,
    pub params: StreamFadeParams,
    pub states: &'a Rc<RefCell<StreamFadeStateStore<K>>>,
}

impl<K> Clone for StreamFadeBinding<'_, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for StreamFadeBinding<'_, K> {}

impl<K> StreamFadeBinding<'_, K> {
    pub const fn with_animate_initial(mut self, animate_initial: bool) -> Self {
        self.params.animate_initial = animate_initial;

        self
    }
}

/// Parameters passed to a selectable text segment participating in streaming fade-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFadeParams {
    pub animate_initial: bool,
    pub allow_delta_fade: bool,
    pub duration_ms: u64,
    pub frame_interval: Option<Duration>,
}

impl StreamFadeParams {
    pub const fn with_animate_initial(mut self, animate_initial: bool) -> Self {
        self.animate_initial = animate_initial;

        self
    }
}

/// Fade specification attached to a `SelectableTextElement`.
pub enum StreamFadeSpec<'a, K> {
    Auto(StreamFadeBinding<'a, K>),
    Keyed {
        segment: SharedString,
        binding: StreamFadeBinding<'a, K>,
    },
}

/// Resolved fade configuration bound to the view's persistent segment store.
pub struct StreamFadeConfig<K> {
    pub item_id: K,
    pub segment: StreamFadeSegmentKey,
    pub params: StreamFadeParams,
    pub states: Rc<RefCell<StreamFadeStateStore<K>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamFadeChunk {
    start: usize,
    end: usize,
    started_at: Instant,
}

/// Per-frame output of advancing a segment's streaming fade state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamFadeFrame {
    pub ranges: Vec<(Range<usize>, f32)>,
    pub needs_next_frame: bool,
}

/// Bounded rolling window of actively fading byte ranges for one text segment.
#[derive(Clone, Debug)]
pub struct StreamFadeElementState {
    total_len: usize,
    chunks: Vec<StreamFadeChunk>,
}

impl StreamFadeElementState {
    pub fn new(text: &str, now: Instant, animate_initial: bool, duration_ms: u64) -> Self {
        let len = text.len();

        if !animate_initial || duration_ms == 0 || len == 0 || len > INITIAL_FADE_MAX_BYTES {
            return Self {
                total_len: len,
                chunks: Vec::new(),
            };
        }

        let mut chunks = Vec::new();

        push_wave_chunks(text, 0, len, now, &mut chunks);

        Self {
            total_len: len,
            chunks,
        }
    }

    /// Advances active fade chunks for `text` at `now` and returns the alpha ranges to paint.
    /// Repeated calls with identical `(text.len(), now)` are idempotent.
    pub fn advance(&mut self, text: &str, now: Instant, duration_ms: u64) -> StreamFadeFrame {
        self.advance_with_policy(text, now, duration_ms, true)
    }

    /// Advances active fade chunks for `text` at `now`, optionally snapping newly appended bytes
    /// without starting fresh fade chunks when `allow_delta_fade` is `false` (e.g. stale off-screen
    /// updates scrolled back into view long after streaming paused).
    pub fn advance_with_policy(
        &mut self,
        text: &str,
        now: Instant,
        duration_ms: u64,
        allow_delta_fade: bool,
    ) -> StreamFadeFrame {
        let next_len = text.len();

        if duration_ms == 0 {
            self.total_len = next_len;

            self.chunks.clear();

            return StreamFadeFrame::default();
        }

        let duration = Duration::from_millis(duration_ms);

        self.prune_expired_chunks(now, duration);

        if next_len < self.total_len {
            self.trim_to_len(text, next_len);
        } else if next_len > self.total_len {
            self.sanitize_chunk_boundaries(text);

            if allow_delta_fade {
                let delta_start = text.floor_char_boundary(self.total_len.min(next_len));
                let delta_len = next_len.saturating_sub(delta_start);

                if delta_len > INITIAL_FADE_MAX_BYTES {
                    self.chunks.clear();
                } else if delta_len > 0 {
                    push_wave_chunks(text, delta_start, next_len, now, &mut self.chunks);

                    self.enforce_chunk_limit();
                }
            }

            self.total_len = next_len;
        } else if !self.chunks.is_empty() {
            self.sanitize_chunk_boundaries(text);
        }

        if self.chunks.is_empty() {
            return StreamFadeFrame::default();
        }

        let duration_secs = (duration_ms as f32) / 1000.0;

        let mut ranges = Vec::with_capacity(self.chunks.len());

        for chunk in &self.chunks {
            if chunk.start >= chunk.end || chunk.end > next_len {
                continue;
            }

            let alpha = match now.checked_duration_since(chunk.started_at) {
                None => 0.0,
                Some(elapsed) => {
                    let progress = (elapsed.as_secs_f32() / duration_secs).clamp(0.0, 1.0);

                    ease_out_cubic(progress)
                }
            };

            if alpha < 0.999 {
                ranges.push((chunk.start..chunk.end, alpha));
            }
        }

        StreamFadeFrame {
            ranges,
            needs_next_frame: !self.chunks.is_empty(),
        }
    }

    #[cfg(test)]
    pub fn active_chunk_count(&self) -> usize {
        self.chunks.len()
    }

    fn prune_expired_chunks(&mut self, now: Instant, duration: Duration) {
        if self.chunks.is_empty() {
            return;
        }

        self.chunks.retain(|chunk| {
            !now.checked_duration_since(chunk.started_at)
                .is_some_and(|elapsed| elapsed >= duration)
        });
    }

    fn trim_to_len(&mut self, text: &str, next_len: usize) {
        self.total_len = next_len;

        self.sanitize_chunk_boundaries(text);
    }

    fn sanitize_chunk_boundaries(&mut self, text: &str) {
        let len = text.len();

        let mut prev_end = 0usize;

        self.chunks.retain_mut(|chunk| {
            let start = text.floor_char_boundary(chunk.start.min(len)).max(prev_end);
            let end = text.floor_char_boundary(chunk.end.min(len));

            if start >= end {
                return false;
            }

            chunk.start = start;
            chunk.end = end;
            prev_end = end;

            true
        });
    }

    fn enforce_chunk_limit(&mut self) {
        if self.chunks.len() <= MAX_STREAM_FADE_CHUNKS {
            return;
        }

        let overflow = self.chunks.len() - MAX_STREAM_FADE_CHUNKS;

        self.chunks.drain(0..overflow);
    }
}

/// Merges sorted, non-overlapping streaming fade alpha ranges onto base Markdown/syntax
/// highlights while scaling inline background, underline, and strikethrough alphas in sync.
pub fn apply_stream_fade_to_highlights(
    text: &str,
    base: Vec<(Range<usize>, HighlightStyle)>,
    fade_ranges: &[(Range<usize>, f32)],
) -> Vec<(Range<usize>, HighlightStyle)> {
    if fade_ranges.is_empty() || text.is_empty() {
        return base;
    }

    let text_len = text.len();

    let mut output = Vec::with_capacity(base.len() + fade_ranges.len() * 2);

    let mut base_ix = 0usize;
    let mut fade_ix = 0usize;
    let mut cursor = 0usize;

    while base_ix < base.len() || fade_ix < fade_ranges.len() {
        while base_ix < base.len() && base[base_ix].0.end <= cursor {
            base_ix += 1;
        }

        while fade_ix < fade_ranges.len() && fade_ranges[fade_ix].0.end <= cursor {
            fade_ix += 1;
        }

        let base_entry = base.get(base_ix);
        let fade_entry = fade_ranges.get(fade_ix);

        if base_entry.is_none() && fade_entry.is_none() {
            break;
        }

        let base_active = base_entry.is_some_and(|(range, _)| range.start <= cursor);
        let fade_active = fade_entry.is_some_and(|(range, _)| range.start <= cursor);

        if !base_active && !fade_active {
            let next_base = base_entry.map_or(usize::MAX, |(range, _)| range.start);
            let next_fade = fade_entry.map_or(usize::MAX, |(range, _)| range.start);
            let next_start = next_base.min(next_fade).min(text_len);

            if next_start <= cursor {
                break;
            }

            cursor = next_start;

            continue;
        }

        let mut seg_end = text_len;

        if let Some((range, _)) = base_entry {
            if base_active {
                seg_end = seg_end.min(range.end);
            } else {
                seg_end = seg_end.min(range.start);
            }
        }

        if let Some((range, _)) = fade_entry {
            if fade_active {
                seg_end = seg_end.min(range.end);
            } else {
                seg_end = seg_end.min(range.start);
            }
        }

        let start = text.floor_char_boundary(cursor.min(text_len));
        let end = text.floor_char_boundary(seg_end.min(text_len));

        if start < end {
            match (base_active, fade_active) {
                (true, false) => {
                    if let Some((_, style)) = base_entry {
                        output.push((start..end, *style));
                    }
                }
                (false, true) => {
                    if let Some((_, alpha)) = fade_entry {
                        let mut style = HighlightStyle::default();

                        apply_alpha_to_highlight(&mut style, *alpha);

                        output.push((start..end, style));
                    }
                }
                (true, true) => {
                    if let (Some((_, base_style)), Some((_, alpha))) = (base_entry, fade_entry) {
                        let mut merged = *base_style;

                        apply_alpha_to_highlight(&mut merged, *alpha);

                        output.push((start..end, merged));
                    }
                }
                (false, false) => {}
            }
        }

        if seg_end <= cursor {
            break;
        }

        cursor = seg_end;
    }

    output
}

fn apply_alpha_to_highlight(style: &mut HighlightStyle, alpha: f32) {
    let clamped = alpha.clamp(0.0, 1.0);

    style.fade_out = Some(match style.fade_out {
        Some(existing) => 1.0 - (1.0 - existing.clamp(0.0, 1.0)) * clamped,
        None => 1.0 - clamped,
    });

    if let Some(bg) = style.background_color.as_mut() {
        bg.a *= clamped;
    }

    if let Some(underline) = style.underline.as_mut()
        && let Some(color) = underline.color.as_mut()
    {
        color.a *= clamped;
    }

    if let Some(strike) = style.strikethrough.as_mut()
        && let Some(color) = strike.color.as_mut()
    {
        color.a *= clamped;
    }
}

fn ease_out_cubic(progress: f32) -> f32 {
    let inv = 1.0 - progress.clamp(0.0, 1.0);

    1.0 - inv * inv * inv
}

fn push_wave_chunks(
    text: &str,
    start: usize,
    end: usize,
    now: Instant,
    out: &mut Vec<StreamFadeChunk>,
) {
    let start = text.floor_char_boundary(start.min(text.len()));
    let end = text.floor_char_boundary(end.min(text.len()));

    if start >= end {
        return;
    }

    let delta_len = end - start;

    if delta_len <= WAVE_SPLIT_THRESHOLD_BYTES {
        out.push(StreamFadeChunk {
            start,
            end,
            started_at: now,
        });

        return;
    }

    let desired_slices = (delta_len / WAVE_SLICE_TARGET_BYTES).clamp(2, MAX_WAVE_SLICES);
    let step_ms = WAVE_STAGGER_MS.min(MAX_WAVE_STAGGER_MS / ((desired_slices - 1) as u64).max(1));

    out.reserve(desired_slices);

    let mut cursor = start;
    let mut wave_idx = 0u64;

    for slice_idx in 1..desired_slices {
        let approx = start + (delta_len * slice_idx) / desired_slices;
        let split = snap_wave_split_point(text, cursor, end, approx);

        if split > cursor && split < end {
            out.push(StreamFadeChunk {
                start: cursor,
                end: split,
                started_at: now + Duration::from_millis(wave_idx * step_ms),
            });

            cursor = split;
            wave_idx += 1;
        }
    }

    if cursor < end {
        out.push(StreamFadeChunk {
            start: cursor,
            end,
            started_at: now + Duration::from_millis(wave_idx * step_ms),
        });
    }
}

fn snap_wave_split_point(text: &str, min_bound: usize, max_bound: usize, approx: usize) -> usize {
    let clamped = text.floor_char_boundary(approx.clamp(min_bound, max_bound).min(text.len()));

    if clamped <= min_bound || clamped >= max_bound {
        return clamped;
    }

    // Prefer splitting right after whitespace or break punctuation within a short window so
    // Latin words keep natural kerning while CJK and long identifiers split cleanly at chars.
    let search_start =
        text.floor_char_boundary(clamped.saturating_sub(10).max(min_bound).min(text.len()));

    let search_end = text.ceil_char_boundary((clamped + 10).min(max_bound).min(text.len()));

    let mut best_ws: Option<(usize, usize)> = None;
    let mut best_punct: Option<(usize, usize)> = None;

    for (rel_idx, ch) in text[search_start..search_end].char_indices() {
        let after = search_start + rel_idx + ch.len_utf8();

        if after <= min_bound || after >= max_bound {
            continue;
        }

        let dist = after.abs_diff(clamped);

        if ch.is_whitespace() {
            if best_ws.is_none_or(|(_, best_d)| dist < best_d) {
                best_ws = Some((after, dist));
            }
        } else if is_soft_break_char(ch) && best_punct.is_none_or(|(_, best_d)| dist < best_d) {
            best_punct = Some((after, dist));
        }
    }

    best_ws.or(best_punct).map_or(clamped, |(pos, _)| pos)
}

fn is_soft_break_char(ch: char) -> bool {
    matches!(
        ch,
        '/' | '.'
            | ','
            | ';'
            | ':'
            | '-'
            | '_'
            | '('
            | ')'
            | '['
            | ']'
            | '，'
            | '。'
            | '、'
            | '；'
            | '：'
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use gpui::{
        FontWeight, HighlightStyle, SharedString, StrikethroughStyle, UnderlineStyle, hsla, px,
    };

    use super::{
        INITIAL_FADE_MAX_BYTES, MAX_STREAM_FADE_CHUNKS, STREAM_FADE_SETTLE_GRACE_MS,
        StreamFadeElementState, StreamFadeItemState, StreamFadeLookup, StreamFadeSegmentKey,
        StreamFadeStateStore, apply_stream_fade_to_highlights,
    };

    #[test]
    fn incremental_chunks_fade_smoothly_and_settle_after_duration() {
        let t0 = Instant::now();

        let mut state = StreamFadeElementState::new("Hello", t0, true, 220);

        let frame0 = state.advance("Hello", t0, 220);

        assert!(frame0.needs_next_frame);
        assert_eq!(frame0.ranges.len(), 1);
        assert_eq!(frame0.ranges[0].0, 0..5);
        assert!(frame0.ranges[0].1 < 0.01);

        // Idempotent within the same timestamp and length.
        let frame0_again = state.advance("Hello", t0, 220);

        assert_eq!(frame0_again, frame0);

        let t1 = t0 + Duration::from_millis(80);
        let frame1 = state.advance("Hello world", t1, 220);

        assert!(frame1.needs_next_frame);
        assert_eq!(frame1.ranges.len(), 2);
        assert_eq!(frame1.ranges[0].0, 0..5);
        assert!(frame1.ranges[0].1 > 0.7 && frame1.ranges[0].1 < 0.9);
        assert_eq!(frame1.ranges[1].0, 5..11);
        assert!(frame1.ranges[1].1 < 0.01);

        // First chunk expires at 220ms while second chunk is still fading.
        let t2 = t0 + Duration::from_millis(230);
        let frame2 = state.advance("Hello world", t2, 220);

        assert!(frame2.needs_next_frame);
        assert_eq!(frame2.ranges.len(), 1);
        assert_eq!(frame2.ranges[0].0, 5..11);
        assert!(frame2.ranges[0].1 > 0.9);

        // All chunks settle once 220ms passes after the last chunk.
        let t3 = t1 + Duration::from_millis(220);
        let frame3 = state.advance("Hello world", t3, 220);

        assert!(!frame3.needs_next_frame);
        assert!(frame3.ranges.is_empty());
        assert_eq!(state.active_chunk_count(), 0);
    }

    #[test]
    fn burst_delta_splits_into_staggered_wave_on_word_and_cjk_boundaries() {
        let t0 = Instant::now();

        let mut state = StreamFadeElementState::new("", t0, true, 220);

        let burst = "The streaming runtime merges incremental patches smoothly across frames.";
        let frame0 = state.advance(burst, t0, 220);

        assert!(frame0.needs_next_frame);
        assert!(frame0.ranges.len() >= 3);
        assert_eq!(frame0.ranges.first().expect("first").0.start, 0);
        assert_eq!(frame0.ranges.last().expect("last").0.end, burst.len());

        // Later wave slices remain behind earlier slices at mid-fade.
        let t_mid = t0 + Duration::from_millis(45);
        let frame_mid = state.advance(burst, t_mid, 220);

        assert!(
            frame_mid.ranges.first().expect("first").1 > frame_mid.ranges.last().expect("last").1
        );

        // Verify CJK burst splits strictly on UTF-8 char boundaries.
        let mut cjk_state = StreamFadeElementState::new("", t0, true, 220);

        let cjk =
            "这是一段比较长的中文流式输出测试文本，用来验证波浪渐显切片不会在多字节字符中间断开。";

        let cjk_frame = cjk_state.advance(cjk, t0, 220);

        assert!(cjk_frame.ranges.len() >= 3);

        for (range, _) in &cjk_frame.ranges {
            assert!(cjk.is_char_boundary(range.start));
            assert!(cjk.is_char_boundary(range.end));
        }
    }

    #[test]
    fn large_initial_snapshot_and_zero_duration_start_settled() {
        let t0 = Instant::now();
        let big = "a".repeat(INITIAL_FADE_MAX_BYTES + 10);

        let mut big_state = StreamFadeElementState::new(&big, t0, true, 220);

        let frame_big = big_state.advance(&big, t0, 220);

        assert!(!frame_big.needs_next_frame);
        assert!(frame_big.ranges.is_empty());

        let mut reduced = StreamFadeElementState::new("hello", t0, true, 0);

        let frame_reduced = reduced.advance("hello world", t0, 0);

        assert!(!frame_reduced.needs_next_frame);
        assert!(frame_reduced.ranges.is_empty());

        let mut snapshot = StreamFadeElementState::new("existing text", t0, false, 220);

        let frame_snap = snapshot.advance("existing text", t0, 220);

        assert!(!frame_snap.needs_next_frame);

        let frame_append = snapshot.advance("existing text + new", t0, 220);

        assert!(frame_append.needs_next_frame);
        assert_eq!(frame_append.ranges.len(), 1);
        assert_eq!(frame_append.ranges[0].0, 13..19);
    }

    #[test]
    fn shrink_and_chunk_cap_preserve_utf8_boundaries() {
        let t0 = Instant::now();

        let mut state = StreamFadeElementState::new("", t0, true, 220);
        let mut buf = String::new();

        for idx in 0..(MAX_STREAM_FADE_CHUNKS + 10) {
            buf.push('字');

            let t = t0 + Duration::from_millis(idx as u64);
            let _ = state.advance(&buf, t, 220);
        }

        assert!(state.active_chunk_count() <= MAX_STREAM_FADE_CHUNKS);

        // Simulate markdown closing inline markers that shorten rendered text.
        let shorter = &buf[..buf.len() - "字".len() * 3];
        let frame = state.advance(shorter, t0 + Duration::from_millis(50), 220);

        for (range, _) in &frame.ranges {
            assert!(range.start < range.end);
            assert!(range.end <= shorter.len());
            assert!(shorter.is_char_boundary(range.start));
            assert!(shorter.is_char_boundary(range.end));
        }
    }

    #[test]
    fn highlight_merger_scales_inline_code_link_and_strikethrough_alphas() {
        let text = "see `code` link ~~old~~ end";
        let code_range = 4..10;
        let link_range = 11..15;
        let strike_range = 16..23;

        let base = vec![
            (
                code_range.clone(),
                HighlightStyle {
                    font_weight: Some(FontWeight::MEDIUM),
                    background_color: Some(hsla(0.0, 0.0, 0.5, 0.4)),
                    ..HighlightStyle::default()
                },
            ),
            (
                link_range.clone(),
                HighlightStyle {
                    color: Some(hsla(0.6, 0.8, 0.5, 1.0)),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(hsla(0.6, 0.8, 0.5, 0.6)),
                        wavy: false,
                        dashed: false,
                    }),
                    ..HighlightStyle::default()
                },
            ),
            (
                strike_range.clone(),
                HighlightStyle {
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.0),
                        color: Some(hsla(0.0, 0.0, 0.4, 0.8)),
                    }),
                    ..HighlightStyle::default()
                },
            ),
        ];

        // Fade starts halfway into `code` and runs to the end of text.
        let fade = vec![(7..text.len(), 0.5)];
        let merged = apply_stream_fade_to_highlights(text, base, &fade);

        // Verify strictly sorted, non-overlapping spans.
        for pair in merged.windows(2) {
            assert!(pair[0].0.end <= pair[1].0.start);
        }

        // First half of `code` (4..7) keeps full background alpha.
        let code_settled = merged
            .iter()
            .find(|(r, _)| *r == (4..7))
            .expect("code settled");

        assert_eq!(code_settled.1.fade_out, None);
        assert!((code_settled.1.background_color.expect("bg").a - 0.4).abs() < 1e-4);

        // Second half of `code` (7..10) fades both text and background alpha by 0.5.
        let code_fading = merged
            .iter()
            .find(|(r, _)| *r == (7..10))
            .expect("code fading");

        assert!((code_fading.1.fade_out.expect("fade_out") - 0.5).abs() < 1e-4);
        assert!((code_fading.1.background_color.expect("bg").a - 0.2).abs() < 1e-4);

        // Link underline color alpha scales by 0.5.
        let link_fading = merged
            .iter()
            .find(|(r, _)| *r == link_range)
            .expect("link fading");

        assert!((link_fading.1.underline.expect("ul").color.expect("c").a - 0.3).abs() < 1e-4);

        // Strikethrough color alpha scales by 0.5.
        let strike_fading = merged
            .iter()
            .find(|(r, _)| *r == strike_range)
            .expect("strike fading");

        assert!(
            (strike_fading
                .1
                .strikethrough
                .expect("st")
                .color
                .expect("c")
                .a
                - 0.4)
                .abs()
                < 1e-4
        );
    }

    #[test]
    fn state_store_preserves_settled_progress_and_suppresses_stale_offscreen_deltas() {
        let t0 = Instant::now();
        let duration_ms = 220;

        let mut items = HashMap::new();

        items.insert(
            "a1".to_string(),
            StreamFadeItemState::Streaming {
                animate_initial: true,
                last_update_at: Some(t0),
            },
        );

        let store = Rc::new(RefCell::new(StreamFadeStateStore::<String>::new()));
        let seg = StreamFadeSegmentKey::Auto(0);
        let item_id = "a1".to_string();

        // Initial render starts fading in.
        let lookup0 = StreamFadeLookup {
            items: &items,
            states: &store,
            now: t0,
            duration_ms,
            frame_interval: None,
        };

        let binding0 = lookup0.binding_for(&item_id).expect("active binding");

        let frame0 = store
            .borrow_mut()
            .advance(&item_id, &seg, "Bottom line", t0, binding0.params);

        assert!(frame0.needs_next_frame);
        assert_eq!(frame0.ranges.len(), 1);
        assert!(frame0.ranges[0].1 < 0.05);

        // Advance past fade duration while still inside the item's freshness window:
        // simulating virtualized scroll-out + scroll-back must NOT replay fade-in.
        let t_settled = t0 + Duration::from_millis(duration_ms + 20);

        let lookup_settled = StreamFadeLookup {
            items: &items,
            states: &store,
            now: t_settled,
            duration_ms,
            frame_interval: None,
        };

        let binding_settled = lookup_settled.binding_for(&item_id).expect("still active");

        assert!(
            binding_settled.params.animate_initial,
            "fresh streaming item still enables animate_initial for brand-new segments"
        );

        let frame_remount = store.borrow_mut().advance(
            &item_id,
            &seg,
            "Bottom line",
            t_settled,
            binding_settled.params,
        );

        assert!(!frame_remount.needs_next_frame);
        assert!(frame_remount.ranges.is_empty());

        // Stale off-screen delta after streaming paused past settle grace must snap without fading.
        let t_stale = t0 + Duration::from_millis(duration_ms + STREAM_FADE_SETTLE_GRACE_MS + 50);

        let lookup_stale = StreamFadeLookup {
            items: &items,
            states: &store,
            now: t_stale,
            duration_ms,
            frame_interval: None,
        };

        let binding_stale = lookup_stale.binding_for(&item_id).expect("still streaming");

        assert!(!binding_stale.params.animate_initial);
        assert!(!binding_stale.params.allow_delta_fade);

        let frame_stale_delta = store.borrow_mut().advance(
            &item_id,
            &seg,
            "Bottom line + stale offscreen text",
            t_stale,
            binding_stale.params,
        );

        assert!(!frame_stale_delta.needs_next_frame);
        assert!(frame_stale_delta.ranges.is_empty());

        let new_seg = StreamFadeSegmentKey::Keyed(SharedString::from("thought-1"));

        let frame_stale_new_seg = store.borrow_mut().advance(
            &item_id,
            &new_seg,
            "Stale brand-new segment",
            t_stale,
            binding_stale.params,
        );

        assert!(!frame_stale_new_seg.needs_next_frame);
        assert!(frame_stale_new_seg.ranges.is_empty());

        // Pruning settled items evicts their stored segment states.
        store.borrow_mut().retain_items(|_| false);

        assert_eq!(store.borrow().item_count(), 0);
    }
}
