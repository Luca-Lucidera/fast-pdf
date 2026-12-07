//! Per-document viewer state (`DocTab`) and the set of open tabs (`TabSet`).
//!
//! A `DocTab` owns everything that belongs to one open document: scroll position, zoom, fit
//! mode, page layout, rendered tiles and previews. It never looks at the window: the geometry it
//! is shown in arrives as a `Pane`, so the same tab can be driven by the single viewport or by
//! one half of a split view (see `split.rs`).
//!
//! A `TabSet` owns the tabs: which one is active, de-duplication by path, the empty start slot
//! and the memory budgets that all the open documents share.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::engine::{DocState, JobKey, TILE};
use crate::gfx::GpuImage;

/// Plain state of the toolbar's "go to page" field for one tab.
#[derive(Clone, Debug, Default)]
pub struct PageEdit {
    pub text: String,
    pub focused: bool,
}

impl PageEdit {
    pub fn new(text: impl Into<String>) -> PageEdit {
        PageEdit { text: text.into(), focused: false }
    }
}

pub const MARGIN: f32 = 24.0;
pub const GAP: f32 = 16.0;
pub const THUMB_W: f32 = 140.0;
pub const THUMB_PAD_TOP: f32 = 8.0;
pub const THUMB_PAD_BOT: f32 = 6.0;
pub const THUMB_LABEL_GAP: f32 = 5.0;
pub const THUMB_LABEL_H: f32 = 15.0;
pub const THUMB_GAP: f32 = 8.0;
pub const ZOOMS: [f32; 20] = [
    0.1, 0.17, 0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0,
    5.0, 6.0, 8.0,
];

/// Rendered tiles kept in memory, summed over every open tab.
pub const TILE_BUDGET: usize = 256 << 20;
/// Low-resolution page previews kept in memory, summed over every open tab.
pub const PREVIEW_BUDGET: usize = 96 << 20;
/// Display lists and decoded images kept by the open documents, summed over every open tab.
pub const DOC_CACHE_BUDGET: usize = 512 << 20;
/// Title of a tab with no document.
pub const EMPTY_TITLE: &str = "Nuova scheda";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fit {
    None,
    Width,
    Page,
}

/// A page rectangle in content space, device pixels.
#[derive(Clone, Copy, Default)]
pub struct PageBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub struct Layout {
    /// Device pixels per PDF point, in 1/1000.
    pub scale_q: u32,
    /// Device pixels per logical point this layout was built for.
    pub dpr: f32,
    pub pages: Vec<PageBox>,
    pub w: i32,
    pub h: i32,
}

impl Default for Layout {
    fn default() -> Layout {
        Layout { scale_q: 0, dpr: 1.0, pages: Vec::new(), w: 0, h: 0 }
    }
}

pub struct TileEntry {
    pub pixels: GpuImage,
    pub w: u32,
    pub h: u32,
    pub used: u64,
}

pub struct ShowTile {
    pub page: u32,
    pub tx: u32,
    pub ty: u32,
    pub w: u32,
    pub h: u32,
    pub pixels: GpuImage,
}

/// A tile of the previous zoom level, kept on screen (scaled) until the new tiles arrive.
pub struct OldTile {
    pub page: usize,
    /// Rectangle in page points.
    pub rect: [f32; 4],
    pub pixels: GpuImage,
    pub id: u64,
}

/// Precomputed thumbnail card placement inside the virtualized sidebar.
#[derive(Clone, Copy)]
pub struct ThumbBox {
    pub y: f32,
    pub img_h: f32,
    pub card_h: f32,
}

/// Where a tab is being shown: the viewport it scrolls in, in logical points, and the state of
/// the thumbnail rail next to it. One per visible pane.
#[derive(Clone, Copy, Debug)]
pub struct Pane {
    pub vw: f32,
    pub vh: f32,
    /// Device pixels per logical point.
    pub dpr: f32,
    pub now: f64,
    pub sidebar: bool,
    /// Scroll offset and height of the thumbnail rail.
    pub thumbs_y: f32,
    pub thumbs_h: f32,
}

/// Heavy contents taken out of a tab, to be dropped away from the UI thread.
pub struct Discarded {
    _tiles: HashMap<JobKey, TileEntry>,
    _show: Vec<ShowTile>,
    _old: Vec<OldTile>,
    _previews: Vec<Option<GpuImage>>,
    _doc: Option<Arc<DocState>>,
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string())
}

/// Identity of a file on disk, so the same PDF reached through two spellings of its path is
/// recognised as already open.
pub fn path_key(path: &str) -> String {
    let full = std::fs::canonicalize(path).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| path.to_string());
    let full = full.replace('\\', "/");
    let full = full.strip_prefix("//?/").unwrap_or(&full).to_string();
    if cfg!(windows) {
        full.to_lowercase()
    } else {
        full
    }
}

/// One open document (or an empty slot waiting for one) with all of its viewer state.
pub struct DocTab {
    /// Stable identity of the tab, never reused.
    pub id: u64,
    /// Generation of the last document this tab asked for; the engine stamps its results with
    /// it. 0 until the tab is asked to open something.
    pub generation: u64,
    /// Path of the document this tab holds or is loading.
    pub path: Option<String>,
    path_key: Option<String>,
    pub doc: Option<Arc<DocState>>,
    pub loading: Option<String>,
    /// True while a load is paused waiting for a PDF password: reserves the tab slot so another
    /// open cannot reuse it as blank.
    pub locked: bool,
    pub error: Option<String>,
    pub zoom: f32,
    pub fit: Fit,
    pub layout: Layout,
    pub sx: f32,
    pub sy: f32,
    /// Scroll request for the view: (x, y, smooth).
    pub pending: Option<(f32, f32, bool)>,
    /// Scroll position the view was asked for and has not confirmed yet, with retries left.
    pub expect: Option<(f32, f32, u8)>,
    pub glide_y: Option<(f32, f64)>,
    pub dragging: bool,
    pub drag_start_scroll: (f32, f32),
    pub tiles: HashMap<JobKey, TileEntry>,
    pub tile_bytes: usize,
    pub tick: u64,
    pub previews: Vec<Option<GpuImage>>,
    pub preview_bytes: usize,
    pub show: Vec<ShowTile>,
    pub old: Vec<OldTile>,
    pub old_until: f64,
    pub vis: (usize, usize),
    /// Range of pages currently visible (or prefetched) in the thumbnail rail.
    pub thumb_vis: (usize, usize),
    pub missing_visible: usize,
    pub current: usize,
    pub page_edit: PageEdit,
    pub thumbs: Vec<ThumbBox>,
    pub thumbs_h: f32,
    /// Scroll offset of the thumbnail rail when the tab was last shown.
    pub thumbs_y: f32,
    pub thumb_follow: Option<f32>,
    pub dirty: bool,
    pub refit: bool,
    pub sig: u64,
    /// Value of the tab set's clock when this tab was last made active.
    pub last_active: u64,
    /// When `Some(source_id)`, this tab is a lightweight companion view of another open tab
    /// (used to compare two pages of the same PDF side-by-side without duplicating memory).
    pub clone_of: Option<u64>,
}

impl DocTab {
    pub fn new(id: u64) -> DocTab {
        DocTab {
            id,
            generation: 0,
            path: None,
            path_key: None,
            doc: None,
            loading: None,
            locked: false,
            error: None,
            zoom: 1.0,
            fit: Fit::Width,
            layout: Layout::default(),
            sx: 0.0,
            sy: 0.0,
            pending: None,
            expect: None,
            glide_y: None,
            dragging: false,
            drag_start_scroll: (0.0, 0.0),
            tiles: HashMap::new(),
            tile_bytes: 0,
            tick: 0,
            previews: Vec::new(),
            preview_bytes: 0,
            show: Vec::new(),
            old: Vec::new(),
            old_until: 0.0,
            vis: (0, 0),
            thumb_vis: (0, 0),
            missing_visible: 0,
            current: 0,
            page_edit: PageEdit::new("1"),
            thumbs: Vec::new(),
            thumbs_h: 0.0,
            thumbs_y: 0.0,
            thumb_follow: None,
            dirty: true,
            refit: true,
            sig: 0,
            last_active: 0,
            clone_of: None,
        }
    }

    /// No document and none on its way: the slot can take the next document that is opened.
    pub fn is_blank(&self) -> bool {
        self.doc.is_none() && self.loading.is_none() && !self.locked
    }

    /// A pristine start slot: blank, and not showing the error of a failed open either.
    pub fn is_empty(&self) -> bool {
        self.is_blank() && self.error.is_none()
    }

    /// Label of the tab.
    pub fn title(&self) -> String {
        if let Some(name) = &self.loading {
            return name.clone();
        }
        if let Some(doc) = &self.doc {
            return doc.name.clone();
        }
        match &self.path {
            Some(path) => file_name(path),
            None => EMPTY_TITLE.to_string(),
        }
    }

    pub fn page_count(&self) -> usize {
        self.doc.as_ref().map(|d| d.page_count()).unwrap_or(0)
    }

    /// Whether results stamped with `generation` belong to the document shown in this tab.
    pub fn shows_generation(&self, generation: u64) -> bool {
        self.doc.as_ref().is_some_and(|d| d.generation == generation)
    }

    /// Marks the tab as waiting for the document at `path`, requested as `generation`. A
    /// document already in the tab stays on screen until the new one is installed.
    pub fn begin_load(&mut self, path: &str, generation: u64) {
        self.generation = generation;
        self.path = Some(path.to_string());
        self.path_key = Some(path_key(path));
        self.loading = Some(file_name(path));
        self.locked = false;
        self.error = None;
        self.dirty = true;
    }

    /// Records a failed open.
    pub fn fail(&mut self, error: String) {
        self.loading = None;
        self.locked = false;
        self.error = Some(error);
        if let Some(doc) = &self.doc {
            // The previous document is still the one on screen.
            self.path = Some(doc.path.clone());
            self.path_key = Some(path_key(&doc.path));
        }
        self.dirty = true;
    }

    /// Takes the heavy contents out of the tab, leaving it without a document.
    pub fn strip(&mut self) -> Discarded {
        self.tile_bytes = 0;
        self.preview_bytes = 0;
        Discarded {
            _tiles: std::mem::take(&mut self.tiles),
            _show: std::mem::take(&mut self.show),
            _old: std::mem::take(&mut self.old),
            _previews: std::mem::take(&mut self.previews),
            _doc: self.doc.take(),
        }
    }

    /// Shows `doc` in this tab from its first page, fitted to the width of `pane`. Returns what
    /// the tab held before.
    pub fn install(&mut self, doc: Arc<DocState>, pane: &Pane) -> Discarded {
        let garbage = self.strip();
        self.previews = vec![None; doc.page_count()];
        self.loading = None;
        self.error = None;
        self.path = Some(doc.path.clone());
        if self.path_key.is_none() {
            self.path_key = Some(path_key(&doc.path));
        }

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

        self.doc = Some(doc);
        self.current = 0;
        self.page_edit = PageEdit::new("1");
        self.fit = Fit::Width;
        self.zoom = self.fit_zoom(pane).unwrap_or(1.0);
        self.relayout(pane);
        self.sx = 0.0;
        self.sy = 0.0;
        self.pending = Some((0.0, 0.0, false));
        self.glide_y = None;
        self.dragging = false;
        self.thumbs_y = 0.0;
        self.thumb_follow = Some(0.0);
        self.dirty = true;
        garbage
    }

    /// The tab stops being shown: transient interaction state is forgotten, the position of the
    /// thumbnail rail is remembered. Scroll, zoom, fit, current page, tiles and previews stay.
    pub fn park(&mut self, thumbs_y: f32) {
        self.dragging = false;
        self.glide_y = None;
        self.pending = None;
        self.expect = None;
        self.thumb_follow = None;
        self.old.clear();
        if self.doc.is_some() {
            self.thumbs_y = thumbs_y;
        }
    }

    /// The tab is shown again: the view is asked to go back to where the tab was left.
    pub fn resume(&mut self) {
        self.pending = Some((self.sx, self.sy, false));
        self.expect = None;
        self.glide_y = None;
        self.dragging = false;
        if self.doc.is_some() {
            self.thumb_follow = Some(self.thumbs_y);
            self.page_edit = PageEdit::new((self.current + 1).to_string());
        }
        self.dirty = true;
    }

    pub fn fit_zoom(&self, pane: &Pane) -> Option<f32> {
        let doc = self.doc.as_ref()?;
        match self.fit {
            Fit::None => None,
            Fit::Width => {
                let maxw = doc.sizes.iter().map(|s| s.0).fold(1.0f32, f32::max);
                Some(((pane.vw - 2.0 * MARGIN - 2.0) / maxw).clamp(0.05, 12.0))
            }
            Fit::Page => {
                let (w, h) = doc.sizes.get(self.current).copied().unwrap_or((595.0, 842.0));
                Some(((pane.vw - 2.0 * MARGIN) / w).min((pane.vh - 2.0 * MARGIN) / h).clamp(0.05, 12.0))
            }
        }
    }

    pub fn relayout(&mut self, pane: &Pane) {
        let Some(doc) = self.doc.clone() else {
            self.layout = Layout::default();
            return;
        };
        let dpr = pane.dpr.max(0.25);
        let scale_q = ((self.zoom * dpr * 1000.0).round() as u32).clamp(20, 64_000);
        let s = scale_q as f32 / 1000.0;
        let margin = (MARGIN * dpr).round() as i32;
        let gap = (GAP * dpr).round() as i32;
        let vw_px = (pane.vw * dpr).floor() as i32;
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
            self.old_until = pane.now + 2.0;
            // Clear stale-scale tiles immediately so they are never painted at the new layout
            // before `collect()` runs; `self.old` holds the scaled stand-ins in page-point coords.
            self.show.clear();
        }
        self.layout = Layout { scale_q, dpr, pages, w: cw, h: (y - gap + margin).max(1) };
        self.dirty = true;
    }

    /// Page under the logical content point (x, y), with the position inside it as fractions.
    pub fn locate(&self, x: f32, y: f32) -> (usize, f32, f32) {
        let dpr = self.layout.dpr;
        let (px, py) = (x * dpr, y * dpr);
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

    /// Inverse of `locate` in the current layout.
    pub fn place(&self, at: (usize, f32, f32)) -> (f32, f32) {
        let dpr = self.layout.dpr;
        match self.layout.pages.get(at.0) {
            Some(b) => ((b.x as f32 + at.1 * b.w as f32) / dpr, (b.y as f32 + at.2 * b.h as f32) / dpr),
            None => (0.0, 0.0),
        }
    }

    pub fn max_scroll(&self, pane: &Pane) -> (f32, f32) {
        let dpr = self.layout.dpr;
        ((self.layout.w as f32 / dpr - pane.vw).max(0.0), (self.layout.h as f32 / dpr - pane.vh).max(0.0))
    }

    pub fn scroll_to(&mut self, pane: &Pane, x: f32, y: f32, smooth: bool) {
        let (mx, my) = self.max_scroll(pane);
        let (x, y) = (x.clamp(0.0, mx), y.clamp(0.0, my));
        self.pending = Some((x, y, smooth));
        if !smooth {
            self.sx = x;
            self.sy = y;
            self.glide_y = None;
        }
        self.dirty = true;
    }

    pub fn scroll_by(&mut self, pane: &Pane, dy: f32) {
        let base = match self.glide_y {
            Some((y, until)) if pane.now < until => y,
            _ => self.sy,
        };
        let (_, my) = self.max_scroll(pane);
        let y = (base + dy).clamp(0.0, my);
        self.glide_y = Some((y, pane.now + 0.6));
        self.pending = Some((self.sx, y, true));
    }

    /// Changes the zoom keeping the content under `anchor` (viewport coordinates; the centre
    /// when `None`) where it is.
    pub fn zoom_to(&mut self, pane: &Pane, zoom: f32, anchor: Option<(f32, f32)>) {
        let zoom = zoom.clamp(0.05, 12.0);
        let (ax, ay) = anchor.unwrap_or((pane.vw * 0.5, pane.vh * 0.5));
        let at = self.locate(self.sx + ax, self.sy + ay);
        self.zoom = zoom;
        self.relayout(pane);
        let (cx, cy) = self.place(at);
        self.scroll_to(pane, cx - ax, cy - ay, false);
    }

    pub fn set_fit(&mut self, pane: &Pane, fit: Fit) {
        self.fit = fit;
        if let Some(z) = self.fit_zoom(pane) {
            let page = self.current;
            self.zoom = z;
            self.relayout(pane);
            self.goto_page(pane, page);
        }
    }

    pub fn zoom_step(&mut self, pane: &Pane, dir: i32) {
        let z = self.zoom;
        let next = if dir > 0 {
            ZOOMS.iter().copied().find(|v| *v > z * 1.01).unwrap_or(z)
        } else {
            ZOOMS.iter().rev().copied().find(|v| *v < z * 0.99).unwrap_or(z)
        };
        self.fit = Fit::None;
        self.zoom_to(pane, next, None);
    }

    pub fn goto_page(&mut self, pane: &Pane, page: usize) {
        let Some(b) = self.layout.pages.get(page.min(self.layout.pages.len().saturating_sub(1))).copied() else {
            return;
        };
        let dpr = self.layout.dpr;
        let y = (b.y as f32 - MARGIN * dpr * 0.5) / dpr;
        let x = if self.layout.w as f32 / dpr > pane.vw + 1.0 { self.sx } else { 0.0 };
        self.scroll_to(pane, x, y, false);
    }

    /// Scroll offset of the thumbnail rail that brings the current page into view.
    pub fn thumb_target(&self, rail_h: f32) -> Option<f32> {
        self.thumbs.get(self.current).map(|tb| (tb.y - rail_h.max(100.0) * 0.35).max(0.0))
    }

    /// Adapts the layout to a pane whose size or pixel density changed, keeping the content at
    /// the top-left corner of the viewport in place.
    pub fn apply_refit(&mut self, pane: &Pane) {
        self.refit = false;
        if self.doc.is_none() {
            return;
        }
        let at = self.locate(self.sx, self.sy);
        if let Some(z) = self.fit_zoom(pane) {
            self.zoom = z;
        }
        // A view resting against the top or the left edge stays there: the margin before the
        // first page does not scale with the page, so it must not be scrolled into.
        let (top, left) = (self.sy <= 0.5, self.sx <= 0.5);
        self.relayout(pane);
        let (x, y) = self.place(at);
        self.scroll_to(pane, if left { 0.0 } else { x }, if top { 0.0 } else { y }, false);
    }

    /// Stores a rendered tile. Returns false when the tile was already there.
    pub fn accept_tile(&mut self, key: JobKey, w: u32, h: u32, data: Vec<u8>) -> bool {
        if self.tiles.contains_key(&key) {
            return false;
        }
        self.tile_bytes += data.len();
        self.tiles.insert(key, TileEntry { pixels: GpuImage::from_rgba(w, h, data), w, h, used: self.tick });
        self.dirty = true;
        true
    }

    pub fn accept_tile_image(&mut self, key: JobKey, w: u32, h: u32, pixels: GpuImage) -> bool {
        if self.tiles.contains_key(&key) {
            return false;
        }
        self.tile_bytes += (w as usize) * (h as usize) * 4;
        self.tiles.insert(key, TileEntry { pixels, w, h, used: self.tick });
        self.dirty = true;
        true
    }

    /// Stores the low-resolution render of a page.
    pub fn accept_preview(&mut self, page: u32, w: u32, h: u32, data: Vec<u8>) -> bool {
        let Some(slot) = self.previews.get_mut(page as usize) else {
            return false;
        };
        if slot.is_none() {
            self.preview_bytes += data.len();
        }
        *slot = Some(GpuImage::from_rgba(w, h, data));
        self.dirty = true;
        true
    }

    pub fn accept_preview_image(&mut self, page: usize, w: u32, h: u32, pixels: GpuImage) -> bool {
        let Some(slot) = self.previews.get_mut(page) else {
            return false;
        };
        if slot.is_none() {
            self.preview_bytes += (w as usize) * (h as usize) * 4;
        }
        *slot = Some(pixels);
        self.dirty = true;
        true
    }

    /// Drops the least recently used tile and returns the bytes it held (0 when nothing can
    /// go). With `spare_current` the tiles touched by the latest `collect` are kept: they are
    /// the ones on screen.
    pub fn evict_lru_tile(&mut self, spare_current: bool) -> usize {
        let tick = self.tick;
        let victim = self.tiles.iter().filter(|(_, t)| !spare_current || t.used < tick).min_by_key(|(_, t)| t.used).map(|(k, _)| *k);
        let Some(key) = victim else {
            return 0;
        };
        let Some(t) = self.tiles.remove(&key) else {
            return 0;
        };
        let bytes = (t.w * t.h * 4) as usize;
        self.tile_bytes = self.tile_bytes.saturating_sub(bytes);
        if let JobKey::Tile { page, scale, tx, ty } = key {
            if scale == self.layout.scale_q {
                // Nothing may keep the pixels alive: a parked tab still lists what it showed.
                self.show.retain(|s| !(s.page == page && s.tx == tx && s.ty == ty));
            }
        }
        self.dirty = true;
        bytes
    }

    /// Drops the preview of the page farthest from the current one; returns the bytes freed.
    /// When `spare_visible` is set, pages inside the viewport range (`vis`) or thumbnail rail
    /// range (`thumb_vis`) are never evicted.
    pub fn evict_far_preview(&mut self, spare_visible: bool) -> usize {
        let current = self.current;
        let vis = self.vis;
        let tvis = self.thumb_vis;
        let victim = self
            .previews
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                p.is_some()
                    && (!spare_visible
                        || !((*i >= vis.0 && *i < vis.1) || (*i >= tvis.0 && *i < tvis.1)))
            })
            .max_by_key(|(i, _)| i.abs_diff(current))
            .map(|(i, _)| i);
        let Some(i) = victim else {
            return 0;
        };
        let (w, h) = self.previews[i].take().map(|p| p.size()).unwrap_or((0, 0));
        let bytes = (w * h * 4) as usize;
        self.preview_bytes = self.preview_bytes.saturating_sub(bytes);
        self.dirty = true;
        bytes
    }

    /// Works out what is on screen in `pane`: fills `show` with the tiles that are ready,
    /// updates the visible range and the current page, and lists in `wanted` the jobs still to
    /// run with their priority (lower is sooner; below 1000 means visible right now).
    pub fn collect(&mut self, pane: &Pane, wanted: &mut Vec<(JobKey, u32)>) {
        wanted.clear();
        if self.doc.is_none() {
            self.show.clear();
            return;
        }
        self.tick += 1;
        let tick = self.tick;
        let dpr = self.layout.dpr;
        let scale_q = self.layout.scale_q;
        let t = TILE as i32;
        let (vx0, vy0) = ((self.sx * dpr) as i32, (self.sy * dpr) as i32);
        let (vw, vh) = ((pane.vw * dpr).ceil() as i32, (pane.vh * dpr).ceil() as i32);
        let (vx1, vy1) = (vx0 + vw, vy0 + vh);
        let (px0, px1) = (vx0 - vw / 4, vx1 + vw / 4);
        let (py0, py1) = (vy0 - vh * 3 / 4, vy1 + vh * 5 / 4);
        let pages = &self.layout.pages;
        let first = pages.partition_point(|b| b.y + b.h <= py0);
        let mut last = first;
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
            if page_visible {
                if let Some(doc) = &self.doc {
                    if doc.cached_page_text(last).is_none() {
                        wanted.push((JobKey::Text { page }, 25));
                    }
                }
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
        let mut thumb_vis = (0usize, 0usize);
        if pane.sidebar && !self.thumbs.is_empty() {
            let ty = pane.thumbs_y;
            let th = pane.thumbs_h.max(pane.vh);
            let a = self.thumbs.partition_point(|tb| tb.y + tb.card_h < ty - 300.0);
            let mut i = a;
            while i < self.thumbs.len() && self.thumbs[i].y < ty + th + 600.0 {
                if self.previews[i].is_none() && !wanted.iter().any(|(k, _)| *k == JobKey::Preview { page: i as u32 }) {
                    wanted.push((JobKey::Preview { page: i as u32 }, 500 + (i as i64 - current as i64).unsigned_abs().min(400) as u32));
                }
                i += 1;
            }
            thumb_vis = (a, i);
        }
        self.missing_visible = missing_visible;
        if missing_visible == 0 || pane.now > self.old_until {
            self.old.clear();
        }
        self.vis = (first, last);
        self.thumb_vis = thumb_vis;
        let cur_changed = current != self.current;
        self.current = current;
        if cur_changed {
            if !self.page_edit.focused {
                self.page_edit = PageEdit::new((current + 1).to_string());
            }
            if let Some(tb) = self.thumbs.get(current).copied() {
                let ty = pane.thumbs_y;
                let th = pane.thumbs_h.max(100.0);
                if tb.y < ty + 8.0 || tb.y + tb.card_h > ty + th - 16.0 {
                    self.thumb_follow = Some((tb.y - th * 0.35).max(0.0));
                }
            }
        }
        self.show = show;
    }

    /// Recomputes the fingerprint of what the tab shows; true when it changed since last time.
    pub fn signature(&mut self) -> bool {
        let sig = if self.doc.is_none() {
            1 + self.loading.is_some() as u64 + 2 * self.error.is_some() as u64
        } else {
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
            hsh.finish()
        };
        let changed = sig != self.sig;
        self.sig = sig;
        changed
    }
}

/// Outcome of asking the tab set to open a path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Opening {
    /// The document is already open (or already loading) in the tab at this index.
    Existing(usize),
    /// The tab at `index` now waits for the document: open it and report back with
    /// `TabSet::finish_open(generation, ..)`.
    Load { index: usize, generation: u64 },
}

/// The open tabs. There is always at least one: closing the last leaves an empty start slot.
pub struct TabSet {
    tabs: Vec<DocTab>,
    active: usize,
    next_id: u64,
    next_generation: u64,
    clock: u64,
}

impl Default for TabSet {
    fn default() -> TabSet {
        TabSet::new()
    }
}

impl TabSet {
    pub fn new() -> TabSet {
        let mut set = TabSet { tabs: Vec::new(), active: 0, next_id: 1, next_generation: 1, clock: 0 };
        set.push_empty();
        set.stamp();
        set
    }

    fn push_empty(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(DocTab::new(id));
        self.tabs.len() - 1
    }

    fn stamp(&mut self) {
        self.clock += 1;
        self.tabs[self.active].last_active = self.clock;
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, DocTab> {
        self.tabs.iter()
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn active(&self) -> &DocTab {
        &self.tabs[self.active]
    }

    pub fn active_mut(&mut self) -> &mut DocTab {
        &mut self.tabs[self.active]
    }

    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// The tab with this identity.
    pub fn get(&self, id: u64) -> Option<&DocTab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut DocTab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// Adds an empty tab at the end without showing it and returns its identity: the slot a
    /// second pane waits in for a document.
    pub fn add_empty(&mut self) -> u64 {
        let index = self.push_empty();
        self.tabs[index].id
    }

    /// Identity of the tab waiting for the document requested as `generation`.
    pub fn loading_id(&self, generation: u64) -> Option<u64> {
        self.tabs.iter().find(|t| t.generation == generation && t.loading.is_some()).map(|t| t.id)
    }

    /// Makes the tab at `index` the active one without parking the tab being left: both stay on
    /// screen, each in a pane of a split view, and only the focus moves. `thumbs_y` is the
    /// scroll offset of the thumbnail rail, remembered for the tab that had it.
    pub fn focus_shown(&mut self, index: usize, thumbs_y: f32) -> bool {
        if index >= self.tabs.len() || index == self.active {
            return false;
        }
        let left = &mut self.tabs[self.active];
        if left.doc.is_some() {
            left.thumbs_y = thumbs_y;
        }
        left.thumb_follow = None;
        left.dirty = true;
        self.active = index;
        let tab = &mut self.tabs[index];
        if tab.doc.is_some() {
            tab.thumb_follow = Some(tab.thumbs_y);
        }
        tab.dirty = true;
        self.stamp();
        true
    }

    /// Index of the primary tab holding (or loading) the file at `path`.
    pub fn find_path(&self, path: &str) -> Option<usize> {
        let key = path_key(path);
        self.tabs
            .iter()
            .position(|t| t.clone_of.is_none() && t.path_key.as_deref() == Some(key.as_str()))
    }

    /// Creates a lightweight companion view sharing the same `Arc<DocState>` as `source_id` so the
    /// user can compare two pages of the same PDF side-by-side with independent scroll & zoom.
    pub fn open_duplicate_view(&mut self, source_id: u64, pane: &Pane) -> Option<u64> {
        let src = self.get(source_id)?;
        let doc = src.doc.clone()?;
        let path = src.path.clone();
        let path_key = src.path_key.clone();
        let generation = src.generation;
        let previews = src.previews.clone();
        let preview_bytes = src.preview_bytes;
        let current = src.current;
        let zoom = src.zoom;
        let fit = src.fit;

        let index = self.push_empty();
        let tab = &mut self.tabs[index];
        tab.path = path;
        tab.path_key = path_key;
        tab.generation = generation;
        tab.clone_of = Some(source_id);
        let _ = tab.install(doc, pane);
        tab.previews = previews;
        tab.preview_bytes = preview_bytes;
        tab.fit = fit;
        tab.zoom = zoom;
        tab.goto_page(pane, current);
        tab.refit = true;
        tab.dirty = true;
        Some(tab.id)
    }

    /// Moves a tab from `from` to `to` in the tab strip, keeping `active` pointing at the same tab.
    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return false;
        }
        let active_id = self.tabs[self.active].id;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        if let Some(idx) = self.index_of(active_id) {
            self.active = idx;
        }
        true
    }

    /// All tabs whose document carries `generation` (usually one, or two when comparing the same
    /// PDF side-by-side).
    pub fn deliver_tile(&mut self, generation: u64, key: JobKey, w: u32, h: u32, data: Vec<u8>) -> Vec<u64> {
        let matching: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.shows_generation(generation))
            .map(|(i, _)| i)
            .collect();
        if matching.is_empty() {
            return Vec::new();
        }
        let pixels = GpuImage::from_rgba(w, h, data);
        let mut accepted = Vec::new();
        for idx in matching {
            if self.tabs[idx].accept_tile_image(key, w, h, pixels.clone()) {
                accepted.push(self.tabs[idx].id);
            }
        }
        accepted
    }

    pub fn deliver_preview(&mut self, generation: u64, page: usize, w: u32, h: u32, data: Vec<u8>) -> Vec<u64> {
        let matching: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.shows_generation(generation))
            .map(|(i, _)| i)
            .collect();
        if matching.is_empty() {
            return Vec::new();
        }
        let pixels = GpuImage::from_rgba(w, h, data);
        let mut accepted = Vec::new();
        for idx in matching {
            if self.tabs[idx].accept_preview_image(page, w, h, pixels.clone()) {
                accepted.push(self.tabs[idx].id);
            }
        }
        accepted
    }

    /// The tab whose document carries `generation`: where the engine's tiles and previews go,
    /// whether or not the tab is the one on screen.
    pub fn showing_generation_mut(&mut self, generation: u64) -> Option<(usize, &mut DocTab)> {
        self.tabs.iter_mut().enumerate().find(|(_, t)| t.shows_generation(generation))
    }

    /// Makes the tab at `index` the active one, parking the previous. `thumbs_y` is the scroll
    /// offset of the thumbnail rail, remembered for the tab being left. Returns false when
    /// nothing changed.
    pub fn activate(&mut self, index: usize, thumbs_y: f32) -> bool {
        if index >= self.tabs.len() || index == self.active {
            return false;
        }
        self.tabs[self.active].park(thumbs_y);
        self.active = index;
        self.tabs[index].resume();
        self.stamp();
        true
    }

    /// Moves to the next (`step` 1) or previous (`step` -1) tab, wrapping around.
    pub fn cycle(&mut self, step: i32, thumbs_y: f32) -> bool {
        let n = self.tabs.len() as i32;
        let next = (self.active as i32 + step).rem_euclid(n) as usize;
        self.activate(next, thumbs_y)
    }

    /// Activates an empty tab, adding one at the end unless an empty one is already there.
    pub fn new_tab(&mut self, thumbs_y: f32) -> usize {
        let index = match self.tabs.iter().position(|t| t.is_empty()) {
            Some(i) => i,
            None => self.push_empty(),
        };
        self.activate(index, thumbs_y);
        index
    }

    /// Asks for `path` in a tab of its own. A document that is already open is not opened
    /// twice: its tab is returned (and focused when `focus`). Otherwise the document goes to the
    /// active tab when that is blank and `focus` is set, else to a new tab at the end, which
    /// becomes active only when `focus`.
    pub fn open(&mut self, path: &str, focus: bool, thumbs_y: f32) -> Opening {
        if let Some(index) = self.find_path(path) {
            if focus {
                self.activate(index, thumbs_y);
            }
            if self.tabs[index].is_blank() {
                // A failed open sits in this tab: try again.
                return self.begin_load(index, path);
            }
            return Opening::Existing(index);
        }
        let index = if focus && self.tabs[self.active].is_blank() { self.active } else { self.push_empty() };
        if focus {
            self.activate(index, thumbs_y);
        }
        self.begin_load(index, path)
    }

    /// Asks for `path` in the active tab, replacing its document once the new one is ready.
    /// A document already open in another tab is focused instead.
    pub fn open_in_active(&mut self, path: &str, thumbs_y: f32) -> Opening {
        if let Some(index) = self.find_path(path) {
            self.activate(index, thumbs_y);
            if self.tabs[index].is_blank() {
                return self.begin_load(index, path);
            }
            return Opening::Existing(index);
        }
        self.begin_load(self.active, path)
    }

    /// Re-triggers loading `path` into the tab with `id`, keeping its slot in place.
    pub fn reload_tab(&mut self, id: u64, path: &str) -> Option<Opening> {
        let index = self.index_of(id)?;
        Some(self.begin_load(index, path))
    }

    /// Returns `(tab_id, path)` for the tab currently waiting on `generation`.
    pub fn loading_target(&self, generation: u64) -> Option<(u64, String)> {
        self.tabs
            .iter()
            .find(|t| t.generation == generation && t.loading.is_some())
            .and_then(|t| t.path.as_ref().map(|p| (t.id, p.clone())))
    }

    /// Cancels an in-flight load for `generation` without marking an error (e.g. while prompting
    /// for a PDF password). Returns the tab's index if found.
    pub fn pause_load(&mut self, generation: u64) -> Option<usize> {
        let index = self.tabs.iter().position(|t| t.generation == generation && t.loading.is_some())?;
        let tab = &mut self.tabs[index];
        tab.loading = None;
        tab.locked = true;
        tab.dirty = true;
        Some(index)
    }

    /// Clears a blank tab's path/loading/error back to a clean empty slot (when unlocking is cancelled).
    pub fn reset_blank(&mut self, id: u64) {
        if let Some(tab) = self.get_mut(id) {
            if tab.doc.is_none() {
                tab.path = None;
                tab.path_key = None;
                tab.loading = None;
                tab.locked = false;
                tab.error = None;
                tab.dirty = true;
            }
        }
    }

    fn begin_load(&mut self, index: usize, path: &str) -> Opening {
        let generation = self.next_generation;
        self.next_generation += 1;
        self.tabs[index].begin_load(path, generation);
        Opening::Load { index, generation }
    }

    /// Delivers the result of the open requested as `generation`. Returns the index of the tab
    /// it went to and what that tab held before, or `None` when the tab was closed or pointed
    /// at another document in the meantime.
    pub fn finish_open(&mut self, generation: u64, result: Result<Arc<DocState>, String>, pane: &Pane) -> Option<(usize, Option<Discarded>)> {
        let index = self.tabs.iter().position(|t| t.generation == generation && t.loading.is_some())?;
        let active = index == self.active;
        let tab = &mut self.tabs[index];
        match result {
            Ok(doc) => {
                let garbage = tab.install(doc, pane);
                if !active {
                    // Nothing shows it yet: `resume` asks for the scroll when it gets on screen.
                    tab.pending = None;
                    tab.thumb_follow = None;
                }
                Some((index, Some(garbage)))
            }
            Err(e) => {
                tab.fail(e);
                Some((index, None))
            }
        }
    }

    /// Closes the tab at `index` and returns its heavy contents. Closing the active tab moves
    /// to its right neighbour (the left one at the end of the strip); closing the last tab
    /// leaves an empty start slot.
    pub fn close(&mut self, index: usize) -> Option<Discarded> {
        if index >= self.tabs.len() {
            return None;
        }
        let mut tab = self.tabs.remove(index);
        let garbage = tab.strip();
        if self.tabs.is_empty() {
            self.push_empty();
            self.active = 0;
            self.tabs[0].resume();
            self.stamp();
        } else if index == self.active {
            self.active = index.min(self.tabs.len() - 1);
            self.tabs[self.active].resume();
            self.stamp();
        } else if index < self.active {
            self.active -= 1;
        }
        Some(garbage)
    }

    /// Asks every tab to adapt its layout to a new pane size or pixel density the next time it
    /// is shown.
    pub fn mark_refit(&mut self) {
        for t in &mut self.tabs {
            t.refit = true;
        }
        self.tabs[self.active].dirty = true;
    }

    /// Bytes of rendered tiles held by all the tabs.
    pub fn tile_bytes(&self) -> usize {
        self.tabs.iter().map(|t| t.tile_bytes).sum()
    }

    /// Bytes of page previews held by all the tabs.
    pub fn preview_bytes(&self) -> usize {
        self.tabs.iter().map(|t| t.preview_bytes).sum()
    }

    /// Bytes of decoded images held by all the open documents.
    pub fn image_cache_bytes(&self) -> usize {
        self.tabs.iter().filter_map(|t| t.doc.as_ref()).map(|d| d.pdf.image_cache.bytes()).sum()
    }

    /// Index of the tab not in `shown` that was visited longest ago, among those `has` accepts.
    fn coldest(&self, shown: &[u64], has: impl Fn(&DocTab) -> bool) -> Option<usize> {
        self.tabs.iter().enumerate().filter(|(_, t)| !shown.contains(&t.id) && has(t)).min_by_key(|(_, t)| t.last_active).map(|(i, _)| i)
    }

    /// Keeps the tiles of all the tabs within `budget` bytes. Tabs not in `shown` (the ids of
    /// the tabs on screen) pay first, the one visited longest ago before the others, each
    /// giving up its least recently used tiles; only then do the tabs on screen lose tiles, and
    /// never the ones they are displaying.
    pub fn enforce_tile_budget(&mut self, budget: usize, shown: &[u64]) {
        let mut total = self.tile_bytes();
        while total > budget {
            let freed = match self.coldest(shown, |t| !t.tiles.is_empty()) {
                Some(i) => self.tabs[i].evict_lru_tile(false),
                None => self.tabs.iter_mut().filter(|t| shown.contains(&t.id)).map(|t| t.evict_lru_tile(true)).find(|freed| *freed > 0).unwrap_or(0),
            };
            if freed == 0 {
                break;
            }
            total = total.saturating_sub(freed);
        }
    }

    /// Keeps the page previews of all the tabs within `budget` bytes: background tabs pay first,
    /// and once they are empty, visible tabs evict previews outside their visible page and
    /// thumbnail ranges (farthest from `current` first).
    pub fn enforce_preview_budget(&mut self, budget: usize, shown: &[u64]) {
        let mut total = self.preview_bytes();
        while total > budget {
            let freed = match self.coldest(shown, |t| t.preview_bytes > 0) {
                Some(i) => self.tabs[i].evict_far_preview(false),
                None => self.tabs.iter_mut().filter(|t| shown.contains(&t.id)).map(|t| t.evict_far_preview(true)).find(|freed| *freed > 0).unwrap_or(0),
            };
            if freed == 0 {
                break;
            }
            total = total.saturating_sub(freed);
        }
    }

    /// Keeps the display lists and decoded images of the open documents within `budget` bytes
    /// by emptying the caches of the tabs not in `shown`, coldest first.
    pub fn trim_doc_caches(&mut self, budget: usize, shown: &[u64]) {
        let mut sizes: Vec<usize> = self.tabs.iter().map(|t| t.doc.as_ref().map(|d| d.cache_bytes()).unwrap_or(0)).collect();
        let mut total: usize = sizes.iter().sum();
        while total > budget {
            let candidate = self.tabs.iter().enumerate().filter(|(i, t)| !shown.contains(&t.id) && sizes[*i] > 0).min_by_key(|(_, t)| t.last_active).map(|(i, _)| i);
            let Some(i) = candidate else {
                break;
            };
            if let Some(doc) = &self.tabs[i].doc {
                doc.trim_caches();
            }
            total -= sizes[i];
            sizes[i] = 0;
        }
    }

    /// Applies every shared memory budget; `shown` lists the ids of the tabs on screen.
    pub fn enforce_budgets(&mut self, shown: &[u64]) {
        self.enforce_tile_budget(TILE_BUDGET, shown);
        self.enforce_preview_budget(PREVIEW_BUDGET, shown);
        self.trim_doc_caches(DOC_CACHE_BUDGET, shown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::tiny_pdf_file;

    const MB: usize = 1 << 20;

    fn pane() -> Pane {
        Pane { vw: 1000.0, vh: 700.0, dpr: 1.0, now: 0.0, sidebar: true, thumbs_y: 0.0, thumbs_h: 700.0 }
    }

    /// Opens `path` the way the viewer does in its synchronous mode; returns the tab index.
    fn load(tabs: &mut TabSet, path: &str, focus: bool) -> usize {
        match tabs.open(path, focus, 0.0) {
            Opening::Existing(index) => index,
            Opening::Load { index, generation } => {
                let doc = DocState::open(path, generation).map(Arc::new);
                let (at, _) = tabs.finish_open(generation, doc, &pane()).expect("the tab is waiting");
                assert_eq!(at, index);
                index
            }
        }
    }

    fn tab(tabs: &TabSet, index: usize) -> &DocTab {
        tabs.iter().nth(index).expect("tab exists")
    }

    fn tab_mut(tabs: &mut TabSet, index: usize) -> &mut DocTab {
        let id = tab(tabs, index).id;
        tabs.tabs.iter_mut().find(|t| t.id == id).unwrap()
    }

    fn tile_key(page: u32, tx: u32) -> JobKey {
        JobKey::Tile { page, scale: 1234, tx, ty: 0 }
    }

    /// Gives the tab `count` one-megabyte tiles.
    fn fill(t: &mut DocTab, count: u32) {
        for i in 0..count {
            assert!(t.accept_tile(tile_key(0, i), 512, 512, vec![0u8; MB]));
        }
    }

    #[test]
    fn starts_with_one_empty_slot() {
        let tabs = TabSet::new();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.active_index(), 0);
        let t = tabs.active();
        assert!(t.is_empty() && t.is_blank());
        assert_eq!(t.title(), EMPTY_TITLE);
        assert_eq!(t.page_count(), 0);
    }

    #[test]
    fn documents_open_in_tabs_of_their_own() {
        let (a, b, c) = (tiny_pdf_file("tabs-open-a", 3), tiny_pdf_file("tabs-open-b", 2), tiny_pdf_file("tabs-open-c", 1));
        let mut tabs = TabSet::new();
        // The first document takes the empty start slot instead of leaving it behind.
        assert_eq!(load(&mut tabs, &a, true), 0);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.active().title(), "tabs-open-a.pdf");
        assert_eq!(tabs.active().page_count(), 3);
        // The next one gets a new tab and the focus.
        assert_eq!(load(&mut tabs, &b, true), 1);
        assert_eq!((tabs.len(), tabs.active_index()), (2, 1));
        // A background open adds a tab without stealing the focus.
        assert_eq!(load(&mut tabs, &c, false), 2);
        assert_eq!((tabs.len(), tabs.active_index()), (3, 1));
        assert_eq!(tab(&tabs, 2).page_count(), 1);
        assert!(tab(&tabs, 2).pending.is_none(), "a background tab asks for no scroll until it is shown");
        // Every tab has its own identity and its own document generation.
        let ids: Vec<u64> = tabs.iter().map(|t| t.id).collect();
        let generations: Vec<u64> = tabs.iter().map(|t| t.doc.as_ref().unwrap().generation).collect();
        assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
        assert!(generations[0] != generations[1] && generations[1] != generations[2] && generations[0] != generations[2]);
        for (i, generation) in generations.iter().enumerate() {
            assert_eq!(tabs.showing_generation_mut(*generation).map(|(index, _)| index), Some(i));
        }
    }

    #[test]
    fn an_open_document_is_focused_instead_of_duplicated() {
        let (a, b) = (tiny_pdf_file("tabs-dedupe-a", 2), tiny_pdf_file("tabs-dedupe-b", 2));
        let mut tabs = TabSet::new();
        load(&mut tabs, &a, true);
        load(&mut tabs, &b, true);
        assert_eq!(tabs.active_index(), 1);
        assert_eq!(tabs.open(&a, true, 0.0), Opening::Existing(0));
        assert_eq!((tabs.len(), tabs.active_index()), (2, 0), "the existing tab is focused");
        // The same file through another spelling of its path.
        let dir = std::path::Path::new(&b).parent().unwrap().to_string_lossy().to_string();
        let respelled = format!("{dir}/./tabs-dedupe-b.pdf");
        assert_eq!(tabs.open(&respelled, true, 0.0), Opening::Existing(1));
        assert_eq!((tabs.len(), tabs.active_index()), (2, 1));
        if cfg!(windows) {
            assert_eq!(tabs.open(&b.to_uppercase(), false, 0.0), Opening::Existing(1));
        }
        // Without focus the existing tab is found but the active one stays.
        assert_eq!(tabs.open(&a, false, 0.0), Opening::Existing(0));
        assert_eq!(tabs.active_index(), 1);
    }

    #[test]
    fn a_document_still_loading_is_not_requested_twice() {
        let a = tiny_pdf_file("tabs-loading-a", 2);
        let mut tabs = TabSet::new();
        let Opening::Load { index, generation } = tabs.open(&a, true, 0.0) else {
            panic!("first request loads");
        };
        assert_eq!(index, 0);
        assert_eq!(tabs.active().loading.as_deref(), Some("tabs-loading-a.pdf"));
        assert_eq!(tabs.active().title(), "tabs-loading-a.pdf");
        assert!(!tabs.active().is_blank());
        // Dropped again before the first load finished.
        assert_eq!(tabs.open(&a, true, 0.0), Opening::Existing(0));
        assert_eq!(tabs.len(), 1);
        let doc = DocState::open(&a, generation).map(Arc::new);
        assert!(tabs.finish_open(generation, doc, &pane()).is_some());
        assert!(tabs.active().loading.is_none() && tabs.active().doc.is_some());
    }

    #[test]
    fn switching_tabs_preserves_scroll_zoom_fit_page_and_pixels() {
        let (a, b) = (tiny_pdf_file("tabs-switch-a", 6), tiny_pdf_file("tabs-switch-b", 4));
        let p = pane();
        let mut tabs = TabSet::new();
        load(&mut tabs, &a, true);
        let mut jobs = Vec::new();
        {
            let t = tabs.active_mut();
            t.fit = Fit::None;
            t.zoom_to(&p, 2.0, None);
            t.goto_page(&p, 3);
            t.pending = None; // the view took the scroll request
            t.collect(&p, &mut jobs);
            assert_eq!(t.current, 3);
            assert!(!jobs.is_empty(), "the visible tiles are wanted");
            let (key, _) = *jobs.iter().find(|(k, prio)| matches!(k, JobKey::Tile { .. }) && *prio < 1000).expect("a visible tile is missing");
            assert!(t.accept_tile(key, 512, 512, vec![7u8; 512 * 512 * 4]));
            assert!(t.accept_preview(3, 10, 10, vec![9u8; 400]));
            t.collect(&p, &mut jobs);
            assert_eq!(t.show.len(), 1, "the tile that arrived is on screen");
        }
        let (sx, sy, zoom, current, layout_h) = {
            let t = tabs.active();
            (t.sx, t.sy, t.zoom, t.current, t.layout.h)
        };
        assert!(sy > 0.0 && (zoom - 2.0).abs() < 1e-6);

        // Work in another document.
        load(&mut tabs, &b, true);
        assert_eq!(tabs.active_index(), 1);
        {
            let t = tabs.active_mut();
            assert_eq!((t.sx, t.sy, t.current, t.fit), (0.0, 0.0, 0, Fit::Width));
            t.set_fit(&p, Fit::Page);
            t.goto_page(&p, 1);
            t.collect(&p, &mut jobs);
            assert_eq!(t.current, 1);
        }
        let b_state = {
            let t = tabs.active();
            (t.sx, t.sy, t.zoom, t.fit, t.current)
        };

        // Back to the first: nothing moved, and the view is asked to scroll there again.
        assert!(tabs.activate(0, 321.0));
        let t = tabs.active();
        assert_eq!((t.sx, t.sy, t.zoom, t.fit, t.current, t.layout.h), (sx, sy, zoom, Fit::None, current, layout_h));
        assert_eq!(t.pending, Some((sx, sy, false)));
        assert_eq!(t.tiles.len(), 1);
        assert_eq!(t.tile_bytes, 512 * 512 * 4);
        assert!(t.previews[3].is_some());
        assert_eq!(t.show.len(), 1, "what was on screen is shown again at once");
        assert_eq!(t.page_edit.text, "4");
        assert!(t.dirty);
        // The tab that was left remembers where its thumbnail rail was.
        assert_eq!(tab(&tabs, 1).thumbs_y, 321.0);

        // And forth: the second document is where it was left too.
        assert!(tabs.activate(1, 0.0));
        let t = tabs.active();
        assert_eq!((t.sx, t.sy, t.zoom, t.fit, t.current), b_state);
        assert_eq!(t.thumb_follow, Some(321.0));
        assert!(!tabs.activate(1, 0.0), "activating the active tab changes nothing");
        assert!(!tabs.activate(9, 0.0), "there is no such tab");
    }

    #[test]
    fn cycling_wraps_around_both_ways() {
        let mut tabs = TabSet::new();
        for name in ["tabs-cycle-a", "tabs-cycle-b", "tabs-cycle-c"] {
            load(&mut tabs, &tiny_pdf_file(name, 1), true);
        }
        assert_eq!(tabs.active_index(), 2);
        assert!(tabs.cycle(1, 0.0));
        assert_eq!(tabs.active_index(), 0);
        assert!(tabs.cycle(-1, 0.0));
        assert_eq!(tabs.active_index(), 2);
        assert!(tabs.cycle(-1, 0.0));
        assert_eq!(tabs.active_index(), 1);
        let mut single = TabSet::new();
        assert!(!single.cycle(1, 0.0), "one tab has nowhere to go");
    }

    #[test]
    fn closing_tabs_keeps_the_right_one_active() {
        let mut tabs = TabSet::new();
        for name in ["tabs-close-a", "tabs-close-b", "tabs-close-c", "tabs-close-d"] {
            load(&mut tabs, &tiny_pdf_file(name, 2), true);
        }
        let ids: Vec<u64> = tabs.iter().map(|t| t.id).collect();
        assert_eq!(tabs.active_index(), 3);

        // An inactive tab before the active one: same document stays active, one slot to the left.
        assert!(tabs.close(1).is_some());
        assert_eq!((tabs.len(), tabs.active_index(), tabs.active().id), (3, 2, ids[3]));
        // An inactive tab after the active one.
        tabs.activate(0, 0.0);
        assert!(tabs.close(2).is_some());
        assert_eq!((tabs.len(), tabs.active_index(), tabs.active().id), (2, 0, ids[0]));
        // The active tab: its right neighbour takes over and is asked to restore its view.
        tab_mut(&mut tabs, 1).sy = 55.0;
        assert!(tabs.close(0).is_some());
        assert_eq!((tabs.len(), tabs.active_index(), tabs.active().id), (1, 0, ids[2]));
        assert_eq!(tabs.active().pending, Some((0.0, 55.0, false)));
        assert!(tabs.close(7).is_none(), "there is no such tab");

        // The last tab: an empty start slot is left, with a new identity.
        assert!(tabs.close(0).is_some());
        assert_eq!((tabs.len(), tabs.active_index()), (1, 0));
        assert!(tabs.active().is_empty());
        assert!(!ids.contains(&tabs.active().id));
        assert_eq!(tabs.tile_bytes(), 0);
        // Closing the empty slot leaves an empty slot.
        assert!(tabs.close(0).is_some());
        assert!(tabs.len() == 1 && tabs.active().is_empty());
    }

    #[test]
    fn closing_the_active_tab_at_the_end_moves_left() {
        let mut tabs = TabSet::new();
        for name in ["tabs-end-a", "tabs-end-b", "tabs-end-c"] {
            load(&mut tabs, &tiny_pdf_file(name, 1), true);
        }
        let ids: Vec<u64> = tabs.iter().map(|t| t.id).collect();
        assert!(tabs.close(2).is_some());
        assert_eq!((tabs.active_index(), tabs.active().id), (1, ids[1]));
    }

    #[test]
    fn a_new_tab_is_an_empty_slot_and_the_next_document_fills_it() {
        let a = tiny_pdf_file("tabs-new-a", 1);
        let b = tiny_pdf_file("tabs-new-b", 1);
        let mut tabs = TabSet::new();
        load(&mut tabs, &a, true);
        assert_eq!(tabs.new_tab(0.0), 1);
        assert_eq!((tabs.len(), tabs.active_index()), (2, 1));
        assert!(tabs.active().is_empty());
        // Asking again does not pile up empty tabs.
        tabs.activate(0, 0.0);
        assert_eq!(tabs.new_tab(0.0), 1);
        assert_eq!((tabs.len(), tabs.active_index()), (2, 1));
        // The document opened from the empty tab lands in it.
        assert_eq!(load(&mut tabs, &b, true), 1);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.active().title(), "tabs-new-b.pdf");
    }

    #[test]
    fn a_failed_open_shows_its_error_and_can_be_retried() {
        let missing = std::env::temp_dir().join(format!("fast-pdf-tests-{}", std::process::id())).join("tabs-missing.pdf");
        let _ = std::fs::create_dir_all(missing.parent().unwrap());
        let _ = std::fs::remove_file(&missing);
        let missing = missing.to_string_lossy().to_string();
        let mut tabs = TabSet::new();
        let Opening::Load { generation, .. } = tabs.open(&missing, true, 0.0) else {
            panic!("loads");
        };
        let result = DocState::open(&missing, generation).map(Arc::new);
        assert!(result.is_err());
        assert_eq!(tabs.finish_open(generation, result, &pane()).map(|(i, g)| (i, g.is_some())), Some((0, false)));
        let t = tabs.active();
        assert!(t.error.is_some() && t.doc.is_none() && t.loading.is_none());
        assert!(t.is_blank() && !t.is_empty());
        assert_eq!(t.title(), "tabs-missing.pdf");

        // The file appears: opening it again retries in the same tab instead of just focusing it.
        std::fs::write(&missing, crate::tests::tiny_pdf(2, 595, 842)).unwrap();
        let Opening::Load { index, generation: retry } = tabs.open(&missing, true, 0.0) else {
            panic!("a failed tab is retried");
        };
        assert_eq!(index, 0);
        assert!(retry != generation);
        let result = DocState::open(&missing, retry).map(Arc::new);
        assert!(tabs.finish_open(retry, result, &pane()).is_some());
        assert_eq!((tabs.len(), tabs.active().page_count()), (1, 2));
        assert!(tabs.active().error.is_none());

        // A tab showing only an error is reused by the next document.
        let gone = format!("{missing}.gone.pdf");
        let Opening::Load { generation, .. } = tabs.open(&gone, true, 0.0) else {
            panic!("loads");
        };
        assert_eq!(tabs.len(), 2);
        tabs.finish_open(generation, Err("non trovato".into()), &pane());
        assert_eq!(load(&mut tabs, &tiny_pdf_file("tabs-after-error", 1), true), 1);
        assert_eq!(tabs.len(), 2);
    }

    #[test]
    fn a_result_for_a_closed_or_retargeted_tab_is_ignored() {
        let (a, b) = (tiny_pdf_file("tabs-stale-a", 1), tiny_pdf_file("tabs-stale-b", 3));
        let mut tabs = TabSet::new();
        let Opening::Load { generation: first, .. } = tabs.open(&a, true, 0.0) else {
            panic!("loads");
        };
        // The same tab is pointed at another document before the first arrives.
        let Opening::Load { generation: second, index } = tabs.open_in_active(&b, 0.0) else {
            panic!("loads");
        };
        assert_eq!(index, 0);
        let stale = DocState::open(&a, first).map(Arc::new);
        assert!(tabs.finish_open(first, stale, &pane()).is_none());
        assert!(tabs.active().doc.is_none());
        let fresh = DocState::open(&b, second).map(Arc::new);
        assert!(tabs.finish_open(second, fresh, &pane()).is_some());
        assert_eq!(tabs.active().page_count(), 3);

        // A tab closed while its document was loading.
        let Opening::Load { generation: third, index } = tabs.open(&a, false, 0.0) else {
            panic!("loads");
        };
        assert!(tabs.close(index).is_some());
        let late = DocState::open(&a, third).map(Arc::new);
        assert!(tabs.finish_open(third, late, &pane()).is_none());
        assert_eq!(tabs.len(), 1);
    }

    #[test]
    fn replacing_the_document_of_the_active_tab() {
        let (a, b) = (tiny_pdf_file("tabs-replace-a", 2), tiny_pdf_file("tabs-replace-b", 5));
        let mut tabs = TabSet::new();
        load(&mut tabs, &a, true);
        fill(tabs.active_mut(), 3);
        // The document already in the tab: nothing to do.
        assert_eq!(tabs.open_in_active(&a, 0.0), Opening::Existing(0));
        let Opening::Load { index, generation } = tabs.open_in_active(&b, 0.0) else {
            panic!("loads");
        };
        assert_eq!(index, 0);
        // The old document stays on screen until the new one is ready.
        assert_eq!(tabs.active().page_count(), 2);
        let doc = DocState::open(&b, generation).map(Arc::new);
        let (_, garbage) = tabs.finish_open(generation, doc, &pane()).unwrap();
        assert!(garbage.is_some(), "the previous contents are handed back to be dropped");
        let t = tabs.active();
        assert_eq!((tabs.len(), t.page_count(), t.tiles.len(), t.tile_bytes), (1, 5, 0, 0));
        assert_eq!(tabs.find_path(&a), None);
        assert_eq!(tabs.find_path(&b), Some(0));
    }

    #[test]
    fn tile_budget_is_shared_and_background_tabs_pay_first() {
        let mut tabs = TabSet::new();
        for name in ["tabs-budget-a", "tabs-budget-b", "tabs-budget-c"] {
            load(&mut tabs, &tiny_pdf_file(name, 1), true);
        }
        // Visit order: a (coldest), b, c (active).
        for i in 0..3 {
            fill(tab_mut(&mut tabs, i), 4);
        }
        assert_eq!(tabs.tile_bytes(), 12 * MB);
        let shown = [tabs.active().id];

        // Within budget: nothing goes.
        tabs.enforce_tile_budget(12 * MB, &shown);
        assert_eq!(tabs.tile_bytes(), 12 * MB);

        // Two megabytes over: the tab visited longest ago gives up its oldest tiles.
        tabs.enforce_tile_budget(10 * MB, &shown);
        assert_eq!((tab(&tabs, 0).tiles.len(), tab(&tabs, 1).tiles.len(), tab(&tabs, 2).tiles.len()), (2, 4, 4));
        assert_eq!(tab(&tabs, 0).tile_bytes, 2 * MB);

        // Far over: every background tab is emptied before the visible one loses anything.
        tabs.enforce_tile_budget(4 * MB, &shown);
        assert_eq!((tab(&tabs, 0).tiles.len(), tab(&tabs, 1).tiles.len(), tab(&tabs, 2).tiles.len()), (0, 0, 4));
        assert_eq!(tabs.tile_bytes(), 4 * MB);

        // Recency follows activation: after visiting a, it is b that pays.
        fill(tab_mut(&mut tabs, 0), 2);
        fill(tab_mut(&mut tabs, 1), 2);
        tabs.activate(0, 0.0);
        tabs.activate(2, 0.0);
        tabs.enforce_tile_budget(7 * MB, &[tabs.active().id]);
        assert_eq!((tab(&tabs, 0).tiles.len(), tab(&tabs, 1).tiles.len(), tab(&tabs, 2).tiles.len()), (2, 1, 4));
    }

    #[test]
    fn a_visible_tab_only_loses_tiles_it_is_not_showing() {
        let p = pane();
        let mut tabs = TabSet::new();
        load(&mut tabs, &tiny_pdf_file("tabs-visible-a", 1), true);
        let shown = [tabs.active().id];
        let mut jobs = Vec::new();
        {
            let t = tabs.active_mut();
            // Tiles of an older zoom level, then the ones the current view displays.
            fill(t, 5);
            t.collect(&p, &mut jobs);
            let visible: Vec<JobKey> = jobs.iter().filter(|(k, prio)| matches!(k, JobKey::Tile { .. }) && *prio < 1000).map(|(k, _)| *k).collect();
            assert!(visible.len() >= 2);
            for key in &visible {
                t.accept_tile(*key, 512, 512, vec![0u8; MB]);
            }
            t.collect(&p, &mut jobs);
            assert_eq!(t.show.len(), visible.len());
        }
        let on_screen = tabs.active().show.len();
        // A budget of nothing: the stale tiles go, the displayed ones stay.
        tabs.enforce_tile_budget(0, &shown);
        let t = tabs.active();
        assert_eq!(t.tiles.len(), on_screen);
        assert_eq!(t.tile_bytes, on_screen * MB);
        assert_eq!(t.show.len(), on_screen);
    }

    #[test]
    fn evicting_from_a_parked_tab_releases_what_it_was_showing() {
        let p = pane();
        let (a, b) = (tiny_pdf_file("tabs-parked-a", 1), tiny_pdf_file("tabs-parked-b", 1));
        let mut tabs = TabSet::new();
        load(&mut tabs, &a, true);
        let mut jobs = Vec::new();
        {
            let t = tabs.active_mut();
            t.collect(&p, &mut jobs);
            let visible: Vec<JobKey> = jobs.iter().filter(|(k, prio)| matches!(k, JobKey::Tile { .. }) && *prio < 1000).map(|(k, _)| *k).collect();
            for key in &visible {
                t.accept_tile(*key, 512, 512, vec![0u8; MB]);
            }
            t.collect(&p, &mut jobs);
            assert!(!t.show.is_empty());
        }
        load(&mut tabs, &b, true);
        tabs.enforce_tile_budget(0, &[tabs.active().id]);
        let parked = tab(&tabs, 0);
        assert!(parked.tiles.is_empty() && parked.show.is_empty(), "no pixels are kept alive by the parked tab");
        assert_eq!(parked.tile_bytes, 0);
        // Back on screen it simply asks for its tiles again.
        tabs.activate(0, 0.0);
        tabs.active_mut().collect(&p, &mut jobs);
        assert!(jobs.iter().any(|(k, prio)| matches!(k, JobKey::Tile { .. }) && *prio < 1000));
    }

    #[test]
    fn preview_budget_spares_the_visible_tab() {
        let mut tabs = TabSet::new();
        load(&mut tabs, &tiny_pdf_file("tabs-previews-a", 6), true);
        load(&mut tabs, &tiny_pdf_file("tabs-previews-b", 6), true);
        for i in 0..2 {
            let t = tab_mut(&mut tabs, i);
            for page in 0..6 {
                assert!(t.accept_preview(page, 100, 100, vec![0u8; 40_000]));
            }
            assert_eq!(t.preview_bytes, 240_000);
        }
        tab_mut(&mut tabs, 0).current = 1;
        tabs.enforce_preview_budget(320_000, &[tabs.active().id]);
        let (parked, visible) = (tab(&tabs, 0), tab(&tabs, 1));
        assert_eq!(visible.preview_bytes, 240_000, "the tab on screen keeps every preview");
        assert_eq!(parked.preview_bytes, 80_000);
        // The pages farthest from where the parked tab was left go first.
        let kept: Vec<usize> = parked.previews.iter().enumerate().filter(|(_, p)| p.is_some()).map(|(i, _)| i).collect();
        assert_eq!(kept, vec![0, 1]);
        // Replacing a preview does not count it twice.
        let t = tab_mut(&mut tabs, 1);
        t.accept_preview(0, 100, 100, vec![0u8; 40_000]);
        assert_eq!(t.preview_bytes, 240_000);
        assert!(!t.accept_preview(99, 1, 1, vec![0u8; 4]), "no such page");
    }

    #[test]
    fn visible_tab_evicts_offscreen_previews_when_over_budget() {
        let mut tabs = TabSet::new();
        load(&mut tabs, &tiny_pdf_file("tabs-previews-long", 20), true);
        let shown = [tabs.active().id];
        let t = tabs.active_mut();
        for page in 0..20 {
            assert!(t.accept_preview(page, 100, 100, vec![0u8; 40_000]));
        }
        t.current = 10;
        t.vis = (9, 12);
        t.thumb_vis = (8, 13);
        // Zero budget: every preview outside vis (9..12) and thumb_vis (8..13) is evicted;
        // pages 8..13 stay protected.
        tabs.enforce_preview_budget(0, &shown);
        let kept: Vec<usize> = tabs.active().previews.iter().enumerate().filter(|(_, p)| p.is_some()).map(|(i, _)| i).collect();
        assert_eq!(kept, vec![8, 9, 10, 11, 12]);
        assert_eq!(tabs.active().preview_bytes, 5 * 40_000);
    }

    #[test]
    fn document_caches_of_background_tabs_are_trimmed_first() {
        let mut tabs = TabSet::new();
        load(&mut tabs, &tiny_pdf_file("tabs-caches-a", 2), true);
        load(&mut tabs, &tiny_pdf_file("tabs-caches-b", 2), true);
        for t in tabs.iter() {
            let doc = t.doc.as_ref().unwrap();
            doc.display_list(0);
            assert!(doc.cache_bytes() > 0);
        }
        let shown = [tabs.active().id];
        tabs.trim_doc_caches(usize::MAX, &shown);
        assert!(tabs.iter().all(|t| t.doc.as_ref().unwrap().cache_bytes() > 0));
        tabs.trim_doc_caches(0, &shown);
        assert_eq!(tab(&tabs, 0).doc.as_ref().unwrap().cache_bytes(), 0, "the background document is trimmed");
        assert!(tab(&tabs, 1).doc.as_ref().unwrap().cache_bytes() > 0, "the visible one is left alone");
    }

    #[test]
    fn a_tab_adapts_to_a_resized_pane_when_it_comes_back() {
        let (a, b) = (tiny_pdf_file("tabs-refit-a", 5), tiny_pdf_file("tabs-refit-b", 1));
        let p = pane();
        let mut tabs = TabSet::new();
        load(&mut tabs, &a, true);
        let mut jobs = Vec::new();
        {
            let t = tabs.active_mut();
            t.refit = false;
            t.goto_page(&p, 2);
            t.collect(&p, &mut jobs);
            assert_eq!((t.current, t.fit), (2, Fit::Width));
        }
        let zoom_before = tabs.active().zoom;
        load(&mut tabs, &b, true);
        // The window shrinks while the first tab is in the background.
        let narrow = Pane { vw: 600.0, ..p };
        tabs.mark_refit();
        assert!(tab(&tabs, 0).refit && tab(&tabs, 1).refit);
        tabs.activate(0, 0.0);
        let t = tabs.active_mut();
        t.apply_refit(&narrow);
        assert!(!t.refit);
        assert!(t.zoom < zoom_before, "fit-width follows the narrower pane");
        t.collect(&narrow, &mut jobs);
        assert_eq!(t.current, 2, "the page it was on is still the current one");
        assert_eq!(t.pending, Some((t.sx, t.sy, false)));
    }

    #[test]
    fn layout_maps_points_to_pages_and_back() {
        let p = Pane { dpr: 1.5, ..pane() };
        let mut tabs = TabSet::new();
        let path = tiny_pdf_file("tabs-layout-a", 4);
        let Opening::Load { generation, .. } = tabs.open(&path, true, 0.0) else {
            panic!("loads");
        };
        let doc = DocState::open(&path, generation).map(Arc::new);
        tabs.finish_open(generation, doc, &p).unwrap();
        let t = tabs.active_mut();
        assert_eq!(t.layout.pages.len(), 4);
        assert_eq!(t.layout.dpr, 1.5);
        t.goto_page(&p, 2);
        let at = t.locate(t.sx + 300.0, t.sy + 200.0);
        assert_eq!(at.0, 2);
        let (x, y) = t.place(at);
        assert!((x - (t.sx + 300.0)).abs() < 0.01 && (y - (t.sy + 200.0)).abs() < 0.01);
        // Zooming around a point keeps that point of the page under the pointer.
        t.fit = Fit::None;
        let before = t.locate(t.sx + 300.0, t.sy + 200.0);
        t.zoom_to(&p, t.zoom * 1.5, Some((300.0, 200.0)));
        let after = t.locate(t.sx + 300.0, t.sy + 200.0);
        assert_eq!(before.0, after.0);
        assert!((before.1 - after.1).abs() < 0.01 && (before.2 - after.2).abs() < 0.01);
        let (mx, my) = t.max_scroll(&p);
        assert!(t.sx <= mx && t.sy <= my);
    }

    #[test]
    fn paths_are_compared_by_file_identity() {
        assert_eq!(path_key("C:\\docs\\a.pdf").contains('\\'), false);
        if cfg!(windows) {
            assert_eq!(path_key("Z:\\Nowhere\\A.PDF"), path_key("z:/nowhere/a.pdf"));
        }
        let real = tiny_pdf_file("tabs-key-a", 1);
        let dir = std::path::Path::new(&real).parent().unwrap().to_string_lossy().to_string();
        assert_eq!(path_key(&real), path_key(&format!("{dir}/../{}/tabs-key-a.pdf", std::path::Path::new(&dir).file_name().unwrap().to_string_lossy())));
        assert!(!path_key(&real).starts_with("//?/"));
    }
}
