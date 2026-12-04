//! Native Windows PDF Viewer UI built on Rune.
//!
//! Combines:
//! - Continuous multi-page tiled scroll UX & async engine (512 px tiles, low-res previews,
//!   scaled zoom stand-ins, pointer-anchored Ctrl+Wheel zoom, keyboard & sidebar auto-follow).
//! - Studio Graphite visual design (quiet 3-zone topbar, unified center navigation/zoom island,
//!   segmented benchmark switcher, strictly clipped thumbnail cards, zero-halo dark-page framing,
//!   compact `LiveText` telemetry pill, drag-and-drop PDF opening, drag-to-pan, Monitor #1 launch).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use rune::{
    col, el, row, spacer, text, text_input, App, AppSpec, Color, Cursor, Cx, Drag, El,
    ImageFilter, Key, KeyEvent, LiveText, Phase, Pixels, ScrollPos, ScrollSpec, SurfaceFit,
    TextEdit, TextStyle, Tx, WheelEvent, WindowOptions,
};

use crate::cli;
use crate::engine::{DocState, Engine, JobKey, Msg, Waker, TILE};
use crate::sys;

/// Password modals: unlock prompt for encrypted PDFs and the "Proteggi" export dialog.
#[path = "ui_password.rs"]
mod password;

const MARGIN: f32 = 24.0;
const GAP: f32 = 16.0;
const TOOLBAR_H: f32 = 48.0;
const STATUSBAR_H: f32 = 28.0;
const SIDEBAR_W: f32 = 196.0;
const THUMB_W: f32 = 140.0;
const THUMB_CARD_W: f32 = 166.0;
const THUMB_PAD_TOP: f32 = 8.0;
const THUMB_PAD_BOT: f32 = 6.0;
const THUMB_LABEL_GAP: f32 = 5.0;
const THUMB_LABEL_H: f32 = 15.0;
const THUMB_GAP: f32 = 8.0;
const TILE_BUDGET: usize = 256 << 20;
const ZOOMS: [f32; 20] = [
    0.1, 0.17, 0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0,
    5.0, 6.0, 8.0,
];
const BENCH_LABELS: [&str; 4] = ["Iron Planter", "Domino", "Complementi", "OndaDomino"];

// ============================================================================
// Studio Graphite Design Tokens (neutral charcoal, quiet chrome, crisp focus)
// ============================================================================

fn srgb_to_lin(u: u8) -> f32 {
    let x = u as f32 / 255.0;
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn hex(h: &str) -> Color {
    let s = h.trim_start_matches('#');
    if s.len() == 6 {
        if let Ok(v) = u32::from_str_radix(s, 16) {
            return Color {
                r: srgb_to_lin(((v >> 16) & 0xFF) as u8),
                g: srgb_to_lin(((v >> 8) & 0xFF) as u8),
                b: srgb_to_lin((v & 0xFF) as u8),
                a: 1.0,
            };
        }
    }
    Color::BLACK
}

struct Palette {
    stage: Color,
    chrome: Color,
    rail: Color,
    surface: Color,
    surface_hover: Color,
    surface_active: Color,
    hairline: Color,
    page_border: Color,
    ink: Color,
    ink_dim: Color,
    ink_subtle: Color,
    accent: Color,
    accent_ring: Color,
    good: Color,
    danger: Color,
}

fn palette() -> Palette {
    Palette {
        stage: hex("#121214"),
        chrome: hex("#1B1B1E"),
        rail: hex("#161619"),
        surface: hex("#242429"),
        surface_hover: hex("#2E2E35"),
        surface_active: hex("#34343D"),
        hairline: hex("#29292F"),
        page_border: hex("#32323A"),
        ink: hex("#ECECF0"),
        ink_dim: hex("#8E8E98"),
        ink_subtle: hex("#65656F"),
        accent: hex("#4C8DFF"),
        accent_ring: hex("#4C8DFF").alpha(0.16),
        good: hex("#3ECF8E"),
        danger: hex("#F87171"),
    }
}

fn font_ui(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

fn font_num(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).features("'tnum' 1")
}

/// Values written from layout / scroll callbacks (which cannot touch app state) and read in `poll`.
#[derive(Default)]
struct SyncBridge {
    sx: AtomicU32,
    sy: AtomicU32,
    thumbs_y: AtomicU32,
    thumbs_h: AtomicU32,
    dpr: AtomicU32,
    /// Longest `view` build since the last HUD refresh, in microseconds.
    view_us: AtomicU32,
}

fn put(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}
fn get(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fit {
    None,
    Width,
    Page,
}

/// A page rectangle in content space, device pixels.
#[derive(Clone, Copy, Default)]
struct PageBox {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Default)]
struct Layout {
    /// Device pixels per PDF point, in 1/1000.
    scale_q: u32,
    pages: Vec<PageBox>,
    w: i32,
    h: i32,
}

struct TileEntry {
    pixels: Pixels,
    w: u32,
    h: u32,
    used: u64,
}

struct ShowTile {
    page: u32,
    tx: u32,
    ty: u32,
    w: u32,
    h: u32,
    pixels: Pixels,
}

/// A tile of the previous zoom level, kept on screen (scaled) until the new tiles arrive.
struct OldTile {
    page: usize,
    /// Rectangle in page points.
    rect: [f32; 4],
    pixels: Pixels,
    id: u64,
}

/// Precomputed thumbnail card placement inside the virtualized sidebar.
#[derive(Clone, Copy)]
struct ThumbBox {
    y: f32,
    img_h: f32,
    card_h: f32,
}

#[derive(Default)]
struct Hud {
    frames: VecDeque<f64>,
    last_t: f64,
    last_instant: Option<Instant>,
    frame_ms: f32,
    fps: f32,
    ui_ms: f32,
    poll_us: u32,
    tile_ms: f32,
    tile_max_ms: f32,
    page_ms: f32,
    tiles: u64,
    next: f64,
    pill_text: String,
    detail_text: String,
    was_busy: bool,
}

pub struct Viewer {
    engine: Engine,
    bridge: Arc<SyncBridge>,
    waker: Option<Waker>,
    sync: bool,
    generation: u64,
    doc: Option<Arc<DocState>>,
    loading: Option<String>,
    error: Option<String>,
    zoom: f32,
    fit: Fit,
    dpr: f32,
    layout: Layout,
    vw: f32,
    vh: f32,
    sx: f32,
    sy: f32,
    pending: Option<(f32, f32, bool)>,
    expect: Option<(f32, f32, u8)>,
    glide_y: Option<(f32, f64)>,
    dragging: bool,
    drag_start_scroll: (f32, f32),
    dirty: bool,
    refit: bool,
    tiles: HashMap<JobKey, TileEntry>,
    tile_bytes: usize,
    tick: u64,
    previews: Vec<Option<Pixels>>,
    show: Vec<ShowTile>,
    old: Vec<OldTile>,
    old_until: f64,
    vis: (usize, usize),
    missing_visible: usize,
    current: usize,
    sig: u64,
    page_edit: TextEdit,
    sidebar: bool,
    thumbs: Vec<ThumbBox>,
    thumbs_h: f32,
    thumb_follow: Option<f32>,
    hud: Hud,
    live_hud: LiveText,
    live_detail: LiveText,
    now: f64,
    dialog: Option<mpsc::Receiver<Option<String>>>,
    bench: Vec<String>,
    title: Option<String>,
    trace: bool,
    /// State of the password modals (see `ui_password.rs`).
    pw: password::PasswordUi,
}

fn init() -> Viewer {
    let sync = rune::is_headless();
    let threads = if sync { 0 } else { Engine::default_threads() };
    let mut v = Viewer {
        engine: Engine::new(threads),
        bridge: Arc::new(SyncBridge::default()),
        waker: None,
        sync,
        generation: 0,
        doc: None,
        loading: None,
        error: None,
        zoom: 1.0,
        fit: Fit::Width,
        dpr: 1.0,
        layout: Layout::default(),
        vw: 1440.0 - SIDEBAR_W,
        vh: 900.0 - TOOLBAR_H - STATUSBAR_H,
        sx: 0.0,
        sy: 0.0,
        pending: None,
        expect: None,
        glide_y: None,
        dragging: false,
        drag_start_scroll: (0.0, 0.0),
        dirty: true,
        refit: true,
        tiles: HashMap::new(),
        tile_bytes: 0,
        tick: 0,
        previews: Vec::new(),
        show: Vec::new(),
        old: Vec::new(),
        old_until: 0.0,
        vis: (0, 0),
        missing_visible: 0,
        current: 0,
        sig: 0,
        page_edit: TextEdit::new("1"),
        sidebar: true,
        thumbs: Vec::new(),
        thumbs_h: 0.0,
        thumb_follow: None,
        hud: Hud {
            pill_text: "60 fps  ·  0.0 ms".into(),
            detail_text: "Ctrl+Rotella zoom  ·  Trascina PDF per aprire".into(),
            ..Hud::default()
        },
        live_hud: LiveText::new("60 fps  ·  0.0 ms"),
        live_detail: LiveText::new("Ctrl+Rotella zoom  ·  Trascina PDF per aprire"),
        now: 0.0,
        dialog: None,
        bench: cli::bench_paths(),
        title: None,
        trace: std::env::var_os("PDFRS_TRACE").is_some(),
        pw: password::PasswordUi::default(),
    };
    put(&v.bridge.dpr, 1.0);
    let arg = rune::extra_args()
        .iter()
        .find(|a| !a.starts_with("--") && a.to_ascii_lowercase().ends_with(".pdf"))
        .cloned();
    if let Some(path) = arg.or_else(|| v.bench.first().cloned()) {
        v.open_path(&path);
    }
    v
}

impl Viewer {
    fn open_path(&mut self, path: &str) {
        self.open_path_with(path, None);
    }

    /// Opens `path`; `password` unlocks an encrypted document. A missing or wrong password
    /// brings up the unlock prompt (`ui_password.rs`) instead of an error.
    fn open_path_with(&mut self, path: &str, password: Option<String>) {
        self.generation += 1;
        self.error = None;
        self.pw.opening(path);
        let name = std::path::Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());
        if self.sync {
            match DocState::open_with_password(path, password.as_deref(), self.generation) {
                Ok(d) => self.install(Arc::new(d)),
                Err(e) => {
                    if !self.password_needed(&e) {
                        self.doc = None;
                        self.error = Some(e.to_string());
                    }
                }
            }
        } else {
            self.loading = Some(name);
            self.engine.open_with_password(path.to_string(), password, self.generation);
        }
        self.dirty = true;
    }

    fn open_bench(&mut self, i: usize) {
        if let Some(p) = self.bench.get(i).cloned() {
            self.open_path(&p);
        }
    }

    fn open_dialog(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.dialog = Some(rx);
        let waker = self.waker.clone();
        let dir = self
            .doc
            .as_ref()
            .and_then(|d| std::path::Path::new(&d.path).parent().map(|p| p.to_string_lossy().to_string()))
            .or_else(|| cli::bench_dir().map(|p| p.to_string_lossy().to_string()));
        let _ = std::thread::Builder::new().name("open-dialog".into()).spawn(move || {
            let r = sys::open_file_dialog(dir.as_deref());
            let _ = tx.send(r);
            if let Some(w) = waker {
                w();
            }
        });
    }

    fn install(&mut self, doc: Arc<DocState>) {
        self.engine.clear();
        let garbage = (
            std::mem::take(&mut self.tiles),
            std::mem::take(&mut self.show),
            std::mem::take(&mut self.old),
            std::mem::replace(&mut self.previews, vec![None; doc.page_count()]),
            self.doc.take(),
        );
        if self.sync {
            drop(garbage);
        } else {
            let _ = std::thread::Builder::new().name("pdf-drop".into()).spawn(move || drop(garbage));
        }
        self.tile_bytes = 0;
        self.loading = None;
        self.error = None;
        self.pw.document_opened();
        self.title = Some(format!("{} \u{2014} PDF Viewer", doc.name));

        // Precompute virtualized thumbnail card positions.
        self.thumbs.clear();
        let mut y = 12.0;
        for (w, h) in &doc.sizes {
            let img_h = (THUMB_W * h / w.max(1.0)).clamp(48.0, 220.0);
            let card_h = THUMB_PAD_TOP + img_h + THUMB_LABEL_GAP + THUMB_LABEL_H + THUMB_PAD_BOT;
            self.thumbs.push(ThumbBox { y, img_h, card_h });
            y += card_h + THUMB_GAP;
        }
        self.thumbs_h = y + 8.0;

        self.hud.page_ms = 0.0;
        self.hud.tile_ms = 0.0;
        self.hud.tile_max_ms = 0.0;
        self.doc = Some(doc);
        self.current = 0;
        self.page_edit = TextEdit::new("1");
        self.fit = Fit::Width;
        self.zoom = self.fit_zoom().unwrap_or(1.0);
        self.relayout();
        self.sx = 0.0;
        self.sy = 0.0;
        self.pending = Some((0.0, 0.0, false));
        self.thumb_follow = Some(0.0);
        self.dirty = true;
    }

    fn fit_zoom(&self) -> Option<f32> {
        let doc = self.doc.as_ref()?;
        match self.fit {
            Fit::None => None,
            Fit::Width => {
                let maxw = doc.sizes.iter().map(|s| s.0).fold(1.0f32, f32::max);
                Some(((self.vw - 2.0 * MARGIN - 2.0) / maxw).clamp(0.05, 12.0))
            }
            Fit::Page => {
                let (w, h) = doc.sizes.get(self.current).copied().unwrap_or((595.0, 842.0));
                Some(((self.vw - 2.0 * MARGIN) / w).min((self.vh - 2.0 * MARGIN) / h).clamp(0.05, 12.0))
            }
        }
    }

    fn relayout(&mut self) {
        let Some(doc) = self.doc.clone() else {
            self.layout = Layout::default();
            return;
        };
        let dpr = self.dpr.max(0.25);
        let scale_q = ((self.zoom * dpr * 1000.0).round() as u32).clamp(20, 64_000);
        let s = scale_q as f32 / 1000.0;
        let margin = (MARGIN * dpr).round() as i32;
        let gap = (GAP * dpr).round() as i32;
        let vw_px = (self.vw * dpr).floor() as i32;
        let sizes: Vec<(i32, i32)> = (0..doc.page_count()).map(|i| doc.page_px(i, s)).collect();
        let maxw = sizes.iter().map(|s| s.0).max().unwrap_or(1);
        let cw = (maxw + 2 * margin).max(vw_px);
        let mut y = margin;
        let mut pages = Vec::with_capacity(sizes.len());
        for (w, h) in sizes {
            pages.push(PageBox { x: (cw - w) / 2, y, w, h });
            y += h + gap;
        }
        if scale_q != self.layout.scale_q && self.layout.scale_q != 0 && !self.show.is_empty() {
            if self.missing_visible == 0 || self.old.is_empty() {
                let os = self.layout.scale_q as f32 / 1000.0;
                let t = TILE as f32;
                self.old = self
                    .show
                    .iter()
                    .map(|st| OldTile {
                        page: st.page as usize,
                        rect: [st.tx as f32 * t / os, st.ty as f32 * t / os, st.w as f32 / os, st.h as f32 / os],
                        pixels: st.pixels.clone(),
                        id: ((st.page as u64) << 44) ^ ((self.layout.scale_q as u64) << 24) ^ ((st.tx as u64) << 12) ^ st.ty as u64,
                    })
                    .collect();
            }
            self.old_until = self.now + 2.0;
        }
        self.layout = Layout { scale_q, pages, w: cw, h: (y - gap + margin).max(1) };
        self.dirty = true;
    }

    fn locate(&self, x: f32, y: f32) -> (usize, f32, f32) {
        let (px, py) = (x * self.dpr, y * self.dpr);
        let pages = &self.layout.pages;
        if pages.is_empty() {
            return (0, 0.0, 0.0);
        }
        let mut idx = pages.partition_point(|b| (b.y + b.h) as f32 <= py);
        if idx >= pages.len() {
            idx = pages.len() - 1;
        }
        let b = pages[idx];
        (idx, (px - b.x as f32) / b.w.max(1) as f32, (py - b.y as f32) / b.h.max(1) as f32)
    }

    fn place(&self, at: (usize, f32, f32)) -> (f32, f32) {
        match self.layout.pages.get(at.0) {
            Some(b) => ((b.x as f32 + at.1 * b.w as f32) / self.dpr, (b.y as f32 + at.2 * b.h as f32) / self.dpr),
            None => (0.0, 0.0),
        }
    }

    fn max_scroll(&self) -> (f32, f32) {
        (
            (self.layout.w as f32 / self.dpr - self.vw).max(0.0),
            (self.layout.h as f32 / self.dpr - self.vh).max(0.0),
        )
    }

    fn scroll_to(&mut self, x: f32, y: f32, smooth: bool) {
        let (mx, my) = self.max_scroll();
        let (x, y) = (x.clamp(0.0, mx), y.clamp(0.0, my));
        self.pending = Some((x, y, smooth));
        if !smooth {
            self.sx = x;
            self.sy = y;
            self.glide_y = None;
        }
        self.dirty = true;
    }

    fn scroll_by(&mut self, dy: f32) {
        let base = match self.glide_y {
            Some((y, until)) if self.now < until => y,
            _ => self.sy,
        };
        let (_, my) = self.max_scroll();
        let y = (base + dy).clamp(0.0, my);
        self.glide_y = Some((y, self.now + 0.6));
        self.pending = Some((self.sx, y, true));
    }

    fn zoom_to(&mut self, zoom: f32, anchor: Option<(f32, f32)>) {
        let zoom = zoom.clamp(0.05, 12.0);
        let (ax, ay) = anchor.unwrap_or((self.vw * 0.5, self.vh * 0.5));
        let at = self.locate(self.sx + ax, self.sy + ay);
        self.zoom = zoom;
        self.relayout();
        let (cx, cy) = self.place(at);
        self.scroll_to(cx - ax, cy - ay, false);
    }

    fn set_fit(&mut self, fit: Fit) {
        self.fit = fit;
        if let Some(z) = self.fit_zoom() {
            let page = self.current;
            self.zoom = z;
            self.relayout();
            self.goto_page(page);
        }
    }

    fn zoom_step(&mut self, dir: i32) {
        let z = self.zoom;
        let next = if dir > 0 {
            ZOOMS.iter().copied().find(|v| *v > z * 1.01).unwrap_or(z)
        } else {
            ZOOMS.iter().rev().copied().find(|v| *v < z * 0.99).unwrap_or(z)
        };
        self.fit = Fit::None;
        self.zoom_to(next, None);
    }

    fn goto_page(&mut self, page: usize) {
        let Some(b) = self
            .layout
            .pages
            .get(page.min(self.layout.pages.len().saturating_sub(1)))
            .copied()
        else {
            return;
        };
        let y = (b.y as f32 - MARGIN * self.dpr * 0.5) / self.dpr;
        let x = if self.layout.w as f32 / self.dpr > self.vw + 1.0 { self.sx } else { 0.0 };
        self.scroll_to(x, y, false);
    }

    fn viewport_resized(&mut self, w: f32, h: f32) {
        if (w - self.vw).abs() < 0.25 && (h - self.vh).abs() < 0.25 {
            return;
        }
        self.vw = w.max(50.0);
        self.vh = h.max(50.0);
        self.refit = true;
        self.dirty = true;
    }

    fn apply_refit(&mut self) {
        self.refit = false;
        if self.doc.is_none() {
            return;
        }
        let at = self.locate(self.sx, self.sy);
        if let Some(z) = self.fit_zoom() {
            self.zoom = z;
        }
        self.relayout();
        let (x, y) = self.place(at);
        self.scroll_to(x, y, false);
    }

    fn accept(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Opened { generation, result } => {
                if generation != self.generation {
                    return false;
                }
                match result {
                    Ok(doc) => self.install(doc),
                    Err(e) => {
                        self.loading = None;
                        if !self.password_needed(&e) {
                            self.error = Some(e.to_string());
                        }
                    }
                }
                true
            }
            Msg::Tile { generation, key, w, h, data, ms, dl_ms } => {
                if generation != self.generation || self.tiles.contains_key(&key) {
                    return false;
                }
                let ms = ms as f32;
                self.hud.tiles += 1;
                self.hud.tile_ms = if self.hud.tile_ms == 0.0 { ms } else { self.hud.tile_ms * 0.9 + ms * 0.1 };
                self.hud.tile_max_ms = self.hud.tile_max_ms.max(ms);
                if let Some(d) = dl_ms {
                    self.hud.page_ms = d as f32;
                }
                self.tile_bytes += data.len();
                self.tiles.insert(key, TileEntry { pixels: Pixels::from_rgba(w, h, data), w, h, used: self.tick });
                self.dirty = true;
                true
            }
            Msg::Preview { generation, page, w, h, data, .. } => {
                if generation != self.generation {
                    return false;
                }
                if let Some(slot) = self.previews.get_mut(page as usize) {
                    *slot = Some(Pixels::from_rgba(w, h, data));
                }
                self.dirty = true;
                true
            }
        }
    }

    fn evict(&mut self) {
        while self.tile_bytes > TILE_BUDGET {
            let tick = self.tick;
            let victim = self
                .tiles
                .iter()
                .filter(|(_, t)| t.used < tick)
                .min_by_key(|(_, t)| t.used)
                .map(|(k, _)| *k);
            match victim {
                Some(k) => {
                    if let Some(t) = self.tiles.remove(&k) {
                        self.tile_bytes -= (t.w * t.h * 4) as usize;
                    }
                }
                None => break,
            }
        }
    }

    fn refresh(&mut self) -> bool {
        let Some(doc) = self.doc.clone() else {
            self.show.clear();
            let sig = 1 + self.loading.is_some() as u64 + 2 * self.error.is_some() as u64;
            let changed = sig != self.sig;
            self.sig = sig;
            return changed;
        };
        let mut rounds = 0;
        loop {
            self.tick += 1;
            let tick = self.tick;
            let dpr = self.dpr;
            let scale_q = self.layout.scale_q;
            let t = TILE as i32;
            let (vx0, vy0) = ((self.sx * dpr) as i32, (self.sy * dpr) as i32);
            let (vw, vh) = ((self.vw * dpr).ceil() as i32, (self.vh * dpr).ceil() as i32);
            let (vx1, vy1) = (vx0 + vw, vy0 + vh);
            let (px0, px1) = (vx0 - vw / 4, vx1 + vw / 4);
            let (py0, py1) = (vy0 - vh * 3 / 4, vy1 + vh * 5 / 4);
            let pages = &self.layout.pages;
            let first = pages.partition_point(|b| b.y + b.h <= py0);
            let mut last = first;
            let mut wanted: Vec<(JobKey, u32)> = Vec::new();
            let mut show: Vec<ShowTile> = Vec::new();
            let mut missing_visible = 0usize;
            let (ccx, ccy) = ((vx0 + vx1) / 2, (vy0 + vy1) / 2);
            let mut current = self.current;
            let mut best = -1i64;
            while last < pages.len() && pages[last].y < py1 {
                let b = pages[last];
                let page = last as u32;
                let page_visible = b.y < vy1 && b.y + b.h > vy0;
                if page_visible {
                    let overlap = ((b.y + b.h).min(vy1) - b.y.max(vy0)) as i64;
                    if overlap > best + (vh as i64 / 6) {
                        best = overlap;
                        current = last;
                    }
                }
                if self.previews.get(last).map(|p| p.is_none()).unwrap_or(false) {
                    wanted.push((JobKey::Preview { page }, if page_visible { 0 } else { 40 }));
                }
                let tx0 = ((px0 - b.x).max(0)) / t;
                let tx1 = ((px1 - b.x).min(b.w) + t - 1) / t;
                let ty0 = ((py0 - b.y).max(0)) / t;
                let ty1 = ((py1 - b.y).min(b.h) + t - 1) / t;
                for ty in ty0..ty1.max(ty0) {
                    for tx in tx0..tx1.max(tx0) {
                        let (x0, y0) = (b.x + tx * t, b.y + ty * t);
                        let (w, h) = (t.min(b.w - tx * t), t.min(b.h - ty * t));
                        if w <= 0 || h <= 0 {
                            continue;
                        }
                        let visible = x0 < vx1 && x0 + w > vx0 && y0 < vy1 && y0 + h > vy0;
                        let key = JobKey::Tile { page, scale: scale_q, tx: tx as u32, ty: ty as u32 };
                        if let Some(te) = self.tiles.get_mut(&key) {
                            te.used = tick;
                            show.push(ShowTile { page, tx: tx as u32, ty: ty as u32, w: te.w, h: te.h, pixels: te.pixels.clone() });
                        } else {
                            let dist = (((x0 + w / 2 - ccx).abs() + (y0 + h / 2 - ccy).abs()) / 64) as u32;
                            if visible {
                                missing_visible += 1;
                                wanted.push((key, 10 + dist.min(900)));
                            } else {
                                wanted.push((key, 1000 + dist.min(100_000)));
                            }
                        }
                    }
                }
                last += 1;
            }
            if self.sidebar && !self.thumbs.is_empty() {
                let ty = get(&self.bridge.thumbs_y);
                let th = get(&self.bridge.thumbs_h).max(self.vh);
                let a = self.thumbs.partition_point(|tb| tb.y + tb.card_h < ty - 300.0);
                let mut i = a;
                while i < self.thumbs.len() && self.thumbs[i].y < ty + th + 600.0 {
                    if self.previews[i].is_none()
                        && !wanted.iter().any(|(k, _)| *k == JobKey::Preview { page: i as u32 })
                    {
                        wanted.push((
                            JobKey::Preview { page: i as u32 },
                            500 + (i as i64 - current as i64).unsigned_abs().min(400) as u32,
                        ));
                    }
                    i += 1;
                }
            }
            self.missing_visible = missing_visible;
            if missing_visible == 0 || self.now > self.old_until {
                self.old.clear();
            }
            self.vis = (first, last);
            let cur_changed = current != self.current;
            self.current = current;
            if cur_changed {
                if !self.page_edit.focused {
                    self.page_edit = TextEdit::new((current + 1).to_string());
                }
                if let Some(tb) = self.thumbs.get(current).copied() {
                    let ty = get(&self.bridge.thumbs_y);
                    let th = get(&self.bridge.thumbs_h).max(100.0);
                    if tb.y < ty + 8.0 || tb.y + tb.card_h > ty + th - 16.0 {
                        self.thumb_follow = Some((tb.y - th * 0.35).max(0.0));
                    }
                }
            }
            self.show = show;
            if self.sync {
                let mut did = false;
                for (key, prio) in &wanted {
                    if *prio < 1000 {
                        if let Some(msg) = Engine::run_inline(&doc, *key) {
                            did |= self.accept(msg);
                        }
                    }
                }
                rounds += 1;
                if did && rounds < 3 {
                    continue;
                }
            } else {
                self.engine.set_wanted(&doc, &wanted);
            }
            break;
        }
        self.evict();

        let mut hsh = DefaultHasher::new();
        self.layout.scale_q.hash(&mut hsh);
        (self.layout.w, self.layout.h).hash(&mut hsh);
        self.vis.hash(&mut hsh);
        self.current.hash(&mut hsh);
        for st in &self.show {
            (st.page, st.tx, st.ty).hash(&mut hsh);
        }
        for o in &self.old {
            o.id.hash(&mut hsh);
        }
        for i in self.vis.0..self.vis.1 {
            self.previews.get(i).map(|p| p.is_some()).hash(&mut hsh);
        }
        self.previews.iter().filter(|p| p.is_some()).count().hash(&mut hsh);
        let sig = hsh.finish();
        let changed = sig != self.sig;
        self.sig = sig;
        changed
    }

    /// Updates compact `LiveText` telemetry without triggering full view rebuilds!
    fn update_hud(&mut self, t: f64, force: bool) {
        let (queued, running) = self.engine.load();
        let busy = queued + running > 0;
        let settle = self.hud.was_busy && !busy;
        self.hud.was_busy = busy;
        if !(force || settle || t >= self.hud.next) {
            return;
        }
        self.hud.next = t + 0.25;
        let ui_us = self.hud.poll_us + self.bridge.view_us.swap(0, Ordering::Relaxed);
        self.hud.poll_us = 0;
        self.hud.ui_ms = ui_us as f32 / 1000.0;
        let (ws, _) = sys::memory_mb();

        let pill = if self.sync {
            if self.hud.tile_ms > 0.0 {
                format!("60 fps  \u{00B7}  {:.1} ms", self.hud.tile_ms)
            } else {
                "60 fps".into()
            }
        } else if self.hud.tile_ms > 0.0 {
            format!("{:.0} fps  \u{00B7}  {:.1} ms", self.hud.fps.max(1.0), self.hud.tile_ms)
        } else {
            format!("{:.0} fps  \u{00B7}  {:.1} ms", self.hud.fps.max(1.0), self.hud.frame_ms)
        };

        let cache = self.doc.as_ref().map(|d| d.pdf.image_cache.bytes()).unwrap_or(0);
        let detail = if self.sync {
            format!(
                "tile {:.1} ms (max {:.1})  \u{00B7}  cache {} MB  \u{00B7}  RAM {:.0} MB  \u{00B7}  Ctrl+Rotella zoom  \u{00B7}  Trascina PDF",
                self.hud.tile_ms,
                self.hud.tile_max_ms,
                (self.tile_bytes + cache) >> 20,
                ws,
            )
        } else {
            format!(
                "tile {:.1} ms  \u{00B7}  UI {:.1} ms  \u{00B7}  cache {} MB  \u{00B7}  RAM {:.0} MB  \u{00B7}  {} thread  \u{00B7}  Ctrl+Rotella zoom",
                self.hud.tile_ms,
                self.hud.ui_ms,
                (self.tile_bytes + cache) >> 20,
                ws,
                self.engine.threads,
            )
        };

        if pill != self.hud.pill_text {
            self.hud.pill_text = pill.clone();
            self.live_hud.set(pill);
        }
        if detail != self.hud.detail_text {
            if self.trace {
                eprintln!(
                    "[pdf-viewer {t:8.3}] p{} z{:.0}% | {} | {} (annullati {})",
                    self.current + 1,
                    self.zoom * 100.0,
                    self.hud.pill_text,
                    detail,
                    self.engine.cancelled()
                );
            }
            self.hud.detail_text = detail.clone();
            self.live_detail.set(detail);
        }
    }
}

fn setup(s: &mut Viewer, waker: rune::Waker) {
    s.engine.set_waker(waker.clone());
    s.waker = Some(waker);
}

fn poll(s: &mut Viewer, t: f64, tx: &mut Tx) -> bool {
    let started = Instant::now();
    let changed = poll_inner(s, t, tx);
    s.hud.poll_us = s.hud.poll_us.max(started.elapsed().as_micros() as u32);
    changed
}

fn poll_inner(s: &mut Viewer, t: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    s.now = t;

    if t != s.hud.last_t {
        let now = Instant::now();
        if let Some(prev) = s.hud.last_instant {
            let dt = now.duration_since(prev).as_secs_f32() * 1000.0;
            if dt < 70.0 {
                s.hud.frame_ms = if s.hud.frame_ms == 0.0 { dt } else { s.hud.frame_ms * 0.8 + dt * 0.2 };
            }
        }
        s.hud.last_instant = Some(now);
        s.hud.last_t = t;
        s.hud.frames.push_back(t);
        while s.hud.frames.len() > 2 && t - s.hud.frames[0] > 1.0 {
            s.hud.frames.pop_front();
        }
        if s.hud.frames.len() >= 2 {
            let span = t - s.hud.frames[0];
            if span > 0.0 {
                s.hud.fps = ((s.hud.frames.len() - 1) as f64 / span) as f32;
            }
        }
    }

    let dpr = get(&s.bridge.dpr);
    if dpr > 0.1 && (dpr - s.dpr).abs() > 1e-3 {
        let at = s.locate(s.sx, s.sy);
        s.dpr = dpr;
        s.relayout();
        let (x, y) = s.place(at);
        s.scroll_to(x, y, false);
        changed = true;
    }

    for msg in s.engine.drain() {
        changed |= s.accept(msg);
    }
    changed |= s.poll_password();

    if let Some(rx) = &s.dialog {
        match rx.try_recv() {
            Ok(choice) => {
                s.dialog = None;
                if let Some(path) = choice {
                    s.open_path(&path);
                    changed = true;
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => s.dialog = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    if let Some(title) = s.title.take() {
        tx.set_title(title);
    }
    if s.refit {
        s.apply_refit();
        changed = true;
    }

    if let Some((x, y, smooth)) = s.pending.take() {
        if smooth {
            tx.scroll_to("viewport", x, y);
        } else {
            tx.scroll_to_instant("viewport", x, y);
            s.expect = Some((x, y, 4));
        }
        s.dirty = true;
        changed = true;
    } else {
        let (lx, ly) = (get(&s.bridge.sx), get(&s.bridge.sy));
        match s.expect {
            Some((x, y, n)) => {
                if (lx - x).abs() < 1.0 && (ly - y).abs() < 1.0 {
                    s.expect = None;
                } else if n == 0 {
                    s.expect = None;
                    s.sx = lx;
                    s.sy = ly;
                    s.dirty = true;
                } else {
                    s.expect = Some((x, y, n - 1));
                    tx.scroll_to_instant("viewport", x, y);
                    tx.request_poll();
                }
            }
            None => {
                if lx != s.sx || ly != s.sy {
                    s.sx = lx;
                    s.sy = ly;
                    s.dirty = true;
                }
            }
        }
    }

    if let Some(y) = s.thumb_follow.take() {
        tx.scroll_to("thumbs", 0.0, y);
    }
    if s.dirty {
        s.dirty = false;
        changed |= s.refresh();
    }
    s.update_hud(t, s.sync);
    changed
}

fn on_key(s: &mut Viewer, e: &KeyEvent, tx: &mut Tx) -> bool {
    // A password modal owns the keyboard: no navigation or shortcuts behind it.
    if s.pw.is_open() {
        return false;
    }
    let n = s.doc.as_ref().map(|d| d.page_count()).unwrap_or(0);
    match &e.key {
        Key::Command('o') => s.open_dialog(),
        Key::Command('+') | Key::Command('=') => s.zoom_step(1),
        Key::Command('-') => s.zoom_step(-1),
        Key::Command('0') => {
            s.fit = Fit::None;
            s.zoom_to(1.0, None);
        }
        Key::Command('1') => s.set_fit(Fit::Page),
        Key::Command('2') => s.set_fit(Fit::Width),
        Key::Command('b') => {
            s.sidebar = !s.sidebar;
            s.dirty = true;
        }
        Key::Command('g') => tx.focus("page-field", true),
        Key::Text(t) if !e.mods.cmd && !e.mods.alt => match t.as_str() {
            "+" | "=" => s.zoom_step(1),
            "-" => s.zoom_step(-1),
            "w" | "W" => s.set_fit(Fit::Width),
            "p" | "P" => s.set_fit(Fit::Page),
            " " => s.scroll_by(if e.mods.shift { -0.9 } else { 0.9 } * s.vh),
            _ => return false,
        },
        Key::Text(t) if e.mods.alt => match t.as_str() {
            "1" => s.open_bench(0),
            "2" => s.open_bench(1),
            "3" => s.open_bench(2),
            "4" => s.open_bench(3),
            _ => return false,
        },
        Key::Left => s.goto_page(s.current.saturating_sub(1)),
        Key::Right => s.goto_page((s.current + 1).min(n.saturating_sub(1))),
        Key::Up => s.scroll_by(-90.0),
        Key::Down => s.scroll_by(90.0),
        Key::PageUp => s.scroll_by(-0.9 * s.vh),
        Key::PageDown => s.scroll_by(0.9 * s.vh),
        Key::Home => s.goto_page(0),
        Key::End => s.goto_page(n.saturating_sub(1)),
        Key::Escape => tx.blur(),
        _ => return false,
    }
    true
}

// ============================================================================
// View (Studio Graphite UI over Continuous Tiled Viewport)
// ============================================================================

fn icon_btn(p: &Palette, key: &str, label: &str, active: bool, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    el().key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(26.0)
        .px(8.0)
        .radius(5.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(if active { p.surface_active } else { Color::TRANSPARENT })
        .hover_fill(p.surface_hover)
        .on_press_tx(f)
        .child(
            text(label.to_string())
                .font(font_ui(12.5, if active { 600.0 } else { 500.0 }))
                .color(if active { p.ink } else { p.ink_dim }),
        )
}

fn seg_btn(p: &Palette, key: &str, label: &str, active: bool, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    el().key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(24.0)
        .px(9.0)
        .radius(5.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(if active { p.surface_active } else { Color::TRANSPARENT })
        .hover_fill(if active { p.surface_active } else { p.surface_hover })
        .on_press_tx(f)
        .child(
            text(label.to_string())
                .font(font_ui(11.5, if active { 600.0 } else { 450.0 }))
                .color(if active { p.ink } else { p.ink_dim })
                .nowrap(),
        )
}

fn toolbar(s: &Viewer, p: &Palette) -> El {
    let n = s.doc.as_ref().map(|d| d.page_count()).unwrap_or(0);

    // Left zone: sidebar toggle + Open button + segmented benchmark strip
    let sidebar_toggle = el()
        .key("toggle-thumbs")
        .role("button")
        .label("Miniature")
        .size(30.0, 28.0)
        .radius(6.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(if s.sidebar { p.surface_active } else { Color::TRANSPARENT })
        .hover_fill(p.surface_hover)
        .on_press_tx(|s: &mut Viewer, _| {
            s.sidebar = !s.sidebar;
            s.dirty = true;
        })
        .child(
            text("\u{2630}")
                .font(font_ui(13.0, 500.0))
                .color(if s.sidebar { p.ink } else { p.ink_dim }),
        );

    let open_btn = el()
        .key("open")
        .role("button")
        .label("Apri")
        .h(28.0)
        .px(11.0)
        .radius(6.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(p.surface)
        .hover_fill(p.surface_hover)
        .border(1.0, p.hairline)
        .on_press_tx(|s: &mut Viewer, _| s.open_dialog())
        .child(text("Apri").font(font_ui(12.0, 500.0)).color(p.ink).nowrap());

    let mut left_zone = row().gap(8.0).items_center().child(sidebar_toggle).child(open_btn);

    if !s.bench.is_empty() {
        let mut doc_strip = row()
            .key("bench-strip")
            .h(30.0)
            .px(3.0)
            .gap(2.0)
            .radius(7.0)
            .items_center()
            .fill(p.stage)
            .border(1.0, p.hairline);
        for (i, path) in s.bench.iter().enumerate() {
            let label = BENCH_LABELS.get(i).copied().unwrap_or("PDF");
            let active = s.doc.as_ref().map(|d| &d.path == path).unwrap_or(false);
            doc_strip = doc_strip.child(seg_btn(p, &format!("bench-{i}"), label, active, move |s, _| {
                s.open_bench(i);
            }));
        }
        left_zone = left_zone.child(doc_strip);
    }

    // Center unified island: Page navigation | Zoom | Fit presets
    let prev_btn = icon_btn(p, "prev", "\u{2039}", false, |s, _| {
        s.goto_page(s.current.saturating_sub(1));
    });
    let next_btn = icon_btn(p, "next", "\u{203A}", false, |s, _| {
        let n = s.doc.as_ref().map(|d| d.page_count()).unwrap_or(1);
        s.goto_page((s.current + 1).min(n.saturating_sub(1)));
    });

    let page_field = text_input(&s.page_edit, font_num(12.0, 500.0))
        .key("page-field")
        .label("Vai alla pagina")
        .single_line()
        .w(34.0)
        .color(p.ink)
        .on_edit(|s: &mut Viewer| &mut s.page_edit)
        .on_submit(|s: &mut Viewer, tx: &mut Tx| {
            let n = s.doc.as_ref().map(|d| d.page_count()).unwrap_or(0);
            if let Ok(v) = s.page_edit.text.trim().parse::<usize>() {
                if n > 0 {
                    s.goto_page(v.clamp(1, n) - 1);
                }
            }
            s.page_edit = TextEdit::new((s.current + 1).to_string());
            tx.blur();
        });
    let page_box = el()
        .key("page-box")
        .h(24.0)
        .px(6.0)
        .radius(5.0)
        .center()
        .fill(p.stage)
        .border(1.0, p.hairline)
        .child(page_field);

    let page_total = text(format!("/ {}", n.max(1)))
        .key("page-count")
        .font(font_num(11.5, 450.0))
        .color(p.ink_dim)
        .nowrap();

    let zoom_out = icon_btn(p, "zoom-out", "\u{2212}", false, |s, _| s.zoom_step(-1));
    let zoom_readout = el().w(46.0).center().child(
        text(format!("{:.0}%", s.zoom * 100.0))
            .key("zoom-label")
            .font(font_num(12.0, 550.0))
            .color(p.ink)
            .nowrap(),
    );
    let zoom_in = icon_btn(p, "zoom-in", "+", false, |s, _| s.zoom_step(1));

    let fit_page = seg_btn(p, "fit-page", "Fit", s.fit == Fit::Page, |s, _| s.set_fit(Fit::Page));
    let fit_width = seg_btn(p, "fit-width", "Width", s.fit == Fit::Width, |s, _| s.set_fit(Fit::Width));
    let zoom_100 = seg_btn(
        p,
        "zoom-100",
        "100%",
        s.fit == Fit::None && (s.zoom - 1.0).abs() < 0.02,
        |s, _| {
            s.fit = Fit::None;
            s.zoom_to(1.0, None);
        },
    );

    let divider = || el().w(1.0).h(16.0).fill(p.hairline);

    let center_island = row()
        .key("toolbar-island")
        .h(32.0)
        .px(4.0)
        .gap(4.0)
        .radius(8.0)
        .items_center()
        .fill(p.surface)
        .border(1.0, p.hairline)
        .child(prev_btn)
        .child(page_box)
        .child(page_total)
        .child(next_btn)
        .child(divider())
        .child(zoom_out)
        .child(zoom_readout)
        .child(zoom_in)
        .child(divider())
        .child(fit_page)
        .child(fit_width)
        .child(zoom_100);

    // Right zone: compact live HUD pill (updates via LiveText without rebuilding view)
    let hud_pill = row()
        .key("hud")
        .h(26.0)
        .w(140.0)
        .px(10.0)
        .radius(6.0)
        .items_center()
        .gap(6.0)
        .fill(p.stage)
        .border(1.0, p.hairline)
        .child(el().size(6.0, 6.0).radius(3.0).fill(p.good))
        .child(
            text(s.hud.pill_text.clone())
                .key("hud-text")
                .font(font_num(11.0, 500.0))
                .color(p.ink_dim)
                .nowrap()
                .live_text(&s.live_hud),
        );

    let mut bar = row()
        .key("toolbar")
        .w_full()
        .h(TOOLBAR_H)
        .px(14.0)
        .gap(12.0)
        .items_center()
        .fill(p.chrome)
        .clip_soft(0.0)
        .child(left_zone)
        .child(spacer())
        .child(center_island)
        .child(spacer());
    // "Proteggi": export a password-protected copy (only with a document open).
    if let Some(protect) = password::protect_button(s, p) {
        bar = bar.child(protect);
    }
    bar.child(hud_pill)
}

fn status_bar(s: &Viewer, p: &Palette) -> El {
    let left = match (&s.doc, &s.loading, &s.error) {
        (_, _, Some(e)) => format!("Errore: {e}"),
        (_, Some(name), _) => format!("Apertura di {name}\u{2026}"),
        (Some(d), _, _) => {
            let (pw, ph) = d.sizes.get(s.current).copied().unwrap_or((595.0, 842.0));
            format!(
                "{}   \u{00B7}   Pagina {} di {}   \u{00B7}   {:.0} \u{00D7} {:.0} pt   \u{00B7}   PDF {}   \u{00B7}   {:.1} ms",
                d.name,
                s.current + 1,
                d.page_count(),
                pw,
                ph,
                d.pdf.doc.version,
                d.open_ms
            )
        }
        _ => "Nessun documento".to_string(),
    };
    row()
        .key("status")
        .w_full()
        .h(STATUSBAR_H)
        .px(14.0)
        .gap(12.0)
        .items_center()
        .fill(p.chrome)
        .clip_soft(0.0)
        .child(text(left).key("status-doc").font(font_ui(11.0, 450.0)).color(p.ink_dim).nowrap())
        .child(spacer())
        .child(
            text(s.hud.detail_text.clone())
                .key("hud-detail")
                .font(font_num(11.0, 450.0))
                .color(p.ink_subtle)
                .nowrap()
                .live_text(&s.live_detail),
        )
}

fn sidebar(s: &Viewer, p: &Palette) -> El {
    let bridge = s.bridge.clone();
    let waker = s.waker.clone();
    let ty = get(&s.bridge.thumbs_y);
    let th = get(&s.bridge.thumbs_h).max(s.vh);
    let mut items: Vec<El> = Vec::new();
    let a = s.thumbs.partition_point(|tb| tb.y + tb.card_h < ty - 500.0);
    let mut i = a;
    let card_x = (SIDEBAR_W - 12.0 - THUMB_CARD_W) * 0.5;
    let img_x = (THUMB_CARD_W - THUMB_W) * 0.5;

    while i < s.thumbs.len() && s.thumbs[i].y < ty + th + 800.0 {
        let tb = s.thumbs[i];
        let selected = i == s.current;
        let preview = s.previews.get(i).and_then(|o| o.as_ref());

        let mut img = el()
            .key(format!("thumb-img-{i}"))
            .absolute(img_x, THUMB_PAD_TOP)
            .size(THUMB_W, tb.img_h)
            .radius(3.0)
            .fill(if preview.is_some() { Color::TRANSPARENT } else { p.surface })
            .border(if selected { 2.0 } else { 1.0 }, if selected { p.accent } else { p.hairline })
            .clip_rounded(3.0);
        if let Some(px) = preview {
            img = img.pixels_fit(px, SurfaceFit::Fit);
        }

        let num = el()
            .absolute(0.0, THUMB_PAD_TOP + tb.img_h + THUMB_LABEL_GAP)
            .size(THUMB_CARD_W, THUMB_LABEL_H)
            .center()
            .child(
                text((i + 1).to_string())
                    .font(font_num(11.0, if selected { 600.0 } else { 450.0 }))
                    .color(if selected { p.ink } else { p.ink_subtle }),
            );

        let card = el()
            .key(format!("thumb-{i}"))
            .role("button")
            .label(format!("Pagina {}", i + 1))
            .absolute(card_x, tb.y)
            .size(THUMB_CARD_W, tb.card_h)
            .radius(8.0)
            .cursor(Cursor::Pointer)
            .fill(if selected { p.accent_ring } else { Color::TRANSPARENT })
            .hover_fill(if selected { p.accent_ring } else { p.surface })
            .on_press_tx(move |s: &mut Viewer, _| s.goto_page(i))
            .child(img)
            .child(num);

        items.push(card);
        i += 1;
    }

    let content = el()
        .key("thumbs-content")
        .size(SIDEBAR_W - 12.0, s.thumbs_h.max(1.0))
        .children(items);

    let scroll_list = col()
        .key("thumbs")
        .w(SIDEBAR_W)
        .h_full()
        .min_h(0.0)
        .fill(p.rail)
        .clip_soft(0.0)
        .instant_changes()
        .scroll(ScrollSpec::default())
        .on_scroll_offset(move |pos: ScrollPos| {
            let prev_y = get(&bridge.thumbs_y);
            put(&bridge.thumbs_y, pos.offset[1]);
            put(&bridge.thumbs_h, pos.viewport[1]);
            if (prev_y - pos.offset[1]).abs() > 24.0 {
                if let Some(w) = &waker {
                    w();
                }
            }
        })
        .child(content);

    // Strict outer clip wrapper so thumbnails never bleed over the status bar.
    el().key("sidebar-shell")
        .w(SIDEBAR_W)
        .h_full()
        .min_h(0.0)
        .clip_soft(0.0)
        .child(scroll_list)
}

fn viewport(s: &Viewer, p: &Palette) -> El {
    let bridge = s.bridge.clone();
    let waker = s.waker.clone();
    let dpr = s.dpr.max(0.25);

    let can_pan = s.layout.w as f32 / dpr > s.vw + 1.0 || s.layout.h as f32 / dpr > s.vh + 1.0;
    let vp_cursor = if s.dragging {
        Cursor::Grabbing
    } else if can_pan {
        Cursor::Grab
    } else {
        Cursor::Default
    };

    let mut vp = el()
        .key("viewport")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.stage)
        .clip_soft(0.0)
        .cursor(vp_cursor)
        // Pages and tiles must land exactly where layout puts them: no implicit layout springs.
        .instant_changes()
        .scroll_xy()
        .on_scroll_offset(move |pos: ScrollPos| {
            let moved = get(&bridge.sx) != pos.offset[0] || get(&bridge.sy) != pos.offset[1];
            put(&bridge.sx, pos.offset[0]);
            put(&bridge.sy, pos.offset[1]);
            if moved {
                if let Some(w) = &waker {
                    w();
                }
            }
        })
        .on_layout_tx(|s: &mut Viewer, r: [f32; 4], tx: &mut Tx| {
            s.viewport_resized(r[2], r[3]);
            tx.request_poll();
        })
        .on_wheel(|s: &mut Viewer, e: WheelEvent, _tx: &mut Tx| {
            if !(e.mods.cmd || e.mods.ctrl) || e.dy == 0.0 {
                return false;
            }
            // Natural Windows zoom: Ctrl + Wheel UP (dy > 0) zooms IN, DOWN zooms OUT.
            let f = if e.precise && !e.notch {
                (e.dy * 0.004).exp()
            } else {
                1.12f32.powf(e.dy.signum())
            };
            s.fit = Fit::None;
            s.zoom_to(s.zoom * f, Some((e.x, e.y)));
            true
        })
        .on_drag(|s: &mut Viewer, drag: &mut Drag, tx: &mut Tx| {
            match drag.phase {
                Phase::Down => {
                    if drag.clicks == 2 {
                        if s.fit != Fit::None || s.zoom < 1.4 {
                            s.fit = Fit::None;
                            s.zoom_to((s.zoom * 1.75).clamp(1.25, 3.0), Some((drag.x, drag.y)));
                        } else {
                            s.set_fit(Fit::Width);
                        }
                        return;
                    }
                    s.dragging = true;
                    s.drag_start_scroll = (s.sx, s.sy);
                }
                Phase::Move => {
                    if s.dragging {
                        let (mx, my) = s.max_scroll();
                        let nx = (s.drag_start_scroll.0 - drag.dx).clamp(0.0, mx);
                        let ny = (s.drag_start_scroll.1 - drag.dy).clamp(0.0, my);
                        s.sx = nx;
                        s.sy = ny;
                        s.expect = None;
                        s.glide_y = None;
                        s.dirty = true;
                        tx.scroll_to_instant("viewport", nx, ny);
                        tx.request_poll();
                    }
                }
                Phase::Up => {
                    s.dragging = false;
                }
            }
        });

    if s.doc.is_none() {
        let (msg, col_c) = match (&s.loading, &s.error) {
            (_, Some(e)) => (format!("Impossibile aprire il documento: {e}"), p.danger),
            (Some(name), _) => (format!("Apertura di {name}\u{2026}"), p.ink_dim),
            _ => ("Apri un PDF con \u{201C}Apri\u{201D} (Ctrl+O) o trascina un file nella finestra".to_string(), p.ink_dim),
        };
        return vp.child(
            el().w_full()
                .h_full()
                .center()
                .child(text(msg).key("empty").font(font_ui(14.0, 500.0)).color(col_c)),
        );
    }

    let s_px = s.layout.scale_q as f32 / 1000.0;
    let t = TILE as f32;
    let mut items: Vec<El> = Vec::with_capacity(s.show.len() + s.old.len() + 2 * (s.vis.1 - s.vis.0) + 1);

    for i in s.vis.0..s.vis.1 {
        let Some(b) = s.layout.pages.get(i) else { continue };
        let (x, y, w, h) = (b.x as f32 / dpr, b.y as f32 / dpr, b.w as f32 / dpr, b.h as f32 / dpr);
        let preview = s.previews.get(i).and_then(|o| o.as_ref());
        // Transparent background once preview is loaded so dark covers never show a white subpixel halo.
        let mut page = el()
            .key(format!("page-{i}"))
            .absolute(x, y)
            .size(w, h)
            .radius(2.0)
            .fill(if preview.is_some() { Color::TRANSPARENT } else { p.surface })
            .border(1.0, p.page_border)
            .shadow(12.0, 28.0, Color::BLACK.alpha(0.48));
        if let Some(px) = preview {
            page = page.pixels(px);
        }
        items.push(page);
    }

    for o in &s.old {
        let Some(b) = s.layout.pages.get(o.page) else { continue };
        let x = (b.x as f32 + o.rect[0] * s_px) / dpr;
        let y = (b.y as f32 + o.rect[1] * s_px) / dpr;
        items.push(
            el().key(format!("old-{:x}", o.id))
                .absolute(x, y)
                .size(o.rect[2] * s_px / dpr, o.rect[3] * s_px / dpr)
                .pixels(&o.pixels),
        );
    }

    for st in &s.show {
        let Some(b) = s.layout.pages.get(st.page as usize) else { continue };
        let x = (b.x as f32 + st.tx as f32 * t) / dpr;
        let y = (b.y as f32 + st.ty as f32 * t) / dpr;
        items.push(
            el().key(format!("tile-{}-{}-{}-{}", st.page, s.layout.scale_q, st.tx, st.ty))
                .absolute(x, y)
                .size(st.w as f32 / dpr, st.h as f32 / dpr)
                .pixels(&st.pixels)
                .image_filter(ImageFilter::Nearest),
        );
    }

    vp = vp.child(
        el().key("content")
            .size(s.layout.w as f32 / dpr, s.layout.h as f32 / dpr)
            .children(items),
    );
    vp
}

fn view(s: &Viewer, cx: &mut Cx<Viewer>) -> El {
    let started = Instant::now();
    let root = view_inner(s, cx);
    s.bridge
        .view_us
        .fetch_max(started.elapsed().as_micros() as u32, Ordering::Relaxed);
    root
}

fn view_inner(s: &Viewer, cx: &mut Cx<Viewer>) -> El {
    put(&s.bridge.dpr, cx.env().scale);
    let p = palette();

    let mut body = row().key("body").w_full().grow(1.0).min_h(0.0).clip_soft(0.0);
    if s.sidebar && s.doc.is_some() {
        body = body
            .child(sidebar(s, &p))
            .child(el().w(1.0).h_full().fill(p.hairline));
    }
    body = body.child(viewport(s, &p));

    let root = col()
        .key("root")
        .w_full()
        .h_full()
        .fill(p.stage)
        .clip_soft(0.0)
        .on_drop_files(|s: &mut Viewer, paths: &[PathBuf], _| {
            if let Some(path) = paths
                .iter()
                .find(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
            {
                if let Some(str_path) = path.to_str() {
                    s.open_path(str_path);
                }
            }
        })
        .child(toolbar(s, &p))
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(body)
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(status_bar(s, &p));
    // Password modals are drawn above everything else.
    match password::overlay(s, &p) {
        Some(overlay) => root.child(overlay),
        None => root,
    }
}

// ============================================================================
// Headless scenes & entry point
// ============================================================================

fn scene_iron(s: &mut Viewer) {
    s.open_bench(0);
    s.goto_page(2);
}
fn scene_domino(s: &mut Viewer) {
    s.open_bench(1);
    s.set_fit(Fit::Page);
    s.goto_page(0);
}
fn scene_catalogo(s: &mut Viewer) {
    s.open_bench(1);
    s.goto_page(4);
}
fn scene_tecniche(s: &mut Viewer) {
    s.open_bench(2);
    s.goto_page(1);
}
fn scene_onda(s: &mut Viewer) {
    s.open_bench(3);
    s.goto_page(1);
}
fn scene_zoom(s: &mut Viewer) {
    s.open_bench(2);
    s.fit = Fit::None;
    s.zoom = 2.0;
    s.relayout();
    s.goto_page(1);
}

pub fn run() {
    sys::configure_fast_dxc();

    let spec = AppSpec::<Viewer> {
        min_size: Some((860.0, 520.0)),
        scenes: &[
            ("iron", scene_iron),
            ("domino", scene_domino),
            ("catalogo", scene_catalogo),
            ("tecniche", scene_tecniche),
            ("onda", scene_onda),
            ("zoom", scene_zoom),
            ("password", password::scene_password),
            ("proteggi", password::scene_protect),
        ],
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("PDF Viewer", (1440.0, 900.0), init, view)
    };

    let mut app = App::new(spec);
    if !rune::is_headless() {
        // Place interactive window neatly on Monitor #1 (DISPLAY1) so it never flashbangs the center screen.
        if let Some((left, top, w, h)) = sys::display1_work_area() {
            let x = left + ((w - 1440).max(0)) / 2;
            let y = top + ((h - 900).max(0)) / 2;
            app = app.window_options(WindowOptions {
                position: Some((x, y)),
                ..WindowOptions::default()
            });
        }
    }
    app.run();
}
