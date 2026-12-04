//! Developer Diagnostics Overlay (`F12` or `Ctrl+Shift+D`).
//!
//! Completely separated from the main consumer UI: closed by default so everyday users never
//! see FPS counters, tile timings, RAM/cache figures, worker queue depth, or benchmark files.
//! When opened, renders as a crisp floating translucent-slate developer HUD anchored to the
//! bottom-right corner.

use std::collections::VecDeque;
use std::time::Instant;

use gpui::{
    BoxShadow, Context, CursorStyle, FontWeight, Hsla, MouseButton, Point, Rgba, SharedString,
    div, prelude::*, px, rgb, rgba,
};

use super::icons;
use super::theme::{FONT_MONO, FONT_UI, icon};
use super::{BENCH_LABELS, Viewer};
use crate::sys;

pub struct DiagnosticsState {
    pub open: bool,
    pub trace: bool,
    frames: VecDeque<Instant>,
    last_frame: Option<Instant>,
    pub frame_ms: f32,
    pub fps: f32,
    pub render_ms: f32,
    pub tile_ms: f32,
    pub tile_max_ms: f32,
    pub page_ms: f32,
    pub tiles_rendered: u64,
    pub mem_ws_mb: f64,
    pub mem_peak_mb: f64,
    last_mem_poll: Option<Instant>,
}

impl Default for DiagnosticsState {
    fn default() -> Self {
        let open = std::env::var_os("PDFRS_DIAG").is_some();
        let trace = std::env::var_os("PDFRS_TRACE").is_some();
        Self {
            open,
            trace,
            frames: VecDeque::new(),
            last_frame: None,
            frame_ms: 0.0,
            fps: 60.0,
            render_ms: 0.0,
            tile_ms: 0.0,
            tile_max_ms: 0.0,
            page_ms: 0.0,
            tiles_rendered: 0,
            mem_ws_mb: 0.0,
            mem_peak_mb: 0.0,
            last_mem_poll: None,
        }
    }
}

impl DiagnosticsState {
    pub fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.refresh_memory(true);
        }
    }

    pub fn record_frame(&mut self) {
        let now = Instant::now();
        if let Some(prev) = self.last_frame {
            let dt = now.duration_since(prev).as_secs_f32() * 1000.0;
            if dt < 250.0 {
                self.frame_ms = if self.frame_ms == 0.0 { dt } else { self.frame_ms * 0.8 + dt * 0.2 };
            }
        }
        self.last_frame = Some(now);
        self.frames.push_back(now);
        while self.frames.len() > 2 && now.duration_since(self.frames[0]).as_secs_f64() > 1.0 {
            self.frames.pop_front();
        }
        if self.frames.len() >= 2 {
            let span = now.duration_since(self.frames[0]).as_secs_f64();
            if span > 0.0 {
                self.fps = ((self.frames.len() - 1) as f64 / span) as f32;
            }
        }
        if self.open || self.trace {
            self.refresh_memory(false);
        }
    }

    pub fn record_render_us(&mut self, us: u64) {
        let ms = us as f32 / 1000.0;
        self.render_ms = if self.render_ms == 0.0 { ms } else { self.render_ms * 0.7 + ms * 0.3 };
    }

    pub fn record_tile(&mut self, ms: f32, dl_ms: Option<f32>) {
        self.tiles_rendered += 1;
        self.tile_ms = if self.tile_ms == 0.0 { ms } else { self.tile_ms * 0.85 + ms * 0.15 };
        self.tile_max_ms = self.tile_max_ms.max(ms);
        if let Some(d) = dl_ms {
            self.page_ms = d;
        }
    }

    pub fn reset_doc_timings(&mut self) {
        self.page_ms = 0.0;
        self.tile_ms = 0.0;
        self.tile_max_ms = 0.0;
    }

    pub fn refresh_memory(&mut self, force: bool) {
        let now = Instant::now();
        let due = force || self.last_mem_poll.map(|t| now.duration_since(t).as_millis() >= 350).unwrap_or(true);
        if !due {
            return;
        }
        self.last_mem_poll = Some(now);
        let (ws, peak) = sys::memory_mb();
        self.mem_ws_mb = ws;
        self.mem_peak_mb = peak;
    }
}

fn metric_cell(label: &str, value: String, accent: Rgba) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(7.0))
        .bg(rgba(0xFFFFFF08))
        .border_1()
        .border_color(rgba(0xFFFFFF0E))
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(10.5))
                .text_color(rgb(0x8B95A7))
                .child(label.to_string()),
        )
        .child(
            div()
                .font_family(FONT_MONO)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(accent)
                .child(value),
        )
}

fn kv_row(label: &str, value: String) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(11.0))
                .text_color(rgb(0x8B95A7))
                .child(label.to_string()),
        )
        .child(
            div()
                .font_family(FONT_MONO)
                .text_size(px(11.0))
                .text_color(rgb(0xDCE3F0))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(value),
        )
}

/// Renders the floating Developer Diagnostics HUD overlay when `viewer.diag.open` is true.
pub fn render_overlay(viewer: &Viewer, cx: &mut Context<Viewer>) -> Option<impl IntoElement> {
    if !viewer.diag.open {
        return None;
    }

    let d = &viewer.diag;
    let (queued, running) = viewer.engine.load();
    let busy = queued + running > 0;
    let tile_mb = viewer.tabs.tile_bytes() as f64 / 1_048_576.0;
    let img_mb = viewer.tabs.image_cache_bytes() as f64 / 1_048_576.0;
    let tab = viewer.tab();

    let dot_color = if busy { rgb(0xF5B942) } else { rgb(0x3ECF8E) };
    let ink_bright = rgb(0xEEF2F9);
    let ink_dim = rgb(0x8B95A7);

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(12.0))
        .py(px(9.0))
        .border_b_1()
        .border_color(rgba(0xFFFFFF12))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().size(px(7.0)).rounded_full().bg(dot_color))
                .child(icon(icons::ACTIVITY, px(13.0), rgb(0x7CB0FA)))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ink_bright)
                        .child("Diagnostica sviluppo"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgba(0xFFFFFF10))
                        .font_family(FONT_MONO)
                        .text_size(px(10.0))
                        .text_color(ink_dim)
                        .child("F12"),
                )
                .child(
                    div()
                        .id("diag-close")
                        .size(px(22.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor(CursorStyle::PointingHand)
                        .hover(|s| s.bg(rgba(0xFFFFFF16)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.diag.open = false;
                                cx.notify();
                            }),
                        )
                        .child(icon(icons::X, px(13.0), ink_dim)),
                ),
        );

    let metrics_grid = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(6.0))
                .child(metric_cell(
                    "Frame / Render UI",
                    format!("{:.0} fps · {:.1} ms", d.fps.max(1.0), d.render_ms),
                    rgb(0x3ECF8E),
                ))
                .child(metric_cell(
                    "Tile avg / max",
                    format!("{:.1} / {:.1} ms", d.tile_ms, d.tile_max_ms),
                    rgb(0x7CB0FA),
                )),
        )
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(6.0))
                .child(metric_cell(
                    "Cache (tile + img)",
                    format!("{:.0} + {:.0} MB", tile_mb, img_mb),
                    ink_bright,
                ))
                .child(metric_cell(
                    "RAM processo",
                    format!("{:.0} MB (picco {:.0})", d.mem_ws_mb, d.mem_peak_mb),
                    ink_bright,
                )),
        );

    let engine_section = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .pt(px(8.0))
        .border_t_1()
        .border_color(rgba(0xFFFFFF10))
        .child(kv_row(
            "Motore worker",
            format!("{} thread · coda {} · attivi {}", viewer.engine.threads, queued, running),
        ))
        .child(kv_row(
            "Tile totali / annullati",
            format!("{} · {} annullati · DL {:.1} ms", d.tiles_rendered, viewer.engine.cancelled(), d.page_ms),
        ))
        .child(kv_row(
            "Viewport",
            format!("DPR {:.2} · q{} · {} tile visibili", viewer.dpr, tab.layout.scale_q, tab.show.len()),
        ));

    let doc_section = if let Some(doc) = &tab.doc {
        let (pw, ph) = doc.sizes.get(tab.current).copied().unwrap_or((595.0, 842.0));
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .pt(px(8.0))
                .border_t_1()
                .border_color(rgba(0xFFFFFF10))
                .child(kv_row("Documento", doc.name.clone()))
                .child(kv_row(
                    "Struttura",
                    format!("PDF {} · {} pag · apertura {:.1} ms", doc.pdf.doc.version, doc.page_count(), doc.open_ms),
                ))
                .child(kv_row(
                    "Pagina corrente",
                    format!("{} / {} · {:.0} × {:.0} pt · zoom {:.0}%", tab.current + 1, doc.page_count(), pw, ph, tab.zoom * 100.0),
                )),
        )
    } else {
        None
    };

    let bench_section = if !viewer.bench.is_empty() {
        let mut row = div().flex().flex_row().flex_wrap().gap(px(5.0));
        for (i, path) in viewer.bench.iter().enumerate() {
            let label: SharedString = BENCH_LABELS.get(i).copied().unwrap_or("PDF").into();
            let active = tab.doc.as_ref().is_some_and(|doc| &doc.path == path);
            row = row.child(
                div()
                    .id(SharedString::from(format!("diag-bench-{i}")))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(5.0))
                    .cursor(CursorStyle::PointingHand)
                    .bg(if active { rgb(0x1E5AA8) } else { rgba(0xFFFFFF0E) })
                    .hover(|s| s.bg(if active { rgb(0x2467BE) } else { rgba(0xFFFFFF1A) }))
                    .font_family(FONT_UI)
                    .text_size(px(11.0))
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if active { rgb(0xFFFFFF) } else { rgb(0xCBD5E1) })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_bench(i, window, cx);
                        }),
                    )
                    .child(label),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pt(px(8.0))
                .border_t_1()
                .border_color(rgba(0xFFFFFF10))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(10.5))
                        .text_color(ink_dim)
                        .child("Documenti di benchmark (Alt+1..4)"),
                )
                .child(row),
        )
    } else {
        None
    };

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .child(metrics_grid)
        .child(engine_section);

    if let Some(sec) = doc_section {
        body = body.child(sec);
    }
    if let Some(sec) = bench_section {
        body = body.child(sec);
    }

    Some(
        div()
            .id("dev-diagnostics-overlay")
            .absolute()
            .right(px(16.0))
            .bottom(px(16.0))
            .w(px(388.0))
            .rounded(px(12.0))
            .bg(rgba(0x131720EE))
            .border_1()
            .border_color(rgba(0xFFFFFF1C))
            .shadow(vec![BoxShadow {
                color: Hsla::from(rgba(0x00000075)),
                offset: Point { x: px(0.0), y: px(12.0) },
                blur_radius: px(32.0),
                spread_radius: px(-4.0),
            }])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(header)
            .child(body),
    )
}
