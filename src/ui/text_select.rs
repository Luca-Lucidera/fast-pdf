//! Interactive PDF text selection, highlight overlay, floating quick-copy bar, and clipboard copy.
//!
//! Designed to make selecting and copying text effortless without ever blocking the UI thread:
//! - Default `ToolMode::Select` shows an I-beam cursor over text, falls back gracefully to
//!   pan/zoom on scanned/empty pages or outside page bounds, supports click-drag across lines
//!   and pages, double-click word selection (including internal apostrophes), triple-click line
//!   selection, Shift+click extension, `Ctrl+A` page selection, and `Ctrl+C` clipboard copy.
//! - Multi-page copies spanning uncached pages run on a background worker thread so large
//!   selections never stall the UI.
//! - Respects PDF encryption `allow_copy` permissions across copy, search-selection, floating
//!   bar, and context menu.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ClipboardItem, Context, CursorStyle, FontWeight, MouseButton, SharedString, Window,
    div, prelude::*, px, rgb, rgba,
};

use super::icons;
use super::overlays::{self, ToastTone};
use super::theme::{FONT_UI, Theme, ThemeMode, icon, tooltip};
use super::{DragMode, Viewer};
use crate::engine::DocState;
use crate::pdf::text::{TextPos, TextSelection};
use crate::pdf::writer::PdfPermissions;
use crate::tab::DocTab;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ToolMode {
    #[default]
    Select,
    Hand,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelectGranularity {
    Char,
    Word,
    Line,
}

#[derive(Clone, Debug)]
pub struct ActiveSelection {
    pub tab_id: u64,
    pub doc_generation: u64,
    pub range: TextSelection,
    pub anchor_span: (TextPos, TextPos),
    pub granularity: SelectGranularity,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum HoverState {
    #[default]
    Outside,
    PageBlank,
    OverText,
}

struct CopyJob {
    tab_id: u64,
    doc_generation: u64,
    rx: mpsc::Receiver<String>,
}

#[derive(Default)]
pub struct TextSelectState {
    pub tool: ToolMode,
    pub selection: Option<ActiveSelection>,
    pub hover: [HoverState; 2],
    pub copied_until: Option<Instant>,
    /// Deferred `Ctrl+A` waiting for background `JobKey::Text` to finish on `(tab_id, gen, page)`.
    pending_select_all: Option<(u64, u64, usize)>,
    /// Background multi-page extraction job for `Ctrl+C`.
    copy_job: Option<CopyJob>,
}

impl TextSelectState {
    pub fn clear(&mut self) -> bool {
        let had = self.selection.take().is_some();
        self.copied_until = None;
        self.pending_select_all = None;
        had
    }

    pub fn clear_for(&mut self, tab: &DocTab) -> bool {
        if self.selection_for(tab).is_some() {
            self.selection = None;
            self.copied_until = None;
            true
        } else {
            false
        }
    }

    pub fn clear_tab(&mut self, tab_id: u64) {
        if self.selection.as_ref().is_some_and(|s| s.tab_id == tab_id) {
            self.selection = None;
            self.copied_until = None;
        }
        if self.pending_select_all.is_some_and(|(t, _, _)| t == tab_id) {
            self.pending_select_all = None;
        }
        if self.copy_job.as_ref().is_some_and(|j| j.tab_id == tab_id) {
            self.copy_job = None;
        }
    }

    pub fn selection_for(&self, tab: &DocTab) -> Option<&ActiveSelection> {
        self.selection
            .as_ref()
            .filter(|s| s.tab_id == tab.id && s.doc_generation == tab.generation && !s.range.is_empty())
    }

    pub fn has_selection_for(&self, tab: &DocTab) -> bool {
        self.selection_for(tab).is_some()
    }
}

/// Returns whether the PDF's encryption permissions allow copying text.
pub fn copy_allowed(doc: &DocState) -> bool {
    match doc.pdf.doc.encryption() {
        Some(h) if !h.owner_authenticated => PdfPermissions::from_flags(h.permissions).allow_copy,
        _ => true,
    }
}

/// Converts viewport-local logical coordinates `(lx, ly)` to `(page_idx, pt_x, pt_y)`.
///
/// When `clamp_page` is false, returns `None` if the pointer is outside every page rectangle.
/// When `clamp_page` is true, snaps to the nearest page vertically so dragging across page
/// margins or page gaps stays smooth and continuous.
pub fn page_point(tab: &DocTab, lx: f32, ly: f32, clamp_page: bool) -> Option<(usize, f32, f32)> {
    let pages = &tab.layout.pages;
    if pages.is_empty() {
        return None;
    }
    let dpr = tab.layout.dpr.max(0.25);
    let scale = (tab.layout.scale_q as f32 / 1000.0).max(0.001);
    let cx = (tab.sx + lx) * dpr;
    let cy = (tab.sy + ly) * dpr;

    let mut idx = pages.partition_point(|b| (b.y + b.h) as f32 <= cy);
    if idx >= pages.len() {
        if !clamp_page {
            return None;
        }
        idx = pages.len() - 1;
    }

    if !clamp_page {
        let b = pages[idx];
        if cx < b.x as f32 || cx > (b.x + b.w) as f32 || cy < b.y as f32 || cy > (b.y + b.h) as f32 {
            return None;
        }
        return Some((idx, (cx - b.x as f32) / scale, (cy - b.y as f32) / scale));
    }

    if idx > 0 {
        let prev = pages[idx - 1];
        let cur = pages[idx];
        if cy < cur.y as f32 {
            let d_prev = cy - (prev.y + prev.h) as f32;
            let d_cur = cur.y as f32 - cy;
            if d_prev < d_cur {
                idx -= 1;
            }
        }
    }

    let b = pages[idx];
    let pt_x = (cx - b.x as f32) / scale;
    let pt_y = (cy - b.y as f32) / scale;
    Some((idx, pt_x, pt_y))
}

/// Switches the active pointer tool (`Select` vs `Hand`).
pub fn set_tool(viewer: &mut Viewer, tool: ToolMode, cx: &mut Context<Viewer>) {
    if viewer.text_sel.tool == tool {
        return;
    }
    viewer.text_sel.tool = tool;
    if tool == ToolMode::Hand {
        viewer.text_sel.hover = [HoverState::Outside; 2];
    }
    cx.notify();
}

/// Updates hover cursor state using the non-blocking cached `PageText`.
pub fn on_viewport_hover(viewer: &mut Viewer, pane_idx: usize, lx: f32, ly: f32) -> bool {
    let slot = pane_idx.min(1);
    let next = if viewer.text_sel.tool == ToolMode::Select
        && !viewer.sign.active
        && !matches!(viewer.drag_mode, DragMode::SelectText { .. })
    {
        viewer
            .tabs
            .get(viewer.split.panes[slot].tab_id)
            .and_then(|tab| {
                let doc = tab.doc.as_ref()?;
                let (page, px_pt, py_pt) = page_point(tab, lx, ly, false)?;
                let pt = doc.cached_page_text(page)?;
                if pt.is_empty() {
                    Some(HoverState::Outside)
                } else if pt.is_over_text(px_pt, py_pt) {
                    Some(HoverState::OverText)
                } else {
                    Some(HoverState::PageBlank)
                }
            })
            .unwrap_or(HoverState::Outside)
    } else {
        HoverState::Outside
    };

    if viewer.text_sel.hover[slot] != next {
        viewer.text_sel.hover[slot] = next;
        true
    } else {
        false
    }
}

/// Returns the viewport cursor when Text Selection is active.
/// Falls back to `None` (allowing Hand/Pan cursor) outside pages or on scanned pages with no text.
pub fn viewport_cursor(viewer: &Viewer, pane_idx: usize, tab: &DocTab) -> Option<CursorStyle> {
    if tab.doc.is_none() || viewer.sign.active {
        return None;
    }
    if matches!(viewer.drag_mode, DragMode::SelectText { pane, .. } if pane == pane_idx) {
        return Some(CursorStyle::IBeam);
    }
    if viewer.text_sel.tool == ToolMode::Select {
        return match viewer.text_sel.hover[pane_idx.min(1)] {
            HoverState::OverText => Some(CursorStyle::IBeam),
            HoverState::PageBlank => Some(CursorStyle::Arrow),
            HoverState::Outside => None,
        };
    }
    None
}

/// Handles left mouse down on the viewport when `ToolMode::Select` is active.
/// Returns `true` when consumed by text selection; returns `false` on gray canvas,
/// scanned/empty pages, or double/triple-clicks outside text so pan & zoom stay natural.
pub fn on_viewport_mouse_down(
    viewer: &mut Viewer,
    pane_idx: usize,
    lx: f32,
    ly: f32,
    click_count: usize,
    shift: bool,
    cx: &mut Context<Viewer>,
) -> bool {
    if viewer.text_sel.tool != ToolMode::Select || viewer.sign.active {
        return false;
    }
    let tab_id = viewer.split.panes[pane_idx.min(1)].tab_id;
    let Some(tab) = viewer.tabs.get(tab_id) else { return false };
    let Some(doc) = tab.doc.clone() else { return false };
    let gen = tab.generation;

    // Clicking outside every page rectangle (gray desk canvas) clears selection and allows pan/zoom.
    let Some((page, pt_x, pt_y)) = page_point(tab, lx, ly, false) else {
        if viewer.text_sel.clear() {
            cx.notify();
        }
        return false;
    };

    // Never block the UI thread: rely on the background-warmed `PageText` cache.
    let Some(pt) = doc.cached_page_text(page) else {
        viewer.refresh();
        return false;
    };

    // Scanned / image-only pages have no selectable text: let left-drag pan and double-click zoom work.
    if pt.is_empty() {
        if viewer.text_sel.clear() {
            cx.notify();
        }
        return false;
    }

    viewer.text_sel.copied_until = None;

    if click_count >= 3 {
        if !pt.is_over_text(pt_x, pt_y) {
            if viewer.text_sel.clear() {
                cx.notify();
            }
            return false;
        }
        let Some(ch_idx) = pt.char_at(pt_x, pt_y) else { return false };
        let (ls, le) = pt.line_range(ch_idx);
        let a = TextPos::new(page, ls);
        let b = TextPos::new(page, le);
        viewer.text_sel.selection = Some(ActiveSelection {
            tab_id,
            doc_generation: gen,
            range: TextSelection::new(a, b),
            anchor_span: (a, b),
            granularity: SelectGranularity::Line,
        });
        viewer.drag_mode = DragMode::SelectText { pane: pane_idx, tab_id };
        cx.notify();
        return true;
    }

    if click_count == 2 {
        if !pt.is_over_text(pt_x, pt_y) {
            if viewer.text_sel.clear() {
                cx.notify();
            }
            return false;
        }
        let Some(ch_idx) = pt.char_at(pt_x, pt_y) else { return false };
        let (ws, we) = pt.word_range(ch_idx);
        let a = TextPos::new(page, ws);
        let b = TextPos::new(page, we);
        viewer.text_sel.selection = Some(ActiveSelection {
            tab_id,
            doc_generation: gen,
            range: TextSelection::new(a, b),
            anchor_span: (a, b),
            granularity: SelectGranularity::Word,
        });
        viewer.drag_mode = DragMode::SelectText { pane: pane_idx, tab_id };
        cx.notify();
        return true;
    }

    let Some(offset) = pt.hit_test(pt_x, pt_y) else {
        return false;
    };

    // Single click: Shift extends existing selection on the same tab; plain click starts a fresh drag.
    if shift {
        if let Some(sel) = &mut viewer.text_sel.selection {
            if sel.tab_id == tab_id && sel.doc_generation == gen {
                sel.range.focus = TextPos::new(page, offset);
                sel.granularity = SelectGranularity::Char;
                viewer.drag_mode = DragMode::SelectText { pane: pane_idx, tab_id };
                cx.notify();
                return true;
            }
        }
    }

    let pos = TextPos::new(page, offset);
    viewer.text_sel.selection = Some(ActiveSelection {
        tab_id,
        doc_generation: gen,
        range: TextSelection::new(pos, pos),
        anchor_span: (pos, pos),
        granularity: SelectGranularity::Char,
    });
    viewer.drag_mode = DragMode::SelectText { pane: pane_idx, tab_id };
    cx.notify();
    true
}

/// Updates the active text selection during a pointer drag (with gentle edge auto-scroll).
pub fn on_drag_move(
    viewer: &mut Viewer,
    pane_idx: usize,
    tab_id: u64,
    mx: f32,
    my: f32,
    window: &mut Window,
    cx: &mut Context<Viewer>,
) {
    let bounds = viewer.pane_bounds[pane_idx.min(1)].get();
    let lx = mx - f32::from(bounds.origin.x);
    let ly = my - f32::from(bounds.origin.y);
    let vw = f32::from(bounds.size.width).max(viewer.split.panes[pane_idx.min(1)].vw);
    let vh = f32::from(bounds.size.height).max(viewer.split.panes[pane_idx.min(1)].vh);

    // Gentle auto-scroll when dragging past any edge of the viewport.
    let mut scroll_dx = 0.0f32;
    let mut scroll_dy = 0.0f32;
    if ly < 18.0 {
        scroll_dy = -((18.0 - ly) * 0.45).clamp(4.0, 28.0);
    } else if ly > vh - 18.0 {
        scroll_dy = ((ly - (vh - 18.0)) * 0.45).clamp(4.0, 28.0);
    }
    if lx < 18.0 {
        scroll_dx = -((18.0 - lx) * 0.45).clamp(4.0, 24.0);
    } else if lx > vw - 18.0 {
        scroll_dx = ((lx - (vw - 18.0)) * 0.45).clamp(4.0, 24.0);
    }
    let scrolled = scroll_dx != 0.0 || scroll_dy != 0.0;
    if scrolled {
        viewer.scroll_pane_by(pane_idx, scroll_dx, scroll_dy, window, cx);
    }

    let Some(tab) = viewer.tabs.get(tab_id) else { return };
    let Some(doc) = tab.doc.clone() else { return };
    let Some((page, pt_x, pt_y)) = page_point(tab, lx, ly, true) else { return };

    // Non-blocking lookup; if the page just scrolled into view and isn't cached yet, `refresh`
    // has already queued its `JobKey::Text` and the next move/frame picks it up smoothly.
    let Some(pt) = doc.cached_page_text(page) else {
        return;
    };

    let Some(sel) = &mut viewer.text_sel.selection else { return };
    if sel.tab_id != tab_id || sel.doc_generation != tab.generation {
        return;
    }

    // Dragging across an empty / image-only intermediate page advances focus cleanly through it.
    if pt.is_empty() {
        sel.range.focus = TextPos::new(page, 0);
        viewer.text_sel.copied_until = None;
        if !scrolled {
            cx.notify();
        }
        return;
    }

    match sel.granularity {
        SelectGranularity::Char => {
            if let Some(offset) = pt.hit_test(pt_x, pt_y) {
                sel.range.focus = TextPos::new(page, offset);
            }
        }
        SelectGranularity::Word => {
            if let Some(ch_idx) = pt.char_at(pt_x, pt_y) {
                let (ws, we) = pt.word_range(ch_idx);
                let p_start = TextPos::new(page, ws);
                let p_end = TextPos::new(page, we);
                if p_start < sel.anchor_span.0 {
                    sel.range.anchor = sel.anchor_span.1;
                    sel.range.focus = p_start;
                } else if p_end > sel.anchor_span.1 {
                    sel.range.anchor = sel.anchor_span.0;
                    sel.range.focus = p_end;
                } else {
                    sel.range.anchor = sel.anchor_span.0;
                    sel.range.focus = sel.anchor_span.1;
                }
            }
        }
        SelectGranularity::Line => {
            if let Some(ch_idx) = pt.char_at(pt_x, pt_y) {
                let (ls, le) = pt.line_range(ch_idx);
                let p_start = TextPos::new(page, ls);
                let p_end = TextPos::new(page, le);
                if p_start < sel.anchor_span.0 {
                    sel.range.anchor = sel.anchor_span.1;
                    sel.range.focus = p_start;
                } else if p_end > sel.anchor_span.1 {
                    sel.range.anchor = sel.anchor_span.0;
                    sel.range.focus = p_end;
                } else {
                    sel.range.anchor = sel.anchor_span.0;
                    sel.range.focus = sel.anchor_span.1;
                }
            }
        }
    }

    viewer.text_sel.copied_until = None;
    if !scrolled {
        cx.notify();
    }
}

/// Finalizes a text selection drag (drops empty zero-length selections).
pub fn on_drag_up(viewer: &mut Viewer) {
    if viewer.text_sel.selection.as_ref().is_some_and(|s| s.range.is_empty()) {
        viewer.text_sel.selection = None;
    }
}

/// Selects all selectable text on `page` of `tab_id` (or the active tab's current page).
pub fn select_page_all_at(viewer: &mut Viewer, tab_id: u64, page: usize, cx: &mut Context<Viewer>) {
    if viewer.sign.active {
        return;
    }
    let Some(tab) = viewer.tabs.get(tab_id) else { return };
    let Some(doc) = tab.doc.clone() else { return };
    let gen = tab.generation;
    let page = page.min(doc.page_count().saturating_sub(1));

    let Some(pt) = doc.cached_page_text(page) else {
        viewer.text_sel.pending_select_all = Some((tab_id, gen, page));
        viewer.refresh();
        return;
    };
    apply_select_all(viewer, tab_id, gen, page, &pt, cx);
}

/// Selects all selectable text on the current page of the focused tab (`Ctrl+A`).
pub fn select_page_all(viewer: &mut Viewer, cx: &mut Context<Viewer>) {
    let tab = viewer.tab();
    select_page_all_at(viewer, tab.id, tab.current, cx);
}

fn apply_select_all(
    viewer: &mut Viewer,
    tab_id: u64,
    gen: u64,
    page: usize,
    pt: &crate::pdf::text::PageText,
    cx: &mut Context<Viewer>,
) {
    viewer.text_sel.pending_select_all = None;
    if pt.is_empty() {
        viewer.overlays.notify_toast(
            "Nessun testo selezionabile in questa pagina.",
            ToastTone::Info,
            None,
            None,
        );
        cx.notify();
        return;
    }
    let a = TextPos::new(page, 0);
    let b = TextPos::new(page, pt.chars.len());
    viewer.text_sel.selection = Some(ActiveSelection {
        tab_id,
        doc_generation: gen,
        range: TextSelection::new(a, b),
        anchor_span: (a, b),
        granularity: SelectGranularity::Char,
    });
    viewer.text_sel.copied_until = None;
    cx.notify();
}

/// Called when a background `Msg::Text { generation, page }` completes.
/// Completes any deferred `Ctrl+A` and reports whether a visible pane should redraw.
pub fn on_text_ready(viewer: &mut Viewer, generation: u64, page: usize, cx: &mut Context<Viewer>) -> bool {
    if let Some((tab_id, gen, pending_page)) = viewer.text_sel.pending_select_all {
        if gen == generation && pending_page == page {
            if let Some(doc) = viewer.tabs.get(tab_id).and_then(|t| t.doc.clone()) {
                if let Some(pt) = doc.cached_page_text(page) {
                    apply_select_all(viewer, tab_id, gen, page, &pt, cx);
                    return true;
                }
            }
        }
    }
    viewer.split.shown().into_iter().any(|id| {
        viewer
            .tabs
            .get(id)
            .is_some_and(|t| t.shows_generation(generation) && page >= t.vis.0 && page < t.vis.1)
    })
}

/// Polls expiration of the "Copiato" pill indicator and completion of any background copy job.
pub fn poll(viewer: &mut Viewer, cx: &mut Context<Viewer>) -> bool {
    let mut changed = false;
    if viewer.text_sel.copied_until.is_some_and(|t| Instant::now() >= t) {
        viewer.text_sel.copied_until = None;
        changed = true;
    }
    if let Some(job) = viewer.text_sel.copy_job.as_ref() {
        match job.rx.try_recv() {
            Ok(text) => {
                let (tab_id, gen) = (job.tab_id, job.doc_generation);
                viewer.text_sel.copy_job = None;
                let still_valid = viewer
                    .tabs
                    .get(tab_id)
                    .is_some_and(|t| t.generation == gen);
                if still_valid && !text.is_empty() {
                    finish_clipboard_write(viewer, text, cx);
                }
                changed = true;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                viewer.text_sel.copy_job = None;
                changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    changed
}

fn finish_clipboard_write(viewer: &mut Viewer, text: String, cx: &mut Context<Viewer>) {
    let char_count = text.chars().count();
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    viewer.text_sel.copied_until = Some(Instant::now() + Duration::from_millis(1600));
    let label = if char_count == 1 {
        "Testo copiato negli appunti (1 carattere)".to_string()
    } else {
        format!("Testo copiato negli appunti ({char_count} caratteri)")
    };
    viewer.overlays.notify_toast(label, ToastTone::Good, None, None);
}

/// Attempts fast non-blocking extraction when all pages in `range` are cached.
/// Returns `Ok(text)` if all pages were cached, or `Err(())` if background extraction is needed.
fn extract_cached_range(doc: &DocState, range: TextSelection) -> Result<String, ()> {
    let (lo, hi) = range.ordered();
    let mut out = String::new();
    for p in lo.page..=hi.page {
        let Some(pt) = doc.cached_page_text(p) else {
            return Err(());
        };
        if let Some((s, e)) = range.page_range(p, pt.chars.len()) {
            let chunk = pt.extract_text(s, e);
            if !chunk.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&chunk);
            }
        }
    }
    Ok(out)
}

/// Copies the active selection of the focused tab to the OS clipboard (`Ctrl+C`, pill, context menu).
/// Returns `true` when the active tab had a non-empty selection.
pub fn copy_selection(viewer: &mut Viewer, cx: &mut Context<Viewer>) -> bool {
    let tab = viewer.tab();
    let Some(sel) = viewer.text_sel.selection_for(tab).cloned() else {
        return false;
    };
    let Some(doc) = tab.doc.clone() else {
        return false;
    };
    if !copy_allowed(&doc) {
        viewer.overlays.notify_toast(
            "Questo PDF non consente la copia del testo.",
            ToastTone::Warning,
            None,
            None,
        );
        cx.notify();
        return true;
    }

    match extract_cached_range(&doc, sel.range) {
        Ok(text) => {
            if !text.is_empty() {
                finish_clipboard_write(viewer, text, cx);
                cx.notify();
            }
        }
        Err(()) => {
            // Multi-page selection includes uncached pages: extract on a worker thread so the UI stays fluid.
            let (tx, rx) = mpsc::channel();
            let waker = viewer.waker.clone();
            let range = sel.range;
            viewer.text_sel.copy_job = Some(CopyJob {
                tab_id: sel.tab_id,
                doc_generation: sel.doc_generation,
                rx,
            });
            viewer.overlays.notify_toast(
                "Estrazione del testo selezionato in corso\u{2026}",
                ToastTone::Info,
                None,
                None,
            );
            let _ = std::thread::Builder::new().name("pdf-copy".into()).spawn(move || {
                let (lo, hi) = range.ordered();
                let mut out = String::new();
                for p in lo.page..=hi.page {
                    let pt = doc.cached_page_text(p).unwrap_or_else(|| {
                        let raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            doc.pdf.page_text(p)
                        }))
                        .unwrap_or_default();
                        std::sync::Arc::new(raw)
                    });
                    if let Some((s, e)) = range.page_range(p, pt.chars.len()) {
                        let chunk = pt.extract_text(s, e);
                        if !chunk.is_empty() {
                            if !out.is_empty() {
                                out.push('\n');
                            }
                            out.push_str(&chunk);
                        }
                    }
                }
                let _ = tx.send(out);
                if let Some(w) = waker {
                    w();
                }
            });
            cx.notify();
        }
    }
    true
}

/// Opens the in-document search bar pre-filled with the currently selected text (respects `allow_copy`).
pub fn search_selection(viewer: &mut Viewer, window: &mut Window, cx: &mut Context<Viewer>) {
    let tab = viewer.tab();
    let Some(sel) = viewer.text_sel.selection_for(tab).cloned() else { return };
    let Some(doc) = tab.doc.clone() else { return };
    if !copy_allowed(&doc) {
        viewer.overlays.notify_toast(
            "Questo PDF non consente la copia del testo.",
            ToastTone::Warning,
            None,
            None,
        );
        cx.notify();
        return;
    }
    // Extract up to 120 chars from cached pages (starting at the first selected page).
    let (lo, hi) = sel.range.ordered();
    let mut collected = String::new();
    for p in lo.page..=hi.page.min(lo.page.saturating_add(2)) {
        let Some(pt) = doc.cached_page_text(p) else { break };
        if let Some((s, e)) = sel.range.page_range(p, pt.chars.len()) {
            let chunk = pt.extract_text(s, e);
            if !chunk.is_empty() {
                if !collected.is_empty() {
                    collected.push(' ');
                }
                collected.push_str(&chunk);
                if collected.chars().count() >= 120 {
                    break;
                }
            }
        }
    }
    let query: String = collected
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    if query.is_empty() {
        return;
    }
    viewer.overlays.search.input.update(cx, |inp, cx| inp.set_text(query, cx));
    overlays::open_doc_search(viewer, window, cx);
    overlays::on_doc_search_changed(viewer, window, cx);
}

/// Pre-selects a representative multi-line passage on page 0 for headless `--scene selezione` captures.
pub fn scene_select_demo(viewer: &mut Viewer) {
    let tab = viewer.tab();
    let Some(doc) = tab.doc.clone() else { return };
    let tab_id = tab.id;
    let gen = tab.generation;
    let page = tab.current;
    let pt = doc.page_text(page);
    if pt.lines.is_empty() {
        return;
    }
    let (start, end) = if pt.lines.len() >= 6 {
        (pt.lines[3].start, pt.lines[5].end)
    } else if pt.lines.len() >= 2 {
        (pt.lines[0].start, pt.lines[1].end)
    } else {
        (0, pt.chars.len())
    };
    let a = TextPos::new(page, start);
    let b = TextPos::new(page, end);
    viewer.text_sel.tool = ToolMode::Select;
    viewer.text_sel.selection = Some(ActiveSelection {
        tab_id,
        doc_generation: gen,
        range: TextSelection::new(a, b),
        anchor_span: (a, b),
        granularity: SelectGranularity::Char,
    });
}

/// Appends translucent selection highlight rects and (when settled) the floating quick-copy pill.
pub fn append_page_overlays(
    viewer: &Viewer,
    theme: &Theme,
    pane_idx: usize,
    tab: &DocTab,
    sx: f32,
    sy: f32,
    items: &mut Vec<AnyElement>,
    cx: &mut Context<Viewer>,
) {
    let Some(sel) = viewer.text_sel.selection_for(tab) else {
        return;
    };
    let Some(doc) = tab.doc.as_ref() else { return };
    let dpr = tab.layout.dpr.max(0.25);
    let scale = (tab.layout.scale_q as f32 / 1000.0).max(0.001);
    let slot = &viewer.split.panes[pane_idx.min(1)];
    let vw = slot.vw.max(100.0);
    let vh = slot.vh.max(100.0);

    let hl_bg = match theme.mode {
        ThemeMode::Light => rgba(0x1E5AA844),
        ThemeMode::Dark => rgba(0x5B9AF54D),
    };

    // Track both topmost and bottommost visible highlight rects so the floating pill avoids
    // covering selected lines whenever there is space above or below the whole selection.
    let mut top_anchor: Option<(f32, f32, f32, f32)> = None;
    let mut bot_anchor: Option<(f32, f32, f32, f32)> = None;

    for p in tab.vis.0..tab.vis.1 {
        let Some(b) = tab.layout.pages.get(p) else { continue };
        let Some(pt) = doc.cached_page_text(p) else { continue };
        let Some((s, e)) = sel.range.page_range(p, pt.chars.len()) else { continue };
        let rects = pt.selection_rects(s, e);
        for r in rects {
            let x = (b.x as f32 + r.x0 * scale) / dpr - sx;
            let y = (b.y as f32 + r.y0 * scale) / dpr - sy - 0.5;
            let w = ((r.x1 - r.x0) * scale / dpr).max(2.0);
            let h = ((r.y1 - r.y0) * scale / dpr + 1.0).max(4.0);

            if y + h > 0.0 && y < vh && x + w > 0.0 && x < vw {
                match top_anchor {
                    None => top_anchor = Some((x, y, x + w, y + h)),
                    Some((_, ay0, _, _)) if y < ay0 => top_anchor = Some((x, y, x + w, y + h)),
                    _ => {}
                }
                match bot_anchor {
                    None => bot_anchor = Some((x, y, x + w, y + h)),
                    Some((_, _, _, by1)) if y + h > by1 => bot_anchor = Some((x, y, x + w, y + h)),
                    _ => {}
                }
            }

            items.push(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(2.5))
                    .bg(hl_bg)
                    .into_any_element(),
            );
        }
    }

    let dragging = matches!(viewer.drag_mode, DragMode::SelectText { .. });
    if dragging || viewer.overlays.popover.is_some() {
        return;
    }
    let (Some((tx0, ty0, tx1, _)), Some((bx0, _, bx1, by1))) = (top_anchor, bot_anchor) else {
        return;
    };

    let allowed = copy_allowed(doc);
    let copied = viewer.text_sel.copied_until.is_some();
    let pill_w = if allowed { 186.0f32 } else { 154.0f32 };
    let pill_h = 34.0f32;

    let (center_x, top_y) = if ty0 >= pill_h + 12.0 {
        ((tx0 + tx1) * 0.5, ty0 - pill_h - 8.0)
    } else if by1 + pill_h + 12.0 <= vh {
        ((bx0 + bx1) * 0.5, by1 + 8.0)
    } else {
        ((tx0 + tx1) * 0.5, 10.0)
    };
    let left_x = (center_x - pill_w * 0.5).clamp(12.0, (vw - pill_w - 16.0).max(12.0));

    let mut pill = div()
        .id(SharedString::from(format!("sel-pill-{pane_idx}")))
        .absolute()
        .left(px(left_x))
        .top(px(top_y))
        .h(px(pill_h))
        .px(px(5.0))
        .rounded(px(9.0))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(theme.card_shadow())
        .cursor(CursorStyle::Arrow)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());

    if allowed {
        let copy_bg = if copied { theme.good } else { theme.accent };
        let copy_hover = if copied { theme.good } else { theme.accent_hover };
        pill = pill
            .child(
                div()
                    .id(SharedString::from(format!("sel-copy-{pane_idx}")))
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .bg(copy_bg)
                    .hover(move |s| s.bg(copy_hover))
                    .cursor(CursorStyle::PointingHand)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .tooltip(tooltip("Copia il testo selezionato negli appunti", Some("Ctrl+C")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        copy_selection(this, cx);
                    }))
                    .child(icon(if copied { icons::CHECK } else { icons::COPY }, px(13.0), rgb(0xFFFFFF)))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFFFF))
                            .whitespace_nowrap()
                            .child(if copied { "Copiato" } else { "Copia" }),
                    )
                    .when(!copied, |el| {
                        el.child(
                            div()
                                .ml(px(2.0))
                                .px(px(4.0))
                                .py(px(1.0))
                                .rounded(px(3.5))
                                .bg(rgba(0xFFFFFF24))
                                .font_family(FONT_UI)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgba(0xFFFFFFE6))
                                .whitespace_nowrap()
                                .child("Ctrl+C"),
                        )
                    }),
            )
            .child(div().w(px(1.0)).h(px(16.0)).bg(theme.hairline))
            .child(
                div()
                    .id(SharedString::from(format!("sel-search-{pane_idx}")))
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .hover(|s| s.bg(theme.surface_hover))
                    .tooltip(tooltip("Cerca questo testo nel documento", None))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        search_selection(this, window, cx);
                    }))
                    .child(icon(icons::SEARCH, px(13.0), theme.ink_muted)),
            );
    } else {
        pill = pill
            .child(
                div()
                    .id(SharedString::from(format!("sel-locked-{pane_idx}")))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme.well)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .tooltip(tooltip("Questo PDF non consente la copia del testo", None))
                    .child(icon(icons::LOCK, px(12.5), theme.ink_subtle))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.ink_muted)
                            .whitespace_nowrap()
                            .child("Copia protetta"),
                    ),
            )
            .child(div().w(px(1.0)).h(px(16.0)).bg(theme.hairline));
    }

    pill = pill.child(
        div()
            .id(SharedString::from(format!("sel-clear-{pane_idx}")))
            .size(px(24.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.bg(theme.surface_hover))
            .tooltip(tooltip("Deseleziona", Some("Esc")))
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.text_sel.clear();
                cx.notify();
            }))
            .child(icon(icons::X, px(12.5), theme.ink_muted)),
    );

    items.push(pill.into_any_element());
}
