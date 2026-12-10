//! Sign Mode ("Firma") in GPUI: signing bar, signature library, "Crea firma" modal with live
//! freehand drawing & typed cursive/block preview, interactive page placement/move/resize, and
//! background incremental PDF signing.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};

use gpui::{
    AnyElement, Bounds, Context, CursorStyle, Entity, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, ObjectFit, SharedString, canvas, div, img, prelude::*, px, rgb, rgba,
};

use super::icons;
use super::overlays::{ConfirmKind, ToastAction, ToastTone};
use super::text_input::TextInput;
use super::theme::{FONT_UI, Theme, icon, tooltip};
use super::{DragMode, Viewer, save_dialog_dir};
use crate::engine::DocState;
use crate::gfx::GpuImage;
use crate::pdf::sign_write;
use crate::sign::{self, INKS, PlacedSignature, SignatureAsset, Stroke, Thickness};
use crate::sign_font::TypedStyle;
use crate::tab::DocTab;

const BAR_H: f32 = 54.0;
const CHIP_W: f32 = 132.0;
const CHIP_H: f32 = 38.0;
const PAD_W: f32 = 592.0;
const PAD_H: f32 = 210.0;
const PREVIEW_H: f32 = 148.0;
const MIN_W_PT: f32 = 24.0;
const MAX_RASTER_PX: f32 = 6_000_000.0;

const PAPER: [u8; 3] = [0xFC, 0xFC, 0xFA];
const GUIDE: [u8; 3] = [0xD4, 0xD8, 0xE0];
const HINT_INK: [u8; 3] = [0xB4, 0xBC, 0xC8];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Disegna,
    Digita,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Info,
    Bad,
}

enum SaveMsg {
    Writing(String),
    Cancelled,
    Saved(String),
    Failed(String),
}

struct SavingJob {
    tab_id: u64,
    doc_generation: u64,
    rx: mpsc::Receiver<SaveMsg>,
}

struct TabDraft {
    doc_generation: u64,
    placed: Vec<PlacedSignature>,
    rasters: HashMap<u64, (u32, u32, GpuImage)>,
    selected: Option<u64>,
    undo: Vec<Vec<PlacedSignature>>,
    redo: Vec<Vec<PlacedSignature>>,
}

impl TabDraft {
    fn new(doc_generation: u64) -> TabDraft {
        TabDraft {
            doc_generation,
            placed: Vec::new(),
            rasters: HashMap::new(),
            selected: None,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    fn push_undo(&mut self) {
        self.undo.push(self.placed.clone());
        if self.undo.len() > 60 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
}

pub fn doc_encrypted(t: &DocTab) -> bool {
    t.doc.as_ref().is_some_and(|d| {
        d.pdf.doc.encryption().is_some()
            || d.pdf
                .doc
                .trailer
                .get("Encrypt")
                .map(|e| !d.pdf.doc.resolve(e).is_null())
                .unwrap_or(false)
    })
}

struct Creator {
    tab: Tab,
    raw: Vec<Stroke>,
    ink: usize,
    thickness: Thickness,
    include_date: bool,
    style: TypedStyle,
    pad: GpuImage,
    typed: GpuImage,
    pad_bounds: Rc<Cell<Bounds<gpui::Pixels>>>,
}

struct StoreWriter {
    path: PathBuf,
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
                eprintln!("firme: salvataggio libreria non riuscito: {e}");
            }
        });
        if spawned.is_err() {
            self.slot.lock().unwrap().1 = false;
        }
    }
}

pub struct SignState {
    pub active: bool,
    assets: Vec<SignatureAsset>,
    retired: Vec<SignatureAsset>,
    thumbs: HashMap<u64, GpuImage>,
    armed: Option<u64>,
    hover_target: Option<(u64, usize, f32, f32)>,
    drafts: HashMap<u64, TabDraft>,
    next_id: u64,
    creator: Option<Creator>,
    pub name_input: Entity<TextInput>,
    saving: Option<SavingJob>,
    status: Option<(String, Tone)>,
    store: Option<StoreWriter>,
}

impl SignState {
    pub fn new(ephemeral: bool, name_input: Entity<TextInput>) -> SignState {
        let mut st = SignState {
            active: false,
            assets: Vec::new(),
            retired: Vec::new(),
            thumbs: HashMap::new(),
            armed: None,
            hover_target: None,
            drafts: HashMap::new(),
            next_id: 1,
            creator: None,
            name_input,
            saving: None,
            status: None,
            store: None,
        };
        if !ephemeral {
            if let Some(path) = sign::store_path() {
                match sign::load_signatures(&path) {
                    Ok(list) => {
                        st.assets = list;
                        st.store = Some(StoreWriter {
                            path,
                            slot: Arc::new(Mutex::new((None, false))),
                        });
                    }
                    Err(e) => st.status = Some((format!("Libreria firme non leggibile: {e}"), Tone::Bad)),
                }
            }
        }
        st.next_id = st.assets.iter().map(|a| a.id).max().unwrap_or(0).saturating_add(1);
        for a in &st.assets {
            st.thumbs.insert(a.id, thumb(a));
        }
        st
    }

    pub fn modal_open(&self) -> bool {
        self.creator.is_some()
    }

    pub fn creator_has_unsaved(&self, cx: &Context<Viewer>) -> bool {
        let text = self.name_input.read(cx).text();
        self.creator.as_ref().is_some_and(|c| c.has_any_work(text))
    }

    fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn asset(&self, id: u64) -> Option<&SignatureAsset> {
        self.assets.iter().chain(&self.retired).find(|a| a.id == id)
    }

    fn draft(&self, tab_id: u64, doc_generation: u64) -> Option<&TabDraft> {
        self.drafts.get(&tab_id).filter(|d| d.doc_generation == doc_generation)
    }

    fn draft_mut(&mut self, tab_id: u64, doc_generation: u64) -> &mut TabDraft {
        let entry = self.drafts.entry(tab_id).or_insert_with(|| TabDraft::new(doc_generation));
        if entry.doc_generation != doc_generation {
            *entry = TabDraft::new(doc_generation);
        }
        entry
    }

    pub fn placed_count(&self, tab_id: u64, doc_generation: u64) -> usize {
        self.draft(tab_id, doc_generation).map(|d| d.placed.len()).unwrap_or(0)
    }

    /// Returns `(total_signatures, tabs_with_unsaved)` across all live tabs.
    pub fn total_unsaved(&self, tabs: &crate::tab::TabSet) -> (usize, usize) {
        let mut total = 0usize;
        let mut docs = 0usize;
        for t in tabs.iter() {
            let n = self.placed_count(t.id, t.generation);
            if n > 0 {
                total += n;
                docs += 1;
            }
        }
        (total, docs)
    }

    pub fn can_undo(&self, tab_id: u64, doc_generation: u64) -> bool {
        self.draft(tab_id, doc_generation).is_some_and(|d| !d.undo.is_empty())
    }

    pub fn can_redo(&self, tab_id: u64, doc_generation: u64) -> bool {
        self.draft(tab_id, doc_generation).is_some_and(|d| !d.redo.is_empty())
    }

    fn undo_tab(&mut self, tab_id: u64, doc_generation: u64) -> bool {
        let Some(d) = self.drafts.get_mut(&tab_id).filter(|d| d.doc_generation == doc_generation) else {
            return false;
        };
        let Some(prev) = d.undo.pop() else { return false };
        d.redo.push(std::mem::replace(&mut d.placed, prev));
        d.rasters.retain(|id, _| d.placed.iter().any(|p| p.id == *id));
        if let Some(sel) = d.selected {
            if !d.placed.iter().any(|p| p.id == sel) {
                d.selected = None;
            }
        }
        true
    }

    fn redo_tab(&mut self, tab_id: u64, doc_generation: u64) -> bool {
        let Some(d) = self.drafts.get_mut(&tab_id).filter(|d| d.doc_generation == doc_generation) else {
            return false;
        };
        let Some(next) = d.redo.pop() else { return false };
        d.undo.push(std::mem::replace(&mut d.placed, next));
        d.rasters.retain(|id, _| d.placed.iter().any(|p| p.id == *id));
        if let Some(sel) = d.selected {
            if !d.placed.iter().any(|p| p.id == sel) {
                d.selected = None;
            }
        }
        true
    }

    fn snapshot_for_undo(&mut self, tab_id: u64, doc_generation: u64) {
        if let Some(d) = self.drafts.get_mut(&tab_id).filter(|d| d.doc_generation == doc_generation) {
            d.push_undo();
        }
    }

    fn prune_retired(&mut self) {
        let drafts = &self.drafts;
        self.retired
            .retain(|a| drafts.values().any(|d| d.placed.iter().any(|p| p.asset_id == a.id)));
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

    fn delete_asset(&mut self, id: u64) -> Option<SignatureAsset> {
        let i = self.assets.iter().position(|a| a.id == id)?;
        let asset = self.assets.remove(i);
        let removed_copy = asset.clone();
        self.thumbs.remove(&id);
        if self.armed == Some(id) {
            self.armed = None;
            self.hover_target = None;
        }
        if self.drafts.values().any(|d| d.placed.iter().any(|p| p.asset_id == id)) {
            self.retired.push(asset);
        }
        self.persist();
        Some(removed_copy)
    }

    fn remove_placed(&mut self, tab_id: u64, id: u64) {
        if let Some(d) = self.drafts.get_mut(&tab_id) {
            if d.placed.iter().any(|p| p.id == id) {
                d.push_undo();
            }
            d.placed.retain(|p| p.id != id);
            d.rasters.remove(&id);
            if d.selected == Some(id) {
                d.selected = None;
            }
        }
        self.prune_retired();
    }

    pub fn clear_tab(&mut self, tab_id: u64) {
        if self.drafts.remove(&tab_id).is_some() {
            self.prune_retired();
        }
    }

    fn sync_rasters_for(&mut self, tab_id: u64, doc_generation: u64, scale: f32) -> bool {
        let Some(d) = self.drafts.get_mut(&tab_id).filter(|d| d.doc_generation == doc_generation) else {
            return false;
        };
        let mut changed = false;
        for p in &d.placed {
            let (mut w, mut h) = (p.w_pt * scale, p.h_pt * scale);
            let area = w * h;
            if area > MAX_RASTER_PX {
                let k = (MAX_RASTER_PX / area).sqrt();
                w *= k;
                h *= k;
            }
            let (w, h) = ((w.ceil() as u32).max(1), (h.ceil() as u32).max(1));
            if matches!(d.rasters.get(&p.id), Some((rw, rh, _)) if *rw == w && *rh == h) {
                continue;
            }
            let Some(asset) = self.assets.iter().chain(&self.retired).find(|a| a.id == p.asset_id) else {
                continue;
            };
            let data = sign::rasterize_signature(asset, w, h);
            d.rasters.insert(p.id, (w, h, GpuImage::from_rgba(w, h, data)));
            changed = true;
        }
        changed
    }
}

fn thumb(asset: &SignatureAsset) -> GpuImage {
    let (w, h) = (((CHIP_W - 28.0) * 2.0) as u32, ((CHIP_H - 10.0) * 2.0) as u32);
    GpuImage::from_rgba(w, h, sign::rasterize_signature(asset, w, h))
}

fn paper(w: usize, h: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(w * h * 4);
    for _ in 0..w * h {
        buf.extend_from_slice(&[PAPER[0], PAPER[1], PAPER[2], 255]);
    }
    buf
}

fn pad_image(raw: &[Stroke], dpr: f32) -> GpuImage {
    let dpr = dpr.clamp(1.0, 2.5);
    let (w, h) = ((PAD_W * dpr).round() as usize, (PAD_H * dpr).round() as usize);
    let mut buf = paper(w, h);
    let gy = PAD_H * 0.76 * dpr;
    sign::draw_strokes(
        &mut buf,
        w,
        h,
        &[Stroke {
            points: vec![(32.0 * dpr, gy), ((PAD_W - 32.0) * dpr, gy)],
            color: GUIDE,
            width: dpr,
        }],
    );
    if raw.is_empty() {
        if let Some(hint) = SignatureAsset::typed(0, "Disegna qui la tua firma", TypedStyle::Stampatello, HINT_INK, None) {
            let hw = 250.0 * dpr;
            let hh = hw / hint.aspect;
            sign::draw_strokes(
                &mut buf,
                w,
                h,
                &hint.strokes_in((w as f32 - hw) * 0.5, PAD_H * 0.42 * dpr - hh * 0.5, hw, hh),
            );
        }
    }
    let ink: Vec<Stroke> = raw
        .iter()
        .map(|s| Stroke {
            points: s.points.iter().map(|p| (p.0 * dpr, p.1 * dpr)).collect(),
            color: s.color,
            width: s.width * dpr,
        })
        .collect();
    sign::draw_strokes(&mut buf, w, h, &ink);
    GpuImage::from_rgba(w as u32, h as u32, buf)
}

fn typed_image(asset: Option<&SignatureAsset>, dpr: f32) -> GpuImage {
    let dpr = dpr.clamp(1.0, 2.5);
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
        sign::draw_strokes(
            &mut buf,
            w,
            h,
            &a.strokes_in(margin * 2.0, margin, w as f32 - margin * 4.0, h as f32 - margin * 2.0),
        );
    }
    GpuImage::from_rgba(w as u32, h as u32, buf)
}

fn date_text() -> String {
    let (y, m, d) = sign::today();
    sign::date_line(y, m, d)
}

impl Creator {
    fn new(dpr: f32) -> Creator {
        Creator {
            tab: Tab::Disegna,
            raw: Vec::new(),
            ink: 0,
            thickness: Thickness::Media,
            include_date: false,
            style: TypedStyle::Corsivo,
            pad: pad_image(&[], dpr),
            typed: typed_image(None, dpr),
            pad_bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    fn refresh_pad(&mut self, dpr: f32) {
        self.pad = pad_image(&self.raw, dpr);
    }

    fn typed_asset(&self, id: u64, text: &str) -> Option<SignatureAsset> {
        let date = self.include_date.then(date_text);
        SignatureAsset::typed(id, text, self.style, INKS[self.ink].0, date.as_deref())
    }

    fn refresh_typed(&mut self, text: &str, dpr: f32) {
        let asset = self.typed_asset(0, text);
        self.typed = typed_image(asset.as_ref(), dpr);
    }

    fn ready(&self, text: &str) -> bool {
        match self.tab {
            Tab::Disegna => self.raw.iter().any(|s| !s.points.is_empty()),
            Tab::Digita => text.chars().any(|c| c != ' ' && crate::sign_font::is_supported(c)),
        }
    }

    fn has_any_work(&self, text: &str) -> bool {
        self.raw.iter().any(|s| !s.points.is_empty()) || !text.trim().is_empty()
    }
}

pub fn toggle(s: &mut Viewer) {
    if !s.sign.active && doc_encrypted(s.tab()) {
        s.overlays.notify_toast(
            "Questo PDF \u{00E8} protetto da password e non pu\u{00F2} essere firmato.",
            ToastTone::Warning,
            None,
            None,
        );
        return;
    }
    s.sign.active = !s.sign.active;
    if s.sign.active {
        s.text_sel.clear();
    }
    if !s.sign.active {
        s.sign.armed = None;
        s.sign.hover_target = None;
        for d in s.sign.drafts.values_mut() {
            d.selected = None;
        }
    } else if s.sign.armed.is_none() && s.sign.assets.len() == 1 {
        // Convenience: if user has exactly one saved signature, arm it immediately on entering Sign mode!
        s.sign.armed = Some(s.sign.assets[0].id);
    }
    s.tabs.active_mut().dirty = true;
}

pub fn open_creator(s: &mut Viewer, cx: &mut Context<Viewer>) {
    s.sign.creator = Some(Creator::new(s.dpr));
    s.sign.name_input.update(cx, |inp, cx| inp.clear(cx));
}

pub fn force_close_creator(s: &mut Viewer) {
    s.sign.creator = None;
}

pub fn request_close_creator(s: &mut Viewer, cx: &Context<Viewer>) {
    let text = s.sign.name_input.read(cx).text().to_string();
    let has_work = s.sign.creator.as_ref().is_some_and(|c| c.has_any_work(&text));
    if has_work {
        s.overlays.confirm = Some(ConfirmKind::DiscardSignatureCreator);
    } else {
        s.sign.creator = None;
    }
}

pub fn restore_asset(s: &mut Viewer, asset: SignatureAsset) {
    let id = asset.id;
    s.sign.retired.retain(|a| a.id != id);
    if !s.sign.assets.iter().any(|a| a.id == id) {
        s.sign.thumbs.insert(id, thumb(&asset));
        s.sign.assets.push(asset);
        s.sign.persist();
    }
}

pub fn trigger_save(s: &mut Viewer, cx: &mut Context<Viewer>) {
    start_save(s, cx);
}

pub fn on_viewport_hover(s: &mut Viewer, pane_idx: usize, lx: f32, ly: f32) -> bool {
    if !s.sign.active || s.sign.armed.is_none() || pane_idx != s.split.focused || doc_encrypted(s.tab()) {
        if s.sign.hover_target.is_some() {
            s.sign.hover_target = None;
            return true;
        }
        return false;
    }
    let tab_id = s.tab().id;
    let next = page_point(s, lx, ly).map(|(page, x, y)| (tab_id, page, x, y));
    if next != s.sign.hover_target {
        s.sign.hover_target = next;
        return true;
    }
    false
}

pub fn refresh_creator_typed(s: &mut Viewer, cx: &Context<Viewer>) {
    let text = s.sign.name_input.read(cx).text().to_string();
    let dpr = s.dpr;
    if let Some(c) = s.sign.creator.as_mut() {
        c.refresh_typed(&text, dpr);
    }
}

fn refresh_creator_all(s: &mut Viewer, cx: &Context<Viewer>) {
    let text = s.sign.name_input.read(cx).text().to_string();
    let dpr = s.dpr;
    if let Some(c) = s.sign.creator.as_mut() {
        c.refresh_pad(dpr);
        c.refresh_typed(&text, dpr);
    }
}

fn save_creator(s: &mut Viewer, cx: &Context<Viewer>) {
    let typed_text = s.sign.name_input.read(cx).text().to_string();
    let Some(c) = s.sign.creator.as_ref() else { return };
    let id = s.sign.next_id;
    let asset = match c.tab {
        Tab::Disegna => {
            let date = c.include_date.then(date_text);
            let n = s.sign.assets.len() + 1;
            SignatureAsset::from_freehand(id, format!("Firma {n}"), &c.raw, date.as_deref())
        }
        Tab::Digita => c.typed_asset(id, &typed_text),
    };
    let Some(asset) = asset else { return };
    let tab_id = s.tab().id;
    let encrypted = doc_encrypted(s.tab());
    s.sign.fresh_id();
    s.sign.add_asset(asset);
    s.sign.creator = None;
    s.sign.active = true;
    s.sign.armed = (!encrypted).then_some(id);
    if let Some(d) = s.sign.drafts.get_mut(&tab_id) {
        d.selected = None;
    }
    s.sign.status = None;
    s.tabs.active_mut().dirty = true;
}

pub fn on_pad_move(s: &mut Viewer, mx: f32, my: f32) {
    let dpr = s.dpr;
    let Some(c) = s.sign.creator.as_mut() else { return };
    let b = c.pad_bounds.get();
    let pt = (
        (mx - f32::from(b.origin.x)).clamp(0.0, PAD_W),
        (my - f32::from(b.origin.y)).clamp(0.0, PAD_H),
    );
    if let Some(st) = c.raw.last_mut() {
        if st.points.last() != Some(&pt) {
            st.points.push(pt);
        }
    }
    c.refresh_pad(dpr);
}

pub fn on_pad_up(s: &mut Viewer) {
    let dpr = s.dpr;
    let Some(c) = s.sign.creator.as_mut() else { return };
    if let Some(st) = c.raw.last_mut() {
        st.points = sign::clean_freehand(&st.points);
    }
    c.refresh_pad(dpr);
}

fn tab_scale_px(t: &DocTab) -> f32 {
    (t.layout.scale_q as f32 / 1000.0).max(0.001)
}

pub fn sync(s: &mut Viewer) -> bool {
    let mut changed = false;
    let shown: Vec<(u64, u64, f32)> = s
        .split
        .shown()
        .into_iter()
        .filter_map(|id| s.tabs.get(id).map(|t| (t.id, t.generation, tab_scale_px(t))))
        .collect();
    for (id, gen, scale) in shown {
        changed |= s.sign.sync_rasters_for(id, gen, scale);
    }
    changed
}

fn page_point(s: &Viewer, vx: f32, vy: f32) -> Option<(usize, f32, f32)> {
    let t = s.tab();
    let dpr = t.layout.dpr.max(0.25);
    let (px, py) = ((t.sx + vx) * dpr, (t.sy + vy) * dpr);
    let scale = tab_scale_px(t);
    (t.vis.0..t.vis.1).find_map(|i| {
        let b = t.layout.pages.get(i)?;
        let inside = px >= b.x as f32 && px < (b.x + b.w) as f32 && py >= b.y as f32 && py < (b.y + b.h) as f32;
        inside.then(|| (i, (px - b.x as f32) / scale, (py - b.y as f32) / scale))
    })
}

fn place_at(s: &mut Viewer, asset_id: u64, page: usize, cx: f32, cy: f32) -> Option<u64> {
    if doc_encrypted(s.tab()) {
        s.sign.armed = None;
        s.sign.status = Some(("I PDF protetti da password non possono essere firmati.".into(), Tone::Bad));
        return None;
    }
    let tab_id = s.tab().id;
    let gen = s.tab().generation;
    let (pw, ph) = s.tab().doc.as_ref()?.sizes.get(page).copied()?;
    let (w, h) = s.sign.asset(asset_id)?.default_size_pt(pw, ph);
    let id = s.sign.fresh_id();
    let x = (cx - w * 0.5).clamp(0.0, (pw - w).max(0.0));
    let y = (cy - h * 0.5).clamp(0.0, (ph - h).max(0.0));
    let d = s.sign.draft_mut(tab_id, gen);
    d.push_undo();
    d.placed.push(PlacedSignature {
        id,
        page,
        asset_id,
        x_pt: x,
        y_pt: y,
        w_pt: w,
        h_pt: h,
    });
    d.selected = Some(id);
    s.sign.status = None;
    Some(id)
}

pub fn viewport_cursor(s: &Viewer, t: &DocTab) -> Option<CursorStyle> {
    (s.sign.active && s.sign.armed.is_some() && t.doc.is_some() && !doc_encrypted(t) && t.id == s.tab().id)
        .then_some(CursorStyle::Crosshair)
}

pub fn on_viewport_mouse_down(
    s: &mut Viewer,
    pane_idx: usize,
    lx: f32,
    ly: f32,
    mx: f32,
    my: f32,
    cx: &mut Context<Viewer>,
) -> bool {
    if !s.sign.active || pane_idx != s.split.focused || s.tab().doc.is_none() || doc_encrypted(s.tab()) {
        return false;
    }
    let tab_id = s.tab().id;
    let gen = s.tab().generation;
    let target = s.sign.armed.zip(page_point(s, lx, ly));
    let Some((asset_id, (page, x, y))) = target else {
        if let Some(dr) = s.sign.drafts.get_mut(&tab_id) {
            if dr.selected.take().is_some() {
                cx.notify();
            }
        }
        return false;
    };
    let Some(id) = place_at(s, asset_id, page, x, y) else { return false };
    // Keep the signature armed for effortless multi-page signing until Esc or selecting a placement!
    if let Some(p) = s.sign.draft(tab_id, gen).and_then(|dr| dr.placed.iter().find(|p| p.id == id)) {
        s.drag_mode = DragMode::SignMove {
            id,
            start_mouse: (mx, my),
            start_pt: (p.x_pt, p.y_pt),
        };
    }
    sync(s);
    cx.notify();
    true
}

pub fn apply_move(s: &mut Viewer, id: u64, start_pt: (f32, f32), dx: f32, dy: f32) {
    let tab_id = s.tab().id;
    let gen = s.tab().generation;
    let k = s.tab().layout.dpr.max(0.25) / tab_scale_px(s.tab());
    let (dx, dy) = (dx * k, dy * k);
    let Some(page) = s
        .sign
        .draft(tab_id, gen)
        .and_then(|d| d.placed.iter().find(|p| p.id == id))
        .map(|p| p.page)
    else {
        return;
    };
    let Some((pw, ph)) = s.tab().doc.as_ref().and_then(|d| d.sizes.get(page).copied()) else {
        return;
    };
    if let Some(p) = s
        .sign
        .drafts
        .get_mut(&tab_id)
        .and_then(|d| d.placed.iter_mut().find(|p| p.id == id))
    {
        p.x_pt = (start_pt.0 + dx).clamp(0.0, (pw - p.w_pt).max(0.0));
        p.y_pt = (start_pt.1 + dy).clamp(0.0, (ph - p.h_pt).max(0.0));
    }
}

pub fn apply_resize(s: &mut Viewer, id: u64, start_w: f32, dx: f32, dy: f32) {
    let tab_id = s.tab().id;
    let gen = s.tab().generation;
    let k = s.tab().layout.dpr.max(0.25) / tab_scale_px(s.tab());
    let (dx, dy) = (dx * k, dy * k);
    let Some(page) = s
        .sign
        .draft(tab_id, gen)
        .and_then(|d| d.placed.iter().find(|p| p.id == id))
        .map(|p| p.page)
    else {
        return;
    };
    let Some((pw, ph)) = s.tab().doc.as_ref().and_then(|d| d.sizes.get(page).copied()) else {
        return;
    };
    if let Some(p) = s
        .sign
        .drafts
        .get_mut(&tab_id)
        .and_then(|d| d.placed.iter_mut().find(|p| p.id == id))
    {
        let aspect = (p.w_pt / p.h_pt.max(1e-3)).max(1e-3);
        let max_w = (pw - p.x_pt).min((ph - p.y_pt) * aspect).max(1.0);
        let dy_s = dy * aspect;
        let delta = if dx.abs() >= dy_s.abs() { dx } else { dy_s };
        let new_w = (start_w + delta).clamp(MIN_W_PT.min(max_w), max_w);
        p.w_pt = new_w;
        p.h_pt = new_w / aspect;
    }
    sync(s);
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

fn save_job(doc: &DocState, assets: &[SignatureAsset], placed: &[PlacedSignature], path: String) -> SaveMsg {
    match sign_write::sign_and_verify(&doc.pdf.doc, assets, placed).and_then(|bytes| write_atomically(&path, &bytes)) {
        Ok(()) => SaveMsg::Saved(path),
        Err(e) => SaveMsg::Failed(e),
    }
}

fn start_save(s: &mut Viewer, cx: &mut Context<Viewer>) {
    let tab_id = s.tab().id;
    let doc_generation = s.tab().generation;
    if s.sign.saving.is_some() || s.sign.placed_count(tab_id, doc_generation) == 0 {
        return;
    }
    let Some(doc) = s.tab().doc.clone() else { return };
    let placed = s.sign.draft(tab_id, doc_generation).map(|d| d.placed.clone()).unwrap_or_default();
    let assets: Vec<SignatureAsset> = s
        .sign
        .assets
        .iter()
        .chain(&s.sign.retired)
        .filter(|a| placed.iter().any(|p| p.asset_id == a.id))
        .cloned()
        .collect();

    let (tx, rx) = mpsc::channel();
    s.sign.saving = Some(SavingJob {
        tab_id,
        doc_generation,
        rx,
    });
    s.sign.status = Some(("Scegli dove salvare il PDF firmato\u{2026}".into(), Tone::Info));
    let waker = s.waker.clone();
    let override_path = std::env::var("PDFRS_SIGN_SAVE_AS").ok().filter(|p| !p.is_empty());

    let dir = save_dialog_dir(&doc.path);
    let suggested = sign_write::signed_file_name(&doc.path);
    let tx_cancel = tx.clone();
    let waker_cancel = s.waker.clone();

    let run_write = move |path: String| {
        let wake = || {
            if let Some(w) = &waker {
                w();
            }
        };
        let _ = tx.send(SaveMsg::Writing(path.clone()));
        wake();
        let spawned = std::thread::Builder::new().name("sign-save".into()).spawn(move || {
            let msg = save_job(&doc, &assets, &placed, path);
            let _ = tx.send(msg);
            if let Some(w) = &waker {
                w();
            }
        });
        if spawned.is_err() {
            // Channel will be dropped on error; caller sees disconnected.
        }
    };

    if let Some(path) = override_path {
        run_write(path);
        return;
    }

    let prompt = cx.prompt_for_new_path(&dir, Some(&suggested));
    cx.spawn(async move |_this, _cx| match prompt.await {
        Ok(Ok(Some(path))) => run_write(path.to_string_lossy().into_owned()),
        _ => {
            let _ = tx_cancel.send(SaveMsg::Cancelled);
            if let Some(w) = &waker_cancel {
                w();
            }
        }
    })
    .detach();
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

pub fn poll(s: &mut Viewer, window: &mut gpui::Window, cx: &mut Context<Viewer>) -> bool {
    let mut changed = false;
    let stale: Vec<u64> = s
        .sign
        .drafts
        .iter()
        .filter(|(tab_id, d)| s.tabs.get(**tab_id).map(|t| t.generation != d.doc_generation).unwrap_or(true))
        .map(|(tab_id, _)| *tab_id)
        .collect();
    for tab_id in stale {
        s.sign.clear_tab(tab_id);
        changed = true;
    }
    let mut finished = false;
    let mut reopen: Option<(u64, u64, String)> = None;
    if let Some(job) = &s.sign.saving {
        let (origin_tab, origin_gen) = (job.tab_id, job.doc_generation);
        loop {
            match job.rx.try_recv() {
                Ok(SaveMsg::Writing(path)) => {
                    s.sign.status = Some((format!("Salvataggio di {}\u{2026}", file_name(&path)), Tone::Info));
                    changed = true;
                }
                Ok(SaveMsg::Cancelled) => {
                    s.sign.status = None;
                    finished = true;
                }
                Ok(SaveMsg::Saved(path)) => {
                    s.sign.status = None;
                    reopen = Some((origin_tab, origin_gen, path));
                    finished = true;
                }
                Ok(SaveMsg::Failed(e)) => {
                    s.sign.status = Some((format!("Salvataggio non riuscito: {e}"), Tone::Bad));
                    s.overlays.notify_toast(format!("Salvataggio non riuscito: {e}"), ToastTone::Bad, None, None);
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
    if let Some((origin_tab, origin_gen, path)) = reopen {
        if s.sign.draft(origin_tab, origin_gen).is_some() {
            s.sign.clear_tab(origin_tab);
        }
        s.sign.active = false;
        s.sign.armed = None;
        s.sign.hover_target = None;
        let fname = file_name(&path);
        s.open_signed_copy(origin_tab, origin_gen, &path, window, cx);
        s.overlays.notify_toast(
            format!("PDF firmato salvato: {fname}"),
            ToastTone::Good,
            Some(ToastAction::RevealInExplorer(path)),
            None,
        );
        changed = true;
    }
    changed |= sync(s);
    changed
}

pub fn on_key(s: &mut Viewer, event: &KeyDownEvent) -> bool {
    if !s.sign.active || s.sign.creator.is_some() {
        return false;
    }
    let ks = &event.keystroke;
    let ctrl = ks.modifiers.control || ks.modifiers.platform;
    let shift = ks.modifiers.shift;
    let tab_id = s.tab().id;
    let gen = s.tab().generation;
    match ks.key.as_str() {
        "z" if ctrl && shift => {
            if s.sign.redo_tab(tab_id, gen) {
                sync(s);
                return true;
            }
            false
        }
        "z" if ctrl => {
            if s.sign.undo_tab(tab_id, gen) {
                sync(s);
                return true;
            }
            false
        }
        "y" if ctrl => {
            if s.sign.redo_tab(tab_id, gen) {
                sync(s);
                return true;
            }
            false
        }
        "delete" | "backspace" => match s.sign.draft(tab_id, gen).and_then(|d| d.selected) {
            Some(id) => {
                s.sign.remove_placed(tab_id, id);
                true
            }
            None => false,
        },
        "escape" => {
            let had_sel = s.sign.drafts.get_mut(&tab_id).and_then(|d| d.selected.take()).is_some();
            if had_sel {
                return true;
            }
            if s.sign.armed.take().is_some() {
                s.sign.hover_target = None;
                return true;
            }
            // Nothing selected or armed: Esc cleanly exits Sign mode!
            toggle(s);
            true
        }
        _ => false,
    }
}

/// Renders the signing bar under the toolbar while Sign Mode is active.
pub fn render_bar(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> Option<impl IntoElement> {
    if !(viewer.sign.active && viewer.tab().doc.is_some()) {
        return None;
    }
    let tab_id = viewer.tab().id;
    let gen = viewer.tab().generation;
    let encrypted = doc_encrypted(viewer.tab());

    if encrypted {
        return Some(
            div()
                .id("sign-bar")
                .w_full()
                .h(px(BAR_H))
                .px(px(16.0))
                .bg(theme.toolbar)
                .border_b_1()
                .border_color(theme.hairline)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(div().size(px(8.0)).rounded_full().bg(theme.danger))
                .child(
                    div()
                        .flex_1()
                        .font_family(FONT_UI)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.danger)
                        .child("I PDF protetti da password non possono essere firmati."),
                )
                .child(
                    div()
                        .id("sign-close-enc")
                        .h(px(30.0))
                        .px(px(12.0))
                        .rounded(px(7.0))
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .cursor(CursorStyle::PointingHand)
                        .font_family(FONT_UI)
                        .text_size(px(12.5))
                        .text_color(theme.ink)
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            toggle(this);
                            cx.notify();
                        }))
                        .child("Chiudi"),
                ),
        );
    }

    let mut chips = div().flex().flex_row().items_center().gap(px(8.0));
    for a in &viewer.sign.assets {
        let id = a.id;
        let name = a.name.clone();
        let armed = viewer.sign.armed == Some(id);
        let mut c = div()
            .id(SharedString::from(format!("sign-chip-{id}")))
            .relative()
            .w(px(CHIP_W))
            .h(px(CHIP_H))
            .rounded(px(8.0))
            .bg(rgb(0xFCFCFA))
            .border_color(if armed { theme.accent } else { theme.border })
            .cursor(CursorStyle::PointingHand)
            .flex()
            .items_center()
            .pl(px(8.0))
            .pr(px(24.0))
            .tooltip(tooltip(
                if armed {
                    format!("{name} \u{2014} pronta (clicca sulla pagina o premi Esc)")
                } else {
                    format!("Usa \u{201C}{name}\u{201D}")
                },
                None,
            ))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.sign.armed = if this.sign.armed == Some(id) { None } else { Some(id) };
                if this.sign.armed.is_none() {
                    this.sign.hover_target = None;
                }
                let tid = this.tab().id;
                if let Some(d) = this.sign.drafts.get_mut(&tid) {
                    d.selected = None;
                }
                this.sign.status = None;
                cx.notify();
            }));
        c = if armed { c.border_2() } else { c.border_1() };
        if let Some(px_img) = viewer.sign.thumbs.get(&id) {
            c = c.child(img(px_img.render_image()).w_full().h(px(CHIP_H - 12.0)).object_fit(ObjectFit::Contain));
        }
        if armed {
            c = c.child(
                div()
                    .absolute()
                    .left(px(5.0))
                    .bottom(px(2.0))
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .bg(theme.accent)
                    .font_family(FONT_UI)
                    .text_size(px(8.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(0xFFFFFF))
                    .child("ATTIVA"),
            );
        }
        c = c.child(
            div()
                .id(SharedString::from(format!("sign-del-{id}")))
                .absolute()
                .top(px(3.0))
                .right(px(3.0))
                .size(px(16.0))
                .rounded_full()
                .bg(rgba(0x181C24AA))
                .hover(|s| s.bg(theme.danger))
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::PointingHand)
                .tooltip(tooltip("Rimuovi firma dalla libreria", None))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(removed) = this.sign.delete_asset(id) {
                        let rname = removed.name.clone();
                        this.overlays.notify_toast(
                            format!("Firma \u{201C}{rname}\u{201D} rimossa dalla libreria"),
                            ToastTone::Info,
                            Some(ToastAction::UndoDeleteSignature(removed)),
                            None,
                        );
                    }
                    cx.notify();
                }))
                .child(icon(icons::X, px(10.0), rgb(0xFFFFFF))),
        );
        chips = chips.child(c);
    }

    let new_btn = div()
        .id("sign-new")
        .h(px(CHIP_H))
        .px(px(13.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .hover(|s| s.bg(theme.surface_hover).border_color(theme.accent_border))
        .cursor(CursorStyle::PointingHand)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .tooltip(tooltip("Disegna o digita una nuova firma", None))
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            open_creator(this, cx);
            cx.notify();
        }))
        .child(icon(icons::PLUS, px(14.0), theme.accent))
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink)
                .whitespace_nowrap()
                .child("Nuova firma"),
        );

    let selected = viewer.sign.draft(tab_id, gen).and_then(|d| d.selected);
    let n = viewer.sign.placed_count(tab_id, gen);
    let can_undo = viewer.sign.can_undo(tab_id, gen);
    let can_redo = viewer.sign.can_redo(tab_id, gen);

    let (message, tone) = match &viewer.sign.status {
        Some((m, t)) => (m.clone(), *t),
        None => {
            let hint = if viewer.sign.armed.is_some() {
                "\u{2461} Clicca sulla pagina per apporre la firma (Esc per disattivare)"
            } else if selected.is_some() {
                "Trascina per spostare, ridimensiona dall\u{2019}angolo o premi Canc per eliminare"
            } else if viewer.sign.assets.is_empty() {
                "\u{2460} Crea la tua prima firma con \u{201C}Nuova firma\u{201D}"
            } else if n > 0 {
                "\u{2462} Tutto pronto: clicca \u{201C}Salva PDF firmato\u{201D} oppure aggiungi altre firme"
            } else {
                "\u{2460} Scegli una firma  \u{2461} Clicca sulla pagina  \u{2462} Salva"
            };
            (hint.to_string(), Tone::Info)
        }
    };
    let msg_color = match tone {
        Tone::Info => theme.ink_muted,
        Tone::Bad => theme.danger,
    };

    let saving = viewer.sign.saving.is_some();
    let can_save = n > 0 && !saving;

    Some(
        div()
            .id("sign-bar")
            .w_full()
            .h(px(BAR_H))
            .px(px(16.0))
            .bg(theme.toolbar)
            .border_b_1()
            .border_color(theme.hairline)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.ink_muted)
                    .whitespace_nowrap()
                    .child("Le tue firme"),
            )
            .child(chips)
            .child(new_btn)
            .child(div().w(px(1.0)).h(px(24.0)).bg(theme.hairline))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(FONT_UI)
                    .text_size(px(12.5))
                    .text_color(msg_color)
                    .child(message),
            )
            .when(can_undo || can_redo, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            div()
                                .id("sign-undo")
                                .size(px(30.0))
                                .rounded(px(7.0))
                                .bg(theme.surface)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(can_undo, |b| {
                                    b.cursor(CursorStyle::PointingHand)
                                        .hover(|s| s.bg(theme.surface_hover))
                                        .tooltip(tooltip("Annulla modifica firma", Some("Ctrl+Z")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            let tid = this.tab().id;
                                            let g = this.tab().generation;
                                            if this.sign.undo_tab(tid, g) {
                                                sync(this);
                                                cx.notify();
                                            }
                                        }))
                                })
                                .child(icon(icons::UNDO, px(14.0), if can_undo { theme.ink } else { theme.ink_subtle })),
                        )
                        .child(
                            div()
                                .id("sign-redo")
                                .size(px(30.0))
                                .rounded(px(7.0))
                                .bg(theme.surface)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(can_redo, |b| {
                                    b.cursor(CursorStyle::PointingHand)
                                        .hover(|s| s.bg(theme.surface_hover))
                                        .tooltip(tooltip("Ripeti modifica firma", Some("Ctrl+Y")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            let tid = this.tab().id;
                                            let g = this.tab().generation;
                                            if this.sign.redo_tab(tid, g) {
                                                sync(this);
                                                cx.notify();
                                            }
                                        }))
                                })
                                .child(icon(icons::REDO, px(14.0), if can_redo { theme.ink } else { theme.ink_subtle })),
                        ),
                )
            })
            .child(
                div()
                    .id("sign-save")
                    .h(px(32.0))
                    .px(px(14.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .bg(if can_save { theme.accent } else { theme.well })
                    .when(can_save, |el| {
                        el.cursor(CursorStyle::PointingHand)
                            .hover(|s| s.bg(theme.accent_hover))
                            .tooltip(tooltip("Salva una copia firmata senza sovrascrivere l\u{2019}originale", None))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                start_save(this, cx);
                                cx.notify();
                            }))
                    })
                    .font_family(FONT_UI)
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if can_save { rgb(0xFFFFFF) } else { theme.ink_subtle })
                    .whitespace_nowrap()
                    .child(if n > 0 { format!("Salva PDF firmato ({n})\u{2026}") } else { "Salva PDF firmato\u{2026}".to_string() }),
            )
            .child(
                div()
                    .id("sign-done")
                    .h(px(32.0))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .hover(|s| s.bg(theme.surface_hover))
                    .cursor(CursorStyle::PointingHand)
                    .flex()
                    .items_center()
                    .font_family(FONT_UI)
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.ink)
                    .tooltip(tooltip("Esci dalla modalit\u{00E0} Firma", Some("Esc")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        toggle(this);
                        cx.notify();
                    }))
                    .child("Fine"),
            ),
    )
}

/// Renders the "Crea firma" modal dialog when open.
pub fn render_modal(viewer: &Viewer, theme: &Theme, cx: &mut Context<Viewer>) -> Option<impl IntoElement> {
    let c = viewer.sign.creator.as_ref()?;
    let typed_val = viewer.sign.name_input.read(cx).text().to_string();
    let ready = c.ready(&typed_val);

    let tab_btn = |tab: Tab, label: &'static str, cx: &mut Context<Viewer>| {
        let active = c.tab == tab;
        div()
            .id(SharedString::from(format!("sign-tab-{label}")))
            .h(px(28.0))
            .px(px(14.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .cursor(CursorStyle::PointingHand)
            .bg(if active { theme.surface } else { rgba(0x00000000) })
            .hover(|s| if active { s.bg(theme.surface) } else { s.bg(theme.surface_hover) })
            .font_family(FONT_UI)
            .text_size(px(12.5))
            .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
            .text_color(if active { theme.ink } else { theme.ink_muted })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    if let Some(cr) = this.sign.creator.as_mut() {
                        cr.tab = tab;
                    }
                    refresh_creator_all(this, cx);
                    if tab == Tab::Digita {
                        this.sign.name_input.read(cx).focus(window);
                    } else {
                        this.focus_root(window);
                    }
                    cx.notify();
                }),
            )
            .child(label)
    };

    let tabs = div()
        .p(px(3.0))
        .rounded(px(8.0))
        .bg(theme.well)
        .border_1()
        .border_color(theme.hairline)
        .flex()
        .flex_row()
        .gap(px(2.0))
        .child(tab_btn(Tab::Disegna, "Disegna", cx))
        .child(tab_btn(Tab::Digita, "Digita", cx));

    let swatches = {
        let mut r = div().flex().flex_row().items_center().gap(px(7.0));
        for (i, (rgb_arr, _name)) in INKS.iter().enumerate() {
            let col = rgb(((rgb_arr[0] as u32) << 16) | ((rgb_arr[1] as u32) << 8) | (rgb_arr[2] as u32));
            let on = i == c.ink;
            r = r.child(
                div()
                    .id(SharedString::from(format!("ink-{i}")))
                    .size(px(26.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .border_2()
                    .border_color(if on { theme.accent } else { rgba(0x00000000) })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(cr) = this.sign.creator.as_mut() {
                                cr.ink = i;
                                for st in &mut cr.raw {
                                    st.color = INKS[i].0;
                                }
                            }
                            refresh_creator_all(this, cx);
                            cx.notify();
                        }),
                    )
                    .child(div().size(px(16.0)).rounded_full().bg(col).border_1().border_color(rgba(0x00000033))),
            );
        }
        r
    };

    let body: AnyElement = match c.tab {
        Tab::Disegna => {
            let pad_bounds = c.pad_bounds.clone();
            let measure = canvas(
                move |b: Bounds<gpui::Pixels>, _, _| {
                    pad_bounds.set(b);
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0();

            let pad = div()
                .id("sign-pad")
                .relative()
                .w(px(PAD_W))
                .h(px(PAD_H))
                .rounded(px(10.0))
                .overflow_hidden()
                .border_1()
                .border_color(theme.border)
                .cursor(CursorStyle::Crosshair)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        let dpr = this.dpr;
                        if let Some(cr) = this.sign.creator.as_mut() {
                            let b = cr.pad_bounds.get();
                            let pt = (
                                (f32::from(ev.position.x) - f32::from(b.origin.x)).clamp(0.0, PAD_W),
                                (f32::from(ev.position.y) - f32::from(b.origin.y)).clamp(0.0, PAD_H),
                            );
                            cr.raw.push(Stroke {
                                points: vec![pt],
                                color: INKS[cr.ink].0,
                                width: cr.thickness.pad_width(),
                            });
                            cr.refresh_pad(dpr);
                        }
                        this.drag_mode = DragMode::SignPadDraw;
                        cx.notify();
                    }),
                )
                .child(img(c.pad.render_image()).size_full().object_fit(ObjectFit::Fill))
                .child(measure);

            let mut widths = div()
                .p(px(2.0))
                .rounded(px(7.0))
                .bg(theme.well)
                .border_1()
                .border_color(theme.hairline)
                .flex()
                .flex_row()
                .gap(px(2.0));
            for th in Thickness::ALL {
                let on = c.thickness == th;
                widths = widths.child(
                    div()
                        .id(SharedString::from(format!("th-{}", th.label())))
                        .h(px(26.0))
                        .px(px(10.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .cursor(CursorStyle::PointingHand)
                        .bg(if on { theme.surface } else { rgba(0x00000000) })
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                        .text_color(if on { theme.ink } else { theme.ink_muted })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(cr) = this.sign.creator.as_mut() {
                                    cr.thickness = th;
                                    for st in &mut cr.raw {
                                        st.width = th.pad_width();
                                    }
                                }
                                refresh_creator_all(this, cx);
                                cx.notify();
                            }),
                        )
                        .child(th.label()),
                );
            }

            let has_ink = !c.raw.is_empty();
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(pad)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(div().font_family(FONT_UI).text_size(px(12.0)).text_color(theme.ink_muted).child("Inchiostro"))
                        .child(swatches)
                        .child(div().ml(px(4.0)).font_family(FONT_UI).text_size(px(12.0)).text_color(theme.ink_muted).child("Tratto"))
                        .child(widths)
                        .child(div().flex_1())
                        .when(has_ink, |el| {
                            el.child(
                                div()
                                    .id("pad-undo")
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .items_center()
                                    .cursor(CursorStyle::PointingHand)
                                    .hover(|s| s.bg(theme.surface_hover))
                                    .font_family(FONT_UI)
                                    .text_size(px(12.0))
                                    .text_color(theme.ink)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(cr) = this.sign.creator.as_mut() {
                                            cr.raw.pop();
                                        }
                                        refresh_creator_all(this, cx);
                                        cx.notify();
                                    }))
                                    .child("Annulla tratto"),
                            )
                            .child(
                                div()
                                    .id("pad-clear")
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .items_center()
                                    .cursor(CursorStyle::PointingHand)
                                    .hover(|s| s.bg(theme.surface_hover))
                                    .font_family(FONT_UI)
                                    .text_size(px(12.0))
                                    .text_color(theme.ink)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(cr) = this.sign.creator.as_mut() {
                                            cr.raw.clear();
                                        }
                                        refresh_creator_all(this, cx);
                                        cx.notify();
                                    }))
                                    .child("Pulisci"),
                            )
                        }),
                )
                .into_any_element()
        }
        Tab::Digita => {
            let mut styles = div()
                .p(px(2.0))
                .rounded(px(7.0))
                .bg(theme.well)
                .border_1()
                .border_color(theme.hairline)
                .flex()
                .flex_row()
                .gap(px(2.0));
            for st in TypedStyle::ALL {
                let on = c.style == st;
                styles = styles.child(
                    div()
                        .id(SharedString::from(format!("st-{}", st.label())))
                        .h(px(26.0))
                        .px(px(12.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .cursor(CursorStyle::PointingHand)
                        .bg(if on { theme.surface } else { rgba(0x00000000) })
                        .font_family(FONT_UI)
                        .text_size(px(12.0))
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                        .text_color(if on { theme.ink } else { theme.ink_muted })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(cr) = this.sign.creator.as_mut() {
                                    cr.style = st;
                                }
                                refresh_creator_all(this, cx);
                                cx.notify();
                            }),
                        )
                        .child(st.label()),
                );
            }

            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .w(px(PAD_W))
                        .h(px(40.0))
                        .px(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme.well)
                        .border_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .child(viewer.sign.name_input.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(div().font_family(FONT_UI).text_size(px(12.0)).text_color(theme.ink_muted).child("Stile"))
                        .child(styles)
                        .child(div().ml(px(6.0)).font_family(FONT_UI).text_size(px(12.0)).text_color(theme.ink_muted).child("Inchiostro"))
                        .child(swatches),
                )
                .child(
                    div()
                        .w(px(PAD_W))
                        .h(px(PREVIEW_H))
                        .rounded(px(10.0))
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.border)
                        .child(img(c.typed.render_image()).size_full().object_fit(ObjectFit::Fill)),
                )
                .into_any_element()
        }
    };

    let on_date = c.include_date;
    let footer = div()
        .w_full()
        .pt(px(12.0))
        .border_t_1()
        .border_color(theme.hairline)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .id("sign-date-toggle")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .cursor(CursorStyle::PointingHand)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(cr) = this.sign.creator.as_mut() {
                            cr.include_date = !cr.include_date;
                        }
                        refresh_creator_all(this, cx);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .relative()
                        .w(px(30.0))
                        .h(px(18.0))
                        .rounded_full()
                        .bg(if on_date { theme.accent } else { theme.border })
                        .child(
                            div()
                                .absolute()
                                .top(px(2.0))
                                .left(px(if on_date { 14.0 } else { 2.0 }))
                                .size(px(14.0))
                                .rounded_full()
                                .bg(rgb(0xFFFFFF)),
                        ),
                )
                .child(div().font_family(FONT_UI).text_size(px(12.5)).text_color(theme.ink).child("Includi data"))
                .child(div().font_family(FONT_UI).text_size(px(12.0)).text_color(theme.ink_muted).child(date_text())),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id("sign-cancel")
                        .h(px(34.0))
                        .px(px(14.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .cursor(CursorStyle::PointingHand)
                        .hover(|s| s.bg(theme.surface_hover))
                        .font_family(FONT_UI)
                        .text_size(px(13.0))
                        .text_color(theme.ink)
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            request_close_creator(this, cx);
                            cx.notify();
                        }))
                        .child("Annulla"),
                )
                .child(
                    div()
                        .id("sign-accept")
                        .h(px(34.0))
                        .px(px(16.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .bg(if ready { theme.accent } else { theme.well })
                        .when(ready, |el| {
                            el.cursor(CursorStyle::PointingHand)
                                .hover(|s| s.bg(theme.accent_hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    save_creator(this, cx);
                                    cx.notify();
                                }))
                        })
                        .font_family(FONT_UI)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if ready { rgb(0xFFFFFF) } else { theme.ink_subtle })
                        .child("Salva e usa firma"),
                ),
        );

    Some(
        div()
            .id("sign-modal-scrim")
            .absolute()
            .inset_0()
            .bg(theme.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    request_close_creator(this, cx);
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(640.0))
                    .p(px(24.0))
                    .rounded(px(16.0))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .shadow(theme.modal_shadow())
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.ink)
                                    .child("Crea una firma"),
                            )
                            .child(tabs),
                    )
                    .child(body)
                    .child(footer),
            ),
    )
}

/// Appends placed signature overlays (plus live armed ghost preview) onto the viewport layer.
pub fn append_page_overlays(
    viewer: &Viewer,
    theme: &Theme,
    t: &DocTab,
    sx: f32,
    sy: f32,
    items: &mut Vec<AnyElement>,
    cx: &mut Context<Viewer>,
) {
    let focused = t.id == viewer.tab().id;
    let interactive = viewer.sign.active && focused;
    let dpr = t.layout.dpr.max(0.25);
    let scale = (t.layout.scale_q as f32 / 1000.0).max(0.001);
    let tab_id = t.id;
    let tab_gen = t.generation;

    // Live translucent ghost preview following the cursor when a signature is armed
    if interactive {
        if let (Some(armed_id), Some((htab, hpage, hcx, hcy))) = (viewer.sign.armed, viewer.sign.hover_target) {
            if htab == tab_id && hpage >= t.vis.0 && hpage < t.vis.1 {
                if let (Some(b), Some((pw, ph)), Some(asset), Some(thumb_img)) = (
                    t.layout.pages.get(hpage),
                    t.doc.as_ref().and_then(|d| d.sizes.get(hpage).copied()),
                    viewer.sign.asset(armed_id),
                    viewer.sign.thumbs.get(&armed_id),
                ) {
                    let (w_pt, h_pt) = asset.default_size_pt(pw, ph);
                    let x_pt = (hcx - w_pt * 0.5).clamp(0.0, (pw - w_pt).max(0.0));
                    let y_pt = (hcy - h_pt * 0.5).clamp(0.0, (ph - h_pt).max(0.0));
                    let x = (b.x as f32 + x_pt * scale) / dpr - sx;
                    let y = (b.y as f32 + y_pt * scale) / dpr - sy;
                    let (w, h) = (w_pt * scale / dpr, h_pt * scale / dpr);
                    items.push(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(y))
                            .w(px(w))
                            .h(px(h))
                            .rounded(px(4.0))
                            .bg(theme.accent_soft)
                            .border_1()
                            .border_color(theme.accent)
                            .opacity(0.65)
                            .child(img(thumb_img.render_image()).size_full().object_fit(ObjectFit::Contain))
                            .into_any_element(),
                    );
                }
            }
        }
    }

    let Some(draft) = viewer.sign.draft(t.id, t.generation) else {
        return;
    };

    for pl in &draft.placed {
        if pl.page < t.vis.0 || pl.page >= t.vis.1 {
            continue;
        }
        let Some(b) = t.layout.pages.get(pl.page) else { continue };
        let x = (b.x as f32 + pl.x_pt * scale) / dpr - sx;
        let y = (b.y as f32 + pl.y_pt * scale) / dpr - sy;
        let (w, h) = (pl.w_pt * scale / dpr, pl.h_pt * scale / dpr);
        let id = pl.id;
        let selected = interactive && draft.selected == Some(id);
        let start_pt = (pl.x_pt, pl.y_pt);
        let start_w = pl.w_pt;

        let mut ink = div()
            .id(SharedString::from(format!("sig-{id}")))
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(w))
            .h(px(h));

        if let Some((_, _, px_img)) = draft.rasters.get(&id) {
            ink = ink.child(img(px_img.render_image()).size_full().object_fit(ObjectFit::Fill));
        }
        if interactive {
            ink = ink
                .rounded(px(3.0))
                .border_color(if selected { theme.accent } else { theme.accent_border })
                .cursor(CursorStyle::OpenHand)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.sign.snapshot_for_undo(tab_id, tab_gen);
                        if let Some(dr) = this.sign.drafts.get_mut(&tab_id) {
                            dr.selected = Some(id);
                        }
                        this.sign.armed = None;
                        this.sign.hover_target = None;
                        this.drag_mode = DragMode::SignMove {
                            id,
                            start_mouse: (f32::from(ev.position.x), f32::from(ev.position.y)),
                            start_pt,
                        };
                        cx.notify();
                    }),
                );
            ink = if selected { ink.border_2() } else { ink.border_1() };
        }
        items.push(ink.into_any_element());

        if selected {
            items.push(
                div()
                    .id(SharedString::from(format!("sig-handle-{id}")))
                    .absolute()
                    .left(px(x + w - 7.0))
                    .top(px(y + h - 7.0))
                    .size(px(14.0))
                    .rounded(px(4.0))
                    .bg(rgb(0xFFFFFF))
                    .border_2()
                    .border_color(theme.accent)
                    .cursor(CursorStyle::ResizeUpLeftDownRight)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.sign.snapshot_for_undo(tab_id, tab_gen);
                            this.drag_mode = DragMode::SignResize {
                                id,
                                start_mouse: (f32::from(ev.position.x), f32::from(ev.position.y)),
                                start_w,
                            };
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
            );
            items.push(
                div()
                    .id(SharedString::from(format!("sig-rm-{id}")))
                    .absolute()
                    .left(px(x + w - 10.0))
                    .top(px(y - 10.0))
                    .size(px(20.0))
                    .rounded_full()
                    .bg(theme.danger)
                    .border_2()
                    .border_color(theme.surface)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::PointingHand)
                    .tooltip(tooltip("Rimuovi firma dalla pagina", Some("Canc")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.sign.remove_placed(tab_id, id);
                        cx.notify();
                    }))
                    .child(icon(icons::X, px(11.0), rgb(0xFFFFFF)))
                    .into_any_element(),
            );
        }
    }
}

// ============================================================================
// Snapshot Scenes
// ============================================================================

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
    vec![
        Stroke { points: wave, color: INKS[1].0, width: Thickness::Media.pad_width() },
        Stroke { points: flourish, color: INKS[1].0, width: Thickness::Media.pad_width() },
    ]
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

pub fn scene_firma(s: &mut Viewer) {
    demo_library(s);
    s.sign.active = true;
    let ids: Vec<u64> = s.sign.assets.iter().map(|a| a.id).collect();
    if let Some((pw, ph)) = s.tab().doc.as_ref().and_then(|d| d.sizes.first().copied()) {
        if let Some(a) = ids.first() {
            place_at(s, *a, 0, pw * 0.30, ph * 0.22);
        }
        if let Some(a) = ids.get(1) {
            place_at(s, *a, 0, pw * 0.68, ph * 0.36);
        }
    }
    sync(s);
    s.tabs.active_mut().dirty = true;
}

pub fn scene_crea(s: &mut Viewer, cx: &mut Context<Viewer>) {
    scene_firma(s);
    open_creator(s, cx);
    if let Some(c) = s.sign.creator.as_mut() {
        c.raw = demo_drawing();
        c.ink = 1;
    }
    refresh_creator_all(s, cx);
}
