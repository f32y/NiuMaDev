//! Root window view displaying startup and memory baseline metrics.

#[cfg(test)]
#[path = "main_view/tests.rs"]
mod tests;

use std::time::{Duration, Instant};

use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Render, Rgba,
    StatefulInteractiveElement, Styled, Task, Window, WindowAppearance, WindowControlArea, div, px,
    rgb,
};
use gpui_tokio::Tokio;
use nmt_profiling::memory::{MemorySnapshot, read_process_memory};

use crate::memory::{format_mib, reclaim_unused_memory};
use crate::window::{MACOS_TITLEBAR_LEFT_INSET, TITLEBAR_HEIGHT};

const SIDEBAR_WIDTH: f32 = 232.0;
const INSET_MARGIN: f32 = 8.0;
const CANVAS_RADIUS: f32 = 12.0;

struct MainViewPalette {
    bg_frame: Rgba,
    bg_canvas: Rgba,
    bg_control: Rgba,
    border_subtle: Rgba,
    fg_primary: Rgba,
    fg_muted: Rgba,
    accent: Rgba,
    accent_fg: Rgba,
    ok: Rgba,
}

impl MainViewPalette {
    fn for_appearance(appearance: WindowAppearance) -> Self {
        if is_dark_appearance(appearance) {
            Self {
                bg_frame: rgb(0x111317),
                bg_canvas: rgb(0x181b21),
                bg_control: rgb(0x232730),
                border_subtle: rgb(0x282d37),
                fg_primary: rgb(0xf2f4f8),
                fg_muted: rgb(0x8e96a4),
                accent: rgb(0x5b9bf0),
                accent_fg: rgb(0xffffff),
                ok: rgb(0x22c55e),
            }
        } else {
            Self {
                bg_frame: rgb(0xf8f9fa),
                bg_canvas: rgb(0xffffff),
                bg_control: rgb(0xf1f3f5),
                border_subtle: rgb(0xe6e8ec),
                fg_primary: rgb(0x0a0a0c),
                fg_muted: rgb(0x68707c),
                accent: rgb(0x2f75c3),
                accent_fg: rgb(0xffffff),
                ok: rgb(0x16a34a),
            }
        }
    }
}

/// Top-level application view hosted by the main desktop window.
pub struct MainView {
    cold_start_duration: Duration,
    memory_snapshot: Option<MemorySnapshot>,
    tokio_ready: bool,
    _tokio_probe_task: Task<()>,
}

impl MainView {
    /// Creates the root view and verifies the background Tokio runtime bridge.
    pub fn new(started_at: Instant, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cold_start_duration = started_at.elapsed();
        let memory_snapshot = read_process_memory();
        let probe_task = Tokio::spawn(cx, async {});

        let _tokio_probe_task = cx.spawn(async move |main_view, cx| {
            let ready = probe_task.await.is_ok();
            let refreshed_memory = read_process_memory();

            let _ = main_view.update(cx, |this, cx| {
                this.tokio_ready = ready;
                this.memory_snapshot = refreshed_memory;

                cx.notify();
            });
        });

        Self {
            cold_start_duration,
            memory_snapshot,
            tokio_ready: false,
            _tokio_probe_task,
        }
    }

    pub fn tokio_ready(&self) -> bool {
        self.tokio_ready
    }

    pub fn memory_snapshot(&self) -> Option<MemorySnapshot> {
        self.memory_snapshot
    }

    fn refresh_memory(&mut self, cx: &mut Context<Self>) {
        self.memory_snapshot = read_process_memory();

        cx.notify();
    }

    fn reclaim_and_refresh(&mut self, cx: &mut Context<Self>) {
        reclaim_unused_memory();

        self.memory_snapshot = read_process_memory();

        cx.notify();
    }

    fn render_topbar(
        &self,
        appearance: WindowAppearance,
        palette: &MainViewPalette,
    ) -> impl IntoElement {
        let left_inset = if cfg!(target_os = "macos") {
            px(MACOS_TITLEBAR_LEFT_INSET + 12.0)
        } else {
            px(16.0)
        };

        let mode_label = if is_dark_appearance(appearance) {
            "Dark"
        } else {
            "Light"
        };

        div()
            .flex()
            .items_center()
            .w_full()
            .h(px(TITLEBAR_HEIGHT))
            .bg(palette.bg_frame)
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .w(px(SIDEBAR_WIDTH))
                    .pl(left_inset)
                    .flex()
                    .items_center(),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_between()
                    .pr(px(16.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(13.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.fg_primary)
                                    .child("NiumaTerm"),
                            )
                            .child(div().text_color(palette.fg_muted).child("/"))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.fg_primary)
                                    .child("Native GPUI Baseline"),
                            ),
                    )
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(3.0))
                            .rounded_full()
                            .bg(palette.bg_control)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.fg_muted)
                            .child(mode_label),
                    ),
            )
    }

    fn render_sidebar(&self, palette: &MainViewPalette) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .justify_between()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .px(px(10.0))
            .pb(px(12.0))
            .bg(palette.bg_frame)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(8.0))
                            .bg(palette.bg_control)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.fg_primary)
                            .child("+  New Chat"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(2.0))
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.fg_muted)
                                    .child("NiumaTerm"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(8.0))
                                    .bg(palette.bg_control)
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.fg_primary)
                                    .child("Native GPUI Baseline")
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::NORMAL)
                                            .text_color(palette.fg_muted)
                                            .child("now"),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .text_size(px(13.0))
                    .text_color(palette.fg_muted)
                    .child("Settings"),
            )
    }

    fn render_metric_row(
        palette: &MainViewPalette,
        label: &'static str,
        value: String,
        accent_ok: bool,
        show_divider: bool,
    ) -> impl IntoElement {
        let value_color = if accent_ok {
            palette.ok
        } else {
            palette.fg_primary
        };

        let mut row = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(16.0))
            .py(px(11.0));

        if show_divider {
            row = row.border_b_1().border_color(palette.border_subtle);
        }

        row.child(
            div()
                .text_size(px(13.0))
                .text_color(palette.fg_muted)
                .child(label),
        )
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color)
                .child(value),
        )
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let appearance = window.appearance();
        let palette = MainViewPalette::for_appearance(appearance);
        let cold_start_ms = format!("{:.1} ms", self.cold_start_duration.as_secs_f64() * 1000.0);

        let memory_text = self.memory_snapshot.map_or_else(
            || "N/A".to_string(),
            |sample| format_mib(sample.resident_bytes),
        );

        let tokio_text = if self.tokio_ready {
            "Ready".to_string()
        } else {
            "Starting...".to_string()
        };

        let profiling_text = if nmt_profiling::is_compiled_in() {
            "Compiled In".to_string()
        } else {
            "Zero-Cost Off".to_string()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(palette.bg_frame)
            .text_color(palette.fg_primary)
            .child(self.render_topbar(appearance, &palette))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.render_sidebar(&palette))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .pr(px(INSET_MARGIN))
                            .pb(px(INSET_MARGIN))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .size_full()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(CANVAS_RADIUS))
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .bg(palette.bg_canvas)
                                    .p(px(28.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .w(px(480.0))
                                            .gap(px(16.0))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(4.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(18.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(palette.fg_primary)
                                                            .child("NiumaTerm v3 · 原生 GPUI 基线"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(13.0))
                                                            .text_color(palette.fg_muted)
                                                            .child(
                                                                "一体外框 + 圆角内嵌画布视觉基线 / Native Rust + GPUI",
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .rounded(px(12.0))
                                                    .border_1()
                                                    .border_color(palette.border_subtle)
                                                    .bg(palette.bg_canvas)
                                                    .child(Self::render_metric_row(
                                                        &palette,
                                                        "Window Bootstrap",
                                                        cold_start_ms,
                                                        false,
                                                        true,
                                                    ))
                                                    .child(Self::render_metric_row(
                                                        &palette,
                                                        "Live Process RSS",
                                                        memory_text,
                                                        false,
                                                        true,
                                                    ))
                                                    .child(Self::render_metric_row(
                                                        &palette,
                                                        "Tokio Runtime",
                                                        tokio_text,
                                                        self.tokio_ready,
                                                        true,
                                                    ))
                                                    .child(Self::render_metric_row(
                                                        &palette,
                                                        "Profiling Hooks",
                                                        profiling_text,
                                                        nmt_profiling::is_compiled_in(),
                                                        false,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .justify_end()
                                                    .gap(px(8.0))
                                                    .child(
                                                        div()
                                                            .id("refresh-rss-button")
                                                            .px(px(14.0))
                                                            .py(px(7.0))
                                                            .rounded_full()
                                                            .bg(palette.bg_control)
                                                            .text_size(px(12.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(palette.fg_primary)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                |this, _event, _window, cx| {
                                                                    this.refresh_memory(cx);
                                                                },
                                                            ))
                                                            .child("Refresh RSS"),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("reclaim-memory-button")
                                                            .px(px(14.0))
                                                            .py(px(7.0))
                                                            .rounded_full()
                                                            .bg(palette.accent)
                                                            .text_size(px(12.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(palette.accent_fg)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                |this, _event, _window, cx| {
                                                                    this.reclaim_and_refresh(cx);
                                                                },
                                                            ))
                                                            .child("Reclaim Memory"),
                                                    ),
                                            ),
                                    ),
                            ),
                    ),
            )
    }
}

fn is_dark_appearance(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}
