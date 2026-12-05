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

struct MainViewPalette {
    bg_app: Rgba,
    bg_panel: Rgba,
    bg_elevated: Rgba,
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
                bg_app: rgb(0x0e1015),
                bg_panel: rgb(0x171b24),
                bg_elevated: rgb(0x1e2430),
                border_subtle: rgb(0x262d3d),
                fg_primary: rgb(0xeef1f7),
                fg_muted: rgb(0x98a2b3),
                accent: rgb(0x3b82f6),
                accent_fg: rgb(0xffffff),
                ok: rgb(0x22c55e),
            }
        } else {
            Self {
                bg_app: rgb(0xffffff),
                bg_panel: rgb(0xffffff),
                bg_elevated: rgb(0xf3f4f6),
                border_subtle: rgb(0xe5e7eb),
                fg_primary: rgb(0x111827),
                fg_muted: rgb(0x6b7280),
                accent: rgb(0x2563eb),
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

    fn render_titlebar(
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
            .justify_between()
            .w_full()
            .h(px(TITLEBAR_HEIGHT))
            .pl(left_inset)
            .pr(px(16.0))
            .border_b_1()
            .border_color(palette.border_subtle)
            .bg(palette.bg_panel)
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.fg_primary)
                    .child("NiumaTerm v3"),
            )
            .child(
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .bg(palette.bg_elevated)
                    .text_size(px(11.0))
                    .text_color(palette.fg_muted)
                    .child(mode_label),
            )
    }

    fn render_metric_row(
        palette: &MainViewPalette,
        label: &'static str,
        value: String,
        accent_ok: bool,
    ) -> impl IntoElement {
        let value_color = if accent_ok {
            palette.ok
        } else {
            palette.fg_primary
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .py(px(6.0))
            .border_b_1()
            .border_color(palette.border_subtle)
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(palette.fg_muted)
                    .child(label),
            )
            .child(
                div()
                    .text_size(px(12.0))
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
            .bg(palette.bg_app)
            .text_color(palette.fg_primary)
            .child(self.render_titlebar(appearance, &palette))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .p(px(24.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w(px(460.0))
                            .p(px(24.0))
                            .rounded(px(16.0))
                            .border_1()
                            .border_color(palette.border_subtle)
                            .bg(palette.bg_panel)
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.fg_primary)
                                            .child("NiumaTerm v3 · 原生 GPUI 基线窗口"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(palette.fg_muted)
                                            .child("你好，字体与窗口基线验证 / Native Rust + GPUI"),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(8.0))
                                    .bg(palette.bg_elevated)
                                    .font_family("SF Mono")
                                    .text_size(px(12.0))
                                    .text_color(palette.fg_primary)
                                    .child("cargo run -p nmt_app --bin NiumaTerm"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(Self::render_metric_row(
                                        &palette,
                                        "Window Bootstrap",
                                        cold_start_ms,
                                        false,
                                    ))
                                    .child(Self::render_metric_row(
                                        &palette,
                                        "Live Process RSS",
                                        memory_text,
                                        false,
                                    ))
                                    .child(Self::render_metric_row(
                                        &palette,
                                        "Tokio Runtime",
                                        tokio_text,
                                        self.tokio_ready,
                                    ))
                                    .child(Self::render_metric_row(
                                        &palette,
                                        "Profiling Hooks",
                                        profiling_text,
                                        nmt_profiling::is_compiled_in(),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(8.0))
                                    .pt(px(4.0))
                                    .child(
                                        div()
                                            .id("refresh-rss-button")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(8.0))
                                            .border_1()
                                            .border_color(palette.border_subtle)
                                            .bg(palette.bg_elevated)
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.fg_primary)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _event, _window, cx| {
                                                this.refresh_memory(cx);
                                            }))
                                            .child("Refresh RSS"),
                                    )
                                    .child(
                                        div()
                                            .id("reclaim-memory-button")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(8.0))
                                            .bg(palette.accent)
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.accent_fg)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _event, _window, cx| {
                                                this.reclaim_and_refresh(cx);
                                            }))
                                            .child("Reclaim Memory"),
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
