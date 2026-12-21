//! Custom GPUI `Element` for mixed inline prose + baseline-aligned rasterized LaTeX formulas.
//!
//! Only instantiated when a paragraph/heading/list-item/table-cell has at least one `Ready`
//! inline formula; all other text stays on `SelectableTextElement`'s fast path.
//!
//! Layout runs once per unique wrap width via a UI-thread `Rc<RefCell<...>>` cache handed from
//! `request_measured_layout` to `prepaint`, avoiding duplicate shaping across Taffy measurement
//! probes and prepaint without introducing any `Arc`/`Mutex` or extra GPUI redraws.

use std::cell::RefCell;
use std::mem;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AvailableSpace, Bounds, Corners, CursorStyle, Element, ElementId, Font, GlobalElementId,
    HighlightStyle, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, Pixels, ShapedLine,
    SharedString, Style, TextAlign, TextRun, Window, fill, point, px, relative, size,
};

use crate::diff_body::build_code_text_runs;
use crate::highlight::HighlightRun;
use crate::math::RenderedMath;
use crate::selection::{
    InlineMathLayout, InlineMathLayoutLine, InlineMathLayoutPiece, RegisteredTextSegment,
    SegmentLayout, TextSegmentId, TextSelectionBinding,
};

const INLINE_MATH_PAD_X_PX: f32 = 1.5;
const INLINE_MATH_PAD_Y_PX: f32 = 1.0;

pub(super) struct InlineMathTextElement {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    links: Vec<(Range<usize>, SharedString)>,
    resolved_maths: Vec<(Range<usize>, RenderedMath)>,
    selection: Option<TextSelectionBinding>,
}

impl InlineMathTextElement {
    pub(super) fn new(
        text: SharedString,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        links: Vec<(Range<usize>, SharedString)>,
        resolved_maths: Vec<(Range<usize>, RenderedMath)>,
        selection: Option<TextSelectionBinding>,
    ) -> Self {
        Self {
            text,
            highlights,
            links,
            resolved_maths,
            selection,
        }
    }
}

struct InlineMathMeasureInput {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    resolved_maths: Vec<(Range<usize>, RenderedMath)>,
    font: Font,
    font_size: Pixels,
    base_line_height: Pixels,
    default_fg: Hsla,
}

#[derive(Clone)]
struct WrappedMathItem {
    byte_range: Range<usize>,
    x: Pixels,
    box_width: Pixels,
    img_y_offset: Pixels,
    rendered: RenderedMath,
}

#[derive(Clone)]
struct WrappedTextItem {
    byte_range: Range<usize>,
    x: Pixels,
    paint_y_offset: Pixels,
    shaped: ShapedLine,
}

#[derive(Clone)]
enum WrappedItem {
    Text(Box<WrappedTextItem>),
    Math(WrappedMathItem),
}

#[derive(Clone)]
struct WrappedLine {
    top: Pixels,
    height: Pixels,
    items: Vec<WrappedItem>,
}

#[derive(Clone)]
struct WrappedInlineFlow {
    content_width: Pixels,
    total_height: Pixels,
    base_line_height: Pixels,
    lines: Vec<WrappedLine>,
}

pub(super) struct InlineMathRequestState {
    input: Rc<InlineMathMeasureInput>,
    measured: Rc<RefCell<Option<(Pixels, WrappedInlineFlow)>>>,
}

pub(super) struct InlineMathPrepaintState {
    flow: WrappedInlineFlow,
    text_hitbox: Option<Hitbox>,
    link_hitboxes: Vec<Hitbox>,
    find_rects: Vec<(Bounds<Pixels>, Hsla)>,
    selection_rects: Vec<Bounds<Pixels>>,
    selection_bg: Hsla,
}

impl Element for InlineMathTextElement {
    type RequestLayoutState = InlineMathRequestState;

    type PrepaintState = InlineMathPrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text_style = window.text_style();
        let rem_size = window.rem_size();
        let font_size = text_style.font_size.to_pixels(rem_size);

        let base_line_height = text_style
            .line_height
            .to_pixels(font_size.into(), rem_size)
            .max(font_size * 1.2);

        let input = Rc::new(InlineMathMeasureInput {
            text: self.text.clone(),
            highlights: mem::take(&mut self.highlights),
            resolved_maths: mem::take(&mut self.resolved_maths),
            font: text_style.font(),
            font_size,
            base_line_height,
            default_fg: text_style.color,
        });

        let measured: Rc<RefCell<Option<(Pixels, WrappedInlineFlow)>>> =
            Rc::new(RefCell::new(None));

        let input_for_measure = Rc::clone(&input);
        let measured_for_cb = Rc::clone(&measured);

        let mut style = Style::default();

        style.size.width = relative(1.0).into();

        let layout_id = window.request_measured_layout(
            style,
            move |known_dims, available_space, window, _cx| {
                let wrap_width = match (known_dims.width, available_space.width) {
                    (Some(w), _) => w.max(px(1.0)),
                    (None, AvailableSpace::Definite(w)) => w.max(px(1.0)),
                    (None, AvailableSpace::MinContent) => px(1.0),
                    (None, AvailableSpace::MaxContent) => px(f32::INFINITY),
                };

                let mut slot = measured_for_cb.borrow_mut();

                if let Some((cached_w, flow)) = slot.as_ref()
                    && widths_match(*cached_w, wrap_width)
                {
                    let out_w = known_dims
                        .width
                        .unwrap_or_else(|| flow.content_width.min(wrap_width));

                    return size(out_w, flow.total_height);
                }

                let flow = layout_inline_math_flow(&input_for_measure, wrap_width, window);

                let out_w = known_dims
                    .width
                    .unwrap_or_else(|| flow.content_width.min(wrap_width));

                let out_h = flow.total_height;

                *slot = Some((wrap_width, flow));

                size(out_w, out_h)
            },
        );

        (layout_id, InlineMathRequestState { input, measured })
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let wrap_width = bounds.size.width.max(px(1.0));

        let flow = layout_state
            .measured
            .borrow_mut()
            .take()
            .filter(|(cached_w, _)| widths_match(*cached_w, wrap_width))
            .map(|(_, flow)| flow)
            .unwrap_or_else(|| layout_inline_math_flow(&layout_state.input, wrap_width, window));

        let mut layout_lines = Vec::with_capacity(flow.lines.len());

        for line in &flow.lines {
            let abs_top = bounds.origin.y + line.top;

            let mut pieces = Vec::with_capacity(line.items.len());

            for item in &line.items {
                match item {
                    WrappedItem::Text(text_item) => {
                        pieces.push(InlineMathLayoutPiece::Text {
                            byte_range: text_item.byte_range.clone(),
                            x: bounds.origin.x + text_item.x,
                            width: text_item.shaped.width,
                            shaped: Box::new(text_item.shaped.clone()),
                        });
                    }
                    WrappedItem::Math(math_item) => {
                        pieces.push(InlineMathLayoutPiece::Math {
                            byte_range: math_item.byte_range.clone(),
                            x: bounds.origin.x + math_item.x,
                            width: math_item.box_width,
                        });
                    }
                }
            }

            layout_lines.push(InlineMathLayoutLine {
                top: abs_top,
                height: line.height,
                pieces,
            });
        }

        let math_layout = InlineMathLayout {
            lines: layout_lines,
        };

        let mut text_hitbox = None;
        let mut link_hitboxes = Vec::new();
        let mut find_rects = Vec::new();
        let mut selection_rects = Vec::new();
        let mut selection_bg = Hsla::default();

        if let Some(mut binding) = self.selection.take() {
            text_hitbox = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));

            if !self.links.is_empty() {
                for (range, _) in &self.links {
                    for rect in math_layout.compute_range_rects(self.text.as_ref(), range.clone()) {
                        link_hitboxes.push(window.insert_hitbox(rect, HitboxBehavior::Normal));
                    }
                }
            }

            if let Some(cfg) = &binding.find_paint {
                for (range, is_active) in &cfg.ranges {
                    let rects = math_layout.compute_range_rects(self.text.as_ref(), range.clone());

                    if *is_active && let Some(first_rect) = rects.first() {
                        cfg.active_rect_out.set(Some(*first_rect));
                    }

                    let color = if *is_active {
                        cfg.active_match_bg
                    } else {
                        cfg.match_bg
                    };

                    for rect in rects {
                        find_rects.push((rect, color));
                    }
                }
            }

            selection_rects = binding
                .selection_range
                .as_ref()
                .map(|range| math_layout.compute_range_rects(self.text.as_ref(), range.clone()))
                .unwrap_or_default();

            selection_bg = binding.selection_bg;

            binding.registry.borrow_mut().push(RegisteredTextSegment {
                id: TextSegmentId {
                    row_key: mem::take(&mut binding.segment_id.row_key),
                    segment_index: binding.segment_id.segment_index,
                },
                row_index: binding.row_index,
                layout: SegmentLayout::InlineMath(math_layout),
                text: mem::take(&mut self.text),
                bounds,
                clipped: false,
                links: mem::take(&mut self.links),
                code_language: None,
                min_fade_alpha: None,
            });
        }

        InlineMathPrepaintState {
            flow,
            text_hitbox,
            link_hitboxes,
            find_rects,
            selection_rects,
            selection_bg,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _layout_state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(ref hitbox) = prepaint.text_hitbox {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }

        for link_hitbox in &prepaint.link_hitboxes {
            window.set_cursor_style(CursorStyle::PointingHand, link_hitbox);
        }

        let base_lh = prepaint.flow.base_line_height;

        // 1. Text-run background pills (e.g. inline code) beneath selection/find highlights.
        for line in &prepaint.flow.lines {
            let line_top = bounds.origin.y + line.top;

            for item in &line.items {
                if let WrappedItem::Text(text_item) = item {
                    let origin = point(
                        bounds.origin.x + text_item.x,
                        line_top + text_item.paint_y_offset,
                    );

                    let _ = text_item.shaped.paint_background(
                        origin,
                        base_lh,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            }
        }

        // 2. Find & selection highlight bars.
        for (rect, color) in &prepaint.find_rects {
            window.paint_quad(fill(*rect, *color).corner_radii(Corners::all(px(3.0))));
        }

        for rect in &prepaint.selection_rects {
            window
                .paint_quad(fill(*rect, prepaint.selection_bg).corner_radii(Corners::all(px(3.0))));
        }

        // 3. Foreground text glyphs and baseline-aligned inline math images.
        for line in &prepaint.flow.lines {
            let line_top = bounds.origin.y + line.top;

            for item in &line.items {
                match item {
                    WrappedItem::Text(text_item) => {
                        let origin = point(
                            bounds.origin.x + text_item.x,
                            line_top + text_item.paint_y_offset,
                        );

                        let _ = text_item.shaped.paint(
                            origin,
                            base_lh,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                    WrappedItem::Math(math_item) => {
                        let img_bounds = Bounds::new(
                            point(
                                bounds.origin.x + math_item.x + px(INLINE_MATH_PAD_X_PX),
                                line_top + math_item.img_y_offset,
                            ),
                            size(
                                px(math_item.rendered.metrics.width_px),
                                px(math_item.rendered.metrics.height_px),
                            ),
                        );

                        let _ = window.paint_image(
                            img_bounds,
                            img_bounds,
                            Corners::default(),
                            Arc::clone(&math_item.rendered.render_image),
                            0,
                            false,
                        );
                    }
                }
            }
        }
    }
}

fn widths_match(a: Pixels, b: Pixels) -> bool {
    let af = f32::from(a);
    let bf = f32::from(b);

    (af.is_infinite() && bf.is_infinite()) || (af - bf).abs() < 0.5
}

enum FlowToken {
    Text(Range<usize>),
    Math(Range<usize>, RenderedMath),
    HardBreak,
}

fn tokenize_flow_items(
    text: &str,
    resolved_maths: &[(Range<usize>, RenderedMath)],
) -> Vec<FlowToken> {
    let mut tokens = Vec::with_capacity(resolved_maths.len() * 4 + 4);
    let mut cursor = 0usize;

    for (math_range, rendered) in resolved_maths {
        let start = math_range.start.min(text.len());
        let end = math_range.end.min(text.len());

        if start < cursor || start >= end {
            continue;
        }

        if start > cursor {
            push_text_tokens(text, cursor..start, &mut tokens);
        }

        tokens.push(FlowToken::Math(start..end, rendered.clone()));

        cursor = end;
    }

    if cursor < text.len() {
        push_text_tokens(text, cursor..text.len(), &mut tokens);
    }

    tokens
}

/// Splits plain text slice `range` into wrap-friendly byte sub-ranges: hard `\n` breaks,
/// individual CJK/fullwidth characters (so CJK wraps smoothly without large gaps), and
/// non-whitespace Latin words with their single trailing space attached.
fn push_text_tokens(text: &str, range: Range<usize>, out: &mut Vec<FlowToken>) {
    let slice = &text[range.clone()];
    let base = range.start;

    let mut iter = slice.char_indices().peekable();

    while let Some((rel_start, ch)) = iter.next() {
        if ch == '\n' {
            out.push(FlowToken::HardBreak);

            continue;
        }

        if ch.is_whitespace() {
            let mut rel_end = rel_start + ch.len_utf8();

            while let Some(&(next_rel, next_ch)) = iter.peek() {
                if next_ch == '\n' || !next_ch.is_whitespace() {
                    break;
                }

                iter.next();

                rel_end = next_rel + next_ch.len_utf8();
            }

            out.push(FlowToken::Text((base + rel_start)..(base + rel_end)));

            continue;
        }

        if is_cjk_breakable(ch) {
            let mut rel_end = rel_start + ch.len_utf8();

            // Keep immediate closing punctuation attached to the preceding CJK character.
            if let Some(&(next_rel, next_ch)) = iter.peek()
                && is_closing_cjk_punct(next_ch)
            {
                iter.next();

                rel_end = next_rel + next_ch.len_utf8();
            }

            out.push(FlowToken::Text((base + rel_start)..(base + rel_end)));

            continue;
        }

        let mut rel_end = rel_start + ch.len_utf8();

        while let Some(&(next_rel, next_ch)) = iter.peek() {
            if next_ch == '\n' || next_ch.is_whitespace() || is_cjk_breakable(next_ch) {
                break;
            }

            iter.next();

            rel_end = next_rel + next_ch.len_utf8();
        }

        // Attach trailing horizontal spaces to the word so line wraps don't start with a space.
        while let Some(&(next_rel, next_ch)) = iter.peek() {
            if next_ch == '\n' || !next_ch.is_whitespace() {
                break;
            }

            iter.next();

            rel_end = next_rel + next_ch.len_utf8();
        }

        out.push(FlowToken::Text((base + rel_start)..(base + rel_end)));
    }
}

fn is_cjk_breakable(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

fn is_closing_cjk_punct(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '、' | '；' | '：' | '！' | '？' | '）' | '】' | '》' | '」' | '』'
    )
}

enum LineSlot {
    Text(Range<usize>),
    Math(Range<usize>, RenderedMath),
}

fn slice_highlights_for_range(
    highlights: &[(Range<usize>, HighlightStyle)],
    sub: Range<usize>,
) -> Vec<HighlightRun> {
    if highlights.is_empty() || sub.start >= sub.end {
        return Vec::new();
    }

    let mut out = Vec::new();

    for (range, style) in highlights {
        if range.end <= sub.start {
            continue;
        }

        if range.start >= sub.end {
            break;
        }

        let start = range.start.max(sub.start) - sub.start;
        let end = range.end.min(sub.end) - sub.start;

        if start < end {
            out.push((start..end, *style));
        }
    }

    out
}

fn shape_slice(input: &InlineMathMeasureInput, range: Range<usize>, window: &Window) -> ShapedLine {
    let slice = &input.text[range.clone()];
    let sliced_hl = slice_highlights_for_range(&input.highlights, range);
    let hl_opt = (!sliced_hl.is_empty()).then_some(sliced_hl.as_slice());

    let runs = build_code_text_runs(slice, hl_opt, &input.font, input.default_fg);

    window.text_system().shape_line(
        SharedString::from(slice.to_string()),
        input.font_size,
        &runs,
        None,
    )
}

fn layout_inline_math_flow(
    input: &InlineMathMeasureInput,
    wrap_width: Pixels,
    window: &Window,
) -> WrappedInlineFlow {
    let base_lh = input.base_line_height;
    let max_w = f32::from(wrap_width);

    // Measure font ascent/descent once to compute GPUI's exact text baseline inside `base_lh`.
    let sample_run = TextRun {
        len: 2,
        font: input.font.clone(),
        color: input.default_fg,
        background_color: None,
        underline: None,
        strikethrough: None,
    };

    let sample = window.text_system().shape_line(
        SharedString::new_static("Hg"),
        input.font_size,
        &[sample_run],
        None,
    );

    let text_ascent = f32::from(sample.ascent);
    let text_descent = f32::from(sample.descent);

    let text_baseline_in_box =
        ((f32::from(base_lh) - text_ascent - text_descent) * 0.5 + text_ascent).max(text_ascent);

    let text_below_baseline = (f32::from(base_lh) - text_baseline_in_box).max(text_descent);

    let tokens = tokenize_flow_items(input.text.as_ref(), &input.resolved_maths);

    let mut raw_lines: Vec<Vec<LineSlot>> = vec![Vec::new()];
    let mut cur_x: f32 = 0.0;

    for token in tokens {
        match token {
            FlowToken::HardBreak => {
                raw_lines.push(Vec::new());

                cur_x = 0.0;
            }
            FlowToken::Math(range, rendered) => {
                let box_w = rendered.metrics.width_px + 2.0 * INLINE_MATH_PAD_X_PX;

                if cur_x > 0.0 && cur_x + box_w > max_w {
                    raw_lines.push(Vec::new());

                    cur_x = 0.0;
                }

                raw_lines
                    .last_mut()
                    .expect("non-empty raw_lines")
                    .push(LineSlot::Math(range, rendered));

                cur_x += box_w;
            }
            FlowToken::Text(range) => {
                let shaped = shape_slice(input, range.clone(), window);
                let token_w = f32::from(shaped.width);

                // Ignore trailing-space overflow when measuring if the non-space core still fits.
                let trimmed_slice = input.text[range.clone()].trim_end_matches(' ');

                let core_w = if trimmed_slice.len() < range.len() && !trimmed_slice.is_empty() {
                    f32::from(shaped.x_for_index(trimmed_slice.len()))
                } else {
                    token_w
                };

                if cur_x > 0.0 && cur_x + core_w > max_w {
                    raw_lines.push(Vec::new());

                    cur_x = 0.0;
                }

                // Split an oversized single token (e.g. a long URL) on character boundaries.
                if cur_x == 0.0 && max_w.is_finite() && token_w > max_w && range.len() > 1 {
                    let mut split_start = range.start;

                    while split_start < range.end {
                        let sub = split_start..range.end;
                        let sub_shaped = shape_slice(input, sub.clone(), window);

                        if f32::from(sub_shaped.width) <= max_w {
                            push_merged_text_slot(
                                raw_lines.last_mut().expect("non-empty raw_lines"),
                                sub,
                            );

                            cur_x = f32::from(sub_shaped.width);

                            break;
                        }

                        let mut cut = sub_shaped.index_for_x(px(max_w)).unwrap_or(1).max(1);

                        // Advance at least one full UTF-8 char to guarantee forward progress.
                        let slice_str = &input.text[split_start..range.end];

                        let mut char_cut = slice_str.floor_char_boundary(cut.min(slice_str.len()));

                        if char_cut == 0 {
                            char_cut = slice_str.chars().next().map_or(1, char::len_utf8);
                        }

                        cut = split_start + char_cut;

                        push_merged_text_slot(
                            raw_lines.last_mut().expect("non-empty raw_lines"),
                            split_start..cut,
                        );

                        split_start = cut;

                        if split_start < range.end {
                            raw_lines.push(Vec::new());

                            cur_x = 0.0;
                        }
                    }

                    continue;
                }

                push_merged_text_slot(raw_lines.last_mut().expect("non-empty raw_lines"), range);

                cur_x += token_w;
            }
        }
    }

    let mut lines = Vec::with_capacity(raw_lines.len());
    let mut y_cursor: f32 = 0.0;
    let mut max_line_width: f32 = 0.0;

    for slots in raw_lines {
        let mut line_ascent = text_baseline_in_box;
        let mut line_descent = text_below_baseline;

        for slot in &slots {
            if let LineSlot::Math(_, rendered) = slot {
                line_ascent = line_ascent.max(rendered.metrics.baseline_px + INLINE_MATH_PAD_Y_PX);
                line_descent = line_descent.max(rendered.metrics.depth_px + INLINE_MATH_PAD_Y_PX);
            }
        }

        let line_height = (line_ascent + line_descent).max(f32::from(base_lh));
        let text_paint_y_offset = line_ascent - text_baseline_in_box;

        let mut items = Vec::with_capacity(slots.len());
        let mut x_cursor: f32 = 0.0;

        for slot in slots {
            match slot {
                LineSlot::Text(range) => {
                    let shaped = shape_slice(input, range.clone(), window);
                    let w = f32::from(shaped.width);

                    items.push(WrappedItem::Text(Box::new(WrappedTextItem {
                        byte_range: range,
                        x: px(x_cursor),
                        paint_y_offset: px(text_paint_y_offset),
                        shaped,
                    })));

                    x_cursor += w;
                }
                LineSlot::Math(range, rendered) => {
                    let box_w = rendered.metrics.width_px + 2.0 * INLINE_MATH_PAD_X_PX;
                    let img_y_offset = line_ascent - rendered.metrics.baseline_px;

                    items.push(WrappedItem::Math(WrappedMathItem {
                        byte_range: range,
                        x: px(x_cursor),
                        box_width: px(box_w),
                        img_y_offset: px(img_y_offset),
                        rendered,
                    }));

                    x_cursor += box_w;
                }
            }
        }

        max_line_width = max_line_width.max(x_cursor);

        lines.push(WrappedLine {
            top: px(y_cursor),
            height: px(line_height),
            items,
        });

        y_cursor += line_height;
    }

    WrappedInlineFlow {
        content_width: px(max_line_width.ceil()),
        total_height: px(y_cursor.max(f32::from(base_lh)).ceil()),
        base_line_height: base_lh,
        lines,
    }
}

fn push_merged_text_slot(line: &mut Vec<LineSlot>, range: Range<usize>) {
    if let Some(LineSlot::Text(prev)) = line.last_mut()
        && prev.end == range.start
    {
        prev.end = range.end;
    } else {
        line.push(LineSlot::Text(range));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::render_math_blocking;

    #[test]
    fn tokenize_preserves_exact_byte_coverage_for_ascii_cjk_and_inline_math() {
        let text = "中文公式 E = mc^2 与 next word";
        let math_start = text.find("E = mc^2").expect("math span");
        let math_end = math_start + "E = mc^2".len();

        let rendered =
            render_math_blocking("E = mc^2", false, 14.0, 0x1a1a_1aff).expect("inline math");

        let tokens = tokenize_flow_items(text, &[(math_start..math_end, rendered)]);

        let mut reconstructed = String::new();
        let mut math_count = 0usize;

        for token in &tokens {
            match token {
                FlowToken::Text(r) => reconstructed.push_str(&text[r.clone()]),
                FlowToken::Math(r, _) => {
                    math_count += 1;

                    reconstructed.push_str(&text[r.clone()]);
                }
                FlowToken::HardBreak => reconstructed.push('\n'),
            }
        }

        assert_eq!(math_count, 1);
        assert_eq!(reconstructed, text);
    }
}
