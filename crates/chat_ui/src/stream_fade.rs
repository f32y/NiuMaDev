//! Incremental streaming text fade-in state machine, burst wave splitter, and highlight merger.

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use gpui::{ElementId, HighlightStyle};
use nmd_protocol::id::TranscriptItemId;

pub const MAX_STREAM_FADE_CHUNKS: usize = 32;
pub const INITIAL_FADE_MAX_BYTES: usize = 512;
pub const WAVE_SPLIT_THRESHOLD_BYTES: usize = 24;
pub const WAVE_SLICE_TARGET_BYTES: usize = 18;
pub const MAX_WAVE_SLICES: usize = 6;
pub const WAVE_STAGGER_MS: u64 = 18;
pub const MAX_WAVE_STAGGER_MS: u64 = 90;
pub const STREAM_FADE_SETTLE_GRACE_MS: u64 = MAX_WAVE_STAGGER_MS + 80;

/// Per-item streaming fade lifecycle tracked by `ChatView`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamFadeItemState {
    Streaming { animate_initial: bool },
    SettlingUntil(Instant),
}

/// Read-only view into `ChatView`'s active streaming fade table for a render pass.
#[derive(Clone, Copy)]
pub struct StreamFadeLookup<'a> {
    pub items: &'a HashMap<TranscriptItemId, StreamFadeItemState>,
    pub now: Instant,
    pub duration_ms: u64,
}

impl StreamFadeLookup<'_> {
    pub fn params_for(&self, item_id: &TranscriptItemId) -> Option<StreamFadeParams> {
        if self.duration_ms == 0 {
            return None;
        }

        match self.items.get(item_id)? {
            StreamFadeItemState::Streaming { animate_initial } => Some(StreamFadeParams {
                animate_initial: *animate_initial,
                duration_ms: self.duration_ms,
            }),
            StreamFadeItemState::SettlingUntil(deadline) if self.now < *deadline => {
                Some(StreamFadeParams {
                    animate_initial: false,
                    duration_ms: self.duration_ms,
                })
            }
            StreamFadeItemState::SettlingUntil(_) => None,
        }
    }
}

/// Parameters passed to a selectable text segment participating in streaming fade-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFadeParams {
    pub animate_initial: bool,
    pub duration_ms: u64,
}

impl StreamFadeParams {
    pub const fn with_animate_initial(mut self, animate_initial: bool) -> Self {
        self.animate_initial = animate_initial;

        self
    }
}

/// Fade specification attached to a `SelectableTextElement`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamFadeSpec {
    Auto(StreamFadeParams),
    Keyed {
        id: ElementId,
        params: StreamFadeParams,
    },
}

/// Resolved fade configuration with a stable GPUI element identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFadeConfig {
    pub id: ElementId,
    pub params: StreamFadeParams,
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
    settled_end: usize,
    chunks: Vec<StreamFadeChunk>,
}

impl StreamFadeElementState {
    pub fn new(text: &str, now: Instant, animate_initial: bool, duration_ms: u64) -> Self {
        let len = text.len();

        if !animate_initial || duration_ms == 0 || len == 0 || len > INITIAL_FADE_MAX_BYTES {
            return Self {
                total_len: len,
                settled_end: len,
                chunks: Vec::new(),
            };
        }

        let mut chunks = Vec::new();

        push_wave_chunks(text, 0, len, now, &mut chunks);

        Self {
            total_len: len,
            settled_end: 0,
            chunks,
        }
    }

    /// Advances active fade chunks for `text` at `now` and returns the alpha ranges to paint.
    /// Repeated calls with identical `(text.len(), now)` are idempotent.
    pub fn advance(&mut self, text: &str, now: Instant, duration_ms: u64) -> StreamFadeFrame {
        let next_len = text.len();

        if duration_ms == 0 {
            self.total_len = next_len;
            self.settled_end = next_len;

            self.chunks.clear();

            return StreamFadeFrame::default();
        }

        let duration = Duration::from_millis(duration_ms);

        self.prune_expired_chunks(now, duration);

        if next_len < self.total_len {
            self.trim_to_len(text, next_len);
        } else if next_len > self.total_len {
            self.sanitize_chunk_boundaries(text);

            let delta_start = floor_char_boundary(text, self.total_len);
            let delta_len = next_len.saturating_sub(delta_start);

            if delta_len > INITIAL_FADE_MAX_BYTES {
                self.chunks.clear();

                self.settled_end = next_len;
            } else if delta_len > 0 {
                push_wave_chunks(text, delta_start, next_len, now, &mut self.chunks);

                self.enforce_chunk_limit();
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

    pub fn active_chunk_count(&self) -> usize {
        self.chunks.len()
    }

    fn prune_expired_chunks(&mut self, now: Instant, duration: Duration) {
        if self.chunks.is_empty() {
            return;
        }

        let mut settled_end = self.settled_end;

        self.chunks.retain(|chunk| {
            let expired = now
                .checked_duration_since(chunk.started_at)
                .is_some_and(|elapsed| elapsed >= duration);

            if expired {
                settled_end = settled_end.max(chunk.end);
            }

            !expired
        });

        self.settled_end = settled_end;
    }

    fn trim_to_len(&mut self, text: &str, next_len: usize) {
        self.total_len = next_len;
        self.settled_end = floor_char_boundary(text, self.settled_end.min(next_len));

        self.sanitize_chunk_boundaries(text);
    }

    fn sanitize_chunk_boundaries(&mut self, text: &str) {
        let len = text.len();

        let mut prev_end = 0usize;

        self.chunks.retain_mut(|chunk| {
            let start = floor_char_boundary(text, chunk.start.min(len)).max(prev_end);
            let end = floor_char_boundary(text, chunk.end.min(len));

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

        if let Some(last_evicted) = self.chunks.get(overflow - 1) {
            self.settled_end = self.settled_end.max(last_evicted.end);
        }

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

        let start = floor_char_boundary(text, cursor.min(text_len));
        let end = floor_char_boundary(text, seg_end.min(text_len));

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
    let start = floor_char_boundary(text, start);
    let end = floor_char_boundary(text, end);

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

    let mut slice_bounds = Vec::with_capacity(desired_slices);
    let mut cursor = start;

    for slice_idx in 1..desired_slices {
        let approx = start + (delta_len * slice_idx) / desired_slices;
        let split = snap_wave_split_point(text, cursor, end, approx);

        if split > cursor && split < end {
            slice_bounds.push(cursor..split);

            cursor = split;
        }
    }

    if cursor < end {
        slice_bounds.push(cursor..end);
    }

    for (idx, range) in slice_bounds.into_iter().enumerate() {
        out.push(StreamFadeChunk {
            start: range.start,
            end: range.end,
            started_at: now + Duration::from_millis((idx as u64) * step_ms),
        });
    }
}

fn snap_wave_split_point(text: &str, min_bound: usize, max_bound: usize, approx: usize) -> usize {
    let clamped = floor_char_boundary(text, approx.clamp(min_bound, max_bound));

    if clamped <= min_bound || clamped >= max_bound {
        return clamped;
    }

    // Prefer splitting right after whitespace or break punctuation within a short window so
    // Latin words keep natural kerning while CJK and long identifiers split cleanly at chars.
    let search_start = floor_char_boundary(text, clamped.saturating_sub(10).max(min_bound));
    let search_end = ceil_char_boundary(text, (clamped + 10).min(max_bound));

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

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());

    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }

    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());

    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }

    index
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui::{FontWeight, HighlightStyle, StrikethroughStyle, UnderlineStyle, hsla, px};

    use super::{
        INITIAL_FADE_MAX_BYTES, MAX_STREAM_FADE_CHUNKS, StreamFadeElementState,
        apply_stream_fade_to_highlights,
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
}
