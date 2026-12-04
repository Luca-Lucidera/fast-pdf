//! Sign Mode ("Firma"): toolbar toggle, signing bar, the "Crea firma" modal and the
//! interactive signature overlays on the PDF pages.
//!
//! This is a child module of `ui` (it reads the viewer's layout and palette directly), wired
//! in through a handful of one-line hooks: [`toolbar_button`], [`bar`], [`modal`],
//! [`page_overlays`], [`viewport_drag`], [`viewport_cursor`], [`poll`] and [`on_key`].
//!
//! Signatures are placed in page display points ([`PlacedSignature`]) and shown as `Pixels`
//! rasterized at the exact device resolution of the current zoom; saving embeds them as
//! vector paths through `pdf::sign_write`, off the UI thread.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

use rune::{col, el, row, spacer, text, text_input, Color, Cursor, Drag, El, Key, KeyEvent, Phase, Pixels, SurfaceFit, TextEdit, Tx};

use super::{font_num, font_ui, hex, seg_btn, Palette, Viewer};
use crate::engine::DocState;
use crate::pdf::sign_write;
use crate::sign::{self, PlacedSignature, SignatureAsset, Stroke, Thickness, INKS};
use crate::sign_font::TypedStyle;
use crate::sys;
use crate::tab::DocTab;

const BAR_H: f32 = 56.0;
const CHIP_W: f32 = 132.0;
/// Room kept free on the right of a chip for its delete badge.
const CHIP_BADGE: f32 = 16.0;
const CHIP_H: f32 = 40.0;
const MODAL_W: f32 = 640.0;
const PAD_W: f32 = 600.0;
const PAD_H: f32 = 220.0;
const PREVIEW_H: f32 = 150.0;
/// Smallest width a placed signature can be resized to, in points.
const MIN_W_PT: f32 = 24.0;
/// Upper bound for one overlay raster, in pixels.
const MAX_RASTER_PX: f32 = 6_000_000.0;

const PAPER: [u8; 3] = [0xFA, 0xFA, 0xF7];
const GUIDE: [u8; 3] = [0xD4, 0xD4, 0xD8];
const HINT_INK: [u8; 3] = [0xC4, 0xC4, 0xCA];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Disegna,
    Digita,
}

/// What the pointer is doing to a placed signature.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Grab {
    None,
    /// Moving: the rectangle origin when the drag started.
    Move { id: u64, x: f32, y: f32 },
    /// Resizing from the bottom-right handle: the width when the drag started.
    Resize { id: u64, w: f32 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Info,
    Good,
    Bad,
}

enum SaveMsg {
    /// The user picked a file; signing and writing started.
    Writing(String),
    Cancelled,
    Saved(String),
    Failed(String),
}

/// State of the "Crea firma" modal.
struct Creator {
    tab: Tab,
    /// Strokes drawn on the pad, in pad points.
    raw: Vec<Stroke>,
    ink: usize,
    thickness: Thickness,
    include_date: bool,
    style: TypedStyle,
    pad: Pixels,
    typed: Pixels,
}

/// Writes the signature library on a background thread; the newest snapshot always wins.
struct StoreWriter {
    path: PathBuf,
    /// (snapshot waiting to be written, a writer thread is running)
    slot: Arc<Mutex<(Option<Vec<SignatureAsset>>, bool)>>,
}

impl StoreWriter {
    fn submit(&self, list: Vec<SignatureAsset>) {
        let mut g = self.slot.lock().unwrap();
        g.0 = Some(list);
        if g.1 {
            return;
        }
        g.1 = true;
        drop(g);
        let (slot, path) = (self.slot.clone(), self.path.clone());
        let spawned = std::thread::Builder::new().name("sign-store".into()).spawn(move || loop {
            let next = {
                let mut g = slot.lock().unwrap();
                match g.0.take() {
                    Some(list) => list,
                    None => {
                        g.1 = false;
                        return;
                    }
                }
            };
            if let Err(e) = sign::save_signatures(&path, &next) {
                eprintln!("firme: salvataggio della libreria non riuscito: {e}");
            }
        });
        if spawned.is_err() {
            self.slot.lock().unwrap().1 = false;
        }
    }
}

pub(super) struct SignState {
    pub(super) active: bool,
    /// Saved signatures (the library).
    assets: Vec<SignatureAsset>,
    /// Deleted from the library but still placed on the current document.
    retired: Vec<SignatureAsset>,
    thumbs: HashMap<u64, Pixels>,
    /// Signature armed for placement: the next click on a page drops it.
    armed: Option<u64>,
    placed: Vec<PlacedSignature>,
    /// Overlay rasters per placed signature, with the pixel size they were made for.
    rasters: HashMap<u64, (u32, u32, Pixels)>,
    selected: Option<u64>,
    next_id: u64,
    /// Document generation the placed signatures belong to.
    doc_generation: u64,
    creator: Option<Creator>,
    name_edit: TextEdit,
    grab: Grab,
    saving: Option<mpsc::Receiver<SaveMsg>>,
    status: Option<(String, Tone)>,
    store: Option<StoreWriter>,
}

impl SignState {
    /// `headless` runs (snapshots, tests) neither read nor write the user's library.
    pub(super) fn new(headless: bool) -> SignState {
        let mut st = SignState {
            active: false,
            assets: Vec::new(),
            retired: Vec::new(),
            thumbs: HashMap::new(),
            armed: None,
            placed: Vec::new(),
            rasters: HashMap::new(),
            selected: None,
            next_id: 1,
            doc_generation: 0,
            creator: None,
            name_edit: TextEdit::new(""),
            grab: Grab::None,
            saving: None,
            status: None,
            store: None,
        };
        if !headless {
            if let Some(path) = sign::store_path() {
                match sign::load_signatures(&path) {
                    Ok(list) => {
                        st.assets = list;
                        st.store = Some(StoreWriter { path, slot: Arc::new(Mutex::new((None, false))) });
                    }
                    // Keep a damaged library untouched on disk rather than overwriting it.
                    Err(e) => st.status = Some((format!("Libreria delle firme non leggibile: {e}"), Tone::Bad)),
                }
            }
        }
        st.next_id = st.assets.iter().map(|a| a.id).max().unwrap_or(0).saturating_add(1);
        for a in &st.assets {
            st.thumbs.insert(a.id, thumb(a));
        }
        st
    }

    pub(super) fn modal_open(&self) -> bool {
        self.creator.is_some()
    }

    fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn asset(&self, id: u64) -> Option<&SignatureAsset> {
        self.assets.iter().chain(&self.retired).find(|a| a.id == id)
    }

    fn persist(&self) {
        if let Some(store) = &self.store {
            store.submit(self.assets.clone());
        }
    }

    fn add_asset(&mut self, asset: SignatureAsset) {
        self.thumbs.insert(asset.id, thumb(&asset));
        self.assets.push(asset);
        self.persist();
    }

    fn delete_asset(&mut self, id: u64) {
        let Some(i) = self.assets.iter().position(|a| a.id == id) else { return };
        let asset = self.assets.remove(i);
        self.thumbs.remove(&id);
        if self.armed == Some(id) {
            self.armed = None;
        }
        if self.placed.iter().any(|p| p.asset_id == id) {
            self.retired.push(asset);
        }
        self.persist();
    }

    fn remove_placed(&mut self, id: u64) {
        self.placed.retain(|p| p.id != id);
        self.rasters.remove(&id);
        if self.selected == Some(id) {
            self.selected = None;
        }
        if matches!(self.grab, Grab::Move { id: g, .. } | Grab::Resize { id: g, .. } if g == id) {
            self.grab = Grab::None;
        }
        let placed = &self.placed;
        self.retired.retain(|a| placed.iter().any(|p| p.asset_id == a.id));
    }

    fn clear_placed(&mut self) {
        self.placed.clear();
        self.rasters.clear();
        self.retired.clear();
        self.selected = None;
        self.grab = Grab::None;
    }

    /// Makes sure every placed signature has a raster at the current device resolution
    /// (`scale` = device pixels per point). Returns whether anything was rasterized.
    fn sync_rasters(&mut self, scale: f32) -> bool {
        let mut changed = false;
        for p in &self.placed {
            let (mut w, mut h) = (p.w_pt * scale, p.h_pt * scale);
            let area = w * h;
            if area > MAX_RASTER_PX {
                let k = (MAX_RASTER_PX / area).sqrt();
                w *= k;
                h *= k;
            }
            let (w, h) = ((w.ceil() as u32).max(1), (h.ceil() as u32).max(1));
            if matches!(self.rasters.get(&p.id), Some((rw, rh, _)) if *rw == w && *rh == h) {
                continue;
            }
            let Some(asset) = self.assets.iter().chain(&self.retired).find(|a| a.id == p.asset_id) else { continue };
            let data = sign::rasterize_signature(asset, w, h);
            match self.rasters.get_mut(&p.id) {
                Some(entry) => {
                    entry.2.set(w, h, data);
                    entry.0 = w;
                    entry.1 = h;
                }
                None => {
                    self.rasters.insert(p.id, (w, h, Pixels::from_rgba(w, h, data)));
                }
            }
            changed = true;
        }
        changed
    }
}

fn thumb(asset: &SignatureAsset) -> Pixels {
    let (w, h) = (((CHIP_W - 16.0 - CHIP_BADGE) * 2.0) as u32, ((CHIP_H - 10.0) * 2.0) as u32);
    Pixels::from_rgba(w, h, sign::rasterize_signature(asset, w, h))
}

fn paper(w: usize, h: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(w * h * 4);
    for _ in 0..w * h {
        buf.extend_from_slice(&[PAPER[0], PAPER[1], PAPER[2], 255]);
    }
    buf
}

/// The drawing pad as an opaque image: paper, signing line, an invitation while it is
/// empty, then the ink.
fn pad_image(raw: &[Stroke], dpr: f32) -> (u32, u32, Vec<u8>) {
    let dpr = dpr.clamp(1.0, 3.0);
    let (w, h) = ((PAD_W * dpr).round() as usize, (PAD_H * dpr).round() as usize);
    let mut buf = paper(w, h);
    let gy = PAD_H * 0.76 * dpr;
    sign::draw_strokes(&mut buf, w, h, &[Stroke { points: vec![(32.0 * dpr, gy), ((PAD_W - 32.0) * dpr, gy)], color: GUIDE, width: dpr }]);
    if raw.is_empty() {
        if let Some(hint) = SignatureAsset::typed(0, "Disegna qui la tua firma", TypedStyle::Stampatello, HINT_INK, None) {
            let hw = 250.0 * dpr;
            let hh = hw / hint.aspect;
            sign::draw_strokes(&mut buf, w, h, &hint.strokes_in((w as f32 - hw) * 0.5, PAD_H * 0.42 * dpr - hh * 0.5, hw, hh));
        }
    }
    let ink: Vec<Stroke> = raw
        .iter()
        .map(|s| Stroke { points: s.points.iter().map(|p| (p.0 * dpr, p.1 * dpr)).collect(), color: s.color, width: s.width * dpr })
        .collect();
    sign::draw_strokes(&mut buf, w, h, &ink);
    (w as u32, h as u32, buf)
}

/// Live preview of a typed signature on paper.
fn typed_image(asset: Option<&SignatureAsset>, dpr: f32) -> (u32, u32, Vec<u8>) {
    let dpr = dpr.clamp(1.0, 3.0);
    let (w, h) = ((PAD_W * dpr).round() as usize, (PREVIEW_H * dpr).round() as usize);
    let mut buf = paper(w, h);
    let hint;
    let (asset, margin) = match asset {
        Some(a) => (Some(a), 22.0 * dpr),
        None => {
            hint = SignatureAsset::typed(0, "Anteprima della firma", TypedStyle::Stampatello, HINT_INK, None);
            (hint.as_ref(), 52.0 * dpr)
        }
    };
    if let Some(a) = asset {
        sign::draw_strokes(&mut buf, w, h, &a.strokes_in(margin * 2.0, margin, w as f32 - margin * 4.0, h as f32 - margin * 2.0));
    }
    (w as u32, h as u32, buf)
}

fn date_text() -> String {
    let (y, m, d) = sign::today();
    sign::date_line(y, m, d)
}

impl Creator {
    fn new(dpr: f32) -> Creator {
        let (pw, ph, pad) = pad_image(&[], dpr);
        let (tw, th, typed) = typed_image(None, dpr);
        Creator {
            tab: Tab::Disegna,
            raw: Vec::new(),
            ink: 0,
            thickness: Thickness::Media,
            include_date: false,
            style: TypedStyle::Corsivo,
            pad: Pixels::from_rgba(pw, ph, pad),
            typed: Pixels::from_rgba(tw, th, typed),
        }
    }

    fn refresh_pad(&self, dpr: f32) {
        let (w, h, data) = pad_image(&self.raw, dpr);
        self.pad.set(w, h, data);
    }

    fn typed_asset(&self, id: u64, text: &str) -> Option<SignatureAsset> {
        let date = self.include_date.then(date_text);
        SignatureAsset::typed(id, text, self.style, INKS[self.ink].0, date.as_deref())
    }

    fn refresh_typed(&self, text: &str, dpr: f32) {
        let (w, h, data) = typed_image(self.typed_asset(0, text).as_ref(), dpr);
        self.typed.set(w, h, data);
    }

    /// Whether the active tab holds something that can be saved.
    fn ready(&self, text: &str) -> bool {
        match self.tab {
            Tab::Disegna => self.raw.iter().any(|s| !s.points.is_empty()),
            Tab::Digita => text.chars().any(|c| c != ' ' && crate::sign_font::is_supported(c)),
        }
    }
}

// ============================================================================
// Actions
// ============================================================================

fn toggle(s: &mut Viewer) {
    s.sign.active = !s.sign.active;
    if !s.sign.active {
        s.sign.armed = None;
        s.sign.selected = None;
        s.sign.grab = Grab::None;
    }
    s.tabs.active_mut().dirty = true;
}

fn open_creator(s: &mut Viewer) {
    s.sign.creator = Some(Creator::new(s.dpr));
    s.sign.name_edit = TextEdit::new("");
}

fn refresh_creator(s: &mut Viewer) {
    let dpr = s.dpr;
    if let Some(c) = &s.sign.creator {
        c.refresh_pad(dpr);
        c.refresh_typed(&s.sign.name_edit.text, dpr);
    }
}

fn save_creator(s: &mut Viewer) {
    let Some(c) = s.sign.creator.as_ref() else { return };
    let id = s.sign.next_id;
    let asset = match c.tab {
        Tab::Disegna => {
            let date = c.include_date.then(date_text);
            let n = s.sign.assets.len() + 1;
            SignatureAsset::from_freehand(id, format!("Firma {n}"), &c.raw, date.as_deref())
        }
        Tab::Digita => c.typed_asset(id, &s.sign.name_edit.text),
    };
    let Some(asset) = asset else { return };
    s.sign.fresh_id();
    s.sign.add_asset(asset);
    s.sign.creator = None;
    s.sign.active = true;
    s.sign.armed = Some(id);
    s.sign.selected = None;
    s.sign.status = None;
    s.tabs.active_mut().dirty = true;
}

fn scale_px(s: &Viewer) -> f32 {
    (s.tab().layout.scale_q as f32 / 1000.0).max(0.001)
}

fn sync(s: &mut Viewer) -> bool {
    let scale = scale_px(s);
    s.sign.sync_rasters(scale)
}

/// The page under a point of the viewport element and that point in page display points.
fn page_point(s: &Viewer, vx: f32, vy: f32) -> Option<(usize, f32, f32)> {
    let t = s.tab();
    let dpr = t.layout.dpr.max(0.25);
    let (px, py) = ((t.sx + vx) * dpr, (t.sy + vy) * dpr);
    let scale = scale_px(s);
    (t.vis.0..t.vis.1).find_map(|i| {
        let b = t.layout.pages.get(i)?;
        let inside = px >= b.x as f32 && px < (b.x + b.w) as f32 && py >= b.y as f32 && py < (b.y + b.h) as f32;
        inside.then(|| (i, (px - b.x as f32) / scale, (py - b.y as f32) / scale))
    })
}

/// Drops `asset_id` on `page`, centred on `(cx, cy)` (page points) and kept inside the page.
fn place_at(s: &mut Viewer, asset_id: u64, page: usize, cx: f32, cy: f32) -> Option<u64> {
    let (pw, ph) = s.tab().doc.as_ref()?.sizes.get(page).copied()?;
    let (w, h) = s.sign.asset(asset_id)?.default_size_pt(pw, ph);
    let id = s.sign.fresh_id();
    let x = (cx - w * 0.5).clamp(0.0, (pw - w).max(0.0));
    let y = (cy - h * 0.5).clamp(0.0, (ph - h).max(0.0));
    s.sign.placed.push(PlacedSignature { id, page, asset_id, x_pt: x, y_pt: y, w_pt: w, h_pt: h });
    s.sign.selected = Some(id);
    s.sign.status = None;
    Some(id)
}

/// Applies the pointer travel of the current grab (`dx`, `dy` in window points).
fn apply_grab(s: &mut Viewer, dx: f32, dy: f32) {
    let k = s.tab().layout.dpr.max(0.25) / scale_px(s);
    let (dx, dy) = (dx * k, dy * k);
    let grab = s.sign.grab;
    let id = match grab {
        Grab::Move { id, .. } | Grab::Resize { id, .. } => id,
        Grab::None => return,
    };
    let Some(i) = s.sign.placed.iter().position(|p| p.id == id) else { return };
    let Some((pw, ph)) = s.tab().doc.as_ref().and_then(|d| d.sizes.get(s.sign.placed[i].page).copied()) else { return };
    let p = &mut s.sign.placed[i];
    match grab {
        Grab::Move { x, y, .. } => {
            p.x_pt = (x + dx).clamp(0.0, (pw - p.w_pt).max(0.0));
            p.y_pt = (y + dy).clamp(0.0, (ph - p.h_pt).max(0.0));
        }
        Grab::Resize { w, .. } => {
            // Proportional: follow whichever axis the pointer pulled further.
            let aspect = (p.w_pt / p.h_pt.max(1e-3)).max(1e-3);
            let max_w = (pw - p.x_pt).min((ph - p.y_pt) * aspect).max(1.0);
            let new_w = (w + dx.max(dy * aspect)).clamp(MIN_W_PT.min(max_w), max_w);
            p.w_pt = new_w;
            p.h_pt = new_w / aspect;
        }
        Grab::None => {}
    }
}

/// Pointer gesture on a placed signature (`resize`: on its bottom-right handle).
fn drag_placed(s: &mut Viewer, id: u64, resize: bool, d: &Drag) {
    match d.phase {
        Phase::Down => {
            let Some(p) = s.sign.placed.iter().find(|p| p.id == id).copied() else { return };
            s.sign.selected = Some(id);
            s.sign.armed = None;
            s.sign.grab = if resize { Grab::Resize { id, w: p.w_pt } } else { Grab::Move { id, x: p.x_pt, y: p.y_pt } };
        }
        Phase::Move => apply_grab(s, d.dx, d.dy),
        Phase::Up => {
            if d.cancelled() {
                apply_grab(s, 0.0, 0.0);
            }
            s.sign.grab = Grab::None;
        }
    }
    sync(s);
}

/// Hook at the top of the viewport's drag handler. Returns `true` when Sign Mode consumed
/// the gesture (placing a signature and dragging it into position).
pub(super) fn viewport_drag(s: &mut Viewer, d: &Drag) -> bool {
    if !s.sign.active || s.tab().doc.is_none() {
        return false;
    }
    match d.phase {
        Phase::Down => {
            s.sign.grab = Grab::None;
            let target = s.sign.armed.zip(page_point(s, d.x, d.y));
            let Some((asset_id, (page, x, y))) = target else {
                // A click on the page background deselects; the gesture stays a pan.
                s.sign.selected = None;
                return false;
            };
            let Some(id) = place_at(s, asset_id, page, x, y) else { return false };
            // One click, one signature: keep dragging to fine-tune where it lands.
            s.sign.armed = None;
            if let Some(p) = s.sign.placed.iter().find(|p| p.id == id) {
                s.sign.grab = Grab::Move { id, x: p.x_pt, y: p.y_pt };
            }
            sync(s);
            true
        }
        Phase::Move => {
            if s.sign.grab == Grab::None {
                return false;
            }
            apply_grab(s, d.dx, d.dy);
            true
        }
        Phase::Up => {
            if s.sign.grab == Grab::None {
                return false;
            }
            s.sign.grab = Grab::None;
            true
        }
    }
}

/// Cursor override for the viewport while a signature waits to be placed.
pub(super) fn viewport_cursor(s: &Viewer, t: &DocTab) -> Option<Cursor> {
    (s.sign.active && s.sign.armed.is_some() && t.doc.is_some() && t.id == s.tab().id).then_some(Cursor::Crosshair)
}

fn write_atomically(path: &str, bytes: &[u8]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{path}: {e}");
    let tmp = format!("{path}.firma-tmp");
    std::fs::write(&tmp, bytes).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        err(e)
    })
}

/// Signs `doc` and writes the result to `path`.
fn save_job(doc: &DocState, assets: &[SignatureAsset], placed: &[PlacedSignature], path: String) -> SaveMsg {
    match sign_write::sign_and_verify(&doc.pdf.doc, assets, placed).and_then(|bytes| write_atomically(&path, &bytes)) {
        Ok(()) => SaveMsg::Saved(path),
        Err(e) => SaveMsg::Failed(e),
    }
}

/// `PDFRS_SIGN_SAVE_AS=<path>` saves there without asking (automation and headless checks).
fn save_target_override() -> Option<String> {
    std::env::var("PDFRS_SIGN_SAVE_AS").ok().filter(|p| !p.is_empty())
}

/// "Salva PDF firmato…": native Save dialog, then signing and writing, all off the UI thread.
fn start_save(s: &mut Viewer) {
    if s.sign.saving.is_some() || s.sign.placed.is_empty() {
        return;
    }
    let Some(doc) = s.tab().doc.clone() else { return };
    let placed = s.sign.placed.clone();
    let assets: Vec<SignatureAsset> = s.sign.assets.iter().chain(&s.sign.retired).filter(|a| placed.iter().any(|p| p.asset_id == a.id)).cloned().collect();
    if s.sync {
        // Headless runs have no dialog and no background threads: save inline, when told where.
        match save_target_override() {
            Some(path) => {
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(save_job(&doc, &assets, &placed, path));
                s.sign.saving = Some(rx);
            }
            None => s.sign.status = Some(("Il salvataggio richiede la finestra interattiva".into(), Tone::Info)),
        }
        return;
    }
    let (tx, rx) = mpsc::channel();
    s.sign.saving = Some(rx);
    s.sign.status = Some(("Scegli dove salvare il PDF firmato\u{2026}".into(), Tone::Info));
    let waker = s.waker.clone();
    let spawned = std::thread::Builder::new().name("sign-save".into()).spawn(move || {
        let wake = || {
            if let Some(w) = &waker {
                w();
            }
        };
        let dir = std::path::Path::new(&doc.path).parent().map(|p| p.to_string_lossy().to_string()).filter(|d| !d.is_empty());
        let choice = save_target_override().or_else(|| sys::save_file_dialog(dir.as_deref(), Some(&sign_write::signed_file_name(&doc.path)), "Salva PDF firmato"));
        let msg = match choice {
            None => SaveMsg::Cancelled,
            Some(path) => {
                let _ = tx.send(SaveMsg::Writing(path.clone()));
                wake();
                save_job(&doc, &assets, &placed, path)
            }
        };
        let _ = tx.send(msg);
        wake();
    });
    if spawned.is_err() {
        s.sign.saving = None;
        s.sign.status = Some(("Impossibile avviare il salvataggio".into(), Tone::Bad));
    }
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string())
}

/// Hook in the viewer's `poll`: follows document changes, keeps overlay rasters at the
/// current zoom and collects the outcome of a background save.
pub(super) fn poll(s: &mut Viewer) -> bool {
    let mut changed = false;
    let gen = s.tab().generation;
    if s.sign.doc_generation != gen {
        s.sign.doc_generation = gen;
        if !s.sign.placed.is_empty() {
            s.sign.clear_placed();
            changed = true;
        }
    }
    let mut finished = false;
    let mut reopen: Option<String> = None;
    if let Some(rx) = &s.sign.saving {
        loop {
            match rx.try_recv() {
                Ok(SaveMsg::Writing(path)) => {
                    s.sign.status = Some((format!("Salvataggio di {}\u{2026}", file_name(&path)), Tone::Info));
                    changed = true;
                }
                Ok(SaveMsg::Cancelled) => {
                    s.sign.status = None;
                    finished = true;
                }
                Ok(SaveMsg::Saved(path)) => {
                    s.sign.status = Some((format!("PDF firmato salvato: {}", file_name(&path)), Tone::Good));
                    reopen = Some(path);
                    finished = true;
                }
                Ok(SaveMsg::Failed(e)) => {
                    s.sign.status = Some((format!("Salvataggio non riuscito: {e}"), Tone::Bad));
                    finished = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
    }
    if finished {
        s.sign.saving = None;
        changed = true;
    }
    if let Some(path) = reopen {
        // The signatures now live in the file: show the saved document itself.
        s.sign.clear_placed();
        s.open_here(&path);
        s.sign.doc_generation = s.tab().generation;
    }
    changed |= sync(s);
    changed
}

/// Hook at the top of the viewer's `on_key`. Returns `true` when the key was handled.
pub(super) fn on_key(s: &mut Viewer, e: &KeyEvent) -> bool {
    if !s.sign.active || s.sign.creator.is_some() {
        return false;
    }
    match &e.key {
        Key::Delete | Key::Backspace => match s.sign.selected {
            Some(id) => {
                s.sign.remove_placed(id);
                true
            }
            None => false,
        },
        Key::Escape => {
            if s.sign.armed.take().is_some() || s.sign.selected.take().is_some() {
                s.sign.grab = Grab::None;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

// ============================================================================
// View
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Primary,
    Ghost,
}

fn button(p: &Palette, key: &str, label: &str, kind: Kind, enabled: bool, f: impl Fn(&mut Viewer, &mut Tx) + 'static) -> El {
    let (fill, hover, ink, border) = match (kind, enabled) {
        (Kind::Primary, true) => (p.accent, hex("#6BA1FF"), Color::WHITE, p.accent),
        (Kind::Primary, false) => (p.surface, p.surface, p.ink_subtle, p.hairline),
        (Kind::Ghost, true) => (p.surface, p.surface_hover, p.ink, p.hairline),
        (Kind::Ghost, false) => (Color::TRANSPARENT, Color::TRANSPARENT, p.ink_subtle, p.hairline),
    };
    let mut b = el()
        .key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(30.0)
        .px(12.0)
        .radius(6.0)
        .center()
        .fill(fill)
        .border(1.0, border)
        .child(text(label.to_string()).font(font_ui(12.0, if kind == Kind::Primary { 600.0 } else { 500.0 })).color(ink).nowrap());
    if enabled {
        b = b.cursor(Cursor::Pointer).hover_fill(hover).on_press_tx(f);
    }
    b
}

fn caption(p: &Palette, label: &str) -> El {
    text(label.to_string()).font(font_ui(11.0, 500.0)).color(p.ink_subtle).nowrap()
}

/// Toolbar toggle for Sign Mode, with an accent indicator while it is on.
pub(super) fn toolbar_button(s: &Viewer, p: &Palette) -> El {
    let active = s.sign.active;
    let mut b = row()
        .key("sign-toggle")
        .role("button")
        .label("Firma")
        .h(28.0)
        .px(11.0)
        .gap(7.0)
        .radius(6.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .fill(if active { p.accent_ring } else { p.surface })
        .hover_fill(if active { p.accent.alpha(0.24) } else { p.surface_hover })
        .border(1.0, if active { p.accent } else { p.hairline })
        .on_press_tx(|s: &mut Viewer, _| toggle(s));
    if active {
        b = b.child(el().size(6.0, 6.0).radius(3.0).fill(p.accent));
    }
    b = b.child(text("Firma").font(font_ui(12.0, if active { 600.0 } else { 500.0 })).color(if active { p.accent } else { p.ink }).nowrap());
    if !s.sign.placed.is_empty() {
        b = b.child(
            el().h(16.0)
                .px(5.0)
                .radius(8.0)
                .center()
                .fill(p.accent)
                .child(text(s.sign.placed.len().to_string()).font(font_num(10.5, 600.0)).color(Color::WHITE).nowrap()),
        );
    }
    b
}

fn chip(s: &Viewer, p: &Palette, asset: &SignatureAsset) -> El {
    let id = asset.id;
    let armed = s.sign.armed == Some(id);
    let mut c = el()
        .key(format!("sign-chip-{id}"))
        .role("button")
        .label(format!("Firma: {}", asset.name))
        .size(CHIP_W, CHIP_H)
        .radius(7.0)
        .fill(hex("#F4F4F1"))
        .border(if armed { 2.0 } else { 1.0 }, if armed { p.accent } else { p.page_border })
        .cursor(Cursor::Pointer)
        .on_press_tx(move |s: &mut Viewer, _| {
            s.sign.armed = if s.sign.armed == Some(id) { None } else { Some(id) };
            s.sign.selected = None;
            s.sign.status = None;
        });
    if let Some(px) = s.sign.thumbs.get(&id) {
        c = c.child(el().absolute(8.0, 5.0).size(CHIP_W - 16.0 - CHIP_BADGE, CHIP_H - 10.0).pixels_fit(px, SurfaceFit::Fit));
    }
    c.child(
        el().key(format!("sign-chip-del-{id}"))
            .role("button")
            .label("Elimina firma salvata")
            .absolute(CHIP_W - 18.0, 3.0)
            .size(15.0, 15.0)
            .radius(7.5)
            .center()
            .cursor(Cursor::Pointer)
            .fill(hex("#1B1B1E").alpha(0.72))
            .hover_fill(p.danger)
            .on_press_tx(move |s: &mut Viewer, _| s.sign.delete_asset(id))
            .child(text("\u{00D7}").font(font_ui(11.0, 600.0)).color(Color::WHITE)),
    )
}

/// The signing bar shown under the toolbar while Sign Mode is on.
pub(super) fn bar(s: &Viewer, p: &Palette) -> Option<El> {
    if !(s.sign.active && s.tab().doc.is_some()) {
        return None;
    }
    let mut library = row().key("sign-library").gap(8.0).items_center().min_w(0.0).shrink().clip_soft(0.0);
    for a in &s.sign.assets {
        library = library.child(chip(s, p, a));
    }
    let new_btn = el()
        .key("sign-new")
        .role("button")
        .label("Nuova firma")
        .h(CHIP_H)
        .px(14.0)
        .radius(7.0)
        .center()
        .cursor(Cursor::Pointer)
        .fill(Color::TRANSPARENT)
        .hover_fill(p.surface)
        .border(1.0, p.page_border)
        .on_press_tx(|s: &mut Viewer, _| open_creator(s))
        .child(text("+ Nuova firma").font(font_ui(12.0, 500.0)).color(p.ink).nowrap());

    let (message, tone) = match &s.sign.status {
        Some((m, t)) => (m.clone(), *t),
        None => {
            let hint = if s.sign.armed.is_some() {
                "Clicca sulla pagina per posizionare la firma"
            } else if s.sign.selected.is_some() {
                "Trascina per spostare \u{00B7} Canc per rimuovere"
            } else if s.sign.assets.is_empty() {
                "Crea la tua prima firma con \u{201C}+ Nuova firma\u{201D}"
            } else {
                "Seleziona una firma, poi clicca sulla pagina"
            };
            (hint.to_string(), Tone::Info)
        }
    };
    let message_color = match tone {
        Tone::Info => p.ink_dim,
        Tone::Good => p.good,
        Tone::Bad => p.danger,
    };
    let mut note = row().key("sign-note").grow(1.0).min_w(0.0).gap(7.0).items_center().clip_soft(0.0);
    if tone != Tone::Info {
        note = note.child(el().size(6.0, 6.0).radius(3.0).fill(message_color));
    }
    note = note.child(text(message).key("sign-status").font(font_ui(11.5, 450.0)).color(message_color).nowrap());

    let n = s.sign.placed.len();
    let count = row()
        .key("sign-count")
        .h(26.0)
        .px(10.0)
        .gap(6.0)
        .radius(13.0)
        .items_center()
        .fill(p.stage)
        .border(1.0, p.hairline)
        .child(text(n.to_string()).font(font_num(11.5, 600.0)).color(if n > 0 { p.ink } else { p.ink_subtle }).nowrap())
        .child(text(if n == 1 { "firma posizionata" } else { "firme posizionate" }).font(font_ui(11.0, 450.0)).color(p.ink_dim).nowrap());

    let saving = s.sign.saving.is_some();
    let undo = button(p, "sign-undo", "Annulla ultima", Kind::Ghost, n > 0 && !saving, |s, _| {
        if let Some(last) = s.sign.placed.last().map(|p| p.id) {
            s.sign.remove_placed(last);
        }
    });
    let save = button(p, "sign-save", "Salva PDF firmato\u{2026}", Kind::Primary, n > 0 && !saving, |s, _| start_save(s));

    let bar = row()
        .key("sign-bar")
        .w_full()
        .h(BAR_H)
        .px(14.0)
        .gap(10.0)
        .items_center()
        .fill(p.rail)
        .clip_soft(0.0)
        .child(caption(p, "FIRME"))
        .child(library)
        .child(new_btn)
        .child(el().w(1.0).h(24.0).fill(p.hairline))
        .child(note)
        .child(count)
        .child(undo)
        .child(save);
    Some(col().key("sign-bar-shell").w_full().child(bar).child(el().w_full().h(1.0).fill(p.hairline)))
}

fn swatches(p: &Palette, selected: usize) -> El {
    let mut r = row().gap(8.0).items_center();
    for (i, (rgb, name)) in INKS.iter().enumerate() {
        let color = hex(&format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]));
        let on = i == selected;
        r = r.child(
            el().key(format!("sign-ink-{i}"))
                .role("button")
                .label(name.to_string())
                .size(26.0, 26.0)
                .radius(13.0)
                .center()
                .cursor(Cursor::Pointer)
                .fill(if on { p.accent_ring } else { Color::TRANSPARENT })
                .border(if on { 1.5 } else { 1.0 }, if on { p.accent } else { Color::TRANSPARENT })
                .on_press_tx(move |s: &mut Viewer, _| {
                    if let Some(c) = s.sign.creator.as_mut() {
                        c.ink = i;
                        for st in &mut c.raw {
                            st.color = INKS[i].0;
                        }
                    }
                    refresh_creator(s);
                })
                .child(el().size(16.0, 16.0).radius(8.0).fill(color).border(1.0, Color::WHITE.alpha(0.5))),
        );
    }
    r
}

fn segmented(p: &Palette) -> El {
    row().h(30.0).px(3.0).gap(2.0).radius(7.0).items_center().fill(p.stage).border(1.0, p.hairline)
}

fn draw_tab(c: &Creator, p: &Palette) -> El {
    let pad = el()
        .key("sign-pad")
        .label("Area di disegno della firma")
        .size(PAD_W, PAD_H)
        .radius(8.0)
        .clip_rounded(8.0)
        .cursor(Cursor::Crosshair)
        .pixels(&c.pad)
        .on_drag(|s: &mut Viewer, d: &mut Drag, _: &mut Tx| {
            let dpr = s.dpr;
            let Some(c) = s.sign.creator.as_mut() else { return };
            let pt = (d.x.clamp(0.0, PAD_W), d.y.clamp(0.0, PAD_H));
            match d.phase {
                Phase::Down => c.raw.push(Stroke { points: vec![pt], color: INKS[c.ink].0, width: c.thickness.pad_width() }),
                Phase::Move => {
                    if let Some(st) = c.raw.last_mut() {
                        if st.points.last() != Some(&pt) {
                            st.points.push(pt);
                        }
                    }
                }
                Phase::Up => {
                    if d.cancelled() {
                        c.raw.pop();
                    } else if let Some(st) = c.raw.last_mut() {
                        // Show the stroke exactly as it will be saved.
                        st.points = sign::clean_freehand(&st.points);
                    }
                }
            }
            c.refresh_pad(dpr);
        });
    let mut widths = segmented(p);
    for t in Thickness::ALL {
        widths = widths.child(seg_btn(p, &format!("sign-width-{}", t.label()), t.label(), c.thickness == t, move |s, _| {
            if let Some(c) = s.sign.creator.as_mut() {
                c.thickness = t;
                for st in &mut c.raw {
                    st.width = t.pad_width();
                }
            }
            refresh_creator(s);
        }));
    }
    let has_ink = !c.raw.is_empty();
    let controls = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(caption(p, "Colore"))
        .child(swatches(p, c.ink))
        .child(el().w(6.0))
        .child(caption(p, "Spessore"))
        .child(widths)
        .child(spacer())
        .child(button(p, "sign-undo-stroke", "Annulla tratto", Kind::Ghost, has_ink, |s, _| {
            if let Some(c) = s.sign.creator.as_mut() {
                c.raw.pop();
            }
            refresh_creator(s);
        }))
        .child(button(p, "sign-clear", "Pulisci", Kind::Ghost, has_ink, |s, _| {
            if let Some(c) = s.sign.creator.as_mut() {
                c.raw.clear();
            }
            refresh_creator(s);
        }));
    col().key("sign-tab-draw").w_full().gap(12.0).child(pad).child(controls)
}

fn type_tab(s: &Viewer, c: &Creator, p: &Palette) -> El {
    let field = text_input(&s.sign.name_edit, font_ui(14.0, 500.0))
        .key("sign-name")
        .label("Nome da firmare")
        .single_line()
        .w(PAD_W - 26.0)
        .color(p.ink)
        .max_len(60)
        .placeholder("Nome e cognome", p.ink_subtle)
        .on_edit(|s: &mut Viewer| &mut s.sign.name_edit)
        .on_input_change(|s: &mut Viewer, _: &mut Tx| refresh_creator(s));
    let field_box = el().key("sign-name-box").w(PAD_W).h(40.0).px(13.0).radius(8.0).items_center().fill(p.stage).border(1.0, p.page_border).child(field);
    let mut styles = segmented(p);
    for st in TypedStyle::ALL {
        styles = styles.child(seg_btn(p, &format!("sign-style-{}", st.label()), st.label(), c.style == st, move |s, _| {
            if let Some(c) = s.sign.creator.as_mut() {
                c.style = st;
            }
            refresh_creator(s);
        }));
    }
    let controls = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(caption(p, "Stile"))
        .child(styles)
        .child(el().w(6.0))
        .child(caption(p, "Colore"))
        .child(swatches(p, c.ink));
    let preview = el().key("sign-typed-preview").label("Anteprima della firma").size(PAD_W, PREVIEW_H).radius(8.0).clip_rounded(8.0).pixels(&c.typed);
    col().key("sign-tab-type").w_full().gap(12.0).child(field_box).child(controls).child(preview)
}

/// The "Crea firma" modal, when open.
pub(super) fn modal(s: &Viewer, p: &Palette) -> Option<El> {
    let c = s.sign.creator.as_ref()?;
    let mut tabs = segmented(p);
    for (tab, label) in [(Tab::Disegna, "Disegna"), (Tab::Digita, "Digita")] {
        tabs = tabs.child(seg_btn(p, &format!("sign-tab-{label}"), label, c.tab == tab, move |s, tx| {
            if let Some(c) = s.sign.creator.as_mut() {
                c.tab = tab;
            }
            refresh_creator(s);
            if tab == Tab::Digita {
                tx.focus("sign-name", false);
            } else {
                tx.blur();
            }
        }));
    }
    let header = row()
        .w_full()
        .items_center()
        .child(text("Crea firma").font(font_ui(15.0, 600.0)).color(p.ink).nowrap())
        .child(spacer())
        .child(tabs);

    let body = match c.tab {
        Tab::Disegna => draw_tab(c, p),
        Tab::Digita => type_tab(s, c, p),
    };

    let on = c.include_date;
    let knob_x = if on { 14.0 } else { 2.0 };
    let toggle = row()
        .key("sign-date-toggle")
        .role("switch")
        .label("Includi data")
        .gap(9.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .on_press_tx(|s: &mut Viewer, _| {
            if let Some(c) = s.sign.creator.as_mut() {
                c.include_date = !c.include_date;
            }
            refresh_creator(s);
        })
        .child(
            el().size(28.0, 16.0)
                .radius(8.0)
                .fill(if on { p.accent } else { p.surface_active })
                .child(el().absolute(knob_x, 2.0).size(12.0, 12.0).radius(6.0).fill(Color::WHITE)),
        )
        .child(text("Includi data").font(font_ui(12.0, 500.0)).color(p.ink).nowrap())
        .child(text(date_text()).font(font_num(11.5, 450.0)).color(if on { p.ink_dim } else { p.ink_subtle }).nowrap());

    let ready = c.ready(&s.sign.name_edit.text);
    let footer = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(toggle)
        .child(spacer())
        .child(button(p, "sign-cancel", "Annulla", Kind::Ghost, true, |s, _| s.sign.creator = None))
        .child(button(p, "sign-accept", "Salva e usa firma", Kind::Primary, ready, |s, _| save_creator(s)));

    let dialog = col()
        .key("sign-creator")
        .role("dialog")
        .label("Crea firma")
        .modal(false, |s: &mut Viewer| s.sign.creator = None)
        .w(MODAL_W)
        .padding(20.0)
        .gap(14.0)
        .radius(12.0)
        .fill(p.chrome)
        .border(1.0, p.page_border)
        .shadow(16.0, 48.0, Color::BLACK.alpha(0.6))
        .child(header)
        .child(body)
        .child(el().w_full().h(1.0).fill(p.hairline))
        .child(footer);
    Some(el().key("sign-scrim").absolute(0.0, 0.0).w_full().h_full().center().fill(Color::BLACK.alpha(0.55)).child(dialog))
}

/// Adds the placed signatures of the visible pages on top of the page tiles: the ink at
/// the exact zoom/scroll position and, in Sign Mode, selection chrome with a resize handle
/// and a remove badge.
pub(super) fn page_overlays(s: &Viewer, p: &Palette, t: &DocTab, items: &mut Vec<El>) {
    if t.generation != s.sign.doc_generation || t.id != s.tab().id {
        return;
    }
    let dpr = t.layout.dpr.max(0.25);
    let scale = (t.layout.scale_q as f32 / 1000.0).max(0.001);
    for pl in &s.sign.placed {
        if pl.page < t.vis.0 || pl.page >= t.vis.1 {
            continue;
        }
        let Some(b) = t.layout.pages.get(pl.page) else { continue };
        let x = (b.x as f32 + pl.x_pt * scale) / dpr;
        let y = (b.y as f32 + pl.y_pt * scale) / dpr;
        let (w, h) = (pl.w_pt * scale / dpr, pl.h_pt * scale / dpr);
        let id = pl.id;
        let selected = s.sign.active && s.sign.selected == Some(id);
        let mut ink = el().key(format!("sig-{id}")).label("Firma posizionata").absolute(x, y).size(w, h);
        if let Some((_, _, px)) = s.sign.rasters.get(&id) {
            ink = ink.pixels(px);
        }
        if s.sign.active {
            ink = ink
                .radius(2.0)
                .border(if selected { 1.5 } else { 1.0 }, if selected { p.accent } else { p.accent.alpha(0.32) })
                .cursor(Cursor::Move)
                .on_drag(move |s: &mut Viewer, d: &mut Drag, _: &mut Tx| drag_placed(s, id, false, d));
        }
        items.push(ink);
        if selected {
            items.push(
                el().key(format!("sig-handle-{id}"))
                    .label("Ridimensiona firma")
                    .absolute(x + w - 6.0, y + h - 6.0)
                    .size(12.0, 12.0)
                    .radius(3.0)
                    .fill(Color::WHITE)
                    .border(1.5, p.accent)
                    .cursor(Cursor::ResizeNwse)
                    .on_drag(move |s: &mut Viewer, d: &mut Drag, _: &mut Tx| drag_placed(s, id, true, d)),
            );
            items.push(
                el().key(format!("sig-remove-{id}"))
                    .role("button")
                    .label("Rimuovi firma")
                    .absolute(x + w - 9.0, y - 9.0)
                    .size(18.0, 18.0)
                    .radius(9.0)
                    .center()
                    .cursor(Cursor::Pointer)
                    .fill(p.danger)
                    .hover_fill(hex("#EF4444"))
                    .border(1.5, p.chrome)
                    .on_press_tx(move |s: &mut Viewer, _| s.sign.remove_placed(id))
                    .child(text("\u{00D7}").font(font_ui(12.0, 700.0)).color(Color::WHITE)),
            );
        }
    }
}

// ============================================================================
// Headless scenes (`--snap out.png --scene firma|firma-crea|firma-digita`)
// ============================================================================

fn demo_stroke(points: &[(f32, f32)], thickness: Thickness, ink: usize) -> Stroke {
    Stroke { points: points.to_vec(), color: INKS[ink].0, width: thickness.pad_width() }
}

fn demo_drawing() -> Vec<Stroke> {
    let wave: Vec<(f32, f32)> = (0..90)
        .map(|i| {
            let t = i as f32 / 89.0;
            (90.0 + 400.0 * t, 118.0 - 52.0 * (t * 11.0).sin() * (1.0 - 0.6 * t) - 18.0 * t)
        })
        .collect();
    let flourish: Vec<(f32, f32)> = (0..40)
        .map(|i| {
            let t = i as f32 / 39.0;
            (120.0 + 380.0 * t, 172.0 - 16.0 * (t * 3.4).sin())
        })
        .collect();
    vec![demo_stroke(&wave, Thickness::Media, 1), demo_stroke(&flourish, Thickness::Media, 1)]
}

fn demo_library(s: &mut Viewer) {
    let date = sign::date_line(2026, 12, 4);
    let list = [
        SignatureAsset::typed(s.sign.next_id, "Luca Lucidera", TypedStyle::Corsivo, INKS[1].0, None),
        SignatureAsset::from_freehand(s.sign.next_id + 1, "Firma 2", &demo_drawing(), None),
        SignatureAsset::typed(s.sign.next_id + 2, "L. Lucidera", TypedStyle::Stampatello, INKS[0].0, Some(&date)),
    ];
    for a in list.into_iter().flatten() {
        s.sign.fresh_id();
        s.sign.add_asset(a);
    }
}

pub(super) fn scene_firma(s: &mut Viewer) {
    s.open_bench_here(0);
    demo_library(s);
    s.sign.active = true;
    s.sign.doc_generation = s.tab().generation;
    let ids: Vec<u64> = s.sign.assets.iter().map(|a| a.id).collect();
    if let Some((pw, ph)) = s.tab().doc.as_ref().and_then(|d| d.sizes.first().copied()) {
        if let Some(a) = ids.first() {
            place_at(s, *a, 0, pw * 0.3, ph * 0.2);
        }
        if let Some(a) = ids.get(1) {
            place_at(s, *a, 0, pw * 0.68, ph * 0.36);
        }
    }
    s.tabs.active_mut().dirty = true;
}

pub(super) fn scene_crea(s: &mut Viewer) {
    scene_firma(s);
    open_creator(s);
    if let Some(c) = s.sign.creator.as_mut() {
        c.raw = demo_drawing();
        c.ink = 1;
    }
    refresh_creator(s);
}

pub(super) fn scene_digita(s: &mut Viewer) {
    scene_firma(s);
    open_creator(s);
    s.sign.name_edit = TextEdit::new("Luca Lucidera");
    if let Some(c) = s.sign.creator.as_mut() {
        c.tab = Tab::Digita;
        c.include_date = true;
        c.ink = 1;
    }
    refresh_creator(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_library() -> SignState {
        let mut st = SignState::new(true);
        for (text, style) in [("Ada Lovelace", TypedStyle::Corsivo), ("A. Lovelace", TypedStyle::Stampatello)] {
            let id = st.fresh_id();
            st.add_asset(SignatureAsset::typed(id, text, style, INKS[0].0, None).expect("typed signature"));
        }
        st
    }

    fn place(st: &mut SignState, asset_id: u64, w: f32, h: f32) -> u64 {
        let id = st.fresh_id();
        st.placed.push(PlacedSignature { id, page: 0, asset_id, x_pt: 10.0, y_pt: 20.0, w_pt: w, h_pt: h });
        id
    }

    #[test]
    fn headless_state_starts_empty_and_never_touches_the_user_library() {
        let st = SignState::new(true);
        assert!(st.assets.is_empty() && st.placed.is_empty() && st.store.is_none());
        assert!(!st.active && st.armed.is_none() && st.status.is_none());
    }

    #[test]
    fn a_deleted_signature_stays_available_while_it_is_still_placed() {
        let mut st = state_with_library();
        let asset = st.assets[0].id;
        let other = st.assets[1].id;
        let a = place(&mut st, asset, 160.0, 40.0);
        let b = place(&mut st, asset, 160.0, 40.0);
        st.armed = Some(asset);
        st.delete_asset(asset);
        assert_eq!(st.assets.iter().map(|a| a.id).collect::<Vec<_>>(), vec![other], "gone from the library");
        assert!(st.armed.is_none() && !st.thumbs.contains_key(&asset));
        assert!(st.asset(asset).is_some(), "still resolvable for the placed copies");
        st.remove_placed(a);
        assert!(st.asset(asset).is_some());
        st.remove_placed(b);
        assert!(st.asset(asset).is_none() && st.retired.is_empty(), "dropped with its last placement");
        // Deleting a signature that is not placed anywhere retires nothing.
        st.delete_asset(other);
        assert!(st.assets.is_empty() && st.retired.is_empty());
    }

    #[test]
    fn removing_a_placement_clears_selection_grab_and_raster() {
        let mut st = state_with_library();
        let asset = st.assets[0].id;
        let id = place(&mut st, asset, 160.0, 40.0);
        let keep = place(&mut st, asset, 80.0, 20.0);
        assert!(st.sync_rasters(1.0));
        st.selected = Some(id);
        st.grab = Grab::Move { id, x: 0.0, y: 0.0 };
        st.remove_placed(id);
        assert!(st.selected.is_none() && st.grab == Grab::None);
        assert!(!st.rasters.contains_key(&id) && st.rasters.contains_key(&keep));
        assert_eq!(st.placed.len(), 1);
        st.clear_placed();
        assert!(st.placed.is_empty() && st.rasters.is_empty());
    }

    #[test]
    fn overlay_rasters_follow_the_zoom_and_stay_bounded() {
        let mut st = state_with_library();
        let asset = st.assets[0].id;
        let id = place(&mut st, asset, 160.5, 40.0);
        assert!(st.sync_rasters(1.0));
        assert_eq!(st.rasters[&id].0, 161);
        assert_eq!(st.rasters[&id].1, 40);
        assert!(!st.sync_rasters(1.0), "nothing to do at the same zoom");
        assert!(st.sync_rasters(2.5));
        assert_eq!((st.rasters[&id].0, st.rasters[&id].1), (402, 100));
        // A resize is picked up too.
        st.placed[0].w_pt = 80.0;
        st.placed[0].h_pt = 20.0;
        assert!(st.sync_rasters(2.5));
        assert_eq!((st.rasters[&id].0, st.rasters[&id].1), (200, 50));
        // Extreme zoom on a large signature never allocates an unbounded image.
        st.placed[0].w_pt = 500.0;
        st.placed[0].h_pt = 200.0;
        assert!(st.sync_rasters(64.0));
        let (w, h, _) = &st.rasters[&id];
        assert!((*w as f32) * (*h as f32) <= MAX_RASTER_PX * 1.01, "{w}x{h}");
        assert!((*w as f32 / *h as f32 - 2.5).abs() < 0.01, "aspect kept: {w}x{h}");
        // A placement whose asset is unknown is skipped instead of panicking.
        place(&mut st, 9999, 50.0, 20.0);
        st.sync_rasters(1.0);
        assert_eq!(st.rasters.len(), 1);
    }

    #[test]
    fn pad_and_preview_are_opaque_paper_with_ink_on_top() {
        let is_paper = |px: &[u8]| px == [PAPER[0], PAPER[1], PAPER[2], 255];
        let (w, h, empty) = pad_image(&[], 1.0);
        assert_eq!((w, h), (PAD_W as u32, PAD_H as u32));
        assert_eq!(empty.len(), (w * h * 4) as usize);
        assert!(empty.chunks_exact(4).all(|p| p[3] == 255), "the pad is opaque");
        assert!(is_paper(&empty[..4]));
        assert!(empty.chunks_exact(4).any(|p| !is_paper(p)), "signing line and invitation are drawn");

        let stroke = Stroke { points: vec![(100.0, 60.0), (300.0, 110.0), (500.0, 50.0)], color: INKS[1].0, width: Thickness::Spessa.pad_width() };
        let (_, _, drawn) = pad_image(&[stroke.clone()], 1.0);
        let blue = |buf: &[u8]| buf.chunks_exact(4).filter(|p| p[2] > 180 && p[0] < 90).count();
        assert_eq!(blue(&empty), 0);
        assert!(blue(&drawn) > 400, "ink pixels: {}", blue(&drawn));
        // The pad scales with the display: twice the pixels, roughly four times the ink.
        let (w2, h2, hi) = pad_image(&[stroke], 2.0);
        assert_eq!((w2, h2), (w * 2, h * 2));
        assert!(blue(&hi) > blue(&drawn) * 3);

        let asset = SignatureAsset::typed(1, "Ada", TypedStyle::Corsivo, INKS[2].0, None).unwrap();
        let (pw, ph, preview) = typed_image(Some(&asset), 1.0);
        assert_eq!((pw, ph), (PAD_W as u32, PREVIEW_H as u32));
        assert!(preview.chunks_exact(4).all(|p| p[3] == 255));
        assert!(preview.chunks_exact(4).any(|p| p[0] > 150 && p[1] < 90 && p[2] < 90), "red ink in the preview");
        let (_, _, placeholder) = typed_image(None, 1.0);
        assert!(placeholder.chunks_exact(4).any(|p| !is_paper(p)), "placeholder text");
    }

    #[test]
    fn the_creator_only_accepts_something_that_can_be_saved() {
        let mut c = Creator::new(1.0);
        assert!(!c.ready(""), "empty pad");
        c.raw.push(Stroke { points: vec![(10.0, 10.0)], color: INKS[0].0, width: 2.0 });
        assert!(c.ready(""), "a single dot is a signature");
        c.tab = Tab::Digita;
        assert!(!c.ready("") && !c.ready("   "), "blank text");
        assert!(!c.ready("\u{4E2D}\u{6587}"), "nothing the stroke font can draw");
        assert!(c.ready("Niccol\u{F2}"));
        c.include_date = true;
        let with_date = c.typed_asset(7, "Ada").expect("typed");
        c.include_date = false;
        let plain = c.typed_asset(7, "Ada").expect("typed");
        assert!(with_date.strokes.len() > plain.strokes.len(), "the date line adds ink");
        assert!(with_date.aspect < plain.aspect, "and makes the box taller");
        assert!(c.typed_asset(7, "  ").is_none());
    }

    #[test]
    fn saving_writes_the_whole_file_or_nothing() {
        let dir = std::env::temp_dir().join(format!("fast-pdf-ui-sign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out_firmato.pdf").to_string_lossy().to_string();
        write_atomically(&path, b"first").unwrap();
        write_atomically(&path, b"second version").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second version");
        assert!(!std::path::Path::new(&format!("{path}.firma-tmp")).exists(), "no temporary file left behind");
        let missing = dir.join("no-such-dir").join("x.pdf").to_string_lossy().to_string();
        let err = write_atomically(&missing, b"x").unwrap_err();
        assert!(err.contains("x.pdf"), "{err}");
        assert_eq!(file_name(&path), "out_firmato.pdf");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
