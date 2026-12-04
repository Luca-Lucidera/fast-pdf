//! Native Windows PDF Viewer UI built on Rune.
//!
//! Combines:
//! - Continuous multi-page tiled scroll UX & async engine (512 px tiles, low-res previews,
//!   scaled zoom stand-ins, pointer-anchored Ctrl+Wheel zoom, keyboard & sidebar auto-follow).
//! - Studio Graphite visual design (quiet 3-zone topbar, unified center navigation/zoom island,
//!   segmented benchmark switcher, strictly clipped thumbnail cards, zero-halo dark-page framing,
//!   compact `LiveText` telemetry pill, drag-and-drop PDF opening, drag-to-pan, Monitor #1 launch).
//! - Tabs: every open document lives in a `DocTab` (see `tab.rs`); the `Viewer` here only owns
//!   what is shared by all of them (window geometry, engine, HUD) and forwards to the active tab.
//! - Split view: `split.rs` decides which tab is shown in which of the (one or two) panes; here
//!   each pane gets its own viewport (`viewport-0`, `viewport-1`), and the active tab is always
//!   the one in the focused pane, so toolbar, keyboard and thumbnails drive that pane.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use rune::{
    col, el, row, spacer, text, text_input, App, AppSpec, Color, Cursor, Cx, Drag, El,
    ImageFilter, Key, KeyEvent, LiveText, Phase, ScrollPos, ScrollSpec, SurfaceFit, TextEdit,
    TextStyle, Tx, WheelEvent, WindowOptions,
};

use crate::cli;
use crate::engine::{DocState, Engine, JobKey, Msg, Waker, TILE};
use crate::pdf::document::OpenError;
use crate::split::{self, ScrollMark, SnapZone, SplitLayout, SplitView, DIVIDER, PANE_HEADER_H};
use crate::sys;
use crate::tab::{Discarded, DocTab, Fit, Opening, Pane, TabSet, THUMB_LABEL_GAP, THUMB_LABEL_H, THUMB_PAD_TOP, THUMB_W};

// Home screen and first-run tour. A child module, so it shares the palette and `Viewer`.
#[path = "ui_home.rs"]
mod home;
/// Password modals: unlock prompt for encrypted PDFs and the "Proteggi" export dialog.
#[path = "ui_password.rs"]
mod password;
#[path = "ui_sign.rs"]
mod ui_sign;

const TABBAR_H: f32 = 36.0;
const TAB_H: f32 = 30.0;
const TAB_MIN_W: f32 = 120.0;
const TAB_MAX_W: f32 = 220.0;
const TAB_GAP: f32 = 2.0;
const TABBAR_PAD: f32 = 8.0;
const NEW_TAB_W: f32 = 26.0;
const TOOLBAR_H: f32 = 48.0;
const STATUSBAR_H: f32 = 28.0;
const SIDEBAR_W: f32 = 196.0;
const THUMB_CARD_W: f32 = 166.0;
const APP_TITLE: &str = "PDF Viewer";
/// Keys of the scroll viewports of the two panes.
const VIEWPORT_KEYS: [&str; 2] = ["viewport-0", "viewport-1"];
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
    thumbs_y: AtomicU32,
    thumbs_h: AtomicU32,
    /// Horizontal scroll offset of the tab strip.
    tabs_x: AtomicU32,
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
    /// The open documents; everything per-document lives in there.
    tabs: TabSet,
    /// Which tab is shown in which pane, and the viewport of each pane.
    split: SplitView,
    dpr: f32,
    sidebar: bool,
    /// Width of the tab bar as laid out.
    tabbar_w: f32,
    /// The tab strip must scroll to show the active tab.
    reveal_tab: bool,
    /// A layout measurement changed something the view is built from.
    relaid: bool,
    /// Scroll offset of the thumbnail rail its cards were last built for.
    rail_seen: f32,
    hud: Hud,
    live_hud: LiveText,
    live_detail: LiveText,
    now: f64,
    dialog: Option<mpsc::Receiver<Option<String>>>,
    /// The open dialog was asked for from a pane's own "+": its document goes to that pane.
    dialog_here: bool,
    bench: Vec<String>,
    /// Window title as last set.
    title: String,
    trace: bool,
    /// State of the password modals (see `ui_password.rs`).
    pw: password::PasswordUi,
    sign: ui_sign::SignState,
    home: home::Home,
}

fn init() -> Viewer {
    init_with(rune::is_headless(), true)
}

/// Constructs a synchronous viewer backed exclusively by ephemeral in-memory stores
/// (never reads or writes the user's profile on disk, never spawns worker threads).
#[cfg(test)]
pub(super) fn init_test() -> Viewer {
    init_with(true, false)
}

fn init_with(sync: bool, auto_open: bool) -> Viewer {
    let threads = if sync { 0 } else { Engine::default_threads() };
    let tabs = TabSet::new();
    let split = SplitView::new(tabs.active().id, 1440.0 - SIDEBAR_W, 900.0 - TABBAR_H - TOOLBAR_H - STATUSBAR_H);
    let mut v = Viewer {
        engine: Engine::new(threads),
        bridge: Arc::new(SyncBridge::default()),
        waker: None,
        sync,
        tabs,
        split,
        dpr: 1.0,
        sidebar: true,
        tabbar_w: 1440.0,
        reveal_tab: false,
        relaid: false,
        rail_seen: 0.0,
        hud: Hud {
            pill_text: "60 fps  ·  0.0 ms".into(),
            detail_text: "Ctrl+Rotella zoom  ·  Trascina PDF per aprire".into(),
            ..Hud::default()
        },
        live_hud: LiveText::new("60 fps  ·  0.0 ms"),
        live_detail: LiveText::new("Ctrl+Rotella zoom  ·  Trascina PDF per aprire"),
        now: 0.0,
        dialog: None,
        dialog_here: false,
        bench: if auto_open { cli::bench_paths() } else { Vec::new() },
        title: APP_TITLE.to_string(),
        trace: std::env::var_os("PDFRS_TRACE").is_some(),
        pw: password::PasswordUi::default(),
        sign: ui_sign::SignState::new(sync),
        home: home::Home::new(sync),
    };
    put(&v.bridge.dpr, 1.0);
    if !auto_open {
        return v;
    }
    // Every PDF on the command line gets a tab of its own; the first one is shown.
    let args: Vec<String> = rune::extra_args()
        .iter()
        .filter(|a| !a.starts_with("--") && a.to_ascii_lowercase().ends_with(".pdf"))
        .cloned()
        .collect();
    // Headless runs keep opening the first benchmark document, so every scene starts as before;
    // a window without a file argument lands on the Home screen (the tour, on a first run).
    if !args.is_empty() {
        v.open_paths(&args);
    } else if sync {
        if let Some(path) = v.bench.first().cloned() {
            v.open_path(&path);
        }
    } else {
        home::launch(&mut v);
    }
    v
}

/// Width of one tab and visible width of the strip, for `count` tabs in a bar `bar_w` wide.
/// Tabs shrink down to `TAB_MIN_W`; past that the strip scrolls horizontally.
fn tab_metrics(bar_w: f32, count: usize) -> (f32, f32) {
    let avail = (bar_w - 2.0 * TABBAR_PAD - TAB_GAP - NEW_TAB_W).max(TAB_MIN_W);
    let n = count.max(1) as f32;
    let tab_w = ((avail - (n - 1.0) * TAB_GAP) / n).clamp(TAB_MIN_W, TAB_MAX_W).floor();
    let content = n * tab_w + (n - 1.0) * TAB_GAP;
    (tab_w, content.min(avail))
}

impl Viewer {
    /// The viewport of pane `p`. The thumbnail rail belongs to the focused pane only.
    fn pane_at(&self, p: usize) -> Pane {
        let slot = &self.split.panes[p.min(1)];
        Pane {
            vw: slot.vw,
            vh: slot.vh,
            dpr: self.dpr,
            now: self.now,
            sidebar: self.sidebar && p == self.split.focused,
            thumbs_y: get(&self.bridge.thumbs_y),
            thumbs_h: get(&self.bridge.thumbs_h),
        }
    }

    /// The viewport of the focused pane: the one the active tab is shown in.
    fn pane(&self) -> Pane {
        self.pane_at(self.split.focused)
    }

    fn tab(&self) -> &DocTab {
        self.tabs.active()
    }

    fn rail_y(&self) -> f32 {
        get(&self.bridge.thumbs_y)
    }

    /// Drops the contents of a closed or replaced tab without stalling the UI thread.
    fn discard(&self, garbage: Discarded) {
        if self.sync {
            drop(garbage);
        } else {
            let _ = std::thread::Builder::new().name("pdf-drop".into()).spawn(move || drop(garbage));
        }
    }

    /// Carries out what the tab set decided for an open request.
    fn start(&mut self, opening: Opening, path: &str) {
        self.start_with(opening, path, None);
    }

    /// Carries out an open request, optionally supplying a PDF password.
    fn start_with(&mut self, opening: Opening, path: &str, password: Option<String>) {
        self.reveal_tab = true;
        let Opening::Load { generation, .. } = opening else {
            return;
        };
        if self.sync {
            let result = DocState::open_with_password(path, password.as_deref(), generation).map(Arc::new);
            self.finish_open(generation, result);
        } else {
            self.engine.open_with_password(path.to_string(), password, generation);
        }
    }

    /// Re-opens `path` in tab `tab_id` with `password` (used by the unlock prompt).
    fn unlock_tab_with(&mut self, tab_id: u64, path: &str, password: String) {
        let opening = if let Some(opening) = self.tabs.reload_tab(tab_id, path) {
            opening
        } else {
            let opening = self.tabs.open_in_active(path, self.rail_y());
            let rail = self.rail_y();
            self.split.reconcile(&mut self.tabs, rail);
            opening
        };
        if let Opening::Load { generation, .. } = opening {
            self.pw.set_prompt_generation(tab_id, path, generation);
        }
        self.start_with(opening, path, Some(password));
    }

    /// Reloads the saved signed PDF into the originating tab (when still showing `origin_gen`),
    /// and explicitly reloads any already-open copy of `path` so overwriting a file never leaves
    /// stale pixels on screen or clobbers an unrelated active tab.
    fn reload_signed_output(&mut self, origin_tab: u64, origin_gen: u64, path: &str) {
        let existing_id = self.tabs.find_path(path).and_then(|idx| self.tabs.iter().nth(idx).map(|t| t.id));
        let origin_alive = self.tabs.get(origin_tab).is_some_and(|t| t.generation == origin_gen);
        match (origin_alive, existing_id) {
            (_, Some(target_id)) => {
                // Explicitly reloading `target_id` supersedes any pending unlock prompt on it.
                self.pw.tab_closed(target_id);
                if let Some(opening) = self.tabs.reload_tab(target_id, path) {
                    self.start(opening, path);
                }
                if origin_alive && target_id != origin_tab && self.tab().id == origin_tab {
                    self.switch_tab_id(target_id);
                }
            }
            (true, None) => {
                self.pw.tab_closed(origin_tab);
                if let Some(opening) = self.tabs.reload_tab(origin_tab, path) {
                    self.start(opening, path);
                }
            }
            (false, None) => {
                // Originating tab was closed while saving: open the saved copy in the background
                // so focus stays on the document the user moved to.
                let opening = self.tabs.open(path, false, self.rail_y());
                self.start(opening, path);
            }
        }
    }

    /// Opens `path` in a tab and shows it in the focused pane; a document that is already open
    /// is only focused. A pane of the split still waiting for a document takes it instead.
    fn open_path(&mut self, path: &str) {
        if let Some(pane) = self.split.open_target(&self.tabs) {
            let rail = self.rail_y();
            self.split.focus(&mut self.tabs, pane, rail);
        }
        self.open_focused(path);
    }

    /// Opens `path` in a tab shown in the focused pane, whatever the other pane holds.
    fn open_focused(&mut self, path: &str) {
        let opening = self.tabs.open(path, true, self.rail_y());
        let rail = self.rail_y();
        self.split.reconcile(&mut self.tabs, rail);
        self.start(opening, path);
    }

    /// Opens several documents, each in its own tab; the first one is shown.
    fn open_paths(&mut self, paths: &[String]) {
        for (i, path) in paths.iter().enumerate() {
            if i == 0 {
                self.open_path(path);
            } else {
                let opening = self.tabs.open(path, false, self.rail_y());
                self.start(opening, path);
            }
        }
    }

    /// Opens `path` in the active tab, in place of its document.
    fn open_here(&mut self, path: &str) {
        let opening = self.tabs.open_in_active(path, self.rail_y());
        let rail = self.rail_y();
        self.split.reconcile(&mut self.tabs, rail);
        self.start(opening, path);
    }

    fn open_bench(&mut self, i: usize) {
        if let Some(p) = self.bench.get(i).cloned() {
            self.open_path(&p);
        }
    }

    fn open_bench_here(&mut self, i: usize) {
        if let Some(p) = self.bench.get(i).cloned() {
            self.open_here(&p);
        }
    }

    /// Asks for a document for pane `pane` (the "+" of its header).
    fn open_dialog_in(&mut self, pane: usize) {
        self.focus_pane(pane);
        self.open_dialog();
        self.dialog_here = true;
    }

    fn open_dialog(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog_here = false;
        let (tx, rx) = mpsc::channel();
        self.dialog = Some(rx);
        let waker = self.waker.clone();
        let dir = self
            .tab()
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

    /// Delivers a finished open to the tab that asked for it.
    fn finish_open(&mut self, generation: u64, result: Result<Arc<DocState>, OpenError>) -> bool {
        if let Err(err) = &result {
            if self.password_needed(generation, err) {
                return true;
            }
        }
        // The document is fitted to the pane its tab is shown in, if it is on screen at all.
        let id = self.tabs.loading_id(generation);
        let shown = id.and_then(|id| self.split.pane_of(id));
        let pane = self.pane_at(shown.unwrap_or(self.split.focused));
        let ok = result.is_ok();
        let Some((index, garbage)) = self.tabs.finish_open(generation, result.map_err(|e| e.to_string()), &pane) else {
            return false;
        };
        if ok {
            if let Some(tab_id) = id {
                self.pw.document_opened(tab_id, generation);
                home::on_document_installed(self, tab_id);
            }
        }
        if let Some(garbage) = garbage {
            self.discard(garbage);
        }
        if let (Some(id), Some(p)) = (id, shown) {
            if p != self.split.focused {
                // On screen in the other pane: its view has to be told where to scroll too.
                if let Some(t) = self.tabs.get_mut(id).filter(|t| t.doc.is_some()) {
                    t.pending = Some((t.sx, t.sy, false));
                    t.dirty = true;
                }
            }
        }
        if index == self.tabs.active_index() {
            self.hud.page_ms = 0.0;
            self.hud.tile_ms = 0.0;
            self.hud.tile_max_ms = 0.0;
        }
        true
    }

    // ---- tabs

    /// Shows the tab at `index` in the focused pane (or focuses the pane already showing it).
    fn switch_tab(&mut self, index: usize) {
        let rail = self.rail_y();
        if self.split.select_tab(&mut self.tabs, index, rail) {
            self.reveal_tab = true;
        }
    }

    fn switch_tab_id(&mut self, id: u64) {
        if let Some(index) = self.tabs.index_of(id) {
            self.switch_tab(index);
        }
    }

    fn cycle_tab(&mut self, step: i32) {
        let rail = self.rail_y();
        if self.split.cycle(&mut self.tabs, step, rail) {
            self.reveal_tab = true;
        }
    }

    fn new_tab(&mut self) {
        self.tabs.new_tab(self.rail_y());
        let rail = self.rail_y();
        self.split.reconcile(&mut self.tabs, rail);
        self.reveal_tab = true;
    }

    fn close_tab(&mut self, index: usize) {
        let closed_id = self.tabs.iter().nth(index).map(|t| t.id);
        let rail = self.rail_y();
        let garbage = self.split.close_tab(&mut self.tabs, index, rail);
        if let Some(id) = closed_id {
            self.pw.tab_closed(id);
            self.sign.clear_tab(id);
        }
        self.after_split(garbage);
    }

    fn close_tab_id(&mut self, id: u64) {
        if let Some(index) = self.tabs.index_of(id) {
            self.close_tab(index);
        }
    }

    // ---- split view

    /// Housekeeping after the panes were rearranged.
    fn after_split(&mut self, garbage: Option<Discarded>) {
        if let Some(garbage) = garbage {
            self.discard(garbage);
        }
        self.tabs.active_mut().dirty = true;
        self.reveal_tab = true;
    }

    /// Shows the workspace as `layout` (the toolbar's layout selector).
    fn set_split(&mut self, layout: SplitLayout) {
        if layout == self.split.layout {
            return;
        }
        let garbage = if layout == SplitLayout::Single {
            let rail = self.rail_y();
            self.split.exit(&mut self.tabs, rail)
        } else {
            let rail = self.rail_y();
            self.split.enter(&mut self.tabs, layout, rail);
            None
        };
        self.after_split(garbage);
    }

    /// Enters `layout`, or goes back to a single pane when already in it.
    fn toggle_split(&mut self, layout: SplitLayout) {
        let rail = self.rail_y();
        let garbage = self.split.toggle(&mut self.tabs, layout, rail);
        self.after_split(garbage);
    }

    fn swap_panes(&mut self) {
        let rail = self.rail_y();
        if self.split.swap(&mut self.tabs, rail) {
            self.after_split(None);
        }
    }

    fn toggle_sync_scroll(&mut self) {
        self.split.toggle_sync();
    }

    fn focus_pane(&mut self, pane: usize) {
        let rail = self.rail_y();
        if self.split.focus(&mut self.tabs, pane, rail) {
            self.reveal_tab = true;
        }
    }

    /// Closes `pane`, leaving its document open in the tab bar.
    fn close_pane(&mut self, pane: usize) {
        let rail = self.rail_y();
        let garbage = self.split.close_pane(&mut self.tabs, pane, rail);
        self.after_split(garbage);
    }

    /// Snaps the tab `id` to `zone`, splitting the workspace if needed.
    fn snap_tab(&mut self, id: u64, zone: SnapZone) {
        let rail = self.rail_y();
        if self.split.snap_to(&mut self.tabs, id, zone, rail) {
            self.after_split(None);
        }
    }

    /// Focuses the pane on the left/top (`dir` -1) or right/bottom (`dir` 1). Outside a split
    /// the active tab is snapped to that side instead, as Win+Left / Win+Right do to a window.
    fn focus_or_snap(&mut self, dir: i32) {
        if self.split.is_split() {
            self.focus_pane(if dir < 0 { 0 } else { 1 });
        } else {
            let id = self.tab().id;
            self.snap_tab(id, if dir < 0 { SnapZone::Left } else { SnapZone::Right });
        }
    }

    // ---- navigation of the active tab

    fn goto_page(&mut self, page: usize) {
        let pane = self.pane();
        self.tabs.active_mut().goto_page(&pane, page);
    }

    fn step_page(&mut self, step: i32) {
        let t = self.tab();
        let last = t.page_count().saturating_sub(1);
        let page = if step < 0 { t.current.saturating_sub(1) } else { (t.current + 1).min(last) };
        self.goto_page(page);
    }

    fn scroll_by(&mut self, dy: f32) {
        let pane = self.pane();
        self.tabs.active_mut().scroll_by(&pane, dy);
    }

    fn zoom_to(&mut self, zoom: f32, anchor: Option<(f32, f32)>) {
        let pane = self.pane();
        self.tabs.active_mut().zoom_to(&pane, zoom, anchor);
    }

    /// Leaves any fit mode and shows the document at 100%.
    fn zoom_actual(&mut self) {
        self.tabs.active_mut().fit = Fit::None;
        self.zoom_to(1.0, None);
    }

    fn zoom_step(&mut self, dir: i32) {
        let pane = self.pane();
        self.tabs.active_mut().zoom_step(&pane, dir);
    }

    fn set_fit(&mut self, fit: Fit) {
        let pane = self.pane();
        self.tabs.active_mut().set_fit(&pane, fit);
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar = !self.sidebar;
        let rail_h = get(&self.bridge.thumbs_h);
        let t = self.tabs.active_mut();
        if self.sidebar {
            t.thumb_follow = t.thumb_target(rail_h);
        }
        t.dirty = true;
    }

    /// The viewport of pane `p` was laid out `w` by `h`.
    fn viewport_resized(&mut self, p: usize, w: f32, h: f32) {
        if !self.split.pane_resized(p, w, h) {
            return;
        }
        // Every tab adapts, the background ones when they come back on screen.
        self.tabs.mark_refit();
    }

    fn accept(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Opened { generation, result } => self.finish_open(generation, result),
            Msg::Tile { generation, key, w, h, data, ms, dl_ms } => {
                // A tile goes to the tab of its document even when that tab is in the background.
                let Some((_, tab)) = self.tabs.showing_generation_mut(generation) else {
                    return false;
                };
                let id = tab.id;
                if !tab.accept_tile(key, w, h, data) {
                    return false;
                }
                let ms = ms as f32;
                self.hud.tiles += 1;
                self.hud.tile_ms = if self.hud.tile_ms == 0.0 { ms } else { self.hud.tile_ms * 0.9 + ms * 0.1 };
                self.hud.tile_max_ms = self.hud.tile_max_ms.max(ms);
                if let Some(d) = dl_ms {
                    self.hud.page_ms = d as f32;
                }
                // Only what lands in a pane changes what is on screen.
                self.split.pane_of(id).is_some()
            }
            Msg::Preview { generation, page, w, h, data, .. } => {
                let Some((_, tab)) = self.tabs.showing_generation_mut(generation) else {
                    return false;
                };
                let id = tab.id;
                tab.accept_preview(page, w, h, data) && self.split.pane_of(id).is_some()
            }
        }
    }

    /// Recomputes what every pane shows and tells the engine what is still missing: the jobs
    /// of all the panes go to the engine together, so the documents of a split view render
    /// concurrently and neither cancels the other.
    fn refresh(&mut self) -> bool {
        let shown = self.split.shown();
        let mut wanted: Vec<(Arc<DocState>, JobKey, u32)> = Vec::new();
        let mut jobs: Vec<(JobKey, u32)> = Vec::new();
        let mut rounds = 0;
        loop {
            wanted.clear();
            for (p, id) in shown.iter().enumerate() {
                let pane = self.pane_at(p);
                let Some(tab) = self.tabs.get_mut(*id) else {
                    continue;
                };
                tab.collect(&pane, &mut jobs);
                if let Some(doc) = &tab.doc {
                    wanted.extend(jobs.iter().map(|(key, prio)| (doc.clone(), *key, *prio)));
                }
            }
            if self.sync {
                let mut did = false;
                for (doc, key, prio) in &wanted {
                    if *prio < 1000 {
                        if let Some(msg) = Engine::run_inline(doc, *key) {
                            did |= self.accept(msg);
                        }
                    }
                }
                rounds += 1;
                if did && rounds < 3 {
                    continue;
                }
            } else {
                self.engine.set_wanted_multi(&wanted);
            }
            break;
        }
        // Neither pane may lose the tiles it displays to the shared budgets.
        self.tabs.enforce_budgets(&shown);
        let mut changed = false;
        for id in &shown {
            if let Some(tab) = self.tabs.get_mut(*id) {
                changed |= tab.signature();
            }
        }
        changed
    }

    fn window_title(&self) -> String {
        if self.home.is_showing() {
            return APP_TITLE.to_string();
        }
        match &self.tab().doc {
            Some(doc) => format!("{} \u{2014} {APP_TITLE}", doc.name),
            None => APP_TITLE.to_string(),
        }
    }

    /// Scrolls the tab strip just enough to show the active tab.
    fn reveal_active_tab(&self, tx: &mut Tx) {
        let (tab_w, strip_w) = tab_metrics(self.tabbar_w, self.tabs.len());
        let x0 = self.tabs.active_index() as f32 * (tab_w + TAB_GAP);
        let x1 = x0 + tab_w;
        let offset = get(&self.bridge.tabs_x);
        if x0 < offset {
            tx.scroll_to_x("tabstrip", x0);
        } else if x1 > offset + strip_w {
            tx.scroll_to_x("tabstrip", x1 - strip_w);
        }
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

        // Tiles and decoded images of every open tab.
        let cache = self.tabs.tile_bytes() + self.tabs.image_cache_bytes();
        let detail = if self.sync {
            format!(
                "tile {:.1} ms (max {:.1})  \u{00B7}  cache {} MB  \u{00B7}  RAM {:.0} MB  \u{00B7}  Ctrl+Rotella zoom  \u{00B7}  Trascina PDF",
                self.hud.tile_ms,
                self.hud.tile_max_ms,
                cache >> 20,
                ws,
            )
        } else {
            format!(
                "tile {:.1} ms  \u{00B7}  UI {:.1} ms  \u{00B7}  cache {} MB  \u{00B7}  RAM {:.0} MB  \u{00B7}  {} thread  \u{00B7}  Ctrl+Rotella zoom",
                self.hud.tile_ms,
                self.hud.ui_ms,
                cache >> 20,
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
                    self.tab().current + 1,
                    self.tab().zoom * 100.0,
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
        s.dpr = dpr;
        s.tabs.mark_refit();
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
                    if std::mem::take(&mut s.dialog_here) {
                        s.open_focused(&path);
                    } else {
                        s.open_path(&path);
                    }
                    changed = true;
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => s.dialog = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    changed |= ui_sign::poll(s);
    changed |= home::poll(s, t, tx);

    let title = s.window_title();
    if title != s.title {
        s.title = title.clone();
        tx.set_title(title);
    }
    if std::mem::take(&mut s.relaid) {
        changed = true;
    }
    if std::mem::take(&mut s.reveal_tab) {
        s.reveal_active_tab(tx);
        changed = true;
    }

    // From here on everything concerns the tabs on screen: each pane scrolls and refits on
    // its own, then synchronised scrolling passes the movement of one on to the other.
    let panes = s.split.visible();
    for p in 0..panes {
        changed |= pump_pane(s, p, tx);
    }
    changed |= sync_panes(s, tx);

    // The thumbnail rail follows the focused pane only.
    let focused = s.split.focused;
    for p in (0..panes).filter(|p| *p != focused) {
        if let Some(tab) = s.tabs.get_mut(s.split.panes[p].tab_id) {
            tab.thumb_follow = None;
        }
    }
    let pane = s.pane();
    let tab = s.tabs.active_mut();
    if let Some(y) = tab.thumb_follow.take() {
        tx.scroll_to("thumbs", 0.0, y);
    }
    // The thumbnail rail only holds the cards around its scroll offset: once it has travelled
    // (by hand, following the page, or to where the tab coming back had left it) build the
    // cards of where it is now and ask for their previews.
    if pane.sidebar && tab.doc.is_some() && (pane.thumbs_y - s.rail_seen).abs() > 96.0 {
        s.rail_seen = pane.thumbs_y;
        tab.dirty = true;
        changed = true;
    }
    let mut dirty = false;
    for id in s.split.shown() {
        if let Some(tab) = s.tabs.get_mut(id) {
            dirty |= std::mem::take(&mut tab.dirty);
        }
    }
    if dirty {
        changed |= s.refresh();
    }
    s.update_hud(t, s.sync);
    changed
}

/// Brings the tab in pane `p` and its viewport in line: adapts the layout to a resized pane,
/// hands a pending scroll request to the view, and takes over where the user scrolled to.
fn pump_pane(s: &mut Viewer, p: usize, tx: &mut Tx) -> bool {
    let pane = s.pane_at(p);
    let key = VIEWPORT_KEYS[p.min(1)];
    let slot = &s.split.panes[p.min(1)];
    let (lx, ly) = slot.bridge.get();
    let Some(tab) = s.tabs.get_mut(slot.tab_id) else {
        return false;
    };
    let mut changed = false;
    if tab.refit {
        tab.apply_refit(&pane);
        changed = true;
    }

    if let Some((x, y, smooth)) = tab.pending.take() {
        if smooth {
            tx.scroll_to(key, x, y);
        } else {
            tx.scroll_to_instant(key, x, y);
            tab.expect = Some((x, y, 4));
        }
        tab.dirty = true;
        changed = true;
    } else {
        match tab.expect {
            Some((x, y, n)) => {
                if (lx - x).abs() < 1.0 && (ly - y).abs() < 1.0 {
                    tab.expect = None;
                } else if n == 0 {
                    tab.expect = None;
                    tab.sx = lx;
                    tab.sy = ly;
                    tab.dirty = true;
                } else {
                    tab.expect = Some((x, y, n - 1));
                    tx.scroll_to_instant(key, x, y);
                    tx.request_poll();
                }
            }
            None => {
                if lx != tab.sx || ly != tab.sy {
                    tab.sx = lx;
                    tab.sy = ly;
                    tab.dirty = true;
                }
            }
        }
    }
    changed
}

/// Synchronised scrolling: when one pane of a split was scrolled, the other follows by the same
/// distance. `SplitView::sync_step` makes sure a movement is passed on once and never bounces.
fn sync_panes(s: &mut Viewer, tx: &mut Tx) -> bool {
    if !s.split.is_split() {
        return false;
    }
    let look = |s: &Viewer, p: usize| {
        let id = s.split.panes[p].tab_id;
        match s.tabs.get(id) {
            Some(t) => (ScrollMark { tab_id: id, layout: (t.layout.scale_q, t.layout.w, t.layout.h), x: t.sx, y: t.sy }, t.pending.is_none() && t.expect.is_none()),
            None => (ScrollMark { tab_id: id, layout: (0, 0, 0), x: 0.0, y: 0.0 }, true),
        }
    };
    let (a, b) = (look(s, 0), look(s, 1));
    let Some((follower, dx, dy)) = s.split.sync_step([a.0, b.0], [a.1, b.1]) else {
        return false;
    };
    let pane = s.pane_at(follower);
    let Some(tab) = s.tabs.get_mut(s.split.panes[follower].tab_id).filter(|t| t.doc.is_some()) else {
        return false;
    };
    let Some((x, y)) = split::follow((tab.sx, tab.sy), (dx, dy), tab.max_scroll(&pane)) else {
        return false;
    };
    tab.scroll_to(&pane, x, y, false);
    let (x, y) = (tab.sx, tab.sy);
    s.split.sync_applied(follower, x, y);
    pump_pane(s, follower, tx);
    true
}

fn on_key(s: &mut Viewer, e: &KeyEvent, tx: &mut Tx) -> bool {
    // A password or signature creator modal owns the keyboard: no shortcuts behind it.
    if s.pw.is_open() || s.sign.modal_open() {
        return false;
    }
    if let Some(handled) = home::on_key(s, e, tx) {
        return handled;
    }
    if ui_sign::on_key(s, e) {
        return true;
    }
    let ctrl = e.mods.cmd || e.mods.ctrl;
    // Split view: Ctrl+\ side by side, Ctrl+Shift+\ stacked (Shift+\ types "|"), and the
    // arrows with Ctrl+Alt or Alt+Shift to move between the panes.
    match &e.key {
        Key::Command('\\') if e.mods.shift => {
            s.toggle_split(SplitLayout::Horizontal);
            return true;
        }
        Key::Command('|') => {
            s.toggle_split(SplitLayout::Horizontal);
            return true;
        }
        Key::Command('\\') => {
            s.toggle_split(SplitLayout::Vertical);
            return true;
        }
        Key::Left | Key::Right if (ctrl && e.mods.alt) || (e.mods.alt && e.mods.shift) => {
            s.focus_or_snap(if e.key == Key::Left { -1 } else { 1 });
            return true;
        }
        _ => {}
    }
    // Then tabs: with Ctrl held, Tab and the page keys move between documents.
    match &e.key {
        Key::Command('t') => {
            s.new_tab();
            return true;
        }
        Key::Command('w') => {
            // With nothing left to close the key goes back to the window (which closes).
            if s.tabs.len() == 1 && s.tab().is_empty() {
                return false;
            }
            s.close_tab(s.tabs.active_index());
            return true;
        }
        Key::Tab if ctrl => {
            s.cycle_tab(if e.mods.shift { -1 } else { 1 });
            return true;
        }
        Key::PageDown if ctrl => {
            s.cycle_tab(1);
            return true;
        }
        Key::PageUp if ctrl => {
            s.cycle_tab(-1);
            return true;
        }
        Key::Command(c @ '1'..='9') => {
            s.switch_tab(*c as usize - '1' as usize);
            return true;
        }
        _ => {}
    }
    let n = s.tab().page_count();
    match &e.key {
        Key::Command('o') => s.open_dialog(),
        Key::Command('+') | Key::Command('=') => s.zoom_step(1),
        Key::Command('-') => s.zoom_step(-1),
        Key::Command('0') => s.zoom_actual(),
        Key::Command('b') => s.toggle_sidebar(),
        Key::Command('g') => tx.focus("page-field", true),
        Key::Text(t) if !e.mods.cmd && !e.mods.alt => match t.as_str() {
            "+" | "=" => s.zoom_step(1),
            "-" => s.zoom_step(-1),
            "w" | "W" => s.set_fit(Fit::Width),
            "p" | "P" => s.set_fit(Fit::Page),
            " " => s.scroll_by(if e.mods.shift { -0.9 } else { 0.9 } * s.pane().vh),
            _ => return false,
        },
        Key::Text(t) if e.mods.alt => match t.as_str() {
            "1" => s.open_bench(0),
            "2" => s.open_bench(1),
            "3" => s.open_bench(2),
            "4" => s.open_bench(3),
            _ => return false,
        },
        Key::Left => s.step_page(-1),
        Key::Right => s.step_page(1),
        Key::Up => s.scroll_by(-90.0),
        Key::Down => s.scroll_by(90.0),
        Key::PageUp => s.scroll_by(-0.9 * s.pane().vh),
        Key::PageDown => s.scroll_by(0.9 * s.pane().vh),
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

/// One tab of the strip: document mark, file name, close button. `beside` marks the tab shown
/// in the pane of a split that does not have the focus. `dragged` is the tab on its way to a
/// snap zone.
fn tab_chip(p: &Palette, t: &DocTab, active: bool, beside: bool, dragged: bool, w: f32) -> El {
    let id = t.id;
    let title = t.title();
    let failed = t.error.is_some() && t.doc.is_none();
    let mark_color = if failed {
        p.danger
    } else if (active || beside) && t.doc.is_some() {
        p.accent
    } else {
        p.ink_subtle
    };
    // A small sheet for a PDF, a ring for the empty start slot.
    let mark = if t.path.is_some() {
        el().size(9.0, 11.0).radius(2.0).border(1.25, mark_color)
    } else {
        el().size(8.0, 8.0).radius(4.0).border(1.25, mark_color)
    };

    let label = text(title.clone())
        .key(format!("tab-title-{id}"))
        .font(font_ui(12.0, if active { 550.0 } else { 450.0 }))
        .color(if active { p.ink } else { p.ink_dim })
        // File names tend to differ at the end: keep both ends when the tab is narrow.
        .truncate_middle()
        .grow(1.0);

    let close = el()
        .key(format!("tab-close-{id}"))
        .role("button")
        .label(format!("Chiudi {title}"))
        .size(18.0, 18.0)
        .radius(4.0)
        .center()
        .cursor(Cursor::Pointer)
        .hover_fill(p.surface_hover)
        .on_press_tx(move |s: &mut Viewer, _| s.close_tab_id(id))
        .child(
            text("\u{00D7}")
                .font(font_ui(13.0, 500.0))
                .color(if active { p.ink_dim } else { p.ink_subtle }),
        );

    let mut chip = row()
        .key(format!("tab-{id}"))
        .role("button")
        .label(title)
        .w(w)
        .h(TAB_H)
        .pl(10.0)
        .pr(6.0)
        .gap(7.0)
        .items_center()
        .corners([7.0, 7.0, 0.0, 0.0])
        .cursor(if dragged { Cursor::Grabbing } else { Cursor::Pointer })
        .fill(if active || dragged { p.chrome } else { Color::TRANSPARENT })
        .hover_fill(if active { p.chrome } else { p.surface })
        .on_press_tx(move |s: &mut Viewer, _| s.switch_tab_id(id))
        .on_middle_press(move |s: &mut Viewer, _| s.close_tab_id(id))
        // Dragged down into the workspace, a tab snaps to one of its sides.
        .on_drag(move |s: &mut Viewer, d: &mut Drag, _tx: &mut Tx| match d.phase {
            Phase::Down => s.split.snap_begin(id),
            Phase::Move => {
                let [x, y] = d.window_point();
                s.split.snap_move(x, y, d.dx, d.dy);
            }
            Phase::Up => {
                if let Some((id, zone)) = s.split.snap_end(d.cancelled()) {
                    s.snap_tab(id, zone);
                }
            }
        })
        .child(mark)
        .child(label)
        .child(close);
    if let Some(path) = &t.path {
        chip = chip.help(path.clone());
    }
    if active || beside {
        // Accent highlight along the top edge of the active tab; a fainter one on the tab that
        // shares the screen with it in a split view.
        let edge = if active { p.accent } else { p.accent.alpha(0.4) };
        chip = chip.child(el().absolute(8.0, 0.0).size((w - 16.0).max(0.0), 2.0).radius(1.0).fill(edge));
    }
    chip
}

/// The tab strip: one chip per open document, then the "+" that opens an empty tab.
fn tab_bar(s: &Viewer, p: &Palette) -> El {
    let (tab_w, strip_w) = tab_metrics(s.tabbar_w, s.tabs.len());
    let active = s.tabs.active_index();
    let mut chips = row().key("tabstrip-row").h_full().gap(TAB_GAP).items_end();
    let dragged = s.split.snap.filter(|d| d.armed).map(|d| d.tab_id);
    for (i, t) in s.tabs.iter().enumerate() {
        let beside = i != active && s.split.pane_of(t.id).is_some();
        chips = chips.child(tab_chip(p, t, i == active, beside, dragged == Some(t.id), tab_w));
    }

    let bridge = s.bridge.clone();
    let strip = el()
        .key("tabstrip")
        .w(strip_w)
        .h_full()
        .instant_changes()
        .scroll_x()
        .on_scroll_offset(move |pos: ScrollPos| put(&bridge.tabs_x, pos.offset[0]))
        .child(chips);

    let new_tab = el()
        .key("tab-new")
        .role("button")
        .label("Nuova scheda")
        .help("Nuova scheda (Ctrl+T)")
        .size(NEW_TAB_W, 24.0)
        .mb(3.0)
        .radius(6.0)
        .center()
        .cursor(Cursor::Pointer)
        .hover_fill(p.surface_hover)
        .on_press_tx(|s: &mut Viewer, _| s.new_tab())
        .child(text("+").font(font_ui(15.0, 450.0)).color(p.ink_dim));

    row()
        .key("tabbar")
        .w_full()
        .h(TABBAR_H)
        .px(TABBAR_PAD)
        .gap(TAB_GAP)
        .items_end()
        .fill(p.rail)
        .clip_soft(0.0)
        // Tabs and the "+" land where layout puts them: nothing slides over a neighbour.
        .instant_changes()
        .on_layout_tx(|s: &mut Viewer, r: [f32; 4], tx: &mut Tx| {
            if (r[2] - s.tabbar_w).abs() > 0.5 {
                s.tabbar_w = r[2];
                s.relaid = true;
                s.reveal_tab = true;
                tx.request_poll();
            }
        })
        .child(strip)
        .child(new_tab)
}

/// A miniature of a layout, in the manner of the Windows snap layout picker.
fn layout_glyph(p: &Palette, layout: SplitLayout, active: bool) -> El {
    let ink = if active { p.ink } else { p.ink_dim };
    let cell = |w: f32, h: f32| el().size(w, h).radius(1.5).border(1.25, ink);
    match layout {
        SplitLayout::Single => cell(16.0, 12.0),
        SplitLayout::Vertical => row().gap(2.0).child(cell(7.0, 12.0)).child(cell(7.0, 12.0)),
        SplitLayout::Horizontal => col().gap(2.0).child(cell(16.0, 5.0)).child(cell(16.0, 5.0)),
    }
}

/// The "Affianca" control: one click picks the layout of the workspace; while it is split, the
/// quick actions on the two panes sit next to it.
fn split_strip(s: &Viewer, p: &Palette) -> El {
    let current = s.split.layout;
    let mut strip = row()
        .key("split-strip")
        .h(30.0)
        .px(3.0)
        .gap(2.0)
        .radius(7.0)
        .items_center()
        .fill(p.stage)
        .border(1.0, p.hairline);
    let layouts = [
        (SplitLayout::Single, "split-single", "Singolo: un solo pannello"),
        (SplitLayout::Vertical, "split-vertical", "Affiancato: sinistra | destra (Ctrl+\\)"),
        (SplitLayout::Horizontal, "split-horizontal", "Impilato: sopra / sotto (Ctrl+Maiusc+\\)"),
    ];
    for (layout, key, help) in layouts {
        let active = layout == current;
        strip = strip.child(
            el().key(key)
                .role("button")
                .label(layout.label())
                .help(help)
                .size(30.0, 24.0)
                .radius(5.0)
                .center()
                .cursor(Cursor::Pointer)
                .fill(if active { p.surface_active } else { Color::TRANSPARENT })
                .hover_fill(if active { p.surface_active } else { p.surface_hover })
                .on_press_tx(move |s: &mut Viewer, _| s.set_split(layout))
                .child(layout_glyph(p, layout, active)),
        );
    }
    if s.split.is_split() {
        let close = el()
            .key("split-close")
            .role("button")
            .label("Chiudi vista divisa")
            .help("Chiudi vista divisa")
            .size(24.0, 24.0)
            .radius(5.0)
            .center()
            .cursor(Cursor::Pointer)
            .hover_fill(p.surface_hover)
            .on_press_tx(|s: &mut Viewer, _| s.set_split(SplitLayout::Single))
            .child(text("\u{00D7}").font(font_ui(14.0, 500.0)).color(p.ink_dim));
        strip = strip
            .child(el().w(1.0).h(16.0).mx(2.0).fill(p.hairline))
            .child(seg_btn(p, "split-swap", "Scambia", false, |s, _| s.swap_panes()).help("Scambia i due pannelli"))
            .child(
                seg_btn(p, "split-sync", "Sincronizza", s.split.sync_scroll, |s, _| s.toggle_sync_scroll())
                    .help("Sincronizza scorrimento dei due pannelli"),
            )
            .child(close);
    }
    strip
}

fn toolbar(s: &Viewer, p: &Palette) -> El {
    let t = s.tab();
    let n = t.page_count();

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
        .on_press_tx(|s: &mut Viewer, _| s.toggle_sidebar())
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

    let mut left_zone = row().gap(8.0).items_center().child(home::toolbar_button(p)).child(sidebar_toggle).child(open_btn);

    // Hide the benchmark quick-switcher when Split View expands the right controls or on narrow windows
    // so the toolbar never clips Proteggi / HUD. Benchmarks remain reachable via Alt+1..4 and Home.
    if !s.bench.is_empty() && !s.split.is_split() && s.tabbar_w >= 1360.0 {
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
            let active = t.doc.as_ref().map(|d| &d.path == path).unwrap_or(false);
            doc_strip = doc_strip.child(seg_btn(p, &format!("bench-{i}"), label, active, move |s, _| {
                s.open_bench(i);
            }));
        }
        left_zone = left_zone.child(doc_strip);
    }
    if t.doc.is_some() {
        left_zone = left_zone.child(ui_sign::toolbar_button(s, p));
    }

    // Center unified island: Page navigation | Zoom | Fit presets
    let prev_btn = icon_btn(p, "prev", "\u{2039}", false, |s, _| s.step_page(-1));
    let next_btn = icon_btn(p, "next", "\u{203A}", false, |s, _| s.step_page(1));

    let page_field = text_input(&t.page_edit, font_num(12.0, 500.0))
        .key("page-field")
        .label("Vai alla pagina")
        .single_line()
        .w(34.0)
        .color(p.ink)
        .on_edit(|s: &mut Viewer| &mut s.tabs.active_mut().page_edit)
        .on_submit(|s: &mut Viewer, tx: &mut Tx| {
            let n = s.tab().page_count();
            if let Ok(v) = s.tab().page_edit.text.trim().parse::<usize>() {
                if n > 0 {
                    s.goto_page(v.clamp(1, n) - 1);
                }
            }
            let t = s.tabs.active_mut();
            t.page_edit = TextEdit::new((t.current + 1).to_string());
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
        text(format!("{:.0}%", t.zoom * 100.0))
            .key("zoom-label")
            .font(font_num(12.0, 550.0))
            .color(p.ink)
            .nowrap(),
    );
    let zoom_in = icon_btn(p, "zoom-in", "+", false, |s, _| s.zoom_step(1));

    let fit_page = seg_btn(p, "fit-page", "Fit", t.fit == Fit::Page, |s, _| s.set_fit(Fit::Page));
    let fit_width = seg_btn(p, "fit-width", "Width", t.fit == Fit::Width, |s, _| s.set_fit(Fit::Width));
    let zoom_100 = seg_btn(p, "zoom-100", "100%", t.fit == Fit::None && (t.zoom - 1.0).abs() < 0.02, |s, _| s.zoom_actual());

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

    row()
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
        .child(spacer())
        .child({
            let mut right = row().gap(8.0).items_center().child(split_strip(s, p));
            if let Some(protect) = password::protect_button(s, p) {
                right = right.child(protect);
            }
            right.child(hud_pill)
        })
}

fn status_bar(s: &Viewer, p: &Palette) -> El {
    let t = s.tab();
    let left = match (&t.doc, &t.loading, &t.error) {
        (_, _, Some(e)) => format!("Errore: {e}"),
        (_, Some(name), _) => format!("Apertura di {name}\u{2026}"),
        (Some(d), _, _) => {
            let (pw, ph) = d.sizes.get(t.current).copied().unwrap_or((595.0, 842.0));
            format!(
                "{}   \u{00B7}   Pagina {} di {}   \u{00B7}   {:.0} \u{00D7} {:.0} pt   \u{00B7}   PDF {}   \u{00B7}   {:.1} ms",
                d.name,
                t.current + 1,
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
    let t = s.tab();
    let bridge = s.bridge.clone();
    let waker = s.waker.clone();
    let ty = get(&s.bridge.thumbs_y);
    let th = get(&s.bridge.thumbs_h).max(s.pane().vh);
    let mut items: Vec<El> = Vec::new();
    let a = t.thumbs.partition_point(|tb| tb.y + tb.card_h < ty - 500.0);
    let mut i = a;
    let card_x = (SIDEBAR_W - 12.0 - THUMB_CARD_W) * 0.5;
    let img_x = (THUMB_CARD_W - THUMB_W) * 0.5;

    while i < t.thumbs.len() && t.thumbs[i].y < ty + th + 800.0 {
        let tb = t.thumbs[i];
        let selected = i == t.current;
        let preview = t.previews.get(i).and_then(|o| o.as_ref());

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
        .size(SIDEBAR_W - 12.0, t.thumbs_h.max(1.0))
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

/// The header strip of a pane of the split: focus indicator, document, and the pane's own
/// "open here" and "close" buttons. A press anywhere on it gives the pane the focus.
fn pane_header(s: &Viewer, p: &Palette, i: usize, t: &DocTab) -> El {
    let focused = i == s.split.focused;
    let title = t.title();
    let failed = t.error.is_some() && t.doc.is_none();
    let mark_color = if failed {
        p.danger
    } else if focused && t.doc.is_some() {
        p.accent
    } else {
        p.ink_subtle
    };
    let mark = if t.path.is_some() {
        el().size(9.0, 11.0).radius(2.0).border(1.25, mark_color)
    } else {
        el().size(8.0, 8.0).radius(4.0).border(1.25, mark_color)
    };
    let name = text(title.clone())
        .key(format!("pane-title-{i}"))
        .font(font_ui(11.5, if focused { 550.0 } else { 450.0 }))
        .color(if focused { p.ink } else { p.ink_dim })
        .truncate_middle()
        .grow(1.0);
    let small_btn = |key: String, label: &str, glyph: &str, size: f32| {
        el().key(key)
            .role("button")
            .label(label.to_string())
            .help(label.to_string())
            .size(20.0, 20.0)
            .radius(4.0)
            .center()
            .cursor(Cursor::Pointer)
            .hover_fill(p.surface_hover)
            .child(text(glyph.to_string()).font(font_ui(size, 500.0)).color(p.ink_dim))
    };
    let open = small_btn(format!("pane-open-{i}"), "Apri in questo pannello", "+", 14.0)
        .on_press_tx(move |s: &mut Viewer, _| s.open_dialog_in(i));
    let close = small_btn(format!("pane-close-{i}"), "Chiudi pannello", "\u{00D7}", 13.0)
        .on_press_tx(move |s: &mut Viewer, _| s.close_pane(i));

    let mut header = row()
        .key(format!("pane-head-{i}"))
        .w_full()
        .h(PANE_HEADER_H)
        .pl(10.0)
        .pr(4.0)
        .gap(7.0)
        .items_center()
        .fill(if focused { p.chrome } else { p.rail })
        .clip_soft(0.0)
        .on_background_press_tx(move |s: &mut Viewer, _| s.focus_pane(i))
        .child(mark)
        .child(name);
    if t.doc.is_some() {
        // Where this pane is: the toolbar only speaks for the focused one.
        header = header.child(
            text(format!("{} / {}  \u{00B7}  {:.0}%", t.current + 1, t.page_count().max(1), t.zoom * 100.0))
                .key(format!("pane-info-{i}"))
                .font(font_num(11.0, 450.0))
                .color(p.ink_subtle)
                .nowrap(),
        );
    }
    header = header
        .child(open)
        .child(close)
        .child(el().pin(Some(0.0), None, Some(0.0), Some(0.0)).h(1.0).fill(p.hairline));
    if focused {
        // Accent bar along the top edge of the pane the toolbar drives.
        header = header.child(el().pin(Some(0.0), Some(0.0), Some(0.0), None).h(2.0).fill(p.accent));
    }
    header
}

/// The scrolling viewport of pane `i`, showing the tab `t`.
fn viewport(s: &Viewer, p: &Palette, i: usize, t: &DocTab) -> El {
    let slot = &s.split.panes[i];
    let bridge = slot.bridge.clone();
    let waker = s.waker.clone();
    let dpr = t.layout.dpr.max(0.25);
    let key = VIEWPORT_KEYS[i];

    let can_pan = t.layout.w as f32 / dpr > slot.vw + 1.0 || t.layout.h as f32 / dpr > slot.vh + 1.0;
    let vp_cursor = if t.dragging {
        Cursor::Grabbing
    } else if can_pan {
        Cursor::Grab
    } else {
        Cursor::Default
    };

    let mut vp = el()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(p.stage)
        .clip_soft(0.0)
        .cursor(ui_sign::viewport_cursor(s, t).unwrap_or(vp_cursor))
        // Pages and tiles must land exactly where layout puts them: no implicit layout springs.
        .instant_changes()
        .scroll_xy()
        .on_scroll_offset(move |pos: ScrollPos| {
            if bridge.set(pos.offset[0], pos.offset[1]) {
                if let Some(w) = &waker {
                    w();
                }
            }
        })
        .on_layout_tx(move |s: &mut Viewer, r: [f32; 4], tx: &mut Tx| {
            s.viewport_resized(i, r[2], r[3]);
            tx.request_poll();
        })
        .on_wheel(move |s: &mut Viewer, e: WheelEvent, _tx: &mut Tx| {
            // Scrolling or zooming inside a pane is working in it: it takes the focus.
            s.focus_pane(i);
            if !(e.mods.cmd || e.mods.ctrl) || e.dy == 0.0 {
                return false;
            }
            // Natural Windows zoom: Ctrl + Wheel UP (dy > 0) zooms IN, DOWN zooms OUT.
            let f = if e.precise && !e.notch {
                (e.dy * 0.004).exp()
            } else {
                1.12f32.powf(e.dy.signum())
            };
            let pane = s.pane_at(i);
            let Some(t) = s.tabs.get_mut(s.split.panes[i].tab_id) else {
                return false;
            };
            t.fit = Fit::None;
            t.zoom_to(&pane, t.zoom * f, Some((e.x, e.y)));
            true
        })
        .on_drag(move |s: &mut Viewer, drag: &mut Drag, tx: &mut Tx| {
            if drag.phase == Phase::Down {
                s.focus_pane(i);
            }
            if ui_sign::viewport_drag(s, drag) {
                return;
            }
            let pane = s.pane_at(i);
            let Some(t) = s.tabs.get_mut(s.split.panes[i].tab_id) else {
                return;
            };
            match drag.phase {
                Phase::Down => {
                    if drag.clicks == 2 {
                        if t.fit != Fit::None || t.zoom < 1.4 {
                            t.fit = Fit::None;
                            t.zoom_to(&pane, (t.zoom * 1.75).clamp(1.25, 3.0), Some((drag.x, drag.y)));
                        } else {
                            t.set_fit(&pane, Fit::Width);
                        }
                        return;
                    }
                    t.dragging = true;
                    t.drag_start_scroll = (t.sx, t.sy);
                }
                Phase::Move => {
                    if t.dragging {
                        let (mx, my) = t.max_scroll(&pane);
                        let nx = (t.drag_start_scroll.0 - drag.dx).clamp(0.0, mx);
                        let ny = (t.drag_start_scroll.1 - drag.dy).clamp(0.0, my);
                        t.sx = nx;
                        t.sy = ny;
                        t.expect = None;
                        t.glide_y = None;
                        t.dirty = true;
                        tx.scroll_to_instant(VIEWPORT_KEYS[i], nx, ny);
                        tx.request_poll();
                    }
                }
                Phase::Up => {
                    t.dragging = false;
                }
            }
        });

    if t.doc.is_none() {
        let (msg, col_c) = match (&t.loading, &t.error) {
            (_, Some(e)) => (format!("Impossibile aprire il documento: {e}"), p.danger),
            (Some(name), _) => (format!("Apertura di {name}\u{2026}"), p.ink_dim),
            _ if s.split.is_split() => ("Scegli una scheda, trascinane una qui o apri un PDF in questo pannello".to_string(), p.ink_dim),
            _ => ("Apri un PDF con \u{201C}Apri\u{201D} (Ctrl+O) o trascina un file nella finestra".to_string(), p.ink_dim),
        };
        let mut empty = col()
            .w_full()
            .h_full()
            .px(24.0)
            .gap(14.0)
            .center()
            .child(text(msg).key(format!("empty-{i}")).font(font_ui(if s.split.is_split() { 13.0 } else { 14.0 }, 500.0)).color(col_c));
        if s.split.is_split() && t.loading.is_none() {
            empty = empty.child(
                el().key(format!("pane-pick-{i}"))
                    .role("button")
                    .label("Apri PDF in questo pannello")
                    .h(28.0)
                    .px(12.0)
                    .radius(6.0)
                    .center()
                    .cursor(Cursor::Pointer)
                    .fill(p.surface)
                    .hover_fill(p.surface_hover)
                    .border(1.0, p.hairline)
                    .on_press_tx(move |s: &mut Viewer, _| s.open_dialog_in(i))
                    .child(text("Apri PDF\u{2026}").font(font_ui(12.0, 500.0)).color(p.ink).nowrap()),
            );
        }
        return vp.child(empty);
    }

    let s_px = t.layout.scale_q as f32 / 1000.0;
    let tile = TILE as f32;
    let mut items: Vec<El> = Vec::with_capacity(t.show.len() + t.old.len() + 2 * (t.vis.1 - t.vis.0) + 1);

    for n in t.vis.0..t.vis.1 {
        let Some(b) = t.layout.pages.get(n) else { continue };
        let (x, y, w, h) = (b.x as f32 / dpr, b.y as f32 / dpr, b.w as f32 / dpr, b.h as f32 / dpr);
        let preview = t.previews.get(n).and_then(|o| o.as_ref());
        // Transparent background once preview is loaded so dark covers never show a white subpixel halo.
        let mut page = el()
            .key(format!("page-{i}-{n}"))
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

    for o in &t.old {
        let Some(b) = t.layout.pages.get(o.page) else { continue };
        let x = (b.x as f32 + o.rect[0] * s_px) / dpr;
        let y = (b.y as f32 + o.rect[1] * s_px) / dpr;
        items.push(
            el().key(format!("old-{i}-{:x}", o.id))
                .absolute(x, y)
                .size(o.rect[2] * s_px / dpr, o.rect[3] * s_px / dpr)
                .pixels(&o.pixels),
        );
    }

    for st in &t.show {
        let Some(b) = t.layout.pages.get(st.page as usize) else { continue };
        let x = (b.x as f32 + st.tx as f32 * tile) / dpr;
        let y = (b.y as f32 + st.ty as f32 * tile) / dpr;
        items.push(
            el().key(format!("tile-{i}-{}-{}-{}-{}", st.page, t.layout.scale_q, st.tx, st.ty))
                .absolute(x, y)
                .size(st.w as f32 / dpr, st.h as f32 / dpr)
                .pixels(&st.pixels)
                .image_filter(ImageFilter::Nearest),
        );
    }

    ui_sign::page_overlays(s, p, t, &mut items);

    vp = vp.child(
        el().key(format!("content-{i}"))
            .size(t.layout.w as f32 / dpr, t.layout.h as f32 / dpr)
            .children(items),
    );
    vp
}

/// Pane `i` of the workspace: its header (only while the view is split) over its viewport.
fn pane_view(s: &Viewer, p: &Palette, i: usize, frame: [f32; 4]) -> El {
    let pane = col().key(format!("pane-{i}")).min_w(0.0).min_h(0.0).clip_soft(0.0).instant_changes();
    // The first pane takes the share the divider gives it, the second one what is left.
    let mut pane = match (s.split.layout, i) {
        (SplitLayout::Vertical, 0) => pane.w(frame[2]).h_full(),
        (SplitLayout::Horizontal, 0) => pane.h(frame[3]).w_full(),
        (SplitLayout::Horizontal, _) => pane.grow(1.0).w_full(),
        _ => pane.grow(1.0).h_full(),
    };
    let Some(t) = s.tabs.get(s.split.panes[i].tab_id) else {
        return pane;
    };
    if s.split.is_split() {
        pane = pane.child(pane_header(s, p, i, t));
    }
    pane.child(viewport(s, p, i, t))
}

/// The drag handle between the two panes: drag to resize, double click for two equal halves.
fn divider(s: &Viewer, p: &Palette) -> El {
    let vertical = s.split.layout == SplitLayout::Vertical;
    let grabbed = s.split.resizing();
    let handle = el()
        .key("split-divider")
        .role("separator")
        .label("Ridimensiona i pannelli")
        .help("Trascina per ridimensionare \u{00B7} doppio clic per 50/50")
        .cursor(if vertical { Cursor::ResizeColumn } else { Cursor::ResizeRow })
        .fill(if grabbed { p.accent } else { p.hairline })
        .hover_fill(if grabbed { p.accent } else { p.accent.alpha(0.55) })
        .on_drag(|s: &mut Viewer, d: &mut Drag, tx: &mut Tx| {
            let changed = match d.phase {
                Phase::Down if d.clicks == 2 => s.split.reset_ratio(),
                Phase::Down => {
                    s.split.resize_begin();
                    false
                }
                Phase::Move => s.split.resize_move(d.dx, d.dy),
                Phase::Up => s.split.resize_end(d.cancelled()),
            };
            if changed {
                // Both panes changed size: their tabs refit as soon as layout confirms it.
                s.tabs.mark_refit();
                tx.request_poll();
            }
        });
    if vertical {
        handle.w(DIVIDER).h_full()
    } else {
        handle.h(DIVIDER).w_full()
    }
}

/// The translucent snap zones shown over the workspace while a tab is dragged: the two halves
/// it can snap to, the one under the pointer lit up.
fn snap_overlay(s: &Viewer, p: &Palette, hover: Option<SnapZone>) -> El {
    let [_, _, w, h] = s.split.area;
    let zones = match hover {
        Some(SnapZone::Top | SnapZone::Bottom) => [SnapZone::Top, SnapZone::Bottom],
        _ => [SnapZone::Left, SnapZone::Right],
    };
    let inset = 10.0;
    let mut overlay = el()
        .key("snap-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .inert()
        .fill(p.stage.alpha(0.45));
    for zone in zones {
        let [x, y, zw, zh] = split::zone_frame(zone, w, h);
        let hot = hover == Some(zone);
        let pill = el()
            .h(26.0)
            .px(12.0)
            .radius(13.0)
            .center()
            .fill(if hot { p.accent } else { p.surface })
            .border(1.0, if hot { p.accent } else { p.hairline })
            .child(text(zone.label()).font(font_ui(12.0, 600.0)).color(if hot { p.ink } else { p.ink_dim }).nowrap());
        overlay = overlay.child(
            el().key(format!("snap-zone-{}", zone.pane()))
                .absolute(x + inset, y + inset)
                .size((zw - 2.0 * inset).max(0.0), (zh - 2.0 * inset).max(0.0))
                .radius(10.0)
                .center()
                .fill(p.accent.alpha(if hot { 0.30 } else { 0.07 }))
                .border(if hot { 2.0 } else { 1.0 }, p.accent.alpha(if hot { 0.95 } else { 0.35 }))
                .child(pill),
        );
    }
    overlay
}

/// Everything between the thumbnail rail and the right edge: one pane, or two with the divider
/// between them, and the snap zones on top while a tab is being dragged.
fn workspace(s: &Viewer, p: &Palette) -> El {
    let frames = s.split.frames();
    let stacked = s.split.layout == SplitLayout::Horizontal;
    let mut ws = (if stacked { col() } else { row() })
        .key("workspace")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .clip_soft(0.0)
        .instant_changes()
        .on_layout_tx(|s: &mut Viewer, r: [f32; 4], tx: &mut Tx| {
            if s.split.set_area(r) {
                s.relaid = true;
                tx.request_poll();
            }
        })
        .child(pane_view(s, p, 0, frames.panes[0]));
    if s.split.is_split() {
        ws = ws.child(divider(s, p)).child(pane_view(s, p, 1, frames.panes[1]));
    }
    if let Some(hover) = s.split.snap_overlay() {
        ws = ws.child(snap_overlay(s, p, hover));
    }
    ws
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
    if let Some(screen) = home::view(s, &p, cx) {
        return match password::overlay(s, &p) {
            Some(overlay) => screen.child(overlay),
            None => screen,
        };
    }

    let mut body = row().key("body").w_full().grow(1.0).min_h(0.0).clip_soft(0.0);
    // In a split the rail keeps its place even when the focused pane is still empty, so the
    // panes do not jump every time the focus moves.
    if s.sidebar && (s.tab().doc.is_some() || s.split.is_split()) {
        body = body
            .child(sidebar(s, &p))
            .child(el().w(1.0).h_full().fill(p.hairline));
    }
    body = body.child(workspace(s, &p));

    let root = col()
        .key("root")
        .w_full()
        .h_full()
        .fill(p.stage)
        .clip_soft(0.0)
        .on_drop_files(|s: &mut Viewer, paths: &[PathBuf], _| {
            // Every dropped PDF gets a tab of its own; the first one is shown.
            let pdfs: Vec<String> = paths
                .iter()
                .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
                .filter_map(|p| p.to_str().map(str::to_string))
                .collect();
            s.open_paths(&pdfs);
        })
        .child(tab_bar(s, &p))
        .child(toolbar(s, &p))
        .child(el().w_full().h(1.0).fill(p.hairline))
        .children(ui_sign::bar(s, &p))
        .child(body)
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(status_bar(s, &p))
        .children(ui_sign::modal(s, &p));
    // Password modals are drawn above everything else.
    match password::overlay(s, &p) {
        Some(overlay) => root.child(overlay),
        None => root,
    }
}

// ============================================================================
// Headless scenes & entry point
// ============================================================================

// The single-document scenes load their PDF in the tab that is already there.
fn scene_iron(s: &mut Viewer) {
    s.open_bench_here(0);
    s.goto_page(2);
}
fn scene_domino(s: &mut Viewer) {
    s.open_bench_here(1);
    s.set_fit(Fit::Page);
    s.goto_page(0);
}
fn scene_catalogo(s: &mut Viewer) {
    s.open_bench_here(1);
    s.goto_page(4);
}
fn scene_tecniche(s: &mut Viewer) {
    s.open_bench_here(2);
    s.goto_page(1);
}
fn scene_onda(s: &mut Viewer) {
    s.open_bench_here(3);
    s.goto_page(1);
}
fn scene_zoom(s: &mut Viewer) {
    s.open_bench_here(2);
    let pane = s.pane();
    let t = s.tabs.active_mut();
    t.fit = Fit::None;
    t.zoom = 2.0;
    t.relayout(&pane);
    s.goto_page(1);
}
/// Every benchmark PDF in a tab of its own; the second one is left on page 5, visited away
/// from and come back to.
fn scene_tabs(s: &mut Viewer) {
    for i in 0..s.bench.len() {
        s.open_bench(i);
    }
    s.switch_tab(1);
    s.goto_page(4);
    s.switch_tab(0);
    s.switch_tab(1);
}
/// Two different PDFs side by side: the catalogue on the left, with the focus, on page 5; the
/// Iron Planter on the right on page 3.
fn scene_split(s: &mut Viewer) {
    s.open_bench(0);
    s.open_bench(1);
    s.set_split(SplitLayout::Vertical);
    s.focus_pane(1);
    s.goto_page(2);
    s.focus_pane(0);
    s.goto_page(4);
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
            ("tabs", scene_tabs),
            ("split", scene_split),
            ("password", password::scene_password),
            ("proteggi", password::scene_protect),
            ("firma", ui_sign::scene_firma),
            ("firma-crea", ui_sign::scene_crea),
            ("firma-digita", ui_sign::scene_digita),
            ("onboarding", home::scene_onboarding),
            ("onboarding-2", home::scene_onboarding_2),
            ("onboarding-3", home::scene_onboarding_3),
            ("home", home::scene_home),
            ("home-empty", home::scene_home_empty),
        ],
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new(APP_TITLE, (1440.0, 900.0), init, view)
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
