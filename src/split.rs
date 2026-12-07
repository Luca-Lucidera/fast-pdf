//! Split view: one or two panes over the open tabs, in the manner of Windows Snap Layouts.
//!
//! A `SplitView` only decides *which* tab is shown *where*: the layout (single, side by side,
//! stacked), the share of the workspace each pane takes, the pane the shared toolbar drives, and
//! the transient gestures around them (dragging the divider, dragging a tab onto a snap zone,
//! synchronised scrolling). The documents themselves stay in the `TabSet`; a pane refers to its
//! tab by identity and never owns it.
//!
//! Invariants kept by every operation here:
//! - the focused pane shows the tab the `TabSet` calls active, so everything that works on "the
//!   active tab" (page navigation, zoom, fit, thumbnails) drives the focused pane;
//! - the two panes never show the same tab: a `DocTab` is laid out for one viewport at a time;
//! - a tab entering a pane is asked to restore its scroll position and to refit, a tab leaving
//!   the screen is parked.
//!
//! Nothing in this module touches the UI toolkit: geometry comes in as plain numbers, which is
//! what makes the whole behaviour testable.

use std::cmp::Reverse;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use crate::tab::{Discarded, TabSet};

/// Smallest and largest share of the workspace the first pane may take.
pub const RATIO_MIN: f32 = 0.20;
pub const RATIO_MAX: f32 = 0.80;
/// Thickness of the drag handle between the panes, in logical points.
pub const DIVIDER: f32 = 6.0;
/// Height of the header strip of a pane, shown only while the view is split.
pub const PANE_HEADER_H: f32 = 28.0;
/// Pointer travel that turns a press on a tab into a drag towards a snap zone.
pub const SNAP_ARM: f32 = 8.0;
/// Scroll movement below this is noise, not something to pass on to the other pane.
const SCROLL_EPS: f32 = 0.01;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SplitLayout {
    /// One pane taking the whole workspace.
    #[default]
    Single,
    /// Left | Right.
    Vertical,
    /// Top / Bottom.
    Horizontal,
}

impl SplitLayout {
    /// Italian label of the layout, as the toolbar shows it.
    pub fn label(self) -> &'static str {
        match self {
            SplitLayout::Single => "Singolo",
            SplitLayout::Vertical => "Affiancato",
            SplitLayout::Horizontal => "Impilato",
        }
    }
}

/// Where a dragged tab would land.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapZone {
    Left,
    Right,
    Top,
    Bottom,
}

impl SnapZone {
    pub fn layout(self) -> SplitLayout {
        match self {
            SnapZone::Left | SnapZone::Right => SplitLayout::Vertical,
            SnapZone::Top | SnapZone::Bottom => SplitLayout::Horizontal,
        }
    }

    /// Pane the zone becomes: 0 for left/top, 1 for right/bottom.
    pub fn pane(self) -> usize {
        match self {
            SnapZone::Left | SnapZone::Top => 0,
            SnapZone::Right | SnapZone::Bottom => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SnapZone::Left => "Sinistra",
            SnapZone::Right => "Destra",
            SnapZone::Top => "Sopra",
            SnapZone::Bottom => "Sotto",
        }
    }
}

/// Scroll offset of a pane's viewport, written from the scroll callback (which cannot touch the
/// application state) and read when the application polls.
#[derive(Default)]
pub struct PaneBridge {
    sx: AtomicU32,
    sy: AtomicU32,
}

impl PaneBridge {
    /// Stores the offset; true when it differs from the one stored before.
    pub fn set(&self, x: f32, y: f32) -> bool {
        let px = self.sx.swap(x.to_bits(), Ordering::Relaxed);
        let py = self.sy.swap(y.to_bits(), Ordering::Relaxed);
        px != x.to_bits() || py != y.to_bits()
    }

    pub fn get(&self) -> (f32, f32) {
        (f32::from_bits(self.sx.load(Ordering::Relaxed)), f32::from_bits(self.sy.load(Ordering::Relaxed)))
    }
}

/// Where a pane was scrolled to when the panes were last compared, and for which layout of
/// which tab: a movement only counts as scrolling when both still match.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ScrollMark {
    pub tab_id: u64,
    /// Scale and size of the tab's layout: a zoom or a refit moves the content without anybody
    /// scrolling.
    pub layout: (u32, i32, i32),
    pub x: f32,
    pub y: f32,
}

/// One pane: the tab it shows and the viewport that tab scrolls in.
pub struct PaneSlot {
    /// Identity of the `DocTab` shown here; 0 while the pane is not on screen.
    pub tab_id: u64,
    pub bridge: Arc<PaneBridge>,
    /// Size of the pane's viewport in logical points, as last laid out (or estimated).
    pub vw: f32,
    pub vh: f32,
    mark: Option<ScrollMark>,
}

impl PaneSlot {
    fn new(tab_id: u64, vw: f32, vh: f32) -> PaneSlot {
        PaneSlot { tab_id, bridge: Arc::new(PaneBridge::default()), vw, vh, mark: None }
    }
}

/// A tab being dragged out of the tab bar towards a snap zone.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct SnapDrag {
    pub tab_id: u64,
    /// The pointer travelled far enough for the press to be a drag: the zones are on screen.
    pub armed: bool,
    /// Zone under the pointer.
    pub zone: Option<SnapZone>,
}

/// Rectangles of a split, relative to the top-left corner of the workspace: `[x, y, w, h]`.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Frames {
    pub panes: [[f32; 4]; 2],
    pub divider: [f32; 4],
}

/// Rectangles of `layout` in a workspace `w` by `h`, the first pane taking `ratio` of what the
/// divider leaves.
pub fn frames_of(layout: SplitLayout, ratio: f32, w: f32, h: f32) -> Frames {
    let (w, h) = (w.max(0.0), h.max(0.0));
    match layout {
        SplitLayout::Single => Frames { panes: [[0.0, 0.0, w, h], [0.0; 4]], divider: [0.0; 4] },
        SplitLayout::Vertical => {
            let avail = (w - DIVIDER).max(0.0);
            let a = (avail * ratio).round();
            Frames { panes: [[0.0, 0.0, a, h], [a + DIVIDER, 0.0, avail - a, h]], divider: [a, 0.0, DIVIDER.min(w), h] }
        }
        SplitLayout::Horizontal => {
            let avail = (h - DIVIDER).max(0.0);
            let a = (avail * ratio).round();
            Frames { panes: [[0.0, 0.0, w, a], [0.0, a + DIVIDER, w, avail - a]], divider: [0.0, a, w, DIVIDER.min(h)] }
        }
    }
}

/// Snap zone under the point (x, y) of a workspace `w` by `h` (coordinates from its top-left
/// corner); `None` outside it. The two halves are the main targets; a band along the middle of
/// the top and bottom edges stacks the panes instead.
pub fn zone_at(x: f32, y: f32, w: f32, h: f32) -> Option<SnapZone> {
    if w <= 0.0 || h <= 0.0 || x < 0.0 || y < 0.0 || x > w || y > h {
        return None;
    }
    let (u, v) = (x / w, y / h);
    let middle = (0.3..=0.7).contains(&u);
    Some(if middle && v < 0.25 {
        SnapZone::Top
    } else if middle && v > 0.75 {
        SnapZone::Bottom
    } else if u < 0.5 {
        SnapZone::Left
    } else {
        SnapZone::Right
    })
}

/// Rectangle a tab dropped on `zone` would take: its half of an even split.
pub fn zone_frame(zone: SnapZone, w: f32, h: f32) -> [f32; 4] {
    frames_of(zone.layout(), 0.5, w, h).panes[zone.pane()]
}

/// Where a pane at `pos` ends up after following the other pane by `delta`, kept inside
/// `0..=max`; `None` when it cannot move (it is against the end of its document).
pub fn follow(pos: (f32, f32), delta: (f32, f32), max: (f32, f32)) -> Option<(f32, f32)> {
    let x = (pos.0 + delta.0).clamp(0.0, max.0.max(0.0));
    let y = (pos.1 + delta.1).clamp(0.0, max.1.max(0.0));
    ((x - pos.0).abs() > SCROLL_EPS || (y - pos.1).abs() > SCROLL_EPS).then_some((x, y))
}

/// The tab best suited to fill a pane: none of `exclude`, a document rather than an empty
/// slot, the most recently visited first and, among tabs never visited, the one right after the
/// active tab.
fn companion(tabs: &TabSet, exclude: &[u64]) -> Option<u64> {
    let n = tabs.len();
    let active = tabs.active_index();
    tabs.iter()
        .enumerate()
        .filter(|(_, t)| !exclude.contains(&t.id))
        .max_by_key(|(i, t)| (!t.is_blank(), t.last_active, Reverse((i + n - active) % n)))
        .map(|(_, t)| t.id)
}

pub struct SplitView {
    pub layout: SplitLayout,
    /// Share of the workspace taken by the first pane.
    pub ratio: f32,
    /// Pane the shared toolbar, the keyboard and the thumbnail rail drive.
    pub focused: usize,
    pub panes: [PaneSlot; 2],
    /// Scrolling one pane scrolls the other by the same amount.
    pub sync_scroll: bool,
    /// The workspace both panes share, in window points: `[x, y, w, h]`.
    pub area: [f32; 4],
    /// A tab on its way from the tab bar to a snap zone.
    pub snap: Option<SnapDrag>,
    /// Ratio the divider had when its drag started; `Some` while it is being dragged.
    resize_from: Option<f32>,
    /// Pane this module scrolled itself to follow the other: its movement is not passed back.
    echo: Option<usize>,
}

impl SplitView {
    /// A single pane showing `tab_id` in a workspace estimated at `w` by `h`.
    pub fn new(tab_id: u64, w: f32, h: f32) -> SplitView {
        SplitView {
            layout: SplitLayout::Single,
            ratio: 0.5,
            focused: 0,
            panes: [PaneSlot::new(tab_id, w, h), PaneSlot::new(0, w, h)],
            sync_scroll: false,
            area: [0.0, 0.0, w, h],
            snap: None,
            resize_from: None,
            echo: None,
        }
    }

    pub fn is_split(&self) -> bool {
        self.layout != SplitLayout::Single
    }

    /// Number of panes on screen.
    pub fn visible(&self) -> usize {
        if self.is_split() {
            2
        } else {
            1
        }
    }

    /// Identities of the tabs on screen, pane 0 first.
    pub fn shown(&self) -> Vec<u64> {
        self.panes[..self.visible()].iter().map(|p| p.tab_id).collect()
    }

    /// Pane showing the tab `id`.
    pub fn pane_of(&self, id: u64) -> Option<usize> {
        (0..self.visible()).find(|&p| self.panes[p].tab_id == id)
    }

    // ---- geometry

    /// Rectangles of the panes and of the divider inside the workspace.
    pub fn frames(&self) -> Frames {
        frames_of(self.layout, self.ratio, self.area[2], self.area[3])
    }

    /// Records where the workspace was laid out; true when that changed.
    pub fn set_area(&mut self, r: [f32; 4]) -> bool {
        if r.iter().zip(&self.area).all(|(a, b)| (a - b).abs() < 0.25) {
            return false;
        }
        self.area = r;
        true
    }

    /// Records the size the viewport of `pane` was laid out at; true when it changed, which
    /// means the tab in it has to refit.
    pub fn pane_resized(&mut self, pane: usize, w: f32, h: f32) -> bool {
        let Some(slot) = self.panes.get_mut(pane) else {
            return false;
        };
        if (w - slot.vw).abs() < 0.25 && (h - slot.vh).abs() < 0.25 {
            return false;
        }
        slot.vw = w.max(50.0);
        slot.vh = h.max(50.0);
        true
    }

    /// Sizes the viewports from the workspace, ahead of the layout pass that will report the
    /// real ones: a tab seated in a pane fits it at once instead of one frame later.
    fn estimate(&mut self) {
        if self.area[2] < 1.0 || self.area[3] < 1.0 {
            return;
        }
        let frames = self.frames();
        let header = if self.is_split() { PANE_HEADER_H } else { 0.0 };
        for p in 0..self.visible() {
            let [_, _, w, h] = frames.panes[p];
            self.panes[p].vw = w.max(50.0);
            self.panes[p].vh = (h - header).max(50.0);
        }
    }

    // ---- divider

    /// Sets the share of the first pane, kept inside `RATIO_MIN..=RATIO_MAX`; true when it
    /// changed.
    pub fn set_ratio(&mut self, ratio: f32) -> bool {
        let ratio = if ratio.is_finite() { ratio.clamp(RATIO_MIN, RATIO_MAX) } else { 0.5 };
        if (ratio - self.ratio).abs() < 1e-4 {
            return false;
        }
        self.ratio = ratio;
        self.estimate();
        true
    }

    /// Back to two equal panes (a double click on the divider).
    pub fn reset_ratio(&mut self) -> bool {
        self.resize_from = None;
        self.set_ratio(0.5)
    }

    pub fn resizing(&self) -> bool {
        self.resize_from.is_some()
    }

    /// The divider was grabbed.
    pub fn resize_begin(&mut self) {
        self.resize_from = Some(self.ratio);
    }

    /// The pointer travelled (dx, dy) since the divider was grabbed; true when the panes
    /// changed size.
    pub fn resize_move(&mut self, dx: f32, dy: f32) -> bool {
        let Some(from) = self.resize_from else {
            return false;
        };
        let (travel, total) = match self.layout {
            SplitLayout::Single => return false,
            SplitLayout::Vertical => (dx, self.area[2] - DIVIDER),
            SplitLayout::Horizontal => (dy, self.area[3] - DIVIDER),
        };
        if total < 1.0 {
            return false;
        }
        self.set_ratio(from + travel / total)
    }

    /// The divider was released; a cancelled drag puts the panes back.
    pub fn resize_end(&mut self, cancelled: bool) -> bool {
        match self.resize_from.take() {
            Some(from) if cancelled => self.set_ratio(from),
            _ => false,
        }
    }

    // ---- arranging tabs in panes

    /// Puts `want` on screen in `layout` with the focus on pane `focused`: parks the tabs that
    /// leave the screen, moves the focus, and asks every tab that takes a pane it was not in
    /// to restore its scroll position there and to refit.
    fn arrange(&mut self, tabs: &mut TabSet, layout: SplitLayout, want: [u64; 2], focused: usize, thumbs_y: f32) {
        let n = if layout == SplitLayout::Single { 1 } else { 2 };
        let focused = focused.min(n - 1);
        debug_assert!(n == 1 || want[0] != want[1], "a tab is shown in one pane at a time");
        let before: Vec<(usize, u64)> = (0..self.visible()).map(|p| (p, self.panes[p].tab_id)).collect();
        let relaid = layout != self.layout;
        let had_rail = self.panes[self.focused].tab_id;

        for &(_, id) in &before {
            if want[..n].contains(&id) {
                continue;
            }
            if let Some(t) = tabs.get_mut(id) {
                // The thumbnail rail belonged to the focused tab only.
                let y = if id == had_rail { thumbs_y } else { t.thumbs_y };
                t.park(y);
            }
        }
        if tabs.active().id != want[focused] {
            if let Some(index) = tabs.index_of(want[focused]) {
                tabs.focus_shown(index, thumbs_y);
            }
        }
        for (p, &id) in want[..n].iter().enumerate() {
            let stays = before.contains(&(p, id));
            let was_shown = before.iter().any(|&(_, b)| b == id);
            if let Some(t) = tabs.get_mut(id) {
                if !was_shown {
                    t.resume();
                    t.refit = true;
                } else if !stays || relaid {
                    // Still on screen, but in another viewport or one of another size.
                    t.pending = Some((t.sx, t.sy, false));
                    t.expect = None;
                    t.glide_y = None;
                    t.dragging = false;
                    t.refit = true;
                    t.dirty = true;
                }
                if p != focused {
                    t.thumb_follow = None;
                }
            }
            if !stays {
                self.panes[p].mark = None;
            }
            self.panes[p].tab_id = id;
        }
        if n == 1 {
            self.panes[1].tab_id = 0;
            self.panes[1].mark = None;
        }
        self.layout = layout;
        self.focused = focused;
        self.echo = None;
        self.resize_from = None;
        self.estimate();
    }

    /// Splits the workspace as `layout` (or re-orients a split that is already there). The
    /// active tab keeps pane 0 and the focus; pane 1 takes the most recent other tab, or an
    /// empty slot waiting for a document when there is no other tab.
    pub fn enter(&mut self, tabs: &mut TabSet, layout: SplitLayout, thumbs_y: f32) {
        if layout == SplitLayout::Single {
            self.exit(tabs, thumbs_y);
            return;
        }
        if self.is_split() {
            let want = [self.panes[0].tab_id, self.panes[1].tab_id];
            self.arrange(tabs, layout, want, self.focused, thumbs_y);
            return;
        }
        let active = tabs.active().id;
        let other = companion(tabs, &[active]).unwrap_or_else(|| tabs.add_empty());
        self.arrange(tabs, layout, [active, other], 0, thumbs_y);
    }

    /// Back to a single pane showing the focused tab. The other tab stays open in the tab bar,
    /// unless it was an empty slot: that one is closed, and what it held is returned.
    pub fn exit(&mut self, tabs: &mut TabSet, thumbs_y: f32) -> Option<Discarded> {
        self.close_pane(tabs, 1 - self.focused.min(1), thumbs_y)
    }

    /// Enters `layout`, or leaves the split when it already is in that layout.
    pub fn toggle(&mut self, tabs: &mut TabSet, layout: SplitLayout, thumbs_y: f32) -> Option<Discarded> {
        if self.layout == layout || layout == SplitLayout::Single {
            self.exit(tabs, thumbs_y)
        } else {
            self.enter(tabs, layout, thumbs_y);
            None
        }
    }

    /// Splits the workspace as `layout` with explicit tab IDs `[pane0, pane1]`, keeping focus
    /// on pane 0. Used when comparing two independent views of the same document.
    pub fn enter_with(&mut self, tabs: &mut TabSet, layout: SplitLayout, want: [u64; 2], focused: usize, thumbs_y: f32) {
        if layout == SplitLayout::Single {
            self.exit(tabs, thumbs_y);
            return;
        }
        self.arrange(tabs, layout, want, focused, thumbs_y);
    }

    /// Assigns tab `id` to `pane` (or swaps panes if the other pane already shows `id`), focusing `pane`.
    /// If the displaced tab was an empty slot or a duplicate split view, it is closed cleanly.
    pub fn set_pane_tab(&mut self, tabs: &mut TabSet, pane: usize, id: u64, thumbs_y: f32) -> Option<Discarded> {
        if !self.is_split() || pane > 1 || tabs.index_of(id).is_none() {
            return None;
        }
        let mut want = [self.panes[0].tab_id, self.panes[1].tab_id];
        let old = want[pane];
        if old == id {
            self.focus(tabs, pane, thumbs_y);
            return None;
        }
        if want[1 - pane] == id {
            want.swap(0, 1);
            self.arrange(tabs, self.layout, want, pane, thumbs_y);
            return None;
        }
        want[pane] = id;
        self.arrange(tabs, self.layout, want, pane, thumbs_y);
        let drop_old = tabs
            .get(old)
            .is_some_and(|t| t.is_empty() || t.clone_of.is_some());
        if drop_old && tabs.len() > 1 {
            if let Some(idx) = tabs.index_of(old) {
                return tabs.close(idx);
            }
        }
        None
    }

    /// Closes `pane` (not its document): the other pane takes the whole workspace.
    pub fn close_pane(&mut self, tabs: &mut TabSet, pane: usize, thumbs_y: f32) -> Option<Discarded> {
        if !self.is_split() || pane > 1 {
            return None;
        }
        let (keep, gone) = (self.panes[1 - pane].tab_id, self.panes[pane].tab_id);
        self.arrange(tabs, SplitLayout::Single, [keep, 0], 0, thumbs_y);
        // Empty slots or temporary duplicate split views have no reason to linger in the tab bar.
        let index = tabs
            .index_of(gone)
            .filter(|_| tabs.len() > 1 && tabs.get(gone).is_some_and(|t| t.is_empty() || t.clone_of.is_some()))?;
        tabs.close(index)
    }

    /// Exchanges the two panes; the focus follows its tab to the other side.
    pub fn swap(&mut self, tabs: &mut TabSet, thumbs_y: f32) -> bool {
        if !self.is_split() {
            return false;
        }
        let want = [self.panes[1].tab_id, self.panes[0].tab_id];
        // The viewports stay where they are: only the tabs change side.
        self.arrange(tabs, self.layout, want, 1 - self.focused, thumbs_y);
        true
    }

    /// Gives the focus to `pane`; true when it moved.
    pub fn focus(&mut self, tabs: &mut TabSet, pane: usize, thumbs_y: f32) -> bool {
        if !self.is_split() || pane > 1 || pane == self.focused {
            return false;
        }
        let want = [self.panes[0].tab_id, self.panes[1].tab_id];
        self.arrange(tabs, self.layout, want, pane, thumbs_y);
        true
    }

    /// The tab at `index` was picked in the tab bar: it goes to the focused pane. A tab that
    /// the other pane is already showing is not shown twice: the focus moves to it instead.
    pub fn select_tab(&mut self, tabs: &mut TabSet, index: usize, thumbs_y: f32) -> bool {
        let Some(id) = tabs.iter().nth(index).map(|t| t.id) else {
            return false;
        };
        if !self.is_split() {
            let changed = tabs.activate(index, thumbs_y);
            self.panes[0].tab_id = tabs.active().id;
            return changed;
        }
        match self.pane_of(id) {
            Some(pane) => self.focus(tabs, pane, thumbs_y),
            None => {
                let mut want = [self.panes[0].tab_id, self.panes[1].tab_id];
                want[self.focused] = id;
                self.arrange(tabs, self.layout, want, self.focused, thumbs_y);
                true
            }
        }
    }

    /// Moves to the next (`step` 1) or previous (`step` -1) tab of the bar, wrapping around.
    pub fn cycle(&mut self, tabs: &mut TabSet, step: i32, thumbs_y: f32) -> bool {
        if !self.is_split() {
            let changed = tabs.cycle(step, thumbs_y);
            self.panes[0].tab_id = tabs.active().id;
            return changed;
        }
        let n = tabs.len() as i32;
        let next = (tabs.active_index() as i32 + step).rem_euclid(n) as usize;
        self.select_tab(tabs, next, thumbs_y)
    }

    /// Closes the tab at `index`. A pane that was showing it takes another open tab that is
    /// not on screen; when there is none the split collapses to the tab that is left.
    pub fn close_tab(&mut self, tabs: &mut TabSet, index: usize, thumbs_y: f32) -> Option<Discarded> {
        let id = tabs.iter().nth(index).map(|t| t.id)?;
        if !self.is_split() {
            let garbage = tabs.close(index);
            self.panes[0].tab_id = tabs.active().id;
            return garbage;
        }
        if let Some(pane) = self.pane_of(id) {
            let keep = self.panes[1 - pane].tab_id;
            match companion(tabs, &[id, keep]) {
                Some(next) => {
                    let mut want = [self.panes[0].tab_id, self.panes[1].tab_id];
                    want[pane] = next;
                    self.arrange(tabs, self.layout, want, self.focused, thumbs_y);
                }
                None => self.arrange(tabs, SplitLayout::Single, [keep, 0], 0, thumbs_y),
            }
        }
        // By now the tab is neither shown nor active: closing it moves nothing else.
        let index = tabs.index_of(id)?;
        tabs.close(index)
    }

    /// Drops the tab `id` on `zone`: the workspace splits that way (if it was not already) and
    /// the tab takes the pane of the zone, with the focus.
    pub fn snap_to(&mut self, tabs: &mut TabSet, id: u64, zone: SnapZone, thumbs_y: f32) -> bool {
        if tabs.index_of(id).is_none() {
            return false;
        }
        let target = zone.pane();
        let mut want = [self.panes[0].tab_id, self.panes[1].tab_id];
        if !self.is_split() {
            let shown = self.panes[0].tab_id;
            let other = if shown != id { shown } else { companion(tabs, &[id]).unwrap_or_else(|| tabs.add_empty()) };
            want[target] = id;
            want[1 - target] = other;
        } else {
            match self.pane_of(id) {
                Some(pane) if pane == target => {}
                Some(_) => want.swap(0, 1),
                None => want[target] = id,
            }
        }
        self.arrange(tabs, zone.layout(), want, target, thumbs_y);
        true
    }

    /// Pane that should take the next document opened: the one waiting with an empty slot
    /// while the focused pane already holds a document.
    pub fn open_target(&self, tabs: &TabSet) -> Option<usize> {
        if !self.is_split() {
            return None;
        }
        let blank = |p: usize| tabs.get(self.panes[p].tab_id).is_some_and(|t| t.is_blank());
        let other = 1 - self.focused;
        (blank(other) && !blank(self.focused)).then_some(other)
    }

    /// Brings the panes back in line with a `TabSet` that was changed directly (a document
    /// opened, a new tab, a tab activated or closed without going through this module): the
    /// focused pane shows the active tab, no pane shows a tab that is gone, and no tab is in
    /// both panes.
    pub fn reconcile(&mut self, tabs: &mut TabSet, thumbs_y: f32) {
        let active = tabs.active().id;
        if !self.is_split() {
            self.panes[0].tab_id = active;
            self.focused = 0;
            return;
        }
        let mut want = [self.panes[0].tab_id, self.panes[1].tab_id];
        let mut focused = self.focused;
        match self.pane_of(active) {
            Some(pane) if pane != focused => {
                // The tab set parked the tab that had the focus, but it is still on screen.
                if let Some(t) = tabs.get_mut(want[focused]) {
                    t.resume();
                    t.thumb_follow = None;
                }
                focused = pane;
            }
            Some(_) => {}
            None => want[focused] = active,
        }
        let other = 1 - focused;
        if tabs.index_of(want[other]).is_none() {
            match companion(tabs, &[active]) {
                Some(next) => want[other] = next,
                None => {
                    self.arrange(tabs, SplitLayout::Single, [active, 0], 0, thumbs_y);
                    return;
                }
            }
        }
        if want != [self.panes[0].tab_id, self.panes[1].tab_id] || focused != self.focused {
            self.arrange(tabs, self.layout, want, focused, thumbs_y);
        }
    }

    // ---- drag to snap

    /// A tab of the bar was pressed: it may be on its way to a snap zone.
    pub fn snap_begin(&mut self, tab_id: u64) {
        self.snap = Some(SnapDrag { tab_id, armed: false, zone: None });
    }

    /// The pointer moved to the window point (x, y), having travelled (dx, dy) since the press.
    /// True when what the overlay shows changed.
    pub fn snap_move(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> bool {
        let [ax, ay, aw, ah] = self.area;
        let Some(drag) = &mut self.snap else {
            return false;
        };
        let before = *drag;
        if !drag.armed && dx.hypot(dy) >= SNAP_ARM {
            drag.armed = true;
        }
        drag.zone = if drag.armed { zone_at(x - ax, y - ay, aw, ah) } else { None };
        *drag != before
    }

    /// The tab was released: the tab and the zone to snap it to, when the drag ended on one.
    pub fn snap_end(&mut self, cancelled: bool) -> Option<(u64, SnapZone)> {
        let drag = self.snap.take()?;
        if cancelled || !drag.armed {
            return None;
        }
        drag.zone.map(|zone| (drag.tab_id, zone))
    }

    /// Zones to draw while a tab is dragged, with the hovered one; `None` when no drag is on.
    pub fn snap_overlay(&self) -> Option<Option<SnapZone>> {
        self.snap.filter(|d| d.armed).map(|d| d.zone)
    }

    // ---- synchronised scrolling

    /// Compares where the two panes are (`now`) with where they were at the previous call and
    /// works out whether one of them was scrolled: returns the pane that has to follow and by
    /// how much. `settled[p]` says that pane `p` has no scroll request of ours still pending.
    ///
    /// A pane this module moved to follow the other never drives in turn, a change of tab or of
    /// zoom is not a scroll, and with both panes moving the focused one leads: one gesture is
    /// passed on exactly once and cannot bounce back.
    pub fn sync_step(&mut self, now: [ScrollMark; 2], settled: [bool; 2]) -> Option<(usize, f32, f32)> {
        if !self.is_split() {
            self.echo = None;
            return None;
        }
        let mut delta: [Option<(f32, f32)>; 2] = [None, None];
        for p in 0..2 {
            if let Some(prev) = self.panes[p].mark.replace(now[p]) {
                if prev.tab_id == now[p].tab_id && prev.layout == now[p].layout {
                    let d = (now[p].x - prev.x, now[p].y - prev.y);
                    if d.0.abs() > SCROLL_EPS || d.1.abs() > SCROLL_EPS {
                        delta[p] = Some(d);
                    }
                }
            }
        }
        if let Some(p) = self.echo {
            delta[p] = None;
            if settled[p] {
                self.echo = None;
            }
        }
        if !self.sync_scroll {
            return None;
        }
        let driver = if delta[self.focused].is_some() { self.focused } else { 1 - self.focused };
        let (dx, dy) = delta[driver]?;
        Some((1 - driver, dx, dy))
    }

    /// Pane `pane` was scrolled to (x, y) to follow the other: that movement is ours.
    pub fn sync_applied(&mut self, pane: usize, x: f32, y: f32) {
        if let Some(mark) = self.panes.get_mut(pane).and_then(|slot| slot.mark.as_mut()) {
            mark.x = x;
            mark.y = y;
        }
        self.echo = Some(pane);
    }

    /// Turns synchronised scrolling on or off.
    pub fn toggle_sync(&mut self) -> bool {
        self.sync_scroll = !self.sync_scroll;
        self.echo = None;
        self.sync_scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DocState, Engine, JobKey, Msg};
    use crate::tab::{DocTab, Opening, Pane};
    use crate::tests::tiny_pdf_file;
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    const W: f32 = 1206.0;
    const H: f32 = 760.0;

    fn pane(vw: f32, vh: f32) -> Pane {
        Pane { vw, vh, dpr: 1.0, now: 0.0, sidebar: false, thumbs_y: 0.0, thumbs_h: vh }
    }

    /// The geometry the viewer would hand to the tab in pane `p`.
    fn pane_at(split: &SplitView, p: usize) -> Pane {
        pane(split.panes[p].vw, split.panes[p].vh)
    }

    fn load(tabs: &mut TabSet, name: &str, pages: usize, focus: bool) -> u64 {
        let path = tiny_pdf_file(name, pages);
        let index = match tabs.open(&path, focus, 0.0) {
            Opening::Existing(index) => index,
            Opening::Load { index, generation } => {
                let doc = DocState::open(&path, generation).map(Arc::new);
                tabs.finish_open(generation, doc, &pane(W, H)).expect("the tab is waiting");
                index
            }
        };
        tabs.iter().nth(index).unwrap().id
    }

    /// A tab set with `names.len()` documents, the last one active, and a single pane on it.
    fn setup(names: &[&str]) -> (TabSet, SplitView, Vec<u64>) {
        let mut tabs = TabSet::new();
        let ids: Vec<u64> = names.iter().map(|name| load(&mut tabs, name, 6, true)).collect();
        let mut split = SplitView::new(tabs.active().id, W, H);
        split.set_area([197.0, 85.0, W, H]);
        split.reconcile(&mut tabs, 0.0);
        (tabs, split, ids)
    }

    fn check(split: &SplitView, tabs: &TabSet) {
        assert_eq!(split.panes[split.focused].tab_id, tabs.active().id, "the focused pane shows the active tab");
        for id in split.shown() {
            assert!(tabs.index_of(id).is_some(), "a pane shows a tab that is open");
        }
        if split.is_split() {
            assert_ne!(split.panes[0].tab_id, split.panes[1].tab_id, "no tab is in both panes");
            assert_eq!(split.visible(), 2);
        } else {
            assert_eq!((split.visible(), split.focused, split.panes[1].tab_id), (1, 0, 0));
        }
        assert!((RATIO_MIN..=RATIO_MAX).contains(&split.ratio));
    }

    fn tab(tabs: &TabSet, id: u64) -> &DocTab {
        tabs.get(id).expect("tab is open")
    }

    /// Picks the tab `id` in the tab bar.
    fn pick(split: &mut SplitView, tabs: &mut TabSet, id: u64, thumbs_y: f32) -> bool {
        let index = tabs.index_of(id).expect("tab is open");
        split.select_tab(tabs, index, thumbs_y)
    }

    /// Closes the tab `id`.
    fn close(split: &mut SplitView, tabs: &mut TabSet, id: u64) -> bool {
        let index = tabs.index_of(id).expect("tab is open");
        split.close_tab(tabs, index, 0.0).is_some()
    }

    #[test]
    fn a_new_view_is_a_single_pane() {
        let (tabs, split, ids) = setup(&["split-new-a"]);
        assert_eq!(split.layout, SplitLayout::Single);
        assert!(!split.is_split());
        assert_eq!((split.ratio, split.focused, split.sync_scroll), (0.5, 0, false));
        assert_eq!(split.shown(), vec![ids[0]]);
        assert_eq!(split.pane_of(ids[0]), Some(0));
        assert_eq!(split.frames().panes[0], [0.0, 0.0, W, H]);
        check(&split, &tabs);
    }

    #[test]
    fn entering_a_split_shows_the_active_tab_and_the_most_recent_other() {
        let (mut tabs, mut split, ids) = setup(&["split-enter-a", "split-enter-b", "split-enter-c"]);
        // Visit order: a, b, c (active). The most recent other tab is b.
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(split.layout, SplitLayout::Vertical);
        assert_eq!(split.shown(), vec![ids[2], ids[1]]);
        assert_eq!(split.focused, 0, "the tab that was on screen keeps the focus");
        assert_eq!(tabs.len(), 3, "no tab was added");
        check(&split, &tabs);
        // The tab joining the screen is asked to go back to where it was and to fit its pane.
        let b = tab(&tabs, ids[1]);
        assert_eq!(b.pending, Some((b.sx, b.sy, false)));
        assert!(b.refit);
        assert!(tab(&tabs, ids[2]).refit, "the tab already on screen fits a narrower pane");
        // Each viewport is about half the workspace, less the header strip.
        assert!((split.panes[0].vw - 600.0).abs() < 1.0 && (split.panes[1].vw - 600.0).abs() < 1.0);
        assert_eq!(split.panes[0].vh, H - PANE_HEADER_H);

        // Tabs that were never visited: the one right after the active tab is taken.
        let mut tabs = TabSet::new();
        let first = load(&mut tabs, "split-enter-d", 2, true);
        let second = load(&mut tabs, "split-enter-e", 2, false);
        let _third = load(&mut tabs, "split-enter-f", 2, false);
        let mut split = SplitView::new(first, W, H);
        split.enter(&mut tabs, SplitLayout::Horizontal, 0.0);
        assert_eq!(split.shown(), vec![first, second]);
        check(&split, &tabs);
    }

    #[test]
    fn splitting_a_single_tab_opens_an_empty_slot_that_the_next_document_fills() {
        let (mut tabs, mut split, ids) = setup(&["split-slot-a"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(tabs.len(), 2);
        let slot = split.panes[1].tab_id;
        assert!(tab(&tabs, slot).is_empty(), "the second pane waits with an empty slot");
        assert_eq!((split.panes[0].tab_id, split.focused), (ids[0], 0));
        check(&split, &tabs);
        // The next document is meant for the waiting pane, not for the one already in use.
        assert_eq!(split.open_target(&tabs), Some(1));
        assert!(split.focus(&mut tabs, 1, 0.0));
        let b = load(&mut tabs, "split-slot-b", 3, true);
        split.reconcile(&mut tabs, 0.0);
        assert_eq!(b, slot, "the document took the empty slot");
        assert_eq!((tabs.len(), split.shown()), (2, vec![ids[0], b]));
        assert_eq!(split.open_target(&tabs), None);
        check(&split, &tabs);

        // Two empty slots can be put side by side too, and leaving the split drops the spare.
        let mut tabs = TabSet::new();
        let mut split = SplitView::new(tabs.active().id, W, H);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(tabs.len(), 2);
        check(&split, &tabs);
        assert_eq!(split.open_target(&tabs), None, "both panes are waiting: the focused one is as good");
        assert!(split.exit(&mut tabs, 0.0).is_some());
        assert_eq!(tabs.len(), 1);
        check(&split, &tabs);
    }

    #[test]
    fn leaving_a_split_keeps_the_focused_tab_and_parks_the_other() {
        let (mut tabs, mut split, ids) = setup(&["split-exit-a", "split-exit-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(split.shown(), vec![ids[1], ids[0]]);
        split.focus(&mut tabs, 1, 0.0);
        tabs.get_mut(ids[1]).unwrap().dragging = true;
        assert!(split.exit(&mut tabs, 0.0).is_none(), "nothing is closed");
        assert_eq!((split.layout, split.shown()), (SplitLayout::Single, vec![ids[0]]));
        assert_eq!(tabs.len(), 2, "the other document stays open in the tab bar");
        assert!(!tab(&tabs, ids[1]).dragging && tab(&tabs, ids[1]).pending.is_none(), "it is parked");
        assert!(tab(&tabs, ids[0]).refit, "the tab left on screen fits the whole workspace again");
        assert_eq!(split.panes[0].vw, W);
        assert_eq!(split.panes[0].vh, H);
        check(&split, &tabs);
        // Leaving a view that is not split does nothing.
        assert!(split.exit(&mut tabs, 0.0).is_none());
        assert!(!split.swap(&mut tabs, 0.0) && !split.focus(&mut tabs, 1, 0.0));
        check(&split, &tabs);
    }

    #[test]
    fn toggling_enters_reorients_and_leaves() {
        let (mut tabs, mut split, ids) = setup(&["split-toggle-a", "split-toggle-b"]);
        split.toggle(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(split.layout, SplitLayout::Vertical);
        let shown = split.shown();
        // The other orientation keeps the same tabs in the same panes and refits them.
        for id in &ids {
            tabs.get_mut(*id).unwrap().refit = false;
        }
        split.toggle(&mut tabs, SplitLayout::Horizontal, 0.0);
        assert_eq!((split.layout, split.shown()), (SplitLayout::Horizontal, shown.clone()));
        assert!(ids.iter().all(|id| tab(&tabs, *id).refit));
        assert_eq!(split.panes[0].vw, W);
        assert!((split.panes[0].vh - (377.0 - PANE_HEADER_H)).abs() < 1.0);
        check(&split, &tabs);
        // The same layout again leaves the split.
        split.toggle(&mut tabs, SplitLayout::Horizontal, 0.0);
        assert_eq!((split.layout, split.shown()), (SplitLayout::Single, vec![shown[0]]));
        check(&split, &tabs);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        split.enter(&mut tabs, SplitLayout::Single, 0.0);
        assert_eq!(split.layout, SplitLayout::Single);
        check(&split, &tabs);
    }

    #[test]
    fn swapping_exchanges_the_tabs_and_the_focus_follows() {
        let (mut tabs, mut split, ids) = setup(&["split-swap-a", "split-swap-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        split.set_ratio(0.7);
        let bridges = [Arc::as_ptr(&split.panes[0].bridge), Arc::as_ptr(&split.panes[1].bridge)];
        let sizes = [split.panes[0].vw, split.panes[1].vw];
        assert_eq!((split.shown(), split.focused), (vec![ids[1], ids[0]], 0));
        for id in &ids {
            let t = tabs.get_mut(*id).unwrap();
            t.refit = false;
            t.pending = None;
        }
        assert!(split.swap(&mut tabs, 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[0], ids[1]], 1));
        assert_eq!(tabs.active().id, ids[1], "the same document is still the active one");
        // Viewports and their scroll bridges did not move: only the tabs changed side.
        assert_eq!([Arc::as_ptr(&split.panes[0].bridge), Arc::as_ptr(&split.panes[1].bridge)], bridges);
        assert_eq!([split.panes[0].vw, split.panes[1].vw], sizes);
        assert_eq!(split.ratio, 0.7);
        for id in &ids {
            let t = tab(&tabs, *id);
            assert!(t.refit, "each tab fits the pane it moved to");
            assert_eq!(t.pending, Some((t.sx, t.sy, false)), "and scrolls its new viewport to where it was");
        }
        check(&split, &tabs);
        assert!(split.swap(&mut tabs, 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[1], ids[0]], 0));
        check(&split, &tabs);
    }

    #[test]
    fn the_ratio_is_clamped_and_can_be_reset() {
        let (mut tabs, mut split, _) = setup(&["split-ratio-a", "split-ratio-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert!(split.set_ratio(0.05));
        assert_eq!(split.ratio, RATIO_MIN);
        assert!(split.set_ratio(3.0));
        assert_eq!(split.ratio, RATIO_MAX);
        assert!(!split.set_ratio(0.95), "already against the limit");
        assert!(split.set_ratio(f32::NAN));
        assert_eq!(split.ratio, 0.5);
        assert!(split.set_ratio(0.3));
        // The viewports follow the ratio.
        let f = split.frames();
        assert_eq!(f.panes[0][2] + f.divider[2] + f.panes[1][2], W);
        assert_eq!(f.panes[0][2], (0.3f32 * (W - DIVIDER)).round());
        assert_eq!(f.panes[1][0], f.panes[0][2] + DIVIDER);
        assert_eq!((split.panes[0].vw, split.panes[1].vw), (f.panes[0][2], f.panes[1][2]));
        assert!(split.reset_ratio());
        assert_eq!(split.ratio, 0.5);
        assert!(!split.reset_ratio());
    }

    #[test]
    fn dragging_the_divider_resizes_both_panes() {
        let (mut tabs, mut split, _) = setup(&["split-drag-a", "split-drag-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert!(!split.resize_move(50.0, 0.0), "nothing moves before the divider is grabbed");
        split.resize_begin();
        assert!(split.resizing());
        assert!(split.resize_move(120.0, 400.0));
        assert!((split.ratio - (0.5 + 120.0 / (W - DIVIDER))).abs() < 1e-5, "only the travel across the divider counts");
        // Travel is measured from the press, so the ratio does not run away.
        assert!(!split.resize_move(120.0, 0.0));
        assert!(split.resize_move(5000.0, 0.0));
        assert_eq!(split.ratio, RATIO_MAX);
        assert!(split.resize_move(-5000.0, 0.0));
        assert_eq!(split.ratio, RATIO_MIN);
        assert!(!split.resize_end(false));
        assert!(!split.resizing());
        assert_eq!(split.ratio, RATIO_MIN);
        // A cancelled drag puts the panes back.
        split.resize_begin();
        split.resize_move(300.0, 0.0);
        assert!(split.resize_end(true));
        assert_eq!(split.ratio, RATIO_MIN);
        // Stacked panes follow the vertical travel.
        split.reset_ratio();
        split.enter(&mut tabs, SplitLayout::Horizontal, 0.0);
        split.resize_begin();
        assert!(split.resize_move(900.0, -75.4));
        assert!((split.ratio - (0.5 - 75.4 / (H - DIVIDER))).abs() < 1e-5);
        let f = split.frames();
        assert_eq!(f.panes[0][3] + f.divider[3] + f.panes[1][3], H);
        assert_eq!(f.divider, [0.0, f.panes[0][3], W, DIVIDER]);
    }

    #[test]
    fn a_resized_viewport_reports_the_change_once() {
        let (_, mut split, _) = setup(&["split-resized-a"]);
        assert!(split.pane_resized(0, 800.0, 600.0));
        assert!(!split.pane_resized(0, 800.1, 600.0), "sub-pixel jitter is not a resize");
        assert_eq!((split.panes[0].vw, split.panes[0].vh), (800.0, 600.0));
        assert!(split.pane_resized(1, 10.0, 10.0));
        assert_eq!((split.panes[1].vw, split.panes[1].vh), (50.0, 50.0), "a viewport never collapses to nothing");
        assert!(!split.pane_resized(2, 1.0, 1.0));
        assert!(split.set_area([0.0, 0.0, 900.0, 500.0]));
        assert!(!split.set_area([0.1, 0.0, 900.0, 500.0]));
    }

    #[test]
    fn focusing_a_pane_makes_its_tab_the_active_one() {
        let (mut tabs, mut split, ids) = setup(&["split-focus-a", "split-focus-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        tabs.get_mut(ids[1]).unwrap().pending = None;
        tabs.get_mut(ids[0]).unwrap().thumbs_y = 77.0;
        assert!(split.focus(&mut tabs, 1, 345.0));
        assert_eq!((split.focused, tabs.active().id), (1, ids[0]));
        // The thumbnail rail is remembered for the tab that had it and restored for the other.
        assert_eq!(tab(&tabs, ids[1]).thumbs_y, 345.0);
        assert_eq!(tab(&tabs, ids[0]).thumb_follow, Some(77.0));
        // Nothing was parked or reseated: both tabs are where they were.
        assert!(tab(&tabs, ids[1]).pending.is_none());
        assert!(!split.focus(&mut tabs, 1, 0.0), "already focused");
        assert!(!split.focus(&mut tabs, 5, 0.0), "there is no such pane");
        check(&split, &tabs);
        assert!(split.focus(&mut tabs, 0, 0.0));
        assert_eq!(tabs.active().id, ids[1]);
        check(&split, &tabs);
    }

    #[test]
    fn a_tab_picked_in_the_bar_goes_to_the_focused_pane_and_is_never_shown_twice() {
        let (mut tabs, mut split, ids) = setup(&["split-pick-a", "split-pick-b", "split-pick-c", "split-pick-d"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(split.shown(), vec![ids[3], ids[2]]);
        // A tab that is not on screen replaces the one in the focused pane.
        tabs.get_mut(ids[3]).unwrap().dragging = true;
        assert!(pick(&mut split, &mut tabs, ids[0], 12.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[0], ids[2]], 0));
        assert!(!tab(&tabs, ids[3]).dragging, "the tab that left the screen is parked");
        assert_eq!(tab(&tabs, ids[3]).thumbs_y, 12.0);
        let a = tab(&tabs, ids[0]);
        assert!(a.refit && a.pending == Some((a.sx, a.sy, false)));
        check(&split, &tabs);
        // The tab already in the other pane: the focus moves there, nothing is duplicated.
        assert!(pick(&mut split, &mut tabs, ids[2], 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[0], ids[2]], 1));
        check(&split, &tabs);
        // The tab of the focused pane itself: nothing to do.
        assert!(!pick(&mut split, &mut tabs, ids[2], 0.0));
        assert!(!split.select_tab(&mut tabs, 99, 0.0), "there is no such tab");
        // Now the focus is on pane 1: that is where the next pick lands.
        assert!(pick(&mut split, &mut tabs, ids[1], 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[0], ids[1]], 1));
        check(&split, &tabs);

        // Cycling walks the whole tab bar, focusing a pane instead of duplicating its tab.
        let mut seen = Vec::new();
        for _ in 0..tabs.len() {
            split.cycle(&mut tabs, 1, 0.0);
            check(&split, &tabs);
            seen.push(tabs.active().id);
        }
        let all: HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(seen.iter().copied().collect::<HashSet<u64>>(), all, "every tab got its turn");
        split.cycle(&mut tabs, -1, 0.0);
        check(&split, &tabs);

        // In a single pane picking a tab is plain tab switching.
        split.exit(&mut tabs, 0.0);
        let other = ids.iter().copied().find(|id| *id != tabs.active().id).unwrap();
        assert!(pick(&mut split, &mut tabs, other, 0.0));
        assert_eq!(split.shown(), vec![other]);
        check(&split, &tabs);
    }

    #[test]
    fn closing_the_tab_of_a_pane_falls_back_to_a_tab_that_is_not_on_screen() {
        let (mut tabs, mut split, ids) = setup(&["split-close-a", "split-close-b", "split-close-c", "split-close-d"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!((split.shown(), split.focused), (vec![ids[3], ids[2]], 0));

        // Pane 0 (focused): the most recent tab that is not on screen takes its place.
        assert!(close(&mut split, &mut tabs, ids[3]));
        assert_eq!((split.shown(), split.focused), (vec![ids[1], ids[2]], 0));
        assert_eq!(tabs.len(), 3);
        assert!(tabs.index_of(ids[3]).is_none());
        let b = tab(&tabs, ids[1]);
        assert!(b.refit && b.pending == Some((b.sx, b.sy, false)), "the fallback restores its view in the pane");
        check(&split, &tabs);

        // Pane 1 (not focused): same, and the focus stays where it was.
        assert!(close(&mut split, &mut tabs, ids[2]));
        assert_eq!((split.shown(), split.focused), (vec![ids[1], ids[0]], 0));
        assert_eq!(tabs.active().id, ids[1]);
        check(&split, &tabs);

        // No tab is left off screen: closing the one in pane 1 collapses to a single pane.
        assert!(close(&mut split, &mut tabs, ids[0]));
        assert_eq!((split.layout, split.shown()), (SplitLayout::Single, vec![ids[1]]));
        assert_eq!(tabs.len(), 1);
        assert!(tab(&tabs, ids[1]).refit, "the tab that is left takes the whole workspace");
        check(&split, &tabs);
    }

    #[test]
    fn closing_the_focused_tab_with_nothing_else_open_collapses_onto_the_other_pane() {
        let (mut tabs, mut split, ids) = setup(&["split-collapse-a", "split-collapse-b"]);
        split.enter(&mut tabs, SplitLayout::Horizontal, 0.0);
        assert_eq!((split.shown(), split.focused), (vec![ids[1], ids[0]], 0));
        assert!(close(&mut split, &mut tabs, ids[1]));
        assert_eq!((split.layout, split.shown(), split.focused), (SplitLayout::Single, vec![ids[0]], 0));
        assert_eq!((tabs.len(), tabs.active().id), (1, ids[0]));
        check(&split, &tabs);
        // And the very last tab: the tab set leaves its empty start slot, shown in the pane.
        assert!(split.close_tab(&mut tabs, 0, 0.0).is_some());
        assert!(tabs.active().is_empty());
        check(&split, &tabs);
        assert!(split.close_tab(&mut tabs, 9, 0.0).is_none(), "there is no such tab");
    }

    #[test]
    fn closing_a_tab_that_is_not_on_screen_leaves_the_panes_alone() {
        let (mut tabs, mut split, ids) = setup(&["split-bg-a", "split-bg-b", "split-bg-c"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        let shown = split.shown();
        assert_eq!(shown, vec![ids[2], ids[1]]);
        for id in &shown {
            let t = tabs.get_mut(*id).unwrap();
            t.refit = false;
            t.pending = None;
        }
        assert!(split.close_tab(&mut tabs, 0, 0.0).is_some());
        assert_eq!((split.shown(), tabs.len()), (shown.clone(), 2));
        assert!(shown.iter().all(|id| !tab(&tabs, *id).refit && tab(&tabs, *id).pending.is_none()));
        check(&split, &tabs);
    }

    #[test]
    fn closing_a_pane_keeps_its_document_open() {
        let (mut tabs, mut split, ids) = setup(&["split-pane-a", "split-pane-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        // Closing the focused pane: the other one takes over, focus included.
        assert!(split.close_pane(&mut tabs, 0, 0.0).is_none());
        assert_eq!((split.layout, split.shown()), (SplitLayout::Single, vec![ids[0]]));
        assert_eq!((tabs.len(), tabs.active().id), (2, ids[0]));
        check(&split, &tabs);
        assert!(split.close_pane(&mut tabs, 0, 0.0).is_none(), "a single pane cannot be closed");
    }

    #[test]
    fn the_panes_follow_a_tab_set_changed_behind_their_back() {
        let (mut tabs, mut split, ids) = setup(&["split-rec-a", "split-rec-b", "split-rec-c"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!(split.shown(), vec![ids[2], ids[1]]);
        // A document opened with the focus lands in the focused pane.
        let d = load(&mut tabs, "split-rec-d", 2, true);
        split.reconcile(&mut tabs, 0.0);
        assert_eq!((split.shown(), split.focused), (vec![d, ids[1]], 0));
        check(&split, &tabs);
        // Opening the document of the other pane again only moves the focus there.
        assert_eq!(load(&mut tabs, "split-rec-b", 6, true), ids[1]);
        split.reconcile(&mut tabs, 0.0);
        assert_eq!((split.shown(), split.focused), (vec![d, ids[1]], 1));
        let left = tab(&tabs, d);
        assert_eq!(left.pending, Some((left.sx, left.sy, false)), "the tab still on screen is not left parked");
        check(&split, &tabs);
        // A tab closed directly: its pane takes another one.
        let index = tabs.index_of(d).unwrap();
        tabs.close(index);
        split.reconcile(&mut tabs, 0.0);
        assert_eq!(split.focused, 1);
        assert!(split.shown().contains(&ids[1]) && !split.shown().contains(&d));
        check(&split, &tabs);
        // Everything but one tab closed directly: the split collapses.
        while tabs.len() > 1 {
            let index = (0..tabs.len()).find(|i| *i != tabs.active_index()).unwrap();
            tabs.close(index);
        }
        split.reconcile(&mut tabs, 0.0);
        assert_eq!(split.layout, SplitLayout::Single);
        check(&split, &tabs);
        // A new empty tab in a single pane is simply shown.
        tabs.new_tab(0.0);
        split.reconcile(&mut tabs, 0.0);
        check(&split, &tabs);
    }

    #[test]
    fn snap_zones_cover_the_workspace_like_snap_layouts() {
        assert_eq!(zone_at(100.0, 300.0, 1000.0, 600.0), Some(SnapZone::Left));
        assert_eq!(zone_at(900.0, 300.0, 1000.0, 600.0), Some(SnapZone::Right));
        assert_eq!(zone_at(499.0, 300.0, 1000.0, 600.0), Some(SnapZone::Left));
        assert_eq!(zone_at(501.0, 300.0, 1000.0, 600.0), Some(SnapZone::Right));
        assert_eq!(zone_at(500.0, 40.0, 1000.0, 600.0), Some(SnapZone::Top));
        assert_eq!(zone_at(500.0, 560.0, 1000.0, 600.0), Some(SnapZone::Bottom));
        // The corners belong to the halves, not to the stacking bands.
        assert_eq!(zone_at(50.0, 10.0, 1000.0, 600.0), Some(SnapZone::Left));
        assert_eq!(zone_at(950.0, 590.0, 1000.0, 600.0), Some(SnapZone::Right));
        for (x, y) in [(-1.0, 10.0), (10.0, -1.0), (1001.0, 10.0), (10.0, 601.0)] {
            assert_eq!(zone_at(x, y, 1000.0, 600.0), None);
        }
        assert_eq!(zone_at(1.0, 1.0, 0.0, 0.0), None);

        assert_eq!(zone_frame(SnapZone::Left, 1006.0, 600.0), [0.0, 0.0, 500.0, 600.0]);
        assert_eq!(zone_frame(SnapZone::Right, 1006.0, 600.0), [506.0, 0.0, 500.0, 600.0]);
        assert_eq!(zone_frame(SnapZone::Top, 1000.0, 606.0), [0.0, 0.0, 1000.0, 300.0]);
        assert_eq!(zone_frame(SnapZone::Bottom, 1000.0, 606.0), [0.0, 306.0, 1000.0, 300.0]);
        assert_eq!((SnapZone::Left.pane(), SnapZone::Right.pane(), SnapZone::Top.pane(), SnapZone::Bottom.pane()), (0, 1, 0, 1));
        assert_eq!(SnapZone::Bottom.layout(), SplitLayout::Horizontal);
        assert_eq!([SnapZone::Left.label(), SnapZone::Right.label()], ["Sinistra", "Destra"]);
        assert_eq!(SplitLayout::Vertical.label(), "Affiancato");
    }

    #[test]
    fn dragging_a_tab_arms_the_overlay_and_drops_on_a_zone() {
        let (mut tabs, mut split, ids) = setup(&["split-snap-a", "split-snap-b", "split-snap-c"]);
        let [ax, ay, ..] = split.area;
        assert_eq!(split.snap_overlay(), None);
        // A press that barely moves is a click on the tab, not a drag.
        split.snap_begin(ids[0]);
        assert!(!split.snap_move(ax + 900.0, ay + 300.0, 2.0, 1.0));
        assert_eq!(split.snap_overlay(), None);
        assert_eq!(split.snap_end(false), None);
        assert!(split.snap.is_none());

        // A real drag: the zones appear, the hovered one follows the pointer.
        split.snap_begin(ids[0]);
        assert!(split.snap_move(ax + 300.0, ay - 20.0, 30.0, 10.0), "armed, still over the tab bar");
        assert_eq!(split.snap_overlay(), Some(None));
        assert!(split.snap_move(ax + 300.0, ay + 300.0, 30.0, 300.0));
        assert_eq!(split.snap_overlay(), Some(Some(SnapZone::Left)));
        assert!(!split.snap_move(ax + 310.0, ay + 305.0, 40.0, 305.0), "same zone: nothing to redraw");
        assert!(split.snap_move(ax + 900.0, ay + 300.0, 600.0, 300.0));
        assert_eq!(split.snap_overlay(), Some(Some(SnapZone::Right)));
        let (id, zone) = split.snap_end(false).expect("dropped on a zone");
        assert_eq!((id, zone), (ids[0], SnapZone::Right));
        assert_eq!(split.snap_overlay(), None);

        // The drop splits the workspace: the dragged tab on the right with the focus, the tab
        // that was on screen on the left.
        assert!(split.snap_to(&mut tabs, id, zone, 0.0));
        assert_eq!((split.layout, split.shown(), split.focused), (SplitLayout::Vertical, vec![ids[2], ids[0]], 1));
        assert_eq!(tabs.active().id, ids[0]);
        check(&split, &tabs);

        // A cancelled drag, or one released outside the workspace, changes nothing.
        split.snap_begin(ids[1]);
        split.snap_move(ax + 100.0, ay + 300.0, 100.0, 300.0);
        assert_eq!(split.snap_end(true), None);
        split.snap_begin(ids[1]);
        split.snap_move(ax + 100.0, ay - 40.0, 100.0, 0.0);
        assert_eq!(split.snap_end(false), None);
        assert_eq!(split.shown(), vec![ids[2], ids[0]]);
    }

    #[test]
    fn snapping_into_an_existing_split_moves_tabs_without_duplicating_them() {
        let (mut tabs, mut split, ids) = setup(&["split-snap2-a", "split-snap2-b", "split-snap2-c"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        assert_eq!((split.shown(), split.focused), (vec![ids[2], ids[1]], 0));
        // A tab that is not on screen replaces the one in the pane of the zone.
        assert!(split.snap_to(&mut tabs, ids[0], SnapZone::Right, 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[2], ids[0]], 1));
        check(&split, &tabs);
        // A tab shown on the other side changes side: the panes swap.
        assert!(split.snap_to(&mut tabs, ids[2], SnapZone::Right, 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[0], ids[2]], 1));
        check(&split, &tabs);
        // Dropped where it already is, it only takes the focus...
        assert!(split.snap_to(&mut tabs, ids[0], SnapZone::Left, 0.0));
        assert_eq!((split.shown(), split.focused), (vec![ids[0], ids[2]], 0));
        // ...and a zone of the other orientation re-orients the split.
        assert!(split.snap_to(&mut tabs, ids[0], SnapZone::Bottom, 0.0));
        assert_eq!((split.layout, split.shown(), split.focused), (SplitLayout::Horizontal, vec![ids[2], ids[0]], 1));
        check(&split, &tabs);
        assert!(!split.snap_to(&mut tabs, 987_654, SnapZone::Left, 0.0), "no such tab");

        // Snapping the only tab on screen: the other side takes the most recent other tab, or
        // an empty slot when there is none.
        split.exit(&mut tabs, 0.0);
        let shown = split.shown()[0];
        assert!(split.snap_to(&mut tabs, shown, SnapZone::Left, 0.0));
        assert_eq!((split.panes[0].tab_id, split.focused), (shown, 0));
        check(&split, &tabs);
        let (mut tabs, mut split, ids) = setup(&["split-snap2-d"]);
        assert!(split.snap_to(&mut tabs, ids[0], SnapZone::Right, 0.0));
        assert_eq!((tabs.len(), split.panes[1].tab_id, split.focused), (2, ids[0], 1));
        assert!(tab(&tabs, split.panes[0].tab_id).is_empty());
        check(&split, &tabs);
    }

    fn mark(tab_id: u64, y: f32) -> ScrollMark {
        ScrollMark { tab_id, layout: (1000, 600, 4000), x: 0.0, y }
    }

    #[test]
    fn synchronised_scrolling_passes_a_movement_on_exactly_once() {
        let (mut tabs, mut split, ids) = setup(&["split-sync-a", "split-sync-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        let (a, b) = (ids[1], ids[0]);
        let mut pos = [100.0f32, 40.0f32];
        let now = |pos: &[f32; 2]| [mark(a, pos[0]), mark(b, pos[1])];

        // Off: movements are observed (so turning it on later causes no jump) but not passed on.
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);
        pos[0] += 50.0;
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);
        assert!(split.toggle_sync());
        assert_eq!(split.sync_step(now(&pos), [true, true]), None, "nothing moved since the last look");

        // Pane 0 scrolls by 30: pane 1 has to follow by 30, once.
        pos[0] += 30.0;
        assert_eq!(split.sync_step(now(&pos), [true, true]), Some((1, 0.0, 30.0)));
        pos[1] += 30.0;
        split.sync_applied(1, 0.0, pos[1]);
        // The follower's own movement is ours: it is not sent back, in this poll or the next.
        let mut bounces = 0;
        for settled in [false, false, true, true, true] {
            if split.sync_step(now(&pos), [true, settled]).is_some() {
                bounces += 1;
            }
        }
        assert_eq!(bounces, 0, "no feedback");

        // Even when the view corrects the follower late (it could not scroll that far), the
        // correction is absorbed instead of travelling back.
        pos[0] += 10.0;
        assert_eq!(split.sync_step(now(&pos), [true, true]), Some((1, 0.0, 10.0)));
        pos[1] += 10.0;
        split.sync_applied(1, 0.0, pos[1]);
        pos[1] -= 4.0;
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);

        // Now the other pane is scrolled by hand: it drives, pane 0 follows.
        pos[1] -= 25.0;
        assert_eq!(split.sync_step(now(&pos), [true, true]), Some((0, 0.0, -25.0)));
        pos[0] -= 25.0;
        split.sync_applied(0, 0.0, pos[0]);
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);

        // A long run of wheel steps: every step is passed on once and the panes stay in step.
        let gap = pos[0] - pos[1];
        for i in 0..200 {
            pos[0] += 7.5;
            let (follower, _, dy) = split.sync_step(now(&pos), [true, i % 3 != 0]).expect("each step is passed on");
            assert_eq!(follower, 1);
            pos[1] += dy;
            split.sync_applied(1, 0.0, pos[1]);
        }
        assert!((pos[0] - pos[1] - gap).abs() < 1e-2);
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);

        // Both moved in the same poll: the focused pane leads.
        assert_eq!(split.sync_step(now(&pos), [true, true]), None);
        pos[0] += 5.0;
        pos[1] -= 9.0;
        assert_eq!(split.focused, 0);
        assert_eq!(split.sync_step(now(&pos), [true, true]), Some((1, 0.0, 5.0)));
    }

    #[test]
    fn a_zoom_or_a_change_of_tab_is_not_a_scroll() {
        let (mut tabs, mut split, ids) = setup(&["split-sync2-a", "split-sync2-b", "split-sync2-c"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        split.toggle_sync();
        let (a, b) = (split.panes[0].tab_id, split.panes[1].tab_id);
        assert_eq!(split.sync_step([mark(a, 200.0), mark(b, 200.0)], [true, true]), None);
        // Zooming pane 0 moves its content a lot, at another scale.
        let zoomed = ScrollMark { tab_id: a, layout: (2000, 1200, 8000), x: 0.0, y: 430.0 };
        assert_eq!(split.sync_step([zoomed, mark(b, 200.0)], [true, true]), None);
        // From there on scrolling at the new scale is passed on again.
        let scrolled = ScrollMark { y: 450.0, ..zoomed };
        assert_eq!(split.sync_step([scrolled, mark(b, 200.0)], [true, true]), Some((1, 0.0, 20.0)));
        split.sync_applied(1, 0.0, 220.0);
        // Another tab takes pane 0, at its own position.
        pick(&mut split, &mut tabs, ids[0], 0.0);
        assert_eq!(split.panes[0].tab_id, ids[0]);
        assert_eq!(split.sync_step([mark(ids[0], 0.0), mark(b, 220.0)], [true, true]), None);
        // Not split: nothing to synchronise.
        split.exit(&mut tabs, 0.0);
        assert_eq!(split.sync_step([mark(ids[0], 90.0), mark(0, 0.0)], [true, true]), None);
        assert!(!split.toggle_sync());
    }

    #[test]
    fn a_follower_stops_at_the_end_of_its_document() {
        assert_eq!(follow((0.0, 100.0), (0.0, 30.0), (0.0, 500.0)), Some((0.0, 130.0)));
        assert_eq!(follow((0.0, 490.0), (0.0, 30.0), (0.0, 500.0)), Some((0.0, 500.0)));
        assert_eq!(follow((0.0, 500.0), (0.0, 30.0), (0.0, 500.0)), None, "against the end: nothing to do");
        assert_eq!(follow((0.0, 0.0), (0.0, -30.0), (0.0, 500.0)), None);
        assert_eq!(follow((20.0, 10.0), (-50.0, -4.0), (300.0, 500.0)), Some((0.0, 6.0)));
        assert_eq!(follow((0.0, 0.0), (5.0, 5.0), (-10.0, -10.0)), None, "a document smaller than its pane");
    }

    #[test]
    fn synchronised_scrolling_moves_the_real_tabs_together() {
        let (mut tabs, mut split, ids) = setup(&["split-sync3-a", "split-sync3-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        split.toggle_sync();
        let (a, b) = (ids[1], ids[0]);
        let panes = [pane_at(&split, 0), pane_at(&split, 1)];
        for (p, id) in [a, b].into_iter().enumerate() {
            let t = tabs.get_mut(id).unwrap();
            t.apply_refit(&panes[p]);
            t.pending = None;
        }
        // One poll of the viewer, as far as synchronised scrolling goes.
        let step = |split: &mut SplitView, tabs: &mut TabSet| -> bool {
            let look = |tabs: &TabSet, id: u64| {
                let t = tabs.get(id).unwrap();
                (ScrollMark { tab_id: id, layout: (t.layout.scale_q, t.layout.w, t.layout.h), x: t.sx, y: t.sy }, t.pending.is_none() && t.expect.is_none())
            };
            let ((ma, sa), (mb, sb)) = (look(tabs, a), look(tabs, b));
            let Some((follower, dx, dy)) = split.sync_step([ma, mb], [sa, sb]) else {
                return false;
            };
            let id = split.panes[follower].tab_id;
            let t = tabs.get_mut(id).unwrap();
            let Some((x, y)) = follow((t.sx, t.sy), (dx, dy), t.max_scroll(&panes[follower])) else {
                return false;
            };
            t.scroll_to(&panes[follower], x, y, false);
            split.sync_applied(follower, t.sx, t.sy);
            // The view takes the request and confirms it.
            t.pending = None;
            true
        };
        assert!(!step(&mut split, &mut tabs));
        // The user scrolls pane 0 down by 300.
        tabs.get_mut(a).unwrap().sy += 300.0;
        assert!(step(&mut split, &mut tabs));
        assert_eq!(tab(&tabs, b).sy, 300.0);
        assert!(!step(&mut split, &mut tabs), "and that is the end of it");
        assert!(!step(&mut split, &mut tabs));
        assert_eq!((tab(&tabs, a).sy, tab(&tabs, b).sy), (300.0, 300.0));
        // Scrolling pane 1 back up drags pane 0 along.
        tabs.get_mut(b).unwrap().sy -= 120.0;
        assert!(step(&mut split, &mut tabs));
        assert_eq!((tab(&tabs, a).sy, tab(&tabs, b).sy), (180.0, 180.0));
        assert!(!step(&mut split, &mut tabs));
        // A follower already at the end of its document stays there, and nothing loops.
        split.toggle_sync();
        let end = tab(&tabs, b).max_scroll(&panes[1]).1;
        tabs.get_mut(b).unwrap().sy = end;
        assert!(!step(&mut split, &mut tabs), "not synchronised: each pane scrolls alone");
        assert_eq!(tab(&tabs, a).sy, 180.0);
        split.toggle_sync();
        tabs.get_mut(a).unwrap().sy += 50.0;
        for _ in 0..5 {
            assert!(!step(&mut split, &mut tabs));
        }
        assert_eq!((tab(&tabs, a).sy, tab(&tabs, b).sy), (230.0, end));
        // Coming back the other way it is free to move again.
        tabs.get_mut(a).unwrap().sy -= 60.0;
        assert!(step(&mut split, &mut tabs));
        assert_eq!((tab(&tabs, a).sy, tab(&tabs, b).sy), (170.0, end - 60.0));
        assert!(!step(&mut split, &mut tabs));
        // Zooming one pane leaves the other where it is.
        let before = tab(&tabs, b).sy;
        let t = tabs.get_mut(a).unwrap();
        t.fit = crate::tab::Fit::None;
        t.zoom_to(&panes[0], t.zoom * 2.0, None);
        t.pending = None;
        assert!(!step(&mut split, &mut tabs));
        assert_eq!(tab(&tabs, b).sy, before);
    }

    /// Collects what both panes want, the way `Viewer::refresh` does.
    fn collect_all(split: &SplitView, tabs: &mut TabSet) -> Vec<(Arc<DocState>, JobKey, u32)> {
        let mut all = Vec::new();
        let mut jobs = Vec::new();
        for p in 0..split.visible() {
            let geometry = pane_at(split, p);
            let t = tabs.get_mut(split.panes[p].tab_id).unwrap();
            if t.refit {
                t.apply_refit(&geometry);
            }
            t.collect(&geometry, &mut jobs);
            if let Some(doc) = &t.doc {
                all.extend(jobs.iter().map(|(key, prio)| (doc.clone(), *key, *prio)));
            }
        }
        all
    }

    #[test]
    fn both_panes_render_their_documents_concurrently_without_cancelling_each_other() {
        let (mut tabs, mut split, ids) = setup(&["split-render-a", "split-render-b", "split-render-c"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        let shown = split.shown();
        assert_eq!(shown, vec![ids[2], ids[1]]);
        tabs.get_mut(shown[1]).unwrap().goto_page(&pane_at(&split, 1), 3);

        let wanted = collect_all(&split, &mut tabs);
        let generations: Vec<u64> = shown.iter().map(|id| tab(&tabs, *id).doc.as_ref().unwrap().generation).collect();
        assert_ne!(generations[0], generations[1]);
        let visible: Vec<(u64, JobKey)> = wanted.iter().filter(|(_, _, prio)| *prio < 1000).map(|(d, k, _)| (d.generation, *k)).collect();
        for generation in &generations {
            assert!(visible.iter().any(|(g, k)| g == generation && matches!(k, JobKey::Tile { .. })), "each pane wants its visible tiles");
            assert!(visible.iter().any(|(g, k)| g == generation && matches!(k, JobKey::Preview { .. })), "and the previews of its pages");
        }
        // The panes look at different pages of different documents.
        assert_eq!((tab(&tabs, shown[0]).current, tab(&tabs, shown[1]).current), (0, 3));
        // The tab that is not on screen asks for nothing.
        let hidden = tab(&tabs, ids[0]).doc.as_ref().unwrap().generation;
        assert!(wanted.iter().all(|(d, _, _)| d.generation != hidden));

        let engine = Engine::new(3);
        engine.set_wanted_multi(&wanted);
        let expected: HashSet<(u64, JobKey)> = wanted.iter().map(|(d, k, _)| (d.generation, *k)).collect();
        let mut done: HashSet<(u64, JobKey)> = HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while done.len() < expected.len() && Instant::now() < deadline {
            for msg in engine.drain() {
                match msg {
                    Msg::Tile { generation, key, w, h, data, .. } => {
                        let (_, t) = tabs.showing_generation_mut(generation).expect("the tile belongs to an open tab");
                        assert!(shown.contains(&t.id));
                        assert!(t.accept_tile(key, w, h, data));
                        done.insert((generation, key));
                    }
                    Msg::Preview { generation, page, w, h, data } => {
                        let (_, t) = tabs.showing_generation_mut(generation).expect("the preview belongs to an open tab");
                        assert!(t.accept_preview(page, w, h, data));
                        done.insert((generation, JobKey::Preview { page }));
                    }
                    Msg::Text { generation, page } => {
                        done.insert((generation, JobKey::Text { page }));
                    }
                    Msg::Opened { .. } => panic!("unexpected"),
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(done, expected, "every job of both panes ran");
        assert_eq!(engine.cancelled(), 0, "neither pane cancelled the other");
        assert_eq!(engine.load(), (0, 0));

        // With everything delivered both panes show their tiles and want nothing visible.
        let again = collect_all(&split, &mut tabs);
        assert!(again.iter().all(|(_, _, prio)| *prio >= 1000), "nothing visible is missing in either pane");
        for id in &shown {
            let t = tab(&tabs, *id);
            assert!(!t.show.is_empty() && t.missing_visible == 0);
        }
        // Asking again for the same set cancels nothing; dropping one pane cancels only its jobs.
        engine.set_wanted_multi(&again);
        assert_eq!(engine.cancelled(), 0);

        // The memory budgets spare what both panes display.
        let on_screen: Vec<usize> = shown.iter().map(|id| tab(&tabs, *id).show.len()).collect();
        tabs.enforce_tile_budget(0, &shown);
        for (id, count) in shown.iter().zip(&on_screen) {
            assert_eq!(tab(&tabs, *id).show.len(), *count, "a visible pane never loses the tiles it displays");
        }
        tabs.enforce_budgets(&shown);
        for (id, count) in shown.iter().zip(&on_screen) {
            assert_eq!(tab(&tabs, *id).show.len(), *count);
        }
    }

    #[test]
    fn a_pane_only_ever_collects_for_its_own_viewport() {
        let (mut tabs, mut split, _) = setup(&["split-geom-a", "split-geom-b"]);
        split.enter(&mut tabs, SplitLayout::Vertical, 0.0);
        split.set_ratio(0.25);
        let shown = split.shown();
        collect_all(&split, &mut tabs);
        let (narrow, wide) = (tab(&tabs, shown[0]), tab(&tabs, shown[1]));
        assert!(narrow.zoom < wide.zoom, "fit-width follows each pane's own width");
        assert!((narrow.layout.w as f32 - split.panes[0].vw).abs() <= 1.0);
        assert!((wide.layout.w as f32 - split.panes[1].vw).abs() <= 1.0);
    }
}
