//! Content-stream interpreter: turns a page into a resolution-independent display list.
//!
//! All geometry in the display list lives in "page space": points, y down, origin at the top
//! left corner of the crop box. Colours are resolved to sRGB at interpretation time and glyph
//! outlines are shared `Arc`s, so replaying the list at any zoom / for any tile is cheap.

use std::sync::Arc;

use super::color::{default_cmyk, ColorSpace};
use super::document::Document;
use super::font::{Font, GlyphOutline};
use super::geom::{Matrix, Path, Rect};
use super::image::ImageSource;
use super::object::{Dict, Lexer, Obj, Stream, Token};
use super::raster::StrokeStyle;
use super::text::{PageText, RawGlyph};
use super::Pdf;

pub const NO_CLIP: u32 = u32::MAX;

pub struct ClipNode {
    pub parent: u32,
    pub path: Path,
    pub even_odd: bool,
    /// Set when the clip path is an axis-aligned rectangle.
    pub rect: Option<Rect>,
    /// Intersection of the bounds of this clip and all its ancestors.
    pub bbox: Rect,
}

pub struct GlyphRun {
    /// Linear part of the glyph-space (em, y up) -> page-space transform.
    pub lin: [f32; 4],
    pub glyphs: Vec<(Arc<GlyphOutline>, f32, f32)>,
}

pub enum Item {
    Fill { path: Path, even_odd: bool, color: [u8; 4] },
    Stroke { path: Path, style: StrokeStyle, color: [u8; 4], exact_width: bool },
    Glyphs { run: GlyphRun, color: [u8; 4] },
    /// `m` maps the unit square (u right, v down) to page space.
    Image { img: Arc<ImageSource>, m: [f32; 6], alpha: u8 },
    Stencil { img: Arc<ImageSource>, m: [f32; 6], color: [u8; 4] },
    /// Transparency group painted as a whole with `alpha`; `end` is the index of the matching
    /// `EndGroup` entry.
    BeginGroup { alpha: u8, end: usize },
    EndGroup,
}

pub struct Entry {
    pub bbox: Rect,
    pub clip: u32,
    pub item: Item,
}

pub struct DisplayList {
    pub width: f32,
    pub height: f32,
    pub items: Vec<Entry>,
    pub clips: Vec<ClipNode>,
    pub text: String,
    pub glyph_count: usize,
    pub image_count: usize,
    pub path_count: usize,
}

impl DisplayList {
    /// Approximate heap footprint in bytes (for cache accounting).
    pub fn bytes(&self) -> usize {
        let mut n = self.items.len() * std::mem::size_of::<Entry>() + self.clips.len() * std::mem::size_of::<ClipNode>() + self.text.len();
        for e in &self.items {
            n += match &e.item {
                Item::Fill { path, .. } | Item::Stroke { path, .. } => path.pts.len() * 8 + path.verbs.len(),
                Item::Glyphs { run, .. } => run.glyphs.len() * 16,
                _ => 0,
            };
        }
        for c in &self.clips {
            n += c.path.pts.len() * 8 + c.path.verbs.len();
        }
        n
    }
}

#[derive(Clone)]
struct GState {
    ctm: Matrix,
    clip: u32,
    fill_cs: Arc<ColorSpace>,
    stroke_cs: Arc<ColorSpace>,
    fill: [u8; 3],
    stroke: [u8; 3],
    fill_none: bool,
    stroke_none: bool,
    fill_alpha: f32,
    stroke_alpha: f32,
    lw: f32,
    cap: u8,
    join: u8,
    miter: f32,
    dash: Vec<f32>,
    dash_phase: f32,
    font: Option<Arc<Font>>,
    fs: f64,
    tc: f64,
    tw: f64,
    th: f64,
    tl: f64,
    rise: f64,
    tr: u8,
}

struct Res<'a> {
    dict: Arc<Dict>,
    parent: Option<&'a Res<'a>>,
}

impl<'a> Res<'a> {
    /// Finds `name` in resource category `cat`; returns the raw (unresolved) entry and the
    /// category dictionary.
    fn find(&self, doc: &Document, cat: &str, name: &str) -> Option<(Obj, Arc<Dict>)> {
        let mut cur = Some(self);
        while let Some(r) = cur {
            if let Some(cd) = doc.get_dict(&r.dict, cat) {
                if let Some(o) = cd.get(name) {
                    return Some((o.clone(), cd));
                }
            }
            cur = r.parent;
        }
        None
    }
}

struct Interp<'a> {
    pdf: &'a Pdf,
    doc: &'a Document,
    dl: DisplayList,
    gs: GState,
    stack: Vec<GState>,
    path: Path,
    pending_clip: Option<bool>,
    tm: Matrix,
    tlm: Matrix,
    hidden: u32,
    mc_stack: Vec<bool>,
    render_graphics: bool,
    collect_text: bool,
    raw_glyphs: Option<Vec<RawGlyph>>,
    text_last: Option<(f32, f32)>,
    dev_gray: Arc<ColorSpace>,
    dev_rgb: Arc<ColorSpace>,
    dev_cmyk: Arc<ColorSpace>,
    op_budget: u64,
    ignore_color: bool,
}

fn num(ops: &[Obj], i: usize) -> f64 {
    ops.get(i).and_then(|o| o.as_num()).unwrap_or(0.0)
}

fn rgba(rgb: [u8; 3], alpha: f32) -> [u8; 4] {
    [rgb[0], rgb[1], rgb[2], (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8]
}

/// Interprets page `index` into a display list (including annotation appearance streams).
pub fn interpret(pdf: &Pdf, index: usize, collect_text: bool) -> DisplayList {
    interpret_with_options(pdf, index, collect_text, true)
}

/// Interprets page `index` into a display list, optionally drawing annotation `/AP` streams.
pub fn interpret_with_options(pdf: &Pdf, index: usize, collect_text: bool, render_annotations: bool) -> DisplayList {
    run_page(pdf, index, true, collect_text, false, render_annotations).0
}

/// Extracts positioned, selectable text for page `index` without decoding images or outlines.
pub fn extract_text(pdf: &Pdf, index: usize) -> PageText {
    let raw = run_page(pdf, index, false, false, true, false).1.unwrap_or_default();
    PageText::from_raw(raw)
}

fn run_page(
    pdf: &Pdf,
    index: usize,
    render_graphics: bool,
    collect_text: bool,
    collect_layout: bool,
    render_annotations: bool,
) -> (DisplayList, Option<Vec<RawGlyph>>) {
    let doc = &pdf.doc;
    let Some(page) = doc.pages.get(index) else {
        return (
            DisplayList { width: 1.0, height: 1.0, items: Vec::new(), clips: Vec::new(), text: String::new(), glyph_count: 0, image_count: 0, path_count: 0 },
            collect_layout.then(Vec::new),
        );
    };
    let (w, h) = page.size();
    let (w, h) = (w as f32, h as f32);
    let dev_gray = Arc::new(ColorSpace::Gray);
    let page_rect = Rect::new(0.0, 0.0, w, h);
    let mut root_path = Path::new();
    root_path.move_to(0.0, 0.0);
    root_path.line_to(w, 0.0);
    root_path.line_to(w, h);
    root_path.line_to(0.0, h);
    root_path.close();
    let mut it = Interp {
        pdf,
        doc,
        dl: DisplayList {
            width: w,
            height: h,
            items: Vec::new(),
            clips: vec![ClipNode { parent: NO_CLIP, path: root_path, even_odd: false, rect: Some(page_rect), bbox: page_rect }],
            text: String::new(),
            glyph_count: 0,
            image_count: 0,
            path_count: 0,
        },
        gs: GState {
            ctm: page.base_matrix(),
            clip: 0,
            fill_cs: dev_gray.clone(),
            stroke_cs: dev_gray.clone(),
            fill: [0, 0, 0],
            stroke: [0, 0, 0],
            fill_none: false,
            stroke_none: false,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            lw: 1.0,
            cap: 0,
            join: 0,
            miter: 10.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            font: None,
            fs: 0.0,
            tc: 0.0,
            tw: 0.0,
            th: 1.0,
            tl: 0.0,
            rise: 0.0,
            tr: 0,
        },
        stack: Vec::new(),
        path: Path::new(),
        pending_clip: None,
        tm: Matrix::IDENTITY,
        tlm: Matrix::IDENTITY,
        hidden: 0,
        mc_stack: Vec::new(),
        render_graphics,
        collect_text,
        raw_glyphs: collect_layout.then(Vec::new),
        text_last: None,
        dev_gray,
        dev_rgb: Arc::new(ColorSpace::Rgb(None)),
        dev_cmyk: Arc::new(ColorSpace::Cmyk(default_cmyk())),
        op_budget: 50_000_000,
        ignore_color: false,
    };
    let content = doc.page_content(page);
    let res = Res { dict: doc.page_resources(page).unwrap_or_default(), parent: None };
    it.run(&content, &res, 0);
    if render_annotations && render_graphics {
        it.render_annotations(page, &res);
    }
    (it.dl, it.raw_glyphs)
}

impl<'a> Interp<'a> {
    fn push(&mut self, bbox: Rect, item: Item) {
        if self.hidden > 0 {
            return;
        }
        let clip = self.gs.clip;
        let cb = self.dl.clips[clip as usize].bbox;
        let b = bbox.intersect(&cb);
        if b.is_empty() {
            return;
        }
        self.dl.items.push(Entry { bbox: b, clip, item });
    }

    fn push_clip(&mut self, path: Path, even_odd: bool) {
        if path.is_empty() {
            return;
        }
        let parent = self.gs.clip;
        let pb = self.dl.clips[parent as usize].bbox;
        let rect = path.as_rect();
        if let Some(r) = rect {
            // A rectangle containing everything already visible is a no-op.
            if r.x0 <= pb.x0 && r.y0 <= pb.y0 && r.x1 >= pb.x1 && r.y1 >= pb.y1 {
                return;
            }
        }
        let bbox = path.bounds().intersect(&pb);
        self.dl.clips.push(ClipNode { parent, path, even_odd, rect, bbox });
        self.gs.clip = (self.dl.clips.len() - 1) as u32;
    }

    fn run(&mut self, data: &[u8], res: &Res, depth: u32) {
        let mut lx = Lexer::new(data, 0);
        let mut ops: Vec<Obj> = Vec::with_capacity(8);
        loop {
            if self.op_budget == 0 {
                return;
            }
            self.op_budget -= 1;
            let tok = lx.next();
            match tok {
                Token::Eof => break,
                Token::Keyword(k) => match &k[..] {
                    b"true" => ops.push(Obj::Bool(true)),
                    b"false" => ops.push(Obj::Bool(false)),
                    b"null" => ops.push(Obj::Null),
                    b"BI" => {
                        skip_inline_image(&mut lx);
                        ops.clear();
                    }
                    _ => {
                        self.op(&k, &ops, res, depth);
                        ops.clear();
                    }
                },
                Token::ArrayEnd | Token::DictEnd => {}
                t => {
                    if let Some(o) = lx.parse_from(t, false, 0) {
                        if ops.len() < 64 {
                            ops.push(o);
                        }
                    }
                }
            }
        }
    }

    fn op(&mut self, k: &[u8], ops: &[Obj], res: &Res, depth: u32) {
        match k {
            // ---- graphics state
            b"q" => {
                if self.stack.len() < 512 {
                    self.stack.push(self.gs.clone());
                }
            }
            b"Q" => {
                if let Some(g) = self.stack.pop() {
                    self.gs = g;
                }
            }
            b"cm" => {
                let m = Matrix::new(num(ops, 0), num(ops, 1), num(ops, 2), num(ops, 3), num(ops, 4), num(ops, 5));
                self.gs.ctm = m.then(&self.gs.ctm);
            }
            b"w" => self.gs.lw = num(ops, 0) as f32,
            b"J" => self.gs.cap = num(ops, 0) as u8,
            b"j" => self.gs.join = num(ops, 0) as u8,
            b"M" => self.gs.miter = num(ops, 0) as f32,
            b"d" => {
                self.gs.dash = dash_array(ops.first());
                self.gs.dash_phase = num(ops, 1) as f32;
            }
            b"gs" => {
                if let Some(name) = ops.first().and_then(|o| o.as_name()) {
                    if let Some((o, _)) = res.find(self.doc, "ExtGState", name) {
                        if let Obj::Dict(d) = self.doc.resolve(&o) {
                            self.ext_gstate(&d);
                        }
                    }
                }
            }
            // ---- path construction
            b"m" => self.path.move_to(num(ops, 0) as f32, num(ops, 1) as f32),
            b"l" => self.path.line_to(num(ops, 0) as f32, num(ops, 1) as f32),
            b"c" => self.path.cubic_to(num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32, num(ops, 3) as f32, num(ops, 4) as f32, num(ops, 5) as f32),
            b"v" => {
                let p = self.path.last_point().unwrap_or([0.0, 0.0]);
                self.path.cubic_to(p[0], p[1], num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32, num(ops, 3) as f32);
            }
            b"y" => {
                let (x, y) = (num(ops, 2) as f32, num(ops, 3) as f32);
                self.path.cubic_to(num(ops, 0) as f32, num(ops, 1) as f32, x, y, x, y);
            }
            b"h" => self.path.close(),
            b"re" => {
                let (x, y, w, h) = (num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32, num(ops, 3) as f32);
                self.path.move_to(x, y);
                self.path.line_to(x + w, y);
                self.path.line_to(x + w, y + h);
                self.path.line_to(x, y + h);
                self.path.close();
            }
            // ---- path painting
            b"f" | b"F" => self.paint(Some(false), false, false),
            b"f*" => self.paint(Some(true), false, false),
            b"S" => self.paint(None, true, false),
            b"s" => self.paint(None, true, true),
            b"B" => self.paint(Some(false), true, false),
            b"B*" => self.paint(Some(true), true, false),
            b"b" => self.paint(Some(false), true, true),
            b"b*" => self.paint(Some(true), true, true),
            b"n" => self.paint(None, false, false),
            b"W" => self.pending_clip = Some(false),
            b"W*" => self.pending_clip = Some(true),
            // ---- colour
            b"g" if self.render_graphics && !self.ignore_color => self.set_color(true, self.dev_gray.clone(), &[num(ops, 0) as f32]),
            b"G" if self.render_graphics && !self.ignore_color => self.set_color(false, self.dev_gray.clone(), &[num(ops, 0) as f32]),
            b"rg" if self.render_graphics && !self.ignore_color => self.set_color(true, self.dev_rgb.clone(), &[num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32]),
            b"RG" if self.render_graphics && !self.ignore_color => self.set_color(false, self.dev_rgb.clone(), &[num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32]),
            b"k" if self.render_graphics && !self.ignore_color => self.set_color(true, self.dev_cmyk.clone(), &[num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32, num(ops, 3) as f32]),
            b"K" if self.render_graphics && !self.ignore_color => self.set_color(false, self.dev_cmyk.clone(), &[num(ops, 0) as f32, num(ops, 1) as f32, num(ops, 2) as f32, num(ops, 3) as f32]),
            b"cs" | b"CS" if self.render_graphics && !self.ignore_color => {
                if let Some(name) = ops.first().and_then(|o| o.as_name()) {
                    let cs = match name {
                        "DeviceGray" | "G" => self.dev_gray.clone(),
                        "DeviceRGB" | "RGB" => self.dev_rgb.clone(),
                        "DeviceCMYK" | "CMYK" => self.dev_cmyk.clone(),
                        "Pattern" => Arc::new(ColorSpace::Pattern(None)),
                        _ => match res.find(self.doc, "ColorSpace", name) {
                            Some((o, cd)) => ColorSpace::parse(self.doc, &o, Some(&cd), &self.pdf.cs_cache, 0),
                            None => self.dev_gray.clone(),
                        },
                    };
                    let init = cs.initial_color();
                    self.set_color(k == b"cs", cs, &init);
                }
            }
            b"sc" | b"scn" | b"SC" | b"SCN" if self.render_graphics && !self.ignore_color => {
                let fill = k[0] == b's';
                let comps: Vec<f32> = ops.iter().filter_map(|o| o.as_num()).map(|v| v as f32).collect();
                let cs = if fill { self.gs.fill_cs.clone() } else { self.gs.stroke_cs.clone() };
                let pattern = matches!(ops.last(), Some(Obj::Name(_)));
                self.set_color(fill, cs, &comps);
                if pattern {
                    if fill {
                        self.gs.fill_none = true;
                    } else {
                        self.gs.stroke_none = true;
                    }
                }
            }
            // ---- Type 3 glyph metrics
            b"d0" => {}
            b"d1" => self.ignore_color = true,
            // ---- text
            b"BT" => {
                self.tm = Matrix::IDENTITY;
                self.tlm = Matrix::IDENTITY;
            }
            b"ET" => {}
            b"Tf" => {
                self.gs.fs = num(ops, 1);
                if let Some(name) = ops.first().and_then(|o| o.as_name()) {
                    self.gs.font = res.find(self.doc, "Font", name).and_then(|(o, _)| self.pdf.font(&o));
                }
            }
            b"Tc" => self.gs.tc = num(ops, 0),
            b"Tw" => self.gs.tw = num(ops, 0),
            b"Tz" => self.gs.th = num(ops, 0) / 100.0,
            b"TL" => self.gs.tl = num(ops, 0),
            b"Tr" => self.gs.tr = num(ops, 0) as u8,
            b"Ts" => self.gs.rise = num(ops, 0),
            b"Td" => self.text_move(num(ops, 0), num(ops, 1)),
            b"TD" => {
                self.gs.tl = -num(ops, 1);
                self.text_move(num(ops, 0), num(ops, 1));
            }
            b"Tm" => {
                self.tlm = Matrix::new(num(ops, 0), num(ops, 1), num(ops, 2), num(ops, 3), num(ops, 4), num(ops, 5));
                self.tm = self.tlm;
            }
            b"T*" => self.text_move(0.0, -self.gs.tl),
            b"Tj" => {
                if let Some(s) = ops.first().and_then(|o| o.as_str()) {
                    self.show(&[TextPart::Str(s)], res, depth);
                }
            }
            b"'" => {
                self.text_move(0.0, -self.gs.tl);
                if let Some(s) = ops.first().and_then(|o| o.as_str()) {
                    self.show(&[TextPart::Str(s)], res, depth);
                }
            }
            b"\"" => {
                self.gs.tw = num(ops, 0);
                self.gs.tc = num(ops, 1);
                self.text_move(0.0, -self.gs.tl);
                if let Some(s) = ops.get(2).and_then(|o| o.as_str()) {
                    self.show(&[TextPart::Str(s)], res, depth);
                }
            }
            b"TJ" => {
                if let Some(a) = ops.first().and_then(|o| o.as_array()) {
                    let parts: Vec<TextPart> = a
                        .iter()
                        .filter_map(|o| match o {
                            Obj::Str(s) => Some(TextPart::Str(s)),
                            Obj::Int(i) => Some(TextPart::Adjust(*i as f64)),
                            Obj::Real(r) => Some(TextPart::Adjust(*r)),
                            _ => None,
                        })
                        .collect();
                    self.show(&parts, res, depth);
                }
            }
            // ---- XObjects
            b"Do" => {
                if let Some(name) = ops.first().and_then(|o| o.as_name()) {
                    if let Some((o, _)) = res.find(self.doc, "XObject", name) {
                        self.xobject(&o, res, depth);
                    }
                }
            }
            // ---- marked content
            b"BMC" => self.mc_stack.push(false),
            b"BDC" => {
                let mut hide = false;
                if ops.first().and_then(|o| o.as_name()) == Some("OC") {
                    if let Some(name) = ops.get(1).and_then(|o| o.as_name()) {
                        if let Some((Obj::Ref(n, _), _)) = res.find(self.doc, "Properties", name) {
                            hide = self.pdf.oc_off.contains(&n);
                        }
                    }
                }
                if hide {
                    self.hidden += 1;
                }
                self.mc_stack.push(hide);
            }
            b"EMC" => {
                if self.mc_stack.pop() == Some(true) {
                    self.hidden = self.hidden.saturating_sub(1);
                }
            }
            _ => {}
        }
    }

    fn ext_gstate(&mut self, d: &Dict) {
        let doc = self.doc;
        for (key, val) in &d.0 {
            let v = doc.resolve(val);
            match &**key {
                "LW" => self.gs.lw = v.as_num().unwrap_or(1.0) as f32,
                "LC" => self.gs.cap = v.as_int().unwrap_or(0) as u8,
                "LJ" => self.gs.join = v.as_int().unwrap_or(0) as u8,
                "ML" => self.gs.miter = v.as_num().unwrap_or(10.0) as f32,
                "CA" => self.gs.stroke_alpha = v.as_num().unwrap_or(1.0) as f32,
                "ca" => self.gs.fill_alpha = v.as_num().unwrap_or(1.0) as f32,
                "D" => {
                    if let Some(a) = v.as_array() {
                        self.gs.dash = dash_array(a.first().map(|o| doc.resolve(o)).as_ref());
                        self.gs.dash_phase = a.get(1).map(|o| doc.resolve(o)).and_then(|o| o.as_num()).unwrap_or(0.0) as f32;
                    }
                }
                "Font" => {
                    if let Some(a) = v.as_array() {
                        if let Some(f) = a.first() {
                            self.gs.font = self.pdf.font(f);
                        }
                        self.gs.fs = a.get(1).map(|o| doc.resolve(o)).and_then(|o| o.as_num()).unwrap_or(self.gs.fs);
                    }
                }
                _ => {}
            }
        }
    }

    fn set_color(&mut self, fill: bool, cs: Arc<ColorSpace>, comps: &[f32]) {
        let none = matches!(&*cs, ColorSpace::Pattern(_));
        let rgb = cs.to_rgb(comps);
        if fill {
            self.gs.fill = rgb;
            self.gs.fill_cs = cs;
            self.gs.fill_none = none;
        } else {
            self.gs.stroke = rgb;
            self.gs.stroke_cs = cs;
            self.gs.stroke_none = none;
        }
    }

    fn stroke_style(&self) -> StrokeStyle {
        let s = self.gs.ctm.mean_scale() as f32;
        StrokeStyle {
            width: self.gs.lw.max(0.0) * s,
            cap: self.gs.cap.min(2),
            join: self.gs.join.min(2),
            miter: self.gs.miter.max(1.0),
            dash: self.gs.dash.iter().map(|d| d * s).collect(),
            dash_phase: self.gs.dash_phase * s,
        }
    }

    fn paint(&mut self, fill: Option<bool>, stroke: bool, close: bool) {
        if !self.render_graphics {
            if let Some(eo) = self.pending_clip.take() {
                if !self.path.is_empty() {
                    if close {
                        self.path.close();
                    }
                    let dev = self.path.transformed(&self.gs.ctm);
                    self.push_clip(dev, eo);
                }
            }
            self.path.clear();
            return;
        }
        if close {
            self.path.close();
        }
        if !self.path.is_empty() {
            let need_dev = self.pending_clip.is_some() || (self.hidden == 0 && (fill.is_some() || stroke));
            if need_dev {
                let dev = self.path.transformed(&self.gs.ctm);
                let b = dev.bounds();
                let do_fill = fill.is_some() && !self.gs.fill_none && self.gs.fill_alpha > 0.001;
                let do_stroke = stroke && !self.gs.stroke_none && self.gs.stroke_alpha > 0.001;
                let clip = self.pending_clip;
                if do_stroke {
                    let style = self.stroke_style();
                    let grow = style.width * 0.5 * if style.join == 0 { style.miter.min(4.0) } else { 1.0 } + 1.0;
                    let color = rgba(self.gs.stroke, self.gs.stroke_alpha);
                    if do_fill {
                        let fc = rgba(self.gs.fill, self.gs.fill_alpha);
                        self.dl.path_count += 1;
                        self.push(b, Item::Fill { path: dev.clone(), even_odd: fill == Some(true), color: fc });
                    }
                    self.dl.path_count += 1;
                    if clip.is_some() {
                        self.push(b.inflate(grow), Item::Stroke { path: dev.clone(), style, color, exact_width: false });
                    } else {
                        self.push(b.inflate(grow), Item::Stroke { path: dev, style, color, exact_width: false });
                        self.path.clear();
                        return;
                    }
                } else if do_fill {
                    let fc = rgba(self.gs.fill, self.gs.fill_alpha);
                    self.dl.path_count += 1;
                    if clip.is_some() {
                        self.push(b, Item::Fill { path: dev.clone(), even_odd: fill == Some(true), color: fc });
                    } else {
                        self.push(b, Item::Fill { path: dev, even_odd: fill == Some(true), color: fc });
                        self.path.clear();
                        return;
                    }
                }
                if let Some(eo) = clip {
                    self.push_clip(dev, eo);
                }
            }
        }
        self.pending_clip = None;
        self.path.clear();
    }

    fn text_move(&mut self, tx: f64, ty: f64) {
        self.tlm = Matrix::translate(tx, ty).then(&self.tlm);
        self.tm = self.tlm;
    }

    fn show(&mut self, parts: &[TextPart], res: &Res, depth: u32) {
        let Some(font) = self.gs.font.clone() else { return };
        let type3 = font.type3().cloned();
        let (fs, th, tc, tw, rise) = (self.gs.fs, self.gs.th, self.gs.tc, self.gs.tw, self.gs.rise);
        let ctm = self.gs.ctm;
        let m0 = Matrix::new(fs * th, 0.0, 0.0, fs, 0.0, rise).then(&self.tm).then(&ctm);
        let lin = [m0.a as f32, m0.b as f32, m0.c as f32, m0.d as f32];
        let tr = self.gs.tr;
        let visible = self.render_graphics && self.hidden == 0 && tr != 3 && tr != 7 && font.has_outlines() && m0.det().abs() > 1e-12;
        let collect = self.collect_text && self.hidden == 0;
        let collect_raw = self.raw_glyphs.is_some() && self.hidden == 0 && m0.det().abs() > 1e-12;
        let clip_bbox = if collect_raw {
            self.dl.clips[self.gs.clip as usize].bbox.inflate(2.0)
        } else {
            Rect::EMPTY
        };
        let ascent = font.ascent();
        let descent = font.descent();
        let space_w_em = font.space_width();
        let mut glyphs: Vec<(Arc<GlyphOutline>, f32, f32)> = Vec::new();
        let mut type3_draws: Vec<(u8, Matrix)> = Vec::new();
        let mut raw_out: Vec<RawGlyph> = Vec::new();
        let mut bbox = Rect::EMPTY;
        let mut tm = self.tm;
        let size = (lin[2].hypot(lin[3])).max(0.01);
        let horiz_scale = (lin[0].hypot(lin[1])).max(0.01);
        let space_width = space_w_em * horiz_scale;
        let mut text = String::new();
        let mut last = self.text_last;
        for part in parts {
            match part {
                TextPart::Adjust(a) => {
                    tm = Matrix::translate(-a / 1000.0 * fs * th, 0.0).then(&tm);
                }
                TextPart::Str(s) => {
                    font.codes(s, |code, nbytes| {
                        let t = tm.then(&ctm);
                        let (ox, oy) = t.apply(0.0, rise);
                        let (ox, oy) = (ox as f32, oy as f32);
                        if visible {
                            if let Some(t3) = &type3 {
                                let glyph_ctm = t3
                                    .font_matrix
                                    .then(&Matrix::new(fs * th, 0.0, 0.0, fs, 0.0, rise))
                                    .then(&tm)
                                    .then(&ctm);
                                type3_draws.push(((code & 255) as u8, glyph_ctm));
                            } else if let Some(g) = font.glyph_for_code(code) {
                                let b = g.bounds;
                                for (gx, gy) in [(b.x0, b.y0), (b.x1, b.y0), (b.x0, b.y1), (b.x1, b.y1)] {
                                    bbox.add(lin[0] * gx + lin[2] * gy + ox, lin[1] * gx + lin[3] * gy + oy);
                                }
                                glyphs.push((g, ox, oy));
                            }
                        }
                        let w = font.width(code) as f64;
                        let is_space = nbytes == 1 && code == 32;
                        let mut tx = w * fs + tc;
                        if is_space {
                            tx += tw;
                        }
                        if collect {
                            if let Some((lx, ly)) = last {
                                let dy = (oy - ly).abs();
                                let dx = ox - lx;
                                if dy > size * 0.6 {
                                    text.push('\n');
                                } else if dx > (space_width * 0.5).clamp(size * 0.11, size * 0.145) || dx < -size {
                                    text.push(' ');
                                }
                            }
                            match font.unicode(code) {
                                Some(u) => text.push_str(&u),
                                None => text.push('\u{FFFD}'),
                            }
                        }
                        if collect_raw {
                            let uni = font.unicode(code).or_else(|| (is_space && (w > 0.0 || tw != 0.0)).then(|| " ".to_string()));
                            if let Some(u) = uni {
                                if !u.is_empty() {
                                    let adv = if is_space { tx * th } else { w * fs * th };
                                    let (gx1, gy1) = t.apply(adv, rise);
                                    let (gx1, gy1) = (gx1 as f32, gy1 as f32);
                                    let extra_tc = if !is_space && tc > 0.0 {
                                        let (nx, ny) = t.apply(tx * th, rise);
                                        ((nx as f32 - gx1).hypot(ny as f32 - gy1)).max(0.0)
                                    } else {
                                        0.0
                                    };
                                    let mut gr = Rect::EMPTY;
                                    for &(px, py) in &[
                                        (ox + lin[2] * descent, oy + lin[3] * descent),
                                        (ox + lin[2] * ascent, oy + lin[3] * ascent),
                                        (gx1 + lin[2] * descent, gy1 + lin[3] * descent),
                                        (gx1 + lin[2] * ascent, gy1 + lin[3] * ascent),
                                    ] {
                                        gr.add(px, py);
                                    }
                                    if gr.is_empty() || gr.intersects(&clip_bbox) {
                                        raw_out.push(RawGlyph {
                                            text: u,
                                            origin: [ox, oy],
                                            end: [gx1, gy1],
                                            up: [lin[2], lin[3]],
                                            ascent,
                                            descent,
                                            font_size: size,
                                            extra_tc,
                                            space_width,
                                            is_space,
                                        });
                                    }
                                }
                            }
                        }
                        tm = Matrix::translate(tx * th, 0.0).then(&tm);
                        if collect {
                            let (ex, ey) = tm.then(&ctm).apply(0.0, rise);
                            last = Some((ex as f32, ey as f32));
                        }
                    });
                }
            }
        }
        self.tm = tm;
        if collect {
            self.dl.text.push_str(&text);
            self.text_last = last;
        }
        if let Some(dest) = &mut self.raw_glyphs {
            dest.extend(raw_out);
        }
        if let Some(t3) = type3 {
            if !type3_draws.is_empty() && depth < 16 {
                for (code, glyph_ctm) in type3_draws {
                    let Some(bytes) = t3.char_proc_bytes(self.doc, code) else { continue };
                    let saved_gs = self.gs.clone();
                    let saved_depth = self.stack.len();
                    let saved_path = std::mem::take(&mut self.path);
                    let saved_pending_clip = self.pending_clip.take();
                    let saved_tm = (self.tm, self.tlm);
                    let saved_ignore = self.ignore_color;
                    let saved_collect = self.collect_text;
                    let saved_raw = self.raw_glyphs.take();
                    self.gs.ctm = glyph_ctm;
                    self.ignore_color = false;
                    self.collect_text = false;
                    match &t3.resources {
                        Some(d) => self.run(&bytes, &Res { dict: d.clone(), parent: Some(res) }, depth + 1),
                        None => self.run(&bytes, res, depth + 1),
                    }
                    self.dl.glyph_count += 1;
                    self.raw_glyphs = saved_raw;
                    self.collect_text = saved_collect;
                    self.ignore_color = saved_ignore;
                    self.tm = saved_tm.0;
                    self.tlm = saved_tm.1;
                    self.pending_clip = saved_pending_clip;
                    self.path = saved_path;
                    self.stack.truncate(saved_depth);
                    self.gs = saved_gs;
                }
            }
            return;
        }
        if glyphs.is_empty() || bbox.is_empty() {
            return;
        }
        self.dl.glyph_count += glyphs.len();
        let fill = matches!(tr, 0 | 2 | 4 | 6) && !self.gs.fill_none && self.gs.fill_alpha > 0.001;
        let stroke = matches!(tr, 1 | 2 | 5 | 6) && !self.gs.stroke_none && self.gs.stroke_alpha > 0.001;
        if stroke {
            let mut path = Path::new();
            for (g, ox, oy) in &glyphs {
                let m = Matrix::new(lin[0] as f64, lin[1] as f64, lin[2] as f64, lin[3] as f64, *ox as f64, *oy as f64);
                let p = g.path.transformed(&m);
                path.verbs.extend_from_slice(&p.verbs);
                path.pts.extend_from_slice(&p.pts);
            }
            let style = self.stroke_style();
            let grow = style.width * 2.0 + 1.0;
            let color = rgba(self.gs.stroke, self.gs.stroke_alpha);
            if fill {
                let fc = rgba(self.gs.fill, self.gs.fill_alpha);
                self.push(bbox, Item::Glyphs { run: GlyphRun { lin, glyphs }, color: fc });
            }
            let exact_width = style.width > 0.0;
            self.push(bbox.inflate(grow), Item::Stroke { path, style, color, exact_width });
        } else if fill {
            let fc = rgba(self.gs.fill, self.gs.fill_alpha);
            self.push(bbox, Item::Glyphs { run: GlyphRun { lin, glyphs }, color: fc });
        }
    }

    fn xobject(&mut self, raw: &Obj, res: &Res, depth: u32) {
        let id = if let Obj::Ref(n, _) = raw { Some(*n) } else { None };
        let Obj::Stream(s) = self.doc.resolve(raw) else { return };
        if let Some(Obj::Ref(n, _)) = s.dict.get("OC") {
            if self.pdf.oc_off.contains(n) {
                return;
            }
        }
        match s.dict.name("Subtype") {
            Some("Image") => self.image(id, &s, res),
            Some("Form") => self.form(&s, res, depth),
            _ => {}
        }
    }

    fn image(&mut self, id: Option<u32>, s: &Arc<Stream>, res: &Res) {
        if !self.render_graphics || self.hidden > 0 {
            return;
        }
        let cs_res = self.doc.get_dict(&res.dict, "ColorSpace");
        let img = self.pdf.image(id, s, cs_res.as_deref());
        let m = Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0).then(&self.gs.ctm);
        let mut bbox = Rect::EMPTY;
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let (x, y) = m.apply(u, v);
            bbox.add(x as f32, y as f32);
        }
        self.dl.image_count += 1;
        if img.stencil {
            if self.gs.fill_none {
                return;
            }
            let color = rgba(self.gs.fill, self.gs.fill_alpha);
            self.push(bbox, Item::Stencil { img, m: m.to_f32(), color });
        } else {
            let alpha = (self.gs.fill_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            if alpha == 0 {
                return;
            }
            self.push(bbox, Item::Image { img, m: m.to_f32(), alpha });
        }
    }

    fn form(&mut self, s: &Arc<Stream>, res: &Res, depth: u32) {
        if depth > 16 {
            return;
        }
        let doc = self.doc;
        let saved = self.gs.clone();
        let saved_depth = self.stack.len();
        if let Some(m) = doc.get_nums(&s.dict, "Matrix") {
            if m.len() >= 6 {
                self.gs.ctm = Matrix::new(m[0], m[1], m[2], m[3], m[4], m[5]).then(&self.gs.ctm);
            }
        }
        if let Some(b) = doc.get_nums(&s.dict, "BBox") {
            if b.len() >= 4 {
                let mut p = Path::new();
                p.move_to(b[0] as f32, b[1] as f32);
                p.line_to(b[2] as f32, b[1] as f32);
                p.line_to(b[2] as f32, b[3] as f32);
                p.line_to(b[0] as f32, b[3] as f32);
                p.close();
                let dev = p.transformed(&self.gs.ctm);
                self.push_clip(dev, false);
            }
        }
        let is_group = self.render_graphics
            && doc.get_dict(&s.dict, "Group").map(|g| g.name("S") == Some("Transparency")).unwrap_or(false);
        let mut group_start = None;
        if is_group && self.gs.fill_alpha < 0.995 && self.hidden == 0 {
            let alpha = (self.gs.fill_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let bbox = self.dl.clips[self.gs.clip as usize].bbox;
            if !bbox.is_empty() {
                group_start = Some(self.dl.items.len());
                self.dl.items.push(Entry { bbox, clip: self.gs.clip, item: Item::BeginGroup { alpha, end: 0 } });
                self.gs.fill_alpha = 1.0;
                self.gs.stroke_alpha = 1.0;
            }
        }
        let content = doc.stream_bytes(s);
        let saved_path = std::mem::take(&mut self.path);
        let saved_tm = (self.tm, self.tlm);
        match doc.get_dict(&s.dict, "Resources") {
            Some(d) => self.run(&content, &Res { dict: d, parent: Some(res) }, depth + 1),
            None => self.run(&content, res, depth + 1),
        }
        self.path = saved_path;
        self.pending_clip = None;
        self.tm = saved_tm.0;
        self.tlm = saved_tm.1;
        self.stack.truncate(saved_depth);
        if let Some(start) = group_start {
            if self.dl.items.len() == start + 1 {
                self.dl.items.pop();
            } else {
                let end = self.dl.items.len();
                let (bbox, clip) = (self.dl.items[start].bbox, self.dl.items[start].clip);
                self.dl.items.push(Entry { bbox, clip, item: Item::EndGroup });
                if let Item::BeginGroup { end: e, .. } = &mut self.dl.items[start].item {
                    *e = end;
                }
            }
        }
        self.gs = saved;
    }

    fn fresh_gstate(&self, ctm: Matrix) -> GState {
        GState {
            ctm,
            clip: 0,
            fill_cs: self.dev_gray.clone(),
            stroke_cs: self.dev_gray.clone(),
            fill: [0, 0, 0],
            stroke: [0, 0, 0],
            fill_none: false,
            stroke_none: false,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            lw: 1.0,
            cap: 0,
            join: 0,
            miter: 10.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            font: None,
            fs: 0.0,
            tc: 0.0,
            tw: 0.0,
            th: 1.0,
            tl: 0.0,
            rise: 0.0,
            tr: 0,
        }
    }

    fn render_annotations(&mut self, page: &super::document::PageInfo, page_res: &Res) {
        let doc = self.doc;
        let Obj::Array(annots) = doc.get(&page.dict, "Annots") else { return };
        if annots.is_empty() {
            return;
        }
        let acro_dr = doc
            .get_dict(&doc.trailer, "Root")
            .and_then(|r| doc.get_dict(&r, "AcroForm"))
            .and_then(|af| doc.get_dict(&af, "DR"));
        let dr_res = acro_dr.map(|d| Res { dict: d, parent: None });
        let fallback_res = Res { dict: page_res.dict.clone(), parent: dr_res.as_ref() };
        let base_ctm = page.base_matrix();

        for item in annots.iter() {
            let Obj::Dict(annot) = doc.resolve(item) else { continue };
            if let Some(Obj::Ref(n, _)) = annot.get("OC") {
                if self.pdf.oc_off.contains(n) {
                    continue;
                }
            }
            // Annotation flags (ISO 32000-1 Table 165): bit 2 = Hidden, bit 6 = NoView.
            let flags = doc.get_int(&annot, "F").unwrap_or(0);
            if flags & 2 != 0 || flags & 32 != 0 {
                continue;
            }
            let Some(rect) = doc.get_nums(&annot, "Rect").filter(|v| v.len() >= 4) else { continue };
            let (rx0, ry0, rx1, ry1) = (rect[0].min(rect[2]), rect[1].min(rect[3]), rect[0].max(rect[2]), rect[1].max(rect[3]));
            if rx1 - rx0 <= 1e-4 || ry1 - ry0 <= 1e-4 {
                continue;
            }

            let ap_stream: Option<Arc<Stream>> = doc.get_dict(&annot, "AP").and_then(|ap| match doc.get(&ap, "N") {
                Obj::Stream(s) => Some(s),
                Obj::Dict(states) => {
                    let state_name = doc
                        .get_name(&annot, "AS")
                        .or_else(|| doc.get_name(&annot, "V"))
                        .or_else(|| doc.get_dict(&annot, "Parent").and_then(|p| doc.get_name(&p, "V")));
                    state_name
                        .as_deref()
                        .and_then(|n| match doc.get(&states, n) {
                            Obj::Stream(s) => Some(s),
                            _ => None,
                        })
                        .or_else(|| match doc.get(&states, "Off") {
                            Obj::Stream(s) => Some(s),
                            _ => None,
                        })
                }
                _ => None,
            });

            if let Some(stream) = ap_stream {
                let form_m = doc
                    .get_nums(&stream.dict, "Matrix")
                    .filter(|m| m.len() >= 6)
                    .map(|m| Matrix::new(m[0], m[1], m[2], m[3], m[4], m[5]))
                    .unwrap_or(Matrix::IDENTITY);
                let bbox = doc
                    .get_nums(&stream.dict, "BBox")
                    .filter(|b| b.len() >= 4)
                    .map(|b| [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])])
                    .unwrap_or([0.0, 0.0, rx1 - rx0, ry1 - ry0]);
                let mut tx0 = f64::INFINITY;
                let mut ty0 = f64::INFINITY;
                let mut tx1 = f64::NEG_INFINITY;
                let mut ty1 = f64::NEG_INFINITY;
                for &(bx, by) in &[(bbox[0], bbox[1]), (bbox[2], bbox[1]), (bbox[2], bbox[3]), (bbox[0], bbox[3])] {
                    let (x, y) = form_m.apply(bx, by);
                    tx0 = tx0.min(x);
                    ty0 = ty0.min(y);
                    tx1 = tx1.max(x);
                    ty1 = ty1.max(y);
                }
                let tw = tx1 - tx0;
                let th = ty1 - ty0;
                let sx = if tw.abs() > 1e-6 { (rx1 - rx0) / tw } else { 1.0 };
                let sy = if th.abs() > 1e-6 { (ry1 - ry0) / th } else { 1.0 };
                let map_to_rect = Matrix::new(sx, 0.0, 0.0, sy, rx0 - tx0 * sx, ry0 - ty0 * sy);

                let ca = doc.get_num(&annot, "CA").unwrap_or(1.0).clamp(0.0, 1.0) as f32;
                self.gs = self.fresh_gstate(map_to_rect.then(&base_ctm));
                self.gs.fill_alpha = ca;
                self.gs.stroke_alpha = ca;
                self.stack.clear();
                self.path.clear();
                self.pending_clip = None;
                self.hidden = 0;
                self.mc_stack.clear();
                self.ignore_color = false;
                self.tm = Matrix::IDENTITY;
                self.tlm = Matrix::IDENTITY;
                self.form(&stream, &fallback_res, 0);
            } else if annot.name("Subtype") == Some("Widget") {
                // Fallback for form widgets without an explicit /AP stream: draw /MK background and border.
                if let Some(mk) = doc.get_dict(&annot, "MK") {
                    let ca = doc.get_num(&annot, "CA").unwrap_or(1.0).clamp(0.0, 1.0) as f32;
                    let color_from = |nums: &[f64]| -> Option<[u8; 3]> {
                        match nums.len() {
                            1 => Some(self.dev_gray.to_rgb(&[nums[0] as f32])),
                            3 => Some(self.dev_rgb.to_rgb(&[nums[0] as f32, nums[1] as f32, nums[2] as f32])),
                            4 => Some(self.dev_cmyk.to_rgb(&[nums[0] as f32, nums[1] as f32, nums[2] as f32, nums[3] as f32])),
                            _ => None,
                        }
                    };
                    let bg = doc.get_nums(&mk, "BG").and_then(|v| color_from(&v));
                    let bc = doc.get_nums(&mk, "BC").and_then(|v| color_from(&v));
                    let bw = doc
                        .get_dict(&annot, "BS")
                        .and_then(|bs| doc.get_num(&bs, "W"))
                        .or_else(|| doc.get_nums(&annot, "Border").and_then(|b| b.get(2).copied()))
                        .unwrap_or(1.0) as f32;
                    if bg.is_some() || (bc.is_some() && bw > 0.0) {
                        self.gs = self.fresh_gstate(base_ctm);
                        self.gs.fill_alpha = ca;
                        self.gs.stroke_alpha = ca;
                        self.gs.lw = bw.max(0.0);
                        self.hidden = 0;
                        let mut p = Path::new();
                        let inset = if bc.is_some() && bw > 0.0 { bw * 0.5 } else { 0.0 };
                        let (x0, y0, x1, y1) = (rx0 as f32 + inset, ry0 as f32 + inset, rx1 as f32 - inset, ry1 as f32 - inset);
                        p.move_to(x0, y0);
                        p.line_to(x1, y0);
                        p.line_to(x1, y1);
                        p.line_to(x0, y1);
                        p.close();
                        self.path = p;
                        if let Some(rgb) = bg {
                            self.gs.fill = rgb;
                        } else {
                            self.gs.fill_none = true;
                        }
                        if let Some(rgb) = bc {
                            self.gs.stroke = rgb;
                        } else {
                            self.gs.stroke_none = true;
                        }
                        self.paint(bg.map(|_| false), bc.is_some() && bw > 0.0, false);
                    }
                }
            }
        }
    }
}

enum TextPart<'a> {
    Str(&'a [u8]),
    Adjust(f64),
}

fn dash_array(o: Option<&Obj>) -> Vec<f32> {
    let v: Vec<f32> = o.and_then(|o| o.as_array()).map(|a| a.iter().filter_map(|x| x.as_num()).map(|x| x.max(0.0) as f32).collect()).unwrap_or_default();
    if v.iter().sum::<f32>() <= 1e-6 {
        Vec::new()
    } else {
        v
    }
}

pub(super) fn skip_inline_image(lx: &mut Lexer) {
    // Dictionary part up to ID.
    loop {
        match lx.next() {
            Token::Eof => return,
            Token::Keyword(k) if k == b"ID" => break,
            _ => {}
        }
    }
    let d = lx.data;
    let mut p = lx.pos + 1;
    while p + 1 < d.len() {
        if d[p] == b'E' && d[p + 1] == b'I' {
            let before = p == 0 || super::object::is_white(d[p - 1]);
            let after = p + 2 >= d.len() || super::object::is_white(d[p + 2]);
            if before && after {
                lx.pos = p + 2;
                return;
            }
        }
        p += 1;
    }
    lx.pos = d.len();
}

#[cfg(test)]
mod tests {
    use crate::pdf::render::render_page;
    use crate::pdf::writer::fixtures::{classic_pdf, stream_object};
    use crate::pdf::Pdf;

    #[test]
    fn renders_type3_font_charprocs_and_extracts_text() {
        let objects = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec()),
            (4, stream_object("", b"BT /F1 40 Tf 20 30 Td (AA) Tj ET")),
            (5, b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /sq 6 0 R >> /Encoding << /Type /Encoding /Differences [65 /sq] >> /FirstChar 65 /LastChar 65 /Widths [1000] >>".to_vec()),
            (6, stream_object("", b"1000 0 0 0 800 800 d1 0 0 800 800 re f")),
        ];
        let pdf = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let dl = pdf.display_list(0, true);
        let (_, _, rgba) = render_page(&pdf, &dl, 1.0);
        let dark = rgba.chunks_exact(4).filter(|p| p[0] < 128).count();
        // Two 32x32 squares = 2048 dark pixels.
        assert_eq!(dark, 2048, "expected two 32x32 Type 3 squares");
    }

    #[test]
    fn renders_annotation_appearance_streams_and_respects_toggle() {
        let objects = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << >> /Contents 4 0 R /Annots [5 0 R] >>".to_vec()),
            (4, stream_object("", b"")),
            (5, b"<< /Type /Annot /Subtype /Widget /Rect [20 20 120 60] /F 4 /AP << /N 6 0 R >> >>".to_vec()),
            (6, stream_object("/Type /XObject /Subtype /Form /BBox [0 0 100 40] /Matrix [1 0 0 1 0 0]", b"0 0 0 rg 0 0 100 40 re f")),
        ];
        let pdf = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();

        let dl_on = pdf.display_list_with_annotations(0, false, true);
        let (_, _, rgba_on) = render_page(&pdf, &dl_on, 1.0);
        let dark_on = rgba_on.chunks_exact(4).filter(|p| p[0] < 128).count();
        assert_eq!(dark_on, 4000, "expected 100x40 filled widget box");

        let dl_off = pdf.display_list_with_annotations(0, false, false);
        let (_, _, rgba_off) = render_page(&pdf, &dl_off, 1.0);
        let dark_off = rgba_off.chunks_exact(4).filter(|p| p[0] < 128).count();
        assert_eq!(dark_off, 0, "annotations disabled should draw nothing");
    }

    #[test]
    fn text_faux_bold_stroke_uses_exact_width_while_paths_keep_hairline_floor() {
        use super::Item;
        let objects = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec()),
            (4, stream_object("", b"0.2 w 10 10 m 190 10 l S BT /F1 10 Tf 10 40 Td 2 Tr 0.25 w (HELLO) Tj ET")),
            (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec()),
        ];
        let pdf = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let dl = pdf.display_list(0, false);
        let strokes: Vec<bool> = dl
            .items
            .iter()
            .filter_map(|e| match &e.item {
                Item::Stroke { exact_width, .. } => Some(*exact_width),
                _ => None,
            })
            .collect();
        assert_eq!(strokes, vec![false, true], "vector stroke keeps hairline floor, text stroke uses exact width");
    }
}
