//! Custom GPUI `Element` for mixed inline prose + baseline-aligned rasterized LaTeX formulas.
//!
//! Only instantiated when a paragraph/heading/list-item/table-cell has at least one `Ready`
//! inline formula; all other text stays on `SelectableTextElement`'s fast path.

use std::cell::RefCell;
use std::iter::Peekable;
use std::mem;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;
use std::str::CharIndices;
use std::sync::Arc;

use gpui::{
    App, AvailableSpace, Bounds, Corners, Element, ElementId, Font, GlobalElementId,
    HighlightStyle, Hsla, InspectorElementId, LayoutId, Pixels, ShapedLine, SharedString, Style,
    TextAlign, Window, point, px, relative, size,
};
use nmd_base::text::is_cjk;

use crate::diff_body::build_code_text_runs;
use crate::highlight::HighlightRun;
use crate::markdown::is_cjk_closing_punct;
use crate::math::RenderedMath;
use crate::selection::{
    InlineMathLayout, InlineMathLayoutLine, InlineMathLayoutPiece, SegmentLayout,
    SelectableRunPaintHelper, SelectableRunPaintState, TextSelectionBinding,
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
    paint: Option<SelectableRunPaintState>,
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
        let input_cb = Rc::clone(&input);
        let measured_cb = Rc::clone(&measured);
        let mut style = Style::default();
        style.size.width = relative(1.0).into();

        let layout_id = window.request_measured_layout(
            style,
            move |known_dims, available_space, window, _cx| {
                let wrap_width = SelectableRunPaintHelper::resolve_definite_wrap_width(
                    known_dims.width,
                    available_space.width,
                )
                .unwrap_or(match available_space.width {
                    AvailableSpace::MinContent => px(1.0),
                    _ => px(f32::INFINITY),
                });

                let mut slot = measured_cb.borrow_mut();

                if let Some((cached_w, flow)) = slot.as_ref()
                    && SelectableRunPaintHelper::widths_approx_equal(*cached_w, wrap_width)
                {
                    return size(
                        known_dims
                            .width
                            .unwrap_or_else(|| flow.content_width.min(wrap_width)),
                        flow.total_height,
                    );
                }

                let flow = layout_inline_math_flow(&input_cb, wrap_width, window);

                let out_size = size(
                    known_dims
                        .width
                        .unwrap_or_else(|| flow.content_width.min(wrap_width)),
                    flow.total_height,
                );

                *slot = Some((wrap_width, flow));

                out_size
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
            .filter(|(w, _)| SelectableRunPaintHelper::widths_approx_equal(*w, wrap_width))
            .map(|(_, flow)| flow)
            .unwrap_or_else(|| layout_inline_math_flow(&layout_state.input, wrap_width, window));

        let paint = self.selection.take().map(|binding| {
            let layout_lines = flow
                .lines
                .iter()
                .map(|line| InlineMathLayoutLine {
                    top: bounds.origin.y + line.top,
                    height: line.height,
                    pieces: line
                        .items
                        .iter()
                        .map(|item| match item {
                            WrappedItem::Text(t) => InlineMathLayoutPiece::Text {
                                byte_range: t.byte_range.clone(),
                                x: bounds.origin.x + t.x,
                                width: t.shaped.width,
                                shaped: Box::new(t.shaped.clone()),
                            },
                            WrappedItem::Math(m) => InlineMathLayoutPiece::Math {
                                byte_range: m.byte_range.clone(),
                                x: bounds.origin.x + m.x,
                                width: m.box_width,
                            },
                        })
                        .collect(),
                })
                .collect();

            SelectableRunPaintHelper::prepaint_segment(
                binding,
                SegmentLayout::InlineMath(InlineMathLayout {
                    lines: layout_lines,
                }),
                bounds,
                None,
                mem::take(&mut self.text),
                mem::take(&mut self.links),
                None,
                None,
                window,
            )
        });

        InlineMathPrepaintState { flow, paint }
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
        let base_lh = prepaint.flow.base_line_height;
        let flow = &prepaint.flow;

        SelectableRunPaintHelper::paint_layers(
            prepaint.paint.as_ref(),
            window,
            cx,
            |window, cx| {
                for line in &flow.lines {
                    let line_top = bounds.origin.y + line.top;

                    for item in &line.items {
                        if let WrappedItem::Text(t) = item {
                            let origin = point(bounds.origin.x + t.x, line_top + t.paint_y_offset);

                            let _ = t.shaped.paint_background(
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
            },
            |window, cx| {
                for line in &flow.lines {
                    let line_top = bounds.origin.y + line.top;

                    for item in &line.items {
                        match item {
                            WrappedItem::Text(t) => {
                                let origin =
                                    point(bounds.origin.x + t.x, line_top + t.paint_y_offset);

                                let _ = t.shaped.paint(
                                    origin,
                                    base_lh,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                            WrappedItem::Math(m) => {
                                let img_bounds = Bounds::new(
                                    point(
                                        bounds.origin.x + m.x + px(INLINE_MATH_PAD_X_PX),
                                        line_top + m.img_y_offset,
                                    ),
                                    size(
                                        px(m.rendered.metrics.width_px),
                                        px(m.rendered.metrics.height_px),
                                    ),
                                );

                                let _ = window.paint_image(
                                    img_bounds,
                                    img_bounds,
                                    Corners::default(),
                                    Arc::clone(&m.rendered.render_image),
                                    0,
                                    false,
                                );
                            }
                        }
                    }
                }
            },
        );
    }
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

fn consume_while(
    iter: &mut Peekable<CharIndices<'_>>,
    rel_end: &mut usize,
    mut pred: impl FnMut(char) -> bool,
) {
    while let Some(&(next_rel, next_ch)) = iter.peek() {
        if !pred(next_ch) {
            break;
        }
        iter.next();
        *rel_end = next_rel + next_ch.len_utf8();
    }
}

fn push_text_tokens(text: &str, range: Range<usize>, out: &mut Vec<FlowToken>) {
    let base = range.start;
    let mut iter = text[range].char_indices().peekable();

    while let Some((rel_start, ch)) = iter.next() {
        if ch == '\n' {
            out.push(FlowToken::HardBreak);
            continue;
        }

        let mut rel_end = rel_start + ch.len_utf8();

        if ch.is_whitespace() {
            consume_while(&mut iter, &mut rel_end, |c| c != '\n' && c.is_whitespace());
        } else if is_cjk(ch) {
            if let Some(&(next_rel, next_ch)) = iter.peek()
                && is_cjk_closing_punct(next_ch)
            {
                iter.next();
                rel_end = next_rel + next_ch.len_utf8();
            }
        } else {
            consume_while(&mut iter, &mut rel_end, |c| {
                c != '\n' && !c.is_whitespace() && !is_cjk(c)
            });
            consume_while(&mut iter, &mut rel_end, |c| c != '\n' && c.is_whitespace());
        }

        out.push(FlowToken::Text((base + rel_start)..(base + rel_end)));
    }
}

enum LineSlot {
    Text(Range<usize>),
    Math(Range<usize>, RenderedMath),
}

fn shape_slice(input: &InlineMathMeasureInput, sub: Range<usize>, window: &Window) -> ShapedLine {
    let slice = &input.text[sub.clone()];
    let mut sliced_hl: Vec<HighlightRun> = Vec::new();

    for (range, style) in &input.highlights {
        if range.end <= sub.start {
            continue;
        }
        if range.start >= sub.end {
            break;
        }

        let start = range.start.max(sub.start) - sub.start;
        let end = range.end.min(sub.end) - sub.start;

        if start < end {
            sliced_hl.push((start..end, *style));
        }
    }

    let hl_opt = (!sliced_hl.is_empty()).then_some(sliced_hl.as_slice());
    let runs = build_code_text_runs(slice, hl_opt, &input.font, input.default_fg);

    window.text_system().shape_line(
        SharedString::from(slice.to_string()),
        input.font_size,
        &runs,
        None,
    )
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

fn layout_inline_math_flow(
    input: &InlineMathMeasureInput,
    wrap_width: Pixels,
    window: &Window,
) -> WrappedInlineFlow {
    let base_lh = input.base_line_height;
    let max_w = f32::from(wrap_width);

    let sample = SelectableRunPaintHelper::shape_single_run_line(
        window,
        SharedString::new_static("Hg"),
        &input.font,
        input.font_size,
        input.default_fg,
    );
    let (ascent, descent) = (f32::from(sample.ascent), f32::from(sample.descent));
    let text_baseline = ((f32::from(base_lh) - ascent - descent) * 0.5 + ascent).max(ascent);
    let text_below = (f32::from(base_lh) - text_baseline).max(descent);

    let mut raw_lines: Vec<Vec<LineSlot>> = vec![Vec::new()];
    let mut cur_x: f32 = 0.0;
    let new_line = |raw_lines: &mut Vec<Vec<LineSlot>>, cur_x: &mut f32| {
        raw_lines.push(Vec::new());
        *cur_x = 0.0;
    };

    for token in tokenize_flow_items(input.text.as_ref(), &input.resolved_maths) {
        match token {
            FlowToken::HardBreak => new_line(&mut raw_lines, &mut cur_x),
            FlowToken::Math(range, rendered) => {
                let box_w = rendered.metrics.width_px + 2.0 * INLINE_MATH_PAD_X_PX;

                if cur_x > 0.0 && cur_x + box_w > max_w {
                    new_line(&mut raw_lines, &mut cur_x);
                }

                raw_lines
                    .last_mut()
                    .expect("non-empty")
                    .push(LineSlot::Math(range, rendered));
                cur_x += box_w;
            }
            FlowToken::Text(range) => {
                let shaped = shape_slice(input, range.clone(), window);
                let token_w = f32::from(shaped.width);
                let trimmed = input.text[range.clone()].trim_end_matches(' ');

                let core_w = if trimmed.len() < range.len() && !trimmed.is_empty() {
                    f32::from(shaped.x_for_index(trimmed.len()))
                } else {
                    token_w
                };

                if cur_x > 0.0 && cur_x + core_w > max_w {
                    new_line(&mut raw_lines, &mut cur_x);
                }

                if cur_x == 0.0 && max_w.is_finite() && token_w > max_w && range.len() > 1 {
                    let mut split_start = range.start;

                    while split_start < range.end {
                        let sub = split_start..range.end;
                        let sub_shaped = shape_slice(input, sub.clone(), window);

                        if f32::from(sub_shaped.width) <= max_w {
                            push_merged_text_slot(raw_lines.last_mut().expect("non-empty"), sub);
                            cur_x = f32::from(sub_shaped.width);
                            break;
                        }

                        let cut_raw = sub_shaped.index_for_x(px(max_w)).unwrap_or(1).max(1);
                        let slice_str = &input.text[split_start..range.end];
                        let mut char_cut =
                            slice_str.floor_char_boundary(cut_raw.min(slice_str.len()));

                        if char_cut == 0 {
                            char_cut = slice_str.chars().next().map_or(1, char::len_utf8);
                        }

                        let cut = split_start + char_cut;
                        push_merged_text_slot(
                            raw_lines.last_mut().expect("non-empty"),
                            split_start..cut,
                        );
                        split_start = cut;

                        if split_start < range.end {
                            new_line(&mut raw_lines, &mut cur_x);
                        }
                    }

                    continue;
                }

                push_merged_text_slot(raw_lines.last_mut().expect("non-empty"), range);
                cur_x += token_w;
            }
        }
    }

    let mut lines = Vec::with_capacity(raw_lines.len());
    let mut y_cursor: f32 = 0.0;
    let mut max_line_width: f32 = 0.0;

    for slots in raw_lines {
        let (mut line_ascent, mut line_descent) = (text_baseline, text_below);

        for slot in &slots {
            if let LineSlot::Math(_, rendered) = slot {
                line_ascent = line_ascent.max(rendered.metrics.baseline_px + INLINE_MATH_PAD_Y_PX);
                line_descent = line_descent.max(rendered.metrics.depth_px + INLINE_MATH_PAD_Y_PX);
            }
        }

        let line_height = (line_ascent + line_descent).max(f32::from(base_lh));
        let text_paint_y_offset = line_ascent - text_baseline;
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

                    items.push(WrappedItem::Math(WrappedMathItem {
                        byte_range: range,
                        x: px(x_cursor),
                        box_width: px(box_w),
                        img_y_offset: px(line_ascent - rendered.metrics.baseline_px),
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
