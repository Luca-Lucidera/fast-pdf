//! Home screen ("Ultimi aperti" with cover previews) and the first-run tour.
//!
//! Mounted as a child module of `ui` (see the `#[path]` declaration there), so it shares the
//! Studio Graphite palette and the `Viewer` state without widening their visibility. Everything
//! this feature owns lives in [`Home`]; `ui.rs` touches it through a handful of hooks:
//! [`launch`], [`poll`], [`on_key`], [`view`], [`toolbar_button`] and the headless scenes.
//!
//! The screen never opens a document itself: it calls `Viewer::open_path` / `open_dialog` and
//! notices in [`poll`] that the viewer moved on (its open generation changed), which is also
//! how documents opened by any other route (drop, dialog, shortcut) leave the Home screen and
//! land in the recent list.

use std::collections::HashMap;
use std::path::PathBuf;

use rune::{
    col, el, row, spacer, text, text_input, Color, Cursor, Cx, El, Key, KeyEvent, LineCap, Pixels,
    ScrollSpec, Shape, SurfaceFit, TextEdit, Tx,
};

use super::{font_num, font_ui, hex, Palette, Viewer, BENCH_LABELS, SIDEBAR_W, STATUSBAR_H, TABBAR_H, TOOLBAR_H};
use crate::app_state::{
    file_name, format_size, is_protected_error, load_cover, local_utc_offset, pages_label, parent_folder,
    path_hash, path_key, relative_time, resolve_stored_path, unix_now, Cover, CoverResult, RecentDoc, Store, ThumbLoader,
};
use crate::split::SplitView;
use crate::tab::TabSet;

const HEADER_H: f32 = 76.0;
const PAGE_PAD: f32 = 32.0;
const CONTENT_MAX: f32 = 1180.0;
const GRID_GAP: f32 = 16.0;
const CARD_MIN_W: f32 = 204.0;
const CARD_INFO_H: f32 = 82.0;
const COVER_PAD: f32 = 14.0;
const TOUR_STEPS: usize = 3;
const SEARCH_KEY: &str = "home-search";
/// Clock of the headless scenes (2026-12-04 15:30 UTC), so snapshots never drift.
const SCENE_NOW: u64 = 1_796_398_200;

// Icons: stroked paths on a 16 x 16 grid.
const IC_HOME: &str = "M2.5 7.6 L8 3 L13.5 7.6 M4 6.6 V13 H12 V6.6";
const IC_SEARCH: &str = "M11.2 6.9 A4.3 4.3 0 1 1 2.6 6.9 A4.3 4.3 0 1 1 11.2 6.9 M10.2 10.2 L13.6 13.6";
const IC_CLOSE: &str = "M4.2 4.2 L11.8 11.8 M11.8 4.2 L4.2 11.8";
const IC_PIN: &str = "M6 2.5 H10 L9.6 6.6 L12 9.2 H4 L6.4 6.6 Z M8 9.2 V13.6";
const IC_DOC: &str = "M4.5 2 H9.5 L12 4.5 V14 H4.5 Z M9.5 2 V4.5 H12";
const IC_LOCK: &str = "M4.5 7.5 H11.5 V13 H4.5 Z M6 7.5 V5.6 A2 2 0 0 1 10 5.6 V7.5";
const IC_DROP: &str = "M8 2.5 V9.6 M5 6.8 L8 9.8 L11 6.8 M3 12.8 H13";
const IC_BACK: &str = "M9.6 4 L5.6 8 L9.6 12";
const IC_NEXT: &str = "M6.4 4 L10.4 8 L6.4 12";
const IC_BOLT: &str = "M9 2 L4 9 H7.8 L7 14 L12 7 H8.2 Z";
const IC_TILES: &str = "M2.5 2.5 H7 V7 H2.5 Z M9 2.5 H13.5 V7 H9 Z M2.5 9 H7 V13.5 H2.5 Z M9 9 H13.5 V13.5 H9 Z";
const IC_ZOOM: &str = "M11.2 6.9 A4.3 4.3 0 1 1 2.6 6.9 A4.3 4.3 0 1 1 11.2 6.9 M10.2 10.2 L13.6 13.6 M6.9 5 V8.8 M5 6.9 H8.8";
const IC_TABS: &str = "M2.5 4 H13.5 V12.5 H2.5 Z M2.5 6.6 H13.5 M6.6 4 V6.6";
const IC_SPLIT: &str = "M2.5 3.5 H13.5 V12.5 H2.5 Z M8 3.5 V12.5";
const IC_PEN: &str = "M3 13 L3.8 10.2 L10.8 3.2 L12.8 5.2 L5.8 12.2 Z M9.4 4.6 L11.4 6.6";
const IC_HELP: &str = "M6 6.2 A2 2 0 1 1 8 8.2 V9.4 M8 11.6 V11.7";

// ============================================================================
// State
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Screen {
    /// The viewer itself: this module draws nothing.
    Document,
    Home,
    /// The tour, at a zero-based step.
    Tour(usize),
}

/// A cover uploaded for drawing.
struct Art {
    pixels: Pixels,
    w: u32,
    h: u32,
}

impl Art {
    fn new(c: Cover) -> Art {
        Art { w: c.width, h: c.height, pixels: Pixels::from_rgba(c.width, c.height, c.rgba) }
    }
}

enum CoverSlot {
    Loading,
    Ready(Art),
    /// The file is gone; its last cover is kept when it was cached.
    Missing(Option<Art>),
    Protected,
    Unreadable,
}

enum NoticeKind {
    Missing,
    Unreadable(String),
}

/// The inline message shown when a recent document cannot be opened.
struct Notice {
    path: String,
    kind: NoticeKind,
}

/// A document opened from a card, until it is installed or fails.
struct Opening {
    path: String,
    generation: u64,
    /// Page to return to once the document is up.
    resume: Option<usize>,
}

pub(super) struct Home {
    store: Store,
    screen: Screen,
    search: TextEdit,
    /// Covers by [`path_key`].
    covers: HashMap<String, CoverSlot>,
    /// `None` in headless runs, where covers load inline.
    loader: Option<ThumbLoader>,
    started: bool,
    notice: Option<Notice>,
    opening: Option<Opening>,
    drop_hover: bool,
    confirm_clear: bool,
    /// `Viewer::generation` as last seen: a change means something asked to open a document.
    seen_generation: u64,
    /// Generation of the document already added to the recent list.
    recorded: u64,
    tracked_page: usize,
    /// Whether the window title currently names a document.
    doc_title: bool,
    now: u64,
    utc_offset: i64,
    frozen_clock: bool,
}

impl Home {
    /// `headless` keeps the state in memory: snapshots never read or write the user's files.
    pub(super) fn new(headless: bool) -> Home {
        let store = if headless { Store::ephemeral() } else { Store::open_default() };
        let loader = (!headless).then(|| ThumbLoader::spawn(store.thumbs_dir()));
        Home {
            store,
            screen: Screen::Document,
            search: TextEdit::new(""),
            covers: HashMap::new(),
            loader,
            started: false,
            notice: None,
            opening: None,
            drop_hover: false,
            confirm_clear: false,
            seen_generation: 0,
            recorded: 0,
            tracked_page: 0,
            doc_title: true,
            now: if headless { SCENE_NOW } else { unix_now() },
            utc_offset: if headless { 0 } else { local_utc_offset() },
            frozen_clock: headless,
        }
    }

    pub(super) fn is_showing(&self) -> bool {
        self.screen != Screen::Document
    }

    fn apply_cover(&mut self, path: &str, result: CoverResult) {
        let slot = match result {
            CoverResult::Ready(c) => CoverSlot::Ready(Art::new(c)),
            CoverResult::Missing(c) => CoverSlot::Missing(c.map(Art::new)),
            CoverResult::Protected => CoverSlot::Protected,
            CoverResult::Unreadable(_) => CoverSlot::Unreadable,
        };
        // A failed open turns out to be a file that is gone: say so instead of quoting the OS.
        if let Some(notice) = self.notice.as_mut().filter(|n| path_key(&n.path) == path_key(path)) {
            if matches!(slot, CoverSlot::Missing(_)) {
                notice.kind = NoticeKind::Missing;
            }
        }
        self.covers.insert(path_key(path), slot);
    }

    /// Asks for the cover of every document the Home screen shows and does not have yet.
    /// Documents that were missing are checked again: they may be back (a drive plugged in).
    fn request_covers(&mut self, samples: &[String]) {
        let wanted: Vec<String> = self.store.state().recent.iter().map(|r| r.path.clone()).chain(samples.iter().cloned()).collect();
        for path in wanted {
            let key = path_key(&path);
            match self.covers.get(&key) {
                None => {
                    self.covers.insert(key, CoverSlot::Loading);
                }
                Some(CoverSlot::Missing(_)) => {}
                Some(_) => continue,
            }
            match &self.loader {
                Some(loader) => loader.request(&path),
                None => {
                    let result = load_cover(None, &path);
                    self.apply_cover(&path, result);
                }
            }
        }
    }

    /// Adds a document to the recent list, stamped with this screen's clock and resolved to an
    /// absolute path so launches from another working directory still locate it.
    fn record(&mut self, path: &str, pages: usize, file_size: u64) -> String {
        let abs = resolve_stored_path(path);
        if self.frozen_clock {
            let now = self.now;
            self.store.update(|st| st.record_open_at(&abs, pages, file_size, now));
        } else {
            self.store.record_open(&abs, pages, file_size);
        }
        abs
    }

    fn refresh_clock(&mut self) -> bool {
        if self.frozen_clock {
            return false;
        }
        let now = unix_now();
        // Labels change at most once a minute; half that keeps them from lagging.
        if now / 30 == self.now / 30 {
            return false;
        }
        self.now = now;
        self.utc_offset = local_utc_offset();
        true
    }
}

// ============================================================================
// Hooks called from `ui.rs`
// ============================================================================

/// Start-up without a document: the tour on a first run, the Home screen afterwards.
pub(super) fn launch(s: &mut Viewer) {
    if s.home.store.state().needs_onboarding() {
        s.home.seen_generation = s.tab().generation;
        s.home.screen = Screen::Tour(0);
    } else {
        show(s);
    }
}

/// Records any successfully installed document (focused or background tab) into recents,
/// invalidating stale cover cache entries and resuming saved page when opened from a card.
pub(super) fn on_document_installed(s: &mut Viewer, tab_id: u64) {
    let Some(doc) = s.tabs.get(tab_id).and_then(|t| t.doc.clone()) else { return };
    let abs = s.home.record(&doc.path, doc.page_count(), doc.pdf.file_size as u64);
    if !matches!(s.home.covers.get(&path_key(&abs)), Some(CoverSlot::Ready(_))) {
        s.home.covers.remove(&path_key(&abs));
    }
    if tab_id == s.tab().id {
        s.home.recorded = doc.generation;
        let mut resumed = None;
        if let Some(op) = s.home.opening.take() {
            if path_key(&resolve_stored_path(&op.path)) == path_key(&abs) {
                if let Some(page) = op.resume.filter(|p| *p < doc.page_count()) {
                    s.goto_page(page);
                    resumed = Some(page);
                }
            }
        }
        s.home.tracked_page = resumed.unwrap_or(s.tab().current);
    }
}

/// Switches to the Home screen, leaving any open document as it is.
pub(super) fn show(s: &mut Viewer) {
    let samples = s.bench.clone();
    let gen = s.tab().generation;
    let h = &mut s.home;
    h.seen_generation = gen;
    h.screen = Screen::Home;
    h.confirm_clear = false;
    h.drop_hover = false;
    h.refresh_clock();
    h.request_covers(&samples);
}

fn show_document(s: &mut Viewer) {
    s.home.screen = Screen::Document;
    s.home.notice = None;
    s.tabs.active_mut().dirty = true;
}

fn start_tour(s: &mut Viewer) {
    s.home.seen_generation = s.tab().generation;
    s.home.screen = Screen::Tour(0);
}

/// Ends the tour for good and lands on the Home screen, optionally straight into the picker.
fn finish_tour(s: &mut Viewer, pick_file: bool) {
    s.home.store.complete_onboarding();
    show(s);
    if pick_file {
        s.open_dialog();
    }
}

fn tour_step(s: &mut Viewer, delta: i32) {
    if let Screen::Tour(step) = s.home.screen {
        let next = (step as i32 + delta).clamp(0, TOUR_STEPS as i32 - 1) as usize;
        s.home.screen = Screen::Tour(next);
    }
}

/// Opens a document listed on the Home screen.
fn open_listed(s: &mut Viewer, path: &str) {
    let key = path_key(path);
    if matches!(s.home.covers.get(&key), Some(CoverSlot::Missing(_))) {
        s.home.notice = Some(Notice { path: path.to_string(), kind: NoticeKind::Missing });
        return;
    }
    s.home.notice = None;
    // Still open behind the Home screen (in any tab): focus it rather than loading it again.
    if let Some((idx, doc)) = s.tabs.iter().enumerate().find_map(|(i, t)| {
        t.loading.is_none().then(|| t.doc.as_ref().filter(|d| path_key(&d.path) == key).cloned()).flatten().map(|d| (i, d))
    }) {
        s.switch_tab(idx);
        s.home.record(&doc.path, doc.page_count(), doc.pdf.file_size as u64);
        show_document(s);
        return;
    }
    let resume = s.home.store.state().find(path).map(|r| r.last_page).filter(|p| *p > 0);
    // Register before starting the load so synchronous/inline installs apply the resume jump too.
    s.home.opening = Some(Opening { path: path.to_string(), generation: 0, resume });
    s.open_path(path);
    let gen = s.tab().generation;
    if let Some(op) = s.home.opening.as_mut() {
        op.generation = gen;
    }
}

fn remove_listed(s: &mut Viewer, path: &str) {
    let h = &mut s.home;
    h.store.remove_recent(path);
    if !s.bench.iter().any(|b| path_key(b) == path_key(path)) {
        h.covers.remove(&path_key(path));
        if let Some(loader) = &h.loader {
            loader.forget(path);
        }
    }
    if h.notice.as_ref().is_some_and(|n| path_key(&n.path) == path_key(path)) {
        h.notice = None;
    }
}

fn clear_listed(s: &mut Viewer) {
    let h = &mut s.home;
    h.store.clear_recent();
    h.confirm_clear = false;
    h.notice = None;
    let keep: Vec<String> = s.bench.clone();
    h.covers.retain(|key, _| keep.iter().any(|b| &path_key(b) == key));
    if let Some(loader) = &h.loader {
        loader.prune(keep);
    }
}

/// Runs once per frame from `ui::poll`, before the viewer's own scroll and refresh work.
pub(super) fn poll(s: &mut Viewer, _t: f64, _tx: &mut Tx) -> bool {
    let mut changed = false;

    if !s.home.started {
        s.home.started = true;
        if let (Some(loader), Some(waker)) = (&s.home.loader, &s.waker) {
            loader.set_waker(waker.clone());
            // Covers of documents that left the list in an earlier session.
            let keep = s.home.store.state().recent.iter().map(|r| r.path.clone()).chain(s.bench.iter().cloned()).collect();
            loader.prune(keep);
        }
    }

    // Something asked the viewer to open a document (a card, the dialog, a drop, a shortcut).
    let active_gen = s.tab().generation;
    if active_gen != s.home.seen_generation {
        s.home.seen_generation = active_gen;
        if s.home.screen != Screen::Document {
            show_document(s);
            changed = true;
        }
    }

    // A document opened from a card that failed: back to the list, with the reason inline.
    if let Some(op) = &s.home.opening {
        if op.generation != active_gen {
            s.home.opening = None;
        } else if s.tab().loading.is_none() && s.tab().error.is_some() && !s.pw.is_open() {
            let err = s.tabs.active_mut().error.take().unwrap_or_default();
            let path = op.path.clone();
            s.home.opening = None;
            // Whether the file is gone or just unreadable is the loader's to find out, off this
            // thread: asking for its cover again settles both the card and the message.
            s.home.covers.remove(&path_key(&path));
            s.home.notice = Some(Notice { path, kind: NoticeKind::Unreadable(err) });
            show(s);
            s.tabs.active_mut().dirty = true;
            changed = true;
        }
    }

    // A document came up (fallback if installed outside finish_open), or the active page changed.
    if let Some(doc) = s.tab().doc.clone() {
        if s.home.recorded != doc.generation {
            s.home.recorded = doc.generation;
            s.home.tracked_page = s.tab().current;
            let abs = s.home.record(&doc.path, doc.page_count(), doc.pdf.file_size as u64);
            if !matches!(s.home.covers.get(&path_key(&abs)), Some(CoverSlot::Ready(_))) {
                s.home.covers.remove(&path_key(&abs));
            }
            if let Some(op) = s.home.opening.take() {
                if path_key(&resolve_stored_path(&op.path)) == path_key(&abs) {
                    if let Some(page) = op.resume.filter(|p| *p < doc.page_count()) {
                        s.goto_page(page);
                        changed = true;
                    }
                }
            }
        } else if s.home.screen == Screen::Document && s.tab().loading.is_none() && s.tab().current != s.home.tracked_page {
            let cur = s.tab().current;
            s.home.tracked_page = cur;
            let abs = resolve_stored_path(&doc.path);
            s.home.store.update_last_page(&abs, cur);
        }
    }

    let done = s.home.loader.as_ref().map(|l| l.drain()).unwrap_or_default();
    for msg in done {
        s.home.apply_cover(&msg.path, msg.result);
        changed |= s.home.screen == Screen::Home;
    }

    let on_document = s.home.screen == Screen::Document;
    if on_document != s.home.doc_title {
        s.home.doc_title = on_document;
    }

    if s.home.screen == Screen::Home {
        changed |= s.home.refresh_clock();
    }
    changed
}

/// Keys of the Home screen and the tour. `None` lets the viewer handle the key.
pub(super) fn on_key(s: &mut Viewer, e: &KeyEvent, tx: &mut Tx) -> Option<bool> {
    match s.home.screen {
        Screen::Document => {
            if matches!(e.key, Key::Home) && e.mods.alt {
                show(s);
                return Some(true);
            }
            None
        }
        Screen::Home => Some(match &e.key {
            Key::Command('o') => {
                s.open_dialog();
                true
            }
            Key::Command('f') => {
                tx.focus(SEARCH_KEY, true);
                true
            }
            Key::Text(t) if t == "/" && !tx.text_focused() => {
                tx.focus(SEARCH_KEY, true);
                true
            }
            Key::Text(t) if e.mods.alt => match t.parse::<usize>() {
                Ok(n) if (1..=s.bench.len()).contains(&n) => {
                    let path = s.bench[n - 1].clone();
                    open_listed(s, &path);
                    true
                }
                _ => false,
            },
            Key::Escape => {
                if !s.home.search.text.is_empty() {
                    s.home.search = TextEdit::new("");
                } else if tx.focused().is_some() {
                    tx.blur();
                } else if s.home.notice.is_some() || s.home.confirm_clear {
                    s.home.notice = None;
                    s.home.confirm_clear = false;
                } else if s.tab().doc.is_some() {
                    show_document(s);
                }
                true
            }
            _ => false,
        }),
        Screen::Tour(step) => Some(match &e.key {
            Key::Right | Key::PageDown | Key::Enter if step + 1 < TOUR_STEPS => {
                tour_step(s, 1);
                true
            }
            Key::Enter => {
                finish_tour(s, true);
                true
            }
            Key::Left | Key::PageUp => {
                tour_step(s, -1);
                true
            }
            Key::Escape => {
                finish_tour(s, false);
                true
            }
            Key::Command('o') => {
                finish_tour(s, true);
                true
            }
            _ => false,
        }),
    }
}

/// The Home screen or the tour, or `None` while a document is on screen.
pub(super) fn view(s: &Viewer, p: &Palette, cx: &mut Cx<Viewer>) -> Option<El> {
    match s.home.screen {
        Screen::Document => None,
        Screen::Home => Some(home_view(s, p, cx.window_size())),
        Screen::Tour(step) => Some(tour_view(s, p, step, cx.window_size())),
    }
}

/// The toolbar's way back to the Home screen.
pub(super) fn toolbar_button(p: &Palette) -> El {
    el().key("home")
        .role("button")
        .label("Home")
        .help("Home (Alt+Home)")
        .size(30.0, 28.0)
        .radius(6.0)
        .center()
        .cursor(Cursor::Pointer)
        .hover_fill(p.surface_hover)
        .on_press_tx(|s: &mut Viewer, _| show(s))
        .child(glyph(IC_HOME, 15.0, 1.5, p.ink_dim))
}

// ============================================================================
// Shared pieces
// ============================================================================

fn glyph(path: &str, size: f32, stroke: f32, color: Color) -> El {
    el().size(size, size).shape(Shape::new().stroke_svg(path, stroke, LineCap::Round, color).view_box(16.0, 16.0))
}

fn accent_hover() -> Color {
    hex("#629BFF")
}

fn primary_btn(p: &Palette, key: &str, label: &str, hint: Option<&str>, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    let mut b = row()
        .key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(34.0)
        .px(14.0)
        .gap(10.0)
        .radius(8.0)
        .items_center()
        .justify_center()
        .cursor(Cursor::Pointer)
        .fill(p.accent)
        .hover_fill(accent_hover())
        .press_fill(hex("#3F7AE6"))
        .on_press_tx(f)
        .child(text(label.to_string()).font(font_ui(12.5, 600.0)).color(Color::WHITE).nowrap());
    if let Some(hint) = hint {
        b = b.child(
            el().h(18.0)
                .px(5.0)
                .radius(4.0)
                .center()
                .fill(Color::WHITE.alpha(0.16))
                .child(text(hint.to_string()).font(font_num(10.5, 500.0)).color(Color::WHITE.alpha(0.92)).nowrap()),
        );
    }
    b
}

fn quiet_btn(p: &Palette, key: &str, label: &str, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    el().key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(34.0)
        .px(13.0)
        .radius(8.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(p.surface)
        .hover_fill(p.surface_hover)
        .border(1.0, p.hairline)
        .on_press_tx(f)
        .child(text(label.to_string()).font(font_ui(12.5, 500.0)).color(p.ink).nowrap())
}

fn text_btn(p: &Palette, key: &str, label: &str, color: Color, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    el().key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(26.0)
        .px(8.0)
        .radius(6.0)
        .center()
        .cursor(Cursor::Pointer)
        .hover_fill(p.surface)
        .on_press_tx(f)
        .child(text(label.to_string()).font(font_ui(12.0, 500.0)).color(color).nowrap())
}

fn keycap(p: &Palette, label: &str) -> El {
    el().h(20.0)
        .px(6.0)
        .radius(4.0)
        .center()
        .fill(p.surface)
        .border(1.0, p.page_border)
        .child(text(label.to_string()).font(font_num(10.5, 500.0)).color(p.ink_dim).nowrap())
}

fn pdf_paths(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
        .filter_map(|p| p.to_str().map(str::to_string))
        .collect()
}

/// Width of the centred content column for a window `win_w` wide.
fn content_width(win_w: f32) -> f32 {
    (win_w - 2.0 * PAGE_PAD).clamp(320.0, CONTENT_MAX).floor()
}

// ============================================================================
// Home screen
// ============================================================================

fn home_view(s: &Viewer, p: &Palette, (win_w, _): (f32, f32)) -> El {
    let h = &s.home;
    let content_w = content_width(win_w);
    let recent = &h.store.state().recent;
    let query = h.search.text.trim().to_lowercase();
    let shown: Vec<&RecentDoc> = recent.iter().filter(|r| matches_query(r, &query)).collect();

    let mut content = col().key("home-content").w(content_w).self_center().pt(24.0).pb(40.0).gap(22.0);
    if let Some(notice) = &h.notice {
        content = content.child(notice_bar(p, notice));
    }
    if recent.is_empty() {
        content = content.child(drop_zone(p, h.drop_hover));
    } else {
        content = content.child(drop_hint(p, h.drop_hover));
        content = content.child(
            col().key("recent-section")
                .w_full()
                .gap(14.0)
                .child(recent_header(p, recent.len(), shown.len(), &query, h.confirm_clear))
                .child(if shown.is_empty() { no_results(p, h.search.text.trim()) } else { recent_grid(s, p, &shown, content_w) }),
        );
    }
    if !s.bench.is_empty() && query.is_empty() {
        content = content.child(samples_section(s, p, content_w));
    }
    content = content.child(
        text("Ctrl+O apri un PDF   \u{00B7}   Ctrl+F cerca nei recenti   \u{00B7}   Alt+Home torna qui da un documento")
            .font(font_ui(11.0, 450.0))
            .color(p.ink_subtle)
            .self_center(),
    );

    col().key("home")
        .w_full()
        .h_full()
        .fill(p.stage)
        .clip_soft(0.0)
        .on_drop_files(|s: &mut Viewer, paths: &[PathBuf], _| {
            s.home.drop_hover = false;
            let pdfs = pdf_paths(paths);
            if !pdfs.is_empty() {
                s.open_paths(&pdfs);
            }
        })
        .on_drop_hover(|s: &mut Viewer, over: bool, _| s.home.drop_hover = over)
        .child(header(s, p, content_w))
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(col().key("home-scroll").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).child(content))
}

fn matches_query(r: &RecentDoc, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let (name, path) = (r.name.to_lowercase(), r.path.to_lowercase());
    query.split_whitespace().all(|word| name.contains(word) || path.contains(word))
}

fn header(s: &Viewer, p: &Palette, content_w: f32) -> El {
    let h = &s.home;
    let mark = el()
        .size(36.0, 36.0)
        .radius(9.0)
        .center()
        .fill(p.surface)
        .border(1.0, p.page_border)
        .child(glyph(IC_DOC, 19.0, 1.6, p.accent));
    let title = col()
        .gap(3.0)
        .child(text("fast-pdf").key("home-title").font(font_ui(17.0, 650.0)).color(p.ink).nowrap())
        .child(text("Visualizzatore PDF nativo \u{00B7} motore Rust").font(font_ui(11.5, 450.0)).color(p.ink_dim).nowrap());

    let mut search = row()
        .key("home-search-box")
        .h(34.0)
        .w(248.0)
        .min_w(140.0)
        .shrink()
        .px(10.0)
        .gap(8.0)
        .radius(8.0)
        .items_center()
        .fill(p.stage)
        .border(1.0, p.hairline)
        .hover_border(p.page_border)
        .cursor(Cursor::Text)
        .on_press_tx(|_: &mut Viewer, tx: &mut Tx| tx.focus(SEARCH_KEY, false))
        .child(glyph(IC_SEARCH, 14.0, 1.4, p.ink_subtle))
        .child(
            text_input(&h.search, font_ui(12.5, 450.0))
                .key(SEARCH_KEY)
                .label("Cerca nei recenti")
                .single_line()
                .grow(1.0)
                .min_w(0.0)
                .color(p.ink)
                .placeholder("Cerca nei recenti\u{2026}", p.ink_subtle)
                .on_edit(|s: &mut Viewer| &mut s.home.search),
        );
    if !h.search.text.is_empty() {
        search = search.child(
            el().key("home-search-clear")
                .role("button")
                .label("Cancella ricerca")
                .size(20.0, 20.0)
                .radius(5.0)
                .center()
                .cursor(Cursor::Pointer)
                .hover_fill(p.surface_hover)
                .on_press_tx(|s: &mut Viewer, _| s.home.search = TextEdit::new(""))
                .child(glyph(IC_CLOSE, 11.0, 1.4, p.ink_dim)),
        );
    }

    let guide = row()
        .key("home-guide")
        .role("button")
        .label("Guida")
        .help("Rivedi il tour di benvenuto")
        .h(34.0)
        .px(11.0)
        .gap(7.0)
        .radius(8.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .hover_fill(p.surface)
        .on_press_tx(|s: &mut Viewer, _| start_tour(s))
        .child(
            el().size(18.0, 18.0)
                .radius(9.0)
                .center()
                .border(1.0, p.page_border)
                .child(glyph(IC_HELP, 14.0, 1.4, p.ink_dim)),
        )
        .child(text("Guida").font(font_ui(12.5, 500.0)).color(p.ink_dim).nowrap());

    let mut bar = row().w(content_w).h_full().items_center().gap(10.0).child(mark).child(el().w(2.0)).child(title).child(spacer());
    if let Some(doc) = s.tab().doc.as_ref().filter(|_| s.tab().loading.is_none()) {
        bar = bar.child(
            row().key("home-back")
                .role("button")
                .label(format!("Torna a {}", doc.name))
                .help("Torna al documento aperto (Esc)")
                .h(34.0)
                .max_w(240.0)
                .shrink()
                .pl(8.0)
                .pr(12.0)
                .gap(6.0)
                .radius(8.0)
                .items_center()
                .cursor(Cursor::Pointer)
                .fill(p.accent_ring)
                .hover_fill(p.accent.alpha(0.24))
                .on_press_tx(|s: &mut Viewer, _| show_document(s))
                .child(glyph(IC_BACK, 13.0, 1.6, p.accent))
                .child(text(doc.name.clone()).font(font_ui(12.0, 550.0)).color(p.ink).truncate_middle()),
        );
    }
    bar = bar
        .child(search)
        .child(guide)
        .child(primary_btn(p, "home-open", "Apri PDF", Some("Ctrl+O"), |s, _| s.open_dialog()));

    row().key("home-header").w_full().h(HEADER_H).fill(p.chrome).justify_center().clip_soft(0.0).child(bar)
}

/// The inviting drop target of an empty Home screen.
fn drop_zone(p: &Palette, hot: bool) -> El {
    col().key("home-drop")
        .role("button")
        .label("Apri un PDF")
        .w_full()
        .py(44.0)
        .gap(8.0)
        .radius(14.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .fill(if hot { p.accent_ring } else { p.rail })
        .hover_fill(if hot { p.accent_ring } else { p.chrome })
        .border(1.5, if hot { p.accent } else { p.page_border })
        .border_dash(7.0, 5.0)
        .on_press_tx(|s: &mut Viewer, _| s.open_dialog())
        .child(
            el().size(52.0, 52.0)
                .radius(14.0)
                .center()
                .fill(if hot { p.accent.alpha(0.22) } else { p.surface })
                .border(1.0, if hot { p.accent } else { p.page_border })
                .child(glyph(IC_DROP, 24.0, 1.7, p.accent)),
        )
        .child(el().h(4.0))
        .child(
            text(if hot { "Rilascia per aprire il PDF" } else { "Trascina qui un PDF per aprirlo" })
                .font(font_ui(17.0, 600.0))
                .color(p.ink),
        )
        .child(
            text("I documenti che apri compaiono qui, con l\u{2019}anteprima della prima pagina.")
                .font(font_ui(12.5, 450.0))
                .color(p.ink_dim),
        )
        .child(el().h(8.0))
        .child(
            row().gap(8.0)
                .items_center()
                .child(text("oppure premi").font(font_ui(12.0, 450.0)).color(p.ink_subtle))
                .child(keycap(p, "Ctrl+O"))
                .child(text("per scegliere un file").font(font_ui(12.0, 450.0)).color(p.ink_subtle)),
        )
}

/// The compact drop hint shown above the recent documents.
fn drop_hint(p: &Palette, hot: bool) -> El {
    row().key("home-drop")
        .role("button")
        .label("Apri un PDF")
        .w_full()
        .h(46.0)
        .px(14.0)
        .gap(10.0)
        .radius(10.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .fill(if hot { p.accent_ring } else { Color::TRANSPARENT })
        .hover_fill(if hot { p.accent_ring } else { p.rail })
        .border(1.0, if hot { p.accent } else { p.page_border })
        .border_dash(6.0, 4.0)
        .on_press_tx(|s: &mut Viewer, _| s.open_dialog())
        .child(glyph(IC_DROP, 16.0, 1.5, if hot { p.accent } else { p.ink_dim }))
        .child(
            text(if hot { "Rilascia per aprire il PDF" } else { "Trascina un PDF in questa finestra per aprirlo" })
                .font(font_ui(12.5, 500.0))
                .color(if hot { p.ink } else { p.ink_dim })
                .truncate(),
        )
        .child(spacer())
        .child(text("oppure").font(font_ui(11.5, 450.0)).color(p.ink_subtle).nowrap())
        .child(keycap(p, "Ctrl+O"))
}

fn notice_bar(p: &Palette, notice: &Notice) -> El {
    let name = file_name(&notice.path);
    let (title, detail) = match &notice.kind {
        NoticeKind::Missing => (
            format!("\u{201C}{name}\u{201D} non \u{00E8} pi\u{00F9} disponibile"),
            format!("Il file \u{00E8} stato spostato, rinominato o eliminato: {}", notice.path),
        ),
        NoticeKind::Unreadable(e) if is_protected_error(e) => (
            format!("\u{201C}{name}\u{201D} \u{00E8} protetto"),
            "Il documento \u{00E8} cifrato e non pu\u{00F2} essere aperto senza la sua password.".to_string(),
        ),
        NoticeKind::Unreadable(e) => (format!("Impossibile aprire \u{201C}{name}\u{201D}"), e.clone()),
    };
    let path = notice.path.clone();
    row().key("home-notice")
        .w_full()
        .px(14.0)
        .py(11.0)
        .gap(12.0)
        .radius(10.0)
        .items_center()
        .fill(p.danger.alpha(0.07))
        .border(1.0, p.danger.alpha(0.38))
        .child(el().size(8.0, 8.0).radius(4.0).fill(p.danger))
        .child(
            col().grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(text(title).key("home-notice-title").font(font_ui(12.5, 600.0)).color(p.ink).truncate())
                .child(text(detail).font(font_ui(11.5, 450.0)).color(p.ink_dim).truncate_head()),
        )
        .child(quiet_btn(p, "home-notice-remove", "Rimuovi dai recenti", move |s, _| remove_listed(s, &path)).h(30.0))
        .child(text_btn(p, "home-notice-close", "Chiudi", p.ink_dim, |s, _| s.home.notice = None))
}

fn recent_header(p: &Palette, total: usize, shown: usize, query: &str, confirm_clear: bool) -> El {
    let count = if query.is_empty() {
        total.to_string()
    } else if shown == 1 {
        "1 risultato".to_string()
    } else {
        format!("{shown} risultati")
    };
    let mut r = row()
        .w_full()
        .h(28.0)
        .items_center()
        .gap(10.0)
        .child(text("Ultimi aperti").key("recent-title").font(font_ui(14.0, 650.0)).color(p.ink).nowrap())
        .child(
            el().h(20.0)
                .px(7.0)
                .radius(10.0)
                .center()
                .fill(p.surface)
                .child(text(count).key("recent-count").font(font_num(11.0, 550.0)).color(p.ink_dim).nowrap()),
        )
        .child(spacer());
    if confirm_clear {
        r = r
            .child(text("Svuotare l\u{2019}elenco dei recenti?").font(font_ui(12.0, 450.0)).color(p.ink_dim).nowrap())
            .child(text_btn(p, "recent-clear-cancel", "Annulla", p.ink_dim, |s, _| s.home.confirm_clear = false))
            .child(text_btn(p, "recent-clear-confirm", "Svuota", p.danger, |s, _| clear_listed(s)));
    } else if query.is_empty() {
        r = r.child(text_btn(p, "recent-clear", "Svuota elenco", p.ink_subtle, |s, _| s.home.confirm_clear = true));
    }
    r
}

fn no_results(p: &Palette, query: &str) -> El {
    col().key("recent-empty")
        .w_full()
        .py(44.0)
        .gap(8.0)
        .radius(12.0)
        .items_center()
        .fill(p.rail)
        .border(1.0, p.hairline)
        .child(glyph(IC_SEARCH, 22.0, 1.5, p.ink_subtle))
        .child(text(format!("Nessun documento corrisponde a \u{201C}{query}\u{201D}")).font(font_ui(13.5, 550.0)).color(p.ink))
        .child(text("Prova con parte del nome del file o della cartella.").font(font_ui(12.0, 450.0)).color(p.ink_dim))
        .child(el().h(2.0))
        .child(text_btn(p, "recent-empty-clear", "Cancella ricerca", p.accent, |s, _| s.home.search = TextEdit::new("")))
}

fn recent_grid(s: &Viewer, p: &Palette, shown: &[&RecentDoc], content_w: f32) -> El {
    let cols = (((content_w + GRID_GAP) / (CARD_MIN_W + GRID_GAP)).floor() as usize).max(1);
    // Whole points, so a row of `cols` cards always fits and never wraps early.
    let card_w = ((content_w - (cols - 1) as f32 * GRID_GAP) / cols as f32).floor();
    let cover_h = (card_w * 1.04).round().clamp(180.0, 260.0);
    row().key("recent-grid")
        .w_full()
        .flex_wrap()
        .gaps(GRID_GAP, GRID_GAP)
        .children(shown.iter().map(|r| recent_card(s, p, r, card_w, cover_h)))
}

fn recent_card(s: &Viewer, p: &Palette, r: &RecentDoc, card_w: f32, cover_h: f32) -> El {
    let h = &s.home;
    let id = format!("{:016x}", path_hash(&r.path));
    let slot = h.covers.get(&path_key(&r.path));
    let unavailable = matches!(slot, Some(CoverSlot::Missing(_)));
    let progress = (r.last_page > 0 && r.pages > 1).then(|| (r.last_page + 1) as f32 / r.pages as f32);

    let mut meta: Vec<String> = Vec::new();
    if r.pages > 0 {
        meta.push(pages_label(r.pages));
    }
    if r.file_size > 0 {
        meta.push(format_size(r.file_size));
    }
    let folder = parent_folder(&r.path);
    let info = col()
        .w_full()
        .h(CARD_INFO_H)
        .px(12.0)
        .pt(11.0)
        .gap(4.0)
        .child(
            text(r.name.clone())
                .font(font_ui(13.0, 600.0))
                .color(if unavailable { p.ink_dim } else { p.ink })
                .truncate_middle(),
        )
        .child(text(if folder.is_empty() { "\u{2014}".to_string() } else { folder }).font(font_ui(11.0, 450.0)).color(p.ink_subtle).truncate_head())
        .child(
            row().w_full()
                .pt(5.0)
                .gap(8.0)
                .items_center()
                .child(text(meta.join("  \u{00B7}  ")).font(font_num(11.0, 450.0)).color(p.ink_dim).truncate())
                .child(spacer())
                .child(text(relative_time(r.last_opened, h.now, h.utc_offset)).font(font_num(11.0, 450.0)).color(p.ink_subtle).nowrap()),
        );

    let path = r.path.clone();
    let open = col()
        .key(format!("recent-open-{id}"))
        .role("button")
        .label(format!("Apri {}", r.name))
        .help(match progress {
            Some(_) => format!("{}\nRiprendi da pagina {}", r.path, r.last_page + 1),
            None => r.path.clone(),
        })
        .w_full()
        .h_full()
        .radius(10.0)
        .clip_rounded(10.0)
        .cursor(Cursor::Pointer)
        .fill(p.chrome)
        .hover_fill(p.surface)
        .border(1.0, p.hairline)
        .hover_border(p.page_border)
        // The border takes room, so the cover well never paints over it.
        .border_layout()
        .on_press_tx(move |s: &mut Viewer, _| open_listed(s, &path))
        .child(cover_frame(p, slot, card_w - 2.0, cover_h, progress))
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(info);

    let path = r.path.clone();
    let pin = el()
        .key(format!("recent-pin-{id}"))
        .role("button")
        .label(if r.pinned { "Rimuovi dai fissati" } else { "Fissa in alto" })
        .help(if r.pinned { "Rimuovi dai fissati" } else { "Fissa in alto" })
        .size(26.0, 26.0)
        .radius(7.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(if r.pinned { p.accent } else { p.chrome.alpha(0.94) })
        .hover_fill(if r.pinned { accent_hover() } else { p.surface_hover })
        .border(1.0, if r.pinned { p.accent } else { p.page_border })
        .on_press_tx(move |s: &mut Viewer, _| {
            s.home.store.toggle_pin(&path);
        })
        .child(glyph(IC_PIN, 13.0, 1.4, if r.pinned { Color::WHITE } else { p.ink_dim }));
    // A pinned card keeps its pin on show; everything else waits for the pointer or focus.
    let pin = if r.pinned { pin } else { pin.group_opacity(0.0, 1.0) };

    let path = r.path.clone();
    let remove = el()
        .key(format!("recent-remove-{id}"))
        .role("button")
        .label("Rimuovi dai recenti")
        .help("Rimuovi dai recenti")
        .size(26.0, 26.0)
        .radius(7.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(p.chrome.alpha(0.94))
        .hover_fill(p.danger.alpha(0.28))
        .border(1.0, p.page_border)
        .group_opacity(0.0, 1.0)
        .on_press_tx(move |s: &mut Viewer, _| remove_listed(s, &path))
        .child(glyph(IC_CLOSE, 12.0, 1.5, p.ink));

    // The actions sit beside the card's own button, above it, so a press on one of them never
    // reaches the card.
    el().key(format!("recent-{id}"))
        .size(card_w, cover_h + 1.0 + CARD_INFO_H + 2.0)
        .hover_group()
        .child(open)
        .child(row().pin(None, Some(8.0), Some(8.0), None).gap(5.0).child(pin).child(remove))
}

/// Size of a `w` x `h` image fitted inside `max_w` x `max_h`, in whole points.
fn fit(w: f32, h: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    let aspect = (w / h.max(1.0)).max(0.05);
    if max_w / max_h > aspect {
        ((max_h * aspect).round().max(1.0), max_h.round())
    } else {
        (max_w.round(), (max_w / aspect).round().max(1.0))
    }
}

fn cover_page(p: &Palette, art: &Art, max_w: f32, max_h: f32) -> El {
    let (w, h) = fit(art.w as f32, art.h as f32, max_w, max_h);
    el().size(w, h)
        .radius(2.0)
        .clip_rounded(2.0)
        .border(1.0, p.page_border)
        .shadow(6.0, 18.0, Color::BLACK.alpha(0.5))
        .pixels_fit(&art.pixels, SurfaceFit::Fit)
}

/// A blank sheet standing in for a cover: skeleton lines while loading, an icon otherwise.
fn cover_stand_in(p: &Palette, max_w: f32, max_h: f32, icon: Option<&str>) -> El {
    let (w, h) = fit(210.0, 297.0, max_w, max_h);
    let mut sheet = el().size(w, h).radius(3.0).fill(p.surface).border(1.0, p.page_border);
    match icon {
        Some(icon) => {
            sheet = sheet.border_dash(4.0, 3.0).center().child(glyph(icon, 26.0, 1.4, p.ink_subtle));
        }
        None => {
            let bar = |x: f32, y: f32, bw: f32, bh: f32| el().absolute(w * x, h * y).size(w * bw, bh).radius(2.0).fill(p.surface_active);
            sheet = sheet
                .child(bar(0.12, 0.10, 0.46, 7.0))
                .child(bar(0.12, 0.19, 0.28, 4.0))
                .child(el().absolute(w * 0.12, h * 0.28).size(w * 0.76, h * 0.30).radius(2.0).fill(p.surface_hover))
                .child(bar(0.12, 0.65, 0.76, 4.0))
                .child(bar(0.12, 0.72, 0.68, 4.0))
                .child(bar(0.12, 0.79, 0.72, 4.0))
                .child(bar(0.12, 0.86, 0.40, 4.0));
        }
    }
    sheet
}

fn badge(p: &Palette, mark: El, label: &str) -> El {
    row().pin(Some(0.0), None, Some(0.0), Some(12.0)).justify_center().child(
        row().h(22.0)
            .px(8.0)
            .gap(6.0)
            .radius(11.0)
            .items_center()
            .fill(p.chrome.alpha(0.96))
            .border(1.0, p.page_border)
            .child(mark)
            .child(text(label.to_string()).font(font_ui(10.5, 550.0)).color(p.ink_dim).nowrap()),
    )
}

/// The framed dark-paper well a card shows its cover in.
fn cover_frame(p: &Palette, slot: Option<&CoverSlot>, w: f32, h: f32, progress: Option<f32>) -> El {
    let (max_w, max_h) = (w - 2.0 * COVER_PAD, h - 2.0 * COVER_PAD);
    let mut frame = el().w_full().h(h).center().corners([9.0, 9.0, 0.0, 0.0]).fill(p.rail);
    let danger_dot = || el().size(6.0, 6.0).radius(3.0).fill(p.danger);
    frame = match slot {
        Some(CoverSlot::Ready(art)) => frame.child(cover_page(p, art, max_w, max_h)),
        Some(CoverSlot::Missing(Some(art))) => frame.child(cover_page(p, art, max_w, max_h).opacity(0.28)).child(badge(p, danger_dot(), "File non trovato")),
        Some(CoverSlot::Missing(None)) => frame.child(cover_stand_in(p, max_w, max_h, Some(IC_DOC))).child(badge(p, danger_dot(), "File non trovato")),
        Some(CoverSlot::Protected) => frame.child(cover_stand_in(p, max_w, max_h, Some(IC_LOCK))).child(badge(p, glyph(IC_LOCK, 11.0, 1.3, p.ink_dim), "Protetto")),
        Some(CoverSlot::Unreadable) => frame.child(cover_stand_in(p, max_w, max_h, Some(IC_DOC))).child(badge(p, el().size(6.0, 6.0).radius(3.0).fill(p.ink_subtle), "Anteprima non disponibile")),
        Some(CoverSlot::Loading) | None => frame.child(cover_stand_in(p, max_w, max_h, None)),
    };
    if let Some(t) = progress {
        frame = frame.child(
            el().pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(2.0)
                .fill(p.surface_active)
                .child(el().w((w * t.clamp(0.0, 1.0)).max(2.0)).h_full().fill(p.accent)),
        );
    }
    frame
}

fn samples_section(s: &Viewer, p: &Palette, content_w: f32) -> El {
    let per_row = if content_w >= 900.0 { 4 } else { 2 }.min(s.bench.len().max(1));
    let tile_w = ((content_w - (per_row - 1) as f32 * GRID_GAP) / per_row as f32).floor();
    let mut tiles = row().key("samples-grid").w_full().flex_wrap().gaps(GRID_GAP, GRID_GAP);
    for (i, path) in s.bench.iter().enumerate() {
        let label = BENCH_LABELS.get(i).copied().unwrap_or("PDF");
        let mut mini = el().size(36.0, 48.0).center();
        mini = match s.home.covers.get(&path_key(path)) {
            Some(CoverSlot::Ready(art)) => {
                let (w, h) = fit(art.w as f32, art.h as f32, 36.0, 48.0);
                mini.child(el().size(w, h).radius(1.5).clip_rounded(1.5).border(1.0, p.page_border).pixels_fit(&art.pixels, SurfaceFit::Fit))
            }
            _ => mini.child(el().size(34.0, 48.0).radius(2.0).fill(p.surface).border(1.0, p.page_border)),
        };
        let path = path.clone();
        tiles = tiles.child(
            row().key(format!("sample-{i}"))
                .role("button")
                .label(format!("Apri l\u{2019}esempio {label}"))
                .w(tile_w)
                .h(68.0)
                .px(12.0)
                .gap(12.0)
                .radius(10.0)
                .items_center()
                .cursor(Cursor::Pointer)
                .fill(p.rail)
                .hover_fill(p.chrome)
                .border(1.0, p.hairline)
                .hover_border(p.page_border)
                .on_press_tx({
                    let path = path.clone();
                    move |s: &mut Viewer, _| open_listed(s, &path)
                })
                .child(mini)
                .child(
                    col().grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .child(text(label).font(font_ui(12.5, 600.0)).color(p.ink).truncate())
                        .child(text(file_name(&path)).font(font_ui(11.0, 450.0)).color(p.ink_subtle).truncate_middle()),
                )
                .child(glyph(IC_NEXT, 13.0, 1.5, p.ink_subtle)),
        );
    }
    col().key("samples-section")
        .w_full()
        .gap(12.0)
        .child(
            row().w_full()
                .items_center()
                .gap(10.0)
                .child(text("Documenti di esempio").key("samples-title").font(font_ui(13.0, 600.0)).color(p.ink_dim).nowrap())
                .child(el().grow(1.0).h(1.0).fill(p.hairline))
                .child(text("Provali con un clic").font(font_ui(11.5, 450.0)).color(p.ink_subtle).nowrap()),
        )
        .child(tiles)
}

// ============================================================================
// First-run tour
// ============================================================================

struct TourStep {
    title: &'static str,
    lead: &'static str,
    points: &'static [(&'static str, &'static str, &'static str)],
}

const TOUR: [TourStep; TOUR_STEPS] = [
    TourStep {
        title: "Benvenuto in fast-pdf",
        lead: "Un visualizzatore PDF nativo per Windows, scritto interamente in Rust: si apre all\u{2019}istante e resta fluido anche con i cataloghi pi\u{00F9} pesanti.",
        points: &[
            (IC_BOLT, "Motore PDF nativo in Rust", "Parsing, font, immagini e rasterizzazione scritti da zero, senza dipendenze esterne."),
            (IC_TILES, "Rendering a riquadri, zero attese", "Le pagine si compongono in background: scorri e navighi senza mai bloccare l\u{2019}interfaccia."),
            (IC_ZOOM, "Zoom nitido su schermi HiDPI", "Ogni livello di zoom viene ridisegnato alla risoluzione reale del monitor."),
        ],
    },
    TourStep {
        title: "Spazio di lavoro fluido",
        lead: "Tieni aperti pi\u{00F9} documenti, affiancali come le finestre di Windows e muoviti senza staccare le mani dalla tastiera.",
        points: &[
            (IC_TABS, "Schede multi-documento", "Ogni PDF nella sua scheda: passi dall\u{2019}uno all\u{2019}altro senza perdere la posizione."),
            (IC_SPLIT, "Vista affiancata in stile Windows", "Dividi la finestra e confronta due documenti fianco a fianco."),
        ],
    },
    TourStep {
        title: "Firma e Protezione",
        lead: "Completa i documenti senza uscire dall\u{2019}app e lavora anche con quelli riservati.",
        points: &[
            (IC_PEN, "Firma direttamente sulla pagina", "Disegna la tua firma, posizionala dove serve ed esporta il PDF firmato."),
            (IC_LOCK, "PDF protetti da password", "Apri i documenti cifrati con la loro password ed esporta copie protette."),
        ],
    },
];

const TOUR_SHORTCUTS: [(&str, &str); 4] = [("Ctrl+O", "Apri un PDF"), ("Ctrl+Rotella", "Zoom"), ("Ctrl+B", "Miniature"), ("Ctrl+G", "Vai alla pagina")];

fn tour_view(s: &Viewer, p: &Palette, step: usize, (win_w, win_h): (f32, f32)) -> El {
    let step = step.min(TOUR_STEPS - 1);
    let card_w = (win_w - 64.0).clamp(640.0, 960.0).floor();
    let card_h = (win_h - 64.0).clamp(420.0, 580.0).floor();
    let art_w = (card_w * 0.42).round().clamp(290.0, 400.0);
    let compact = card_h < 500.0;
    let pad = if compact { 28.0 } else { 40.0 };
    let data = &TOUR[step];
    let last = step + 1 == TOUR_STEPS;
    let returning = !s.home.store.state().needs_onboarding();

    // The way out sits on the step's first line, where the eye starts.
    let mut eyebrow = row()
        .w_full()
        .h(26.0)
        .items_center()
        .child(text(format!("PASSO {} DI {TOUR_STEPS}", step + 1)).key("tour-eyebrow").font(font_num(10.5, 650.0)).color(p.accent).nowrap())
        .child(spacer());
    if !last {
        eyebrow = eyebrow.child(text_btn(p, "tour-skip", if returning { "Chiudi" } else { "Salta" }, p.ink_dim, |s, _| finish_tour(s, false)).mr(-8.0));
    }

    let mut copy = col()
        .w_full()
        .gap(if compact { 10.0 } else { 14.0 })
        .child(eyebrow)
        .child(text(data.title).key("tour-title").font(font_ui(if compact { 23.0 } else { 27.0 }, 650.0)).color(p.ink).wrap())
        .child(text(data.lead).font(font_ui(13.5, 450.0)).color(p.ink_dim).wrap())
        .child(el().h(if compact { 0.0 } else { 4.0 }));
    for (icon, title, body) in data.points {
        copy = copy.child(
            row().w_full()
                .gap(13.0)
                .child(
                    el().size(32.0, 32.0)
                        .radius(8.0)
                        .center()
                        .fill(p.surface)
                        .border(1.0, p.page_border)
                        .child(glyph(icon, 16.0, 1.5, p.accent)),
                )
                .child(
                    col().grow(1.0)
                        .min_w(0.0)
                        .gap(3.0)
                        .child(text(*title).font(font_ui(13.0, 600.0)).color(p.ink).wrap())
                        .child(text(*body).font(font_ui(12.0, 450.0)).color(p.ink_dim).wrap()),
                ),
        );
    }
    if step == 1 {
        let mut keys = row().w_full().flex_wrap().gaps(8.0, 16.0);
        for (key, what) in TOUR_SHORTCUTS {
            keys = keys.child(row().gap(7.0).items_center().child(keycap(p, key)).child(text(what).font(font_ui(11.5, 450.0)).color(p.ink_dim).nowrap()));
        }
        keys = keys.child(
            row().gap(7.0)
                .items_center()
                .child(keycap(p, "Trascina e rilascia"))
                .child(text("un PDF nella finestra").font(font_ui(11.5, 450.0)).color(p.ink_dim).nowrap()),
        );
        copy = copy.child(
            col().w_full()
                .gap(9.0)
                .pt(2.0)
                .child(text("Scorciatoie rapide").font(font_ui(12.0, 600.0)).color(p.ink).nowrap())
                .child(keys),
        );
    }

    let mut dots = row().key("tour-dots").gap(6.0).items_center();
    for i in 0..TOUR_STEPS {
        dots = dots.child(
            el().key(format!("tour-dot-{i}"))
                .role("button")
                .label(format!("Vai al passo {}", i + 1))
                .size(if i == step { 20.0 } else { 7.0 }, 7.0)
                .radius(3.5)
                .cursor(Cursor::Pointer)
                .fill(if i == step { p.accent } else { p.surface_active })
                .on_press_tx(move |s: &mut Viewer, _| s.home.screen = Screen::Tour(i)),
        );
    }

    let mut footer = row().key("tour-footer").w_full().items_center().gap(8.0).child(dots).child(spacer());
    if step > 0 {
        footer = footer.child(quiet_btn(p, "tour-back", "Indietro", |s, _| tour_step(s, -1)));
    }
    if !last {
        footer = footer.child(primary_btn(p, "tour-next", if step == 0 { "Inizia" } else { "Avanti" }, None, |s, _| tour_step(s, 1)).min_w(96.0));
    }

    let mut pane = col().key("tour-copy").grow(1.0).min_w(0.0).h_full().padding(pad).child(copy).child(spacer());
    if last {
        pane = pane.child(
            row().key("tour-cta")
                .w_full()
                .gap(10.0)
                .pb(if compact { 14.0 } else { 22.0 })
                .child(primary_btn(p, "tour-open", "Apri il tuo primo PDF", None, |s, _| finish_tour(s, true)).h(40.0).grow(1.0))
                .child(quiet_btn(p, "tour-home", "Vai alla Home", |s, _| finish_tour(s, false)).h(40.0)),
        );
    }
    pane = pane.child(footer);

    let art = el()
        .key("tour-art")
        .w(art_w)
        .h_full()
        .center()
        .corners([15.0, 0.0, 0.0, 15.0])
        .fill(p.rail)
        .child(match step {
            0 => art_engine(p),
            1 => art_workspace(p),
            _ => art_sign(p),
        });

    let card = row()
        .key("tour-card")
        .size(card_w, card_h)
        .radius(16.0)
        .clip_rounded(16.0)
        .fill(p.chrome)
        .border(1.0, p.page_border)
        .border_layout()
        .shadow(24.0, 60.0, Color::BLACK.alpha(0.55))
        .child(art)
        .child(el().w(1.0).h_full().fill(p.hairline))
        .child(pane);

    el().key("tour")
        .w_full()
        .h_full()
        .center()
        .fill(p.stage)
        .clip_soft(0.0)
        // Dropping a PDF is as good an answer to the tour as its last button.
        .on_drop_files(|s: &mut Viewer, paths: &[PathBuf], _| {
            let pdfs = pdf_paths(paths);
            if !pdfs.is_empty() {
                finish_tour(s, false);
                s.open_paths(&pdfs);
            }
        })
        .child(card)
}

fn paper() -> Color {
    hex("#ECECF0")
}

/// A mock PDF page: heading, optional picture, body lines.
fn mock_page(w: f32, h: f32, picture: bool) -> El {
    let (ink, soft) = (hex("#3A3A44"), hex("#C2C2CC"));
    let m = (w * 0.09).round();
    let lw = w - 2.0 * m;
    let line = |y: f32, f: f32, c: Color, t: f32| el().absolute(m, y).size((lw * f).round(), t).radius(t * 0.5).fill(c);
    let mut page = el()
        .size(w, h)
        .radius(3.0)
        .fill(paper())
        .shadow(14.0, 30.0, Color::BLACK.alpha(0.55))
        .child(line(m, 0.52, ink, (h * 0.034).max(4.0)))
        .child(line(m + h * 0.065, 0.3, soft, (h * 0.018).max(2.5)));
    let mut y = m + h * 0.13;
    if picture {
        page = page.child(el().absolute(m, y).size(lw, h * 0.3).radius(2.0).gradient(hex("#86B2FF"), hex("#3B68C4")));
        y += h * 0.3 + h * 0.05;
    }
    let t = (h * 0.018).max(2.5);
    for (i, f) in [1.0, 0.9, 0.96, 0.7, 1.0, 0.84, 0.55].iter().enumerate() {
        let ly = y + i as f32 * (h * 0.052);
        if ly + t > h - m {
            break;
        }
        page = page.child(line(ly, *f, soft, t));
    }
    page
}

fn pill(p: &Palette) -> El {
    row().h(28.0)
        .px(10.0)
        .gap(7.0)
        .radius(8.0)
        .items_center()
        .fill(p.surface)
        .border(1.0, p.page_border)
        .shadow(6.0, 16.0, Color::BLACK.alpha(0.45))
}

/// Step 1: a page built from tiles, with the zoom control and the live HUD.
fn art_engine(p: &Palette) -> El {
    let label = |t: &str, c: Color| text(t.to_string()).font(font_num(11.0, 550.0)).color(c).nowrap();
    el().size(280.0, 330.0)
        .child(el().absolute(40.0, 24.0).child(mock_page(200.0, 270.0, true)))
        // One tile being painted.
        .child(
            el().absolute(140.0, 114.0)
                .size(100.0, 90.0)
                .fill(p.accent.alpha(0.14))
                .border(1.5, p.accent)
                .child(
                    el().absolute(-1.0, -19.0)
                        .h(18.0)
                        .px(5.0)
                        .center()
                        .corners([4.0, 4.0, 0.0, 0.0])
                        .fill(p.accent)
                        .child(text("512 px").font(font_num(9.5, 600.0)).color(Color::WHITE).nowrap()),
                ),
        )
        .child(el().absolute(40.0, 114.0).size(100.0, 1.0).fill(p.accent.alpha(0.35)))
        .child(el().absolute(40.0, 204.0).size(200.0, 1.0).fill(p.accent.alpha(0.35)))
        .child(el().absolute(140.0, 24.0).size(1.0, 270.0).fill(p.accent.alpha(0.35)))
        .child(
            el().absolute(0.0, 50.0)
                .child(pill(p).child(label("\u{2212}", p.ink_dim)).child(label("400%", p.ink)).child(label("+", p.ink_dim))),
        )
        .child(
            el().absolute(128.0, 284.0).child(
                pill(p)
                    .child(el().size(6.0, 6.0).radius(3.0).fill(p.good))
                    .child(label("120 fps  \u{00B7}  1.8 ms", p.ink_dim)),
            ),
        )
}

/// Step 2: a window with tabs, two documents side by side and the snap-layout flyout.
fn art_workspace(p: &Palette) -> El {
    let tab = |name: &str, active: bool| {
        el().h(22.0)
            .px(8.0)
            .radius(5.0)
            .center()
            .fill(if active { p.surface_active } else { Color::TRANSPARENT })
            .child(text(name.to_string()).font(font_ui(9.5, if active { 600.0 } else { 450.0 })).color(if active { p.ink } else { p.ink_subtle }).nowrap())
    };
    let pane = |picture: bool| el().grow(1.0).h_full().center().child(mock_page(84.0, 116.0, picture));
    let layout = |active: bool, split: bool| {
        let c = if active { p.accent } else { p.surface_active };
        let mut l = row().size(36.0, 26.0).gap(2.0).child(el().grow(1.0).h_full().radius(2.0).fill(c));
        l = if split {
            l.child(col().grow(1.0).h_full().gap(2.0).child(el().w_full().grow(1.0).radius(2.0).fill(c)).child(el().w_full().grow(1.0).radius(2.0).fill(c)))
        } else {
            l.child(el().grow(1.0).h_full().radius(2.0).fill(c.alpha(if active { 0.55 } else { 1.0 })))
        };
        l
    };
    el().size(300.0, 300.0)
        .child(
            col().absolute(0.0, 46.0)
                .size(300.0, 214.0)
                .radius(10.0)
                .clip_rounded(10.0)
                .fill(p.stage)
                .border(1.0, p.page_border)
                .border_layout()
                .shadow(16.0, 36.0, Color::BLACK.alpha(0.55))
                .child(
                    row().w_full()
                        .h(34.0)
                        .px(8.0)
                        .gap(3.0)
                        .items_center()
                        .corners([9.0, 9.0, 0.0, 0.0])
                        .fill(p.chrome)
                        .child(tab("Catalogo.pdf", true))
                        .child(tab("Listino.pdf", false))
                        .child(tab("Contratto.pdf", false))
                        .child(text("+").font(font_ui(12.0, 450.0)).color(p.ink_subtle)),
                )
                .child(el().w_full().h(1.0).fill(p.hairline))
                .child(
                    row().w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .child(pane(true))
                        .child(el().w(1.0).h_full().fill(p.page_border))
                        .child(pane(false)),
                ),
        )
        // The divider's grab handle.
        .child(el().absolute(147.5, 150.0).size(5.0, 34.0).radius(2.5).fill(p.accent))
        .child(
            row().absolute(196.0, 14.0)
                .padding(8.0)
                .gap(8.0)
                .radius(9.0)
                .fill(p.surface)
                .border(1.0, p.page_border)
                .shadow(8.0, 22.0, Color::BLACK.alpha(0.5))
                .child(layout(true, false))
                .child(layout(false, true)),
        )
}

/// Step 3: a signed page and its lock.
fn art_sign(p: &Palette) -> El {
    let signature = Shape::new()
        .stroke_svg(
            "M4 30 C12 4 26 4 22 26 C20 38 34 34 42 20 C48 8 58 10 58 24 C58 36 72 32 80 18 C86 8 98 12 100 24 C102 34 122 30 146 10",
            2.2,
            LineCap::Round,
            hex("#2B5FD9"),
        )
        .view_box(150.0, 44.0);
    el().size(280.0, 330.0)
        .child(
            el().absolute(40.0, 28.0).child(
                mock_page(200.0, 270.0, false)
                    .child(el().absolute(18.0, 178.0).size(164.0, 62.0).radius(4.0).fill(p.accent.alpha(0.10)).border(1.0, p.accent.alpha(0.55)).border_dash(4.0, 3.0))
                    .child(el().absolute(26.0, 183.0).size(150.0, 44.0).shape(signature))
                    .child(el().absolute(28.0, 230.0).size(144.0, 1.0).fill(hex("#8E8E9A")))
                    .child(el().absolute(18.0, 245.0).child(text("Firma").font(font_ui(8.0, 500.0)).color(hex("#7A7A86")))),
            ),
        )
        .child(
            el().absolute(204.0, 4.0)
                .size(56.0, 56.0)
                .radius(28.0)
                .center()
                .fill(p.surface)
                .border(1.0, p.page_border)
                .shadow(8.0, 22.0, Color::BLACK.alpha(0.5))
                .child(glyph(IC_LOCK, 24.0, 1.6, p.good)),
        )
        .child(
            el().absolute(152.0, 284.0).child(
                pill(p)
                    .child(glyph(IC_LOCK, 12.0, 1.4, p.ink_dim))
                    .child(text("\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}").font(font_ui(11.0, 600.0)).color(p.ink).nowrap())
                    .child(el().size(6.0, 6.0).radius(3.0).fill(p.good)),
            ),
        )
}

// ============================================================================
// Headless scenes
// ============================================================================

/// Drops the document `init` opened for the other scenes: these screens start without one.
fn scene_reset(s: &mut Viewer) {
    s.engine.clear();
    s.tabs = TabSet::new();
    s.split = SplitView::new(s.tabs.active().id, 1440.0 - SIDEBAR_W, 900.0 - TABBAR_H - TOOLBAR_H - STATUSBAR_H);
    s.home = Home::new(true);
    s.home.seen_generation = s.tab().generation;
}

pub(super) fn scene_onboarding(s: &mut Viewer) {
    scene_reset(s);
    s.home.screen = Screen::Tour(0);
}

pub(super) fn scene_onboarding_2(s: &mut Viewer) {
    scene_reset(s);
    s.home.screen = Screen::Tour(1);
}

pub(super) fn scene_onboarding_3(s: &mut Viewer) {
    scene_reset(s);
    s.home.screen = Screen::Tour(2);
}

/// The Home screen of a first run after the tour: nothing opened yet.
pub(super) fn scene_home_empty(s: &mut Viewer) {
    scene_reset(s);
    s.home.store.complete_onboarding();
    show(s);
}

/// The Home screen with a lived-in recent list: every cover state, a pin, a missing file.
pub(super) fn scene_home(s: &mut Viewer) {
    scene_reset(s);
    let bench = s.bench.clone();
    let h = &mut s.home;
    let docs = r"C:\Users\luca\Documents";
    // (path, pages, size, seconds ago); pages and size of real files are read below.
    let mut entries: Vec<(String, usize, u64, u64)> = Vec::new();
    let ages = [20, 12 * 60, 3 * 3600, 20 * 3600];
    for (i, path) in bench.iter().enumerate() {
        let (pages, size) = crate::pdf::Pdf::open(path).map(|d| (d.page_count(), d.file_size as u64)).unwrap_or((0, 0));
        entries.push((path.clone(), pages, size, ages[i % ages.len()]));
    }
    let missing = format!(r"{docs}\Contratti\Contratto di fornitura 2026.pdf");
    let protected = format!(r"{docs}\Amministrazione\Bilancio riservato.pdf");
    let loading = format!(r"{docs}\Presentazioni\Presentazione risultati Q4.pdf");
    entries.push((missing.clone(), 14, 2_412_000, 2 * 86_400));
    entries.push((protected.clone(), 38, 6_930_000, 6 * 86_400));
    entries.push((loading.clone(), 22, 18_400_000, 40 * 86_400));
    h.store.update(|st| {
        for (path, pages, size, ago) in &entries {
            st.record_open_at(path, *pages, *size, SCENE_NOW - ago);
        }
        if let Some(pinned) = bench.get(1) {
            st.toggle_pin(pinned);
            st.update_last_page(pinned, 23);
        }
        st.complete_onboarding();
    });
    h.covers.insert(path_key(&protected), CoverSlot::Protected);
    h.covers.insert(path_key(&loading), CoverSlot::Loading);
    show(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::tiny_pdf_file;

    #[test]
    fn background_opens_are_recorded_in_recents_without_focus() {
        let a = tiny_pdf_file("home-bg-a", 2);
        let b = tiny_pdf_file("home-bg-b", 3);
        let mut v = super::super::init_test();
        v.open_paths(&[a.clone(), b.clone()]);
        // Never switched to tab 1 (`b`), yet returning straight to Home has both PDFs recorded.
        show(&mut v);
        let keys: Vec<String> = v.home.store.state().recent.iter().map(|r| path_key(&r.path)).collect();
        assert!(keys.contains(&path_key(&resolve_stored_path(&a))), "focused tab recorded: {keys:?}");
        assert!(keys.contains(&path_key(&resolve_stored_path(&b))), "background tab recorded: {keys:?}");
        assert!(v.home.store.state().recent.iter().all(|r| std::path::Path::new(&r.path).is_absolute()));
    }

    #[test]
    fn opening_home_card_resumes_saved_page_inline() {
        let path = tiny_pdf_file("home-resume-25", 25);
        let mut v = super::super::init_test();
        let abs = resolve_stored_path(&path);
        v.home.store.update(|st| {
            st.record_open_at(&abs, 25, 1024, SCENE_NOW);
            st.update_last_page(&abs, 23);
        });
        show(&mut v);
        open_listed(&mut v, &abs);
        let pane = v.pane();
        v.tabs.active_mut().collect(&pane, &mut Vec::new());
        assert!(v.tab().sy > 0.0, "viewport scrolled to saved page");
        assert_eq!(v.tab().current, 23, "card saved at page 24 (index 23) resumes at page 24");
        assert!(v.home.opening.is_none());
    }
}
