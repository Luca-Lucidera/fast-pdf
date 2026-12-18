//! Display-list replay: renders any device-pixel rectangle ("tile") of a page at any scale.
//!
//! Tiles are independent: geometry is evaluated in global device coordinates and snapped
//! consistently, so adjacent tiles join without seams and can be rendered on different threads.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::content::{DisplayList, Item, NO_CLIP};
use super::geom::{IRect, Rect};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

use super::image::{ImageSource, Pixmap};
use super::raster::{stroke_path, Raster};
use super::Pdf;

const MIN_STROKE: f32 = 0.85;

struct MaskBuf {
    rect: IRect,
    data: Vec<u8>,
}

struct Clip {
    rect: IRect,
    mask: Option<Rc<MaskBuf>>,
}

impl MaskBuf {
    #[inline]
    fn row(&self, y: i32, x: i32, n: usize) -> &[u8] {
        let w = self.rect.width() as usize;
        let o = (y - self.rect.y0) as usize * w + (x - self.rect.x0) as usize;
        &self.data[o..o + n]
    }
}

#[inline(always)]
fn div255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

/// Source-over of a solid (straight alpha) colour through a coverage span.
#[inline]
fn blend_solid(dst: &mut [u8], cov: &[u8], mask: Option<&[u8]>, color: [u8; 4]) {
    let ca = color[3] as u32;
    let (r, g, b) = (color[0] as u32, color[1] as u32, color[2] as u32);
    match mask {
        None => {
            for (d, c) in dst.chunks_exact_mut(4).zip(cov) {
                let c = *c as u32;
                if c == 0 {
                    continue;
                }
                let a = if ca == 255 { c } else { div255(c * ca) };
                if a == 255 {
                    d[0] = r as u8;
                    d[1] = g as u8;
                    d[2] = b as u8;
                    d[3] = 255;
                } else {
                    let ia = 255 - a;
                    d[0] = div255(r * a + d[0] as u32 * ia) as u8;
                    d[1] = div255(g * a + d[1] as u32 * ia) as u8;
                    d[2] = div255(b * a + d[2] as u32 * ia) as u8;
                    d[3] = (a + div255(d[3] as u32 * ia)) as u8;
                }
            }
        }
        Some(mask) => {
            for ((d, c), m) in dst.chunks_exact_mut(4).zip(cov).zip(mask) {
                let c = *c as u32 * *m as u32;
                if c == 0 {
                    continue;
                }
                let a = div255(div255(c) * ca);
                if a == 0 {
                    continue;
                }
                let ia = 255 - a;
                d[0] = div255(r * a + d[0] as u32 * ia) as u8;
                d[1] = div255(g * a + d[1] as u32 * ia) as u8;
                d[2] = div255(b * a + d[2] as u32 * ia) as u8;
                d[3] = (a + div255(d[3] as u32 * ia)) as u8;
            }
        }
    }
}

/// Bilinear sampler over a pixmap with 16.16 fixed-point coordinates.
struct Sampler<'a> {
    pm: &'a Pixmap,
    max_x: i64,
    max_y: i64,
}

impl<'a> Sampler<'a> {
    fn new(pm: &'a Pixmap) -> Sampler<'a> {
        Sampler { pm, max_x: ((pm.w.max(1) - 1) as i64) << 16, max_y: ((pm.h.max(1) - 1) as i64) << 16 }
    }

    #[inline(always)]
    fn taps(&self, u: i64, v: i64) -> (usize, usize, usize, usize, u32, u32) {
        let u = u.clamp(0, self.max_x);
        let v = v.clamp(0, self.max_y);
        let x0 = (u >> 16) as usize;
        let y0 = (v >> 16) as usize;
        let x1 = (x0 + 1).min(self.pm.w - 1);
        let y1 = (y0 + 1).min(self.pm.h - 1);
        (x0, y0, x1, y1, ((u & 0xFFFF) >> 8) as u32, ((v & 0xFFFF) >> 8) as u32)
    }

    #[inline(always)]
    fn rgba(&self, u: i64, v: i64) -> [u32; 4] {
        let (x0, y0, x1, y1, fx, fy) = self.taps(u, v);
        let w = self.pm.w;
        let d = &self.pm.data;
        let p00 = &d[(y0 * w + x0) * 4..(y0 * w + x0) * 4 + 4];
        let p10 = &d[(y0 * w + x1) * 4..(y0 * w + x1) * 4 + 4];
        let p01 = &d[(y1 * w + x0) * 4..(y1 * w + x0) * 4 + 4];
        let p11 = &d[(y1 * w + x1) * 4..(y1 * w + x1) * 4 + 4];
        let (ifx, ify) = (256 - fx, 256 - fy);
        let mut out = [0u32; 4];
        for c in 0..4 {
            let top = p00[c] as u32 * ifx + p10[c] as u32 * fx;
            let bot = p01[c] as u32 * ifx + p11[c] as u32 * fx;
            out[c] = (top * ify + bot * fy + 32768) >> 16;
        }
        out
    }

    #[inline(always)]
    fn alpha(&self, u: i64, v: i64) -> u32 {
        let (x0, y0, x1, y1, fx, fy) = self.taps(u, v);
        let w = self.pm.w;
        let d = &self.pm.data;
        let top = d[y0 * w + x0] as u32 * (256 - fx) + d[y0 * w + x1] as u32 * fx;
        let bot = d[y1 * w + x0] as u32 * (256 - fx) + d[y1 * w + x1] as u32 * fx;
        (top * (256 - fy) + bot * fy + 32768) >> 16
    }
}

/// Bilinear rows of an opaque pixmap for axis-aligned draws (constant `v` along a row): blends
/// the two source rows first, then interpolates columns through taps computed once per draw.
/// Gives exactly the pixels of [`Sampler::rgba`].
struct RowLerp<'a> {
    pm: &'a Pixmap,
    /// (u, du, n) the taps were computed for.
    key: Option<(i64, i64, usize)>,
    /// Per output pixel: offsets of the left and right column in `col`, and the x weight.
    taps: Vec<(u32, u32, u32)>,
    x_lo: usize,
    x_hi: usize,
    /// The two source rows blended vertically, per channel (at most 255 * 256).
    col: Vec<u16>,
}

impl<'a> RowLerp<'a> {
    fn new(pm: &'a Pixmap) -> RowLerp<'a> {
        RowLerp { pm, key: None, taps: Vec::new(), x_lo: 0, x_hi: 0, col: Vec::new() }
    }

    /// Writes `dst.len() / 4` opaque pixels sampled at `u + k * du`, `v` (40.24 fixed point).
    fn row(&mut self, u: i64, du: i64, v: i64, dst: &mut [u8]) {
        let (w, h) = (self.pm.w, self.pm.h);
        let n = dst.len() / 4;
        let (max_x, max_y) = (((w.max(1) - 1) as i64) << 16, ((h.max(1) - 1) as i64) << 16);
        if self.key != Some((u, du, n)) {
            self.key = Some((u, du, n));
            let tap = |k: usize| {
                let uu = ((u + du * k as i64) >> 8).clamp(0, max_x);
                let x0 = (uu >> 16) as usize;
                (x0, (x0 + 1).min(w - 1), ((uu & 0xFFFF) >> 8) as u32)
            };
            let (a, b) = (tap(0), tap(n.saturating_sub(1)));
            self.x_lo = a.0.min(b.0);
            self.x_hi = a.1.max(b.1);
            let lo = self.x_lo;
            self.taps.clear();
            self.taps.extend((0..n).map(|k| {
                let (x0, x1, fx) = tap(k);
                (((x0 - lo) * 4) as u32, ((x1 - lo) * 4) as u32, fx)
            }));
        }
        let vv = (v >> 8).clamp(0, max_y);
        let y0 = (vv >> 16) as usize;
        let y1 = (y0 + 1).min(h - 1);
        let fy = ((vv & 0xFFFF) >> 8) as u16;
        let ify = 256 - fy;
        let d = &self.pm.data;
        let r0 = &d[(y0 * w + self.x_lo) * 4..(y0 * w + self.x_hi + 1) * 4];
        let r1 = &d[(y1 * w + self.x_lo) * 4..(y1 * w + self.x_hi + 1) * 4];
        self.col.resize(r0.len(), 0);
        blend_rows(r0, r1, ify, fy, &mut self.col);
        lerp_columns(&self.col, &self.taps, dst);
    }
}

/// Vertical step of [`RowLerp`]: `col = r0 * ify + r1 * fy` (`ify + fy = 256`, so at most 65280).
fn blend_rows(r0: &[u8], r1: &[u8], ify: u16, fy: u16, col: &mut [u16]) {
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    let start = {
        use super::simd::{load, store};
        use core::arch::wasm32::*;
        let (wa, wb) = (u16x8_splat(ify), u16x8_splat(fy));
        let n = r0.len().min(r1.len()).min(col.len()) & !15;
        let mut i = 0;
        while i < n {
            let (a, b) = (load(&r0[i..]), load(&r1[i..]));
            let lo = i16x8_add(i16x8_mul(u16x8_extend_low_u8x16(a), wa), i16x8_mul(u16x8_extend_low_u8x16(b), wb));
            let hi = i16x8_add(i16x8_mul(u16x8_extend_high_u8x16(a), wa), i16x8_mul(u16x8_extend_high_u8x16(b), wb));
            store(&mut col[i..], lo);
            store(&mut col[i + 8..], hi);
            i += 16;
        }
        n
    };
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    let start = 0;
    for ((c, &a), &b) in col[start..].iter_mut().zip(&r0[start..]).zip(&r1[start..]) {
        *c = a as u16 * ify + b as u16 * fy;
    }
}

/// Horizontal step of [`RowLerp`]: `(left * (256 - fx) + right * fx + 32768) >> 16` per channel.
/// Alpha comes out as 255 (both columns hold 255 * 256).
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn lerp_columns(col: &[u16], taps: &[(u32, u32, u32)], dst: &mut [u8]) {
    use super::simd::load64;
    use core::arch::wasm32::*;
    let half = u32x4_splat(32768);
    for (px, &(i0, i1, fx)) in dst.chunks_exact_mut(4).zip(taps) {
        let a = u32x4_extend_low_u16x8(load64(&col[i0 as usize..]));
        let b = u32x4_extend_low_u16x8(load64(&col[i1 as usize..]));
        let v = i32x4_add(i32x4_mul(a, u32x4_splat(256 - fx)), i32x4_mul(b, u32x4_splat(fx)));
        let v = u32x4_shr(i32x4_add(v, half), 16);
        let w = u16x8_narrow_i32x4(v, v);
        let bytes = u8x16_narrow_i16x8(w, w);
        px.copy_from_slice(&u32x4_extract_lane::<0>(bytes).to_le_bytes());
    }
}

#[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
fn lerp_columns(col: &[u16], taps: &[(u32, u32, u32)], dst: &mut [u8]) {
    for (px, &(i0, i1, fx)) in dst.chunks_exact_mut(4).zip(taps) {
        let (i0, i1, ifx) = (i0 as usize, i1 as usize, 256 - fx);
        let (a, b) = (&col[i0..i0 + 3], &col[i1..i1 + 3]);
        for c in 0..3 {
            px[c] = ((a[c] as u32 * ifx + b[c] as u32 * fx + 32768) >> 16) as u8;
        }
        px[3] = 255;
    }
}

/// Inverse image mapping: device pixel centre -> texel coordinates in 40.24 fixed point.
///
/// The value at a pixel is defined from global device coordinates only
/// (`floor(b*y + c) + step*x`), so every tile samples exactly the same texels.
const FIX: f64 = 16_777_216.0;

struct ImageMap {
    ua: f64,
    ub: f64,
    uc: f64,
    va: f64,
    vb: f64,
    vc: f64,
}

impl ImageMap {
    /// `m` maps the unit square to device pixels.
    fn new(m: &[f64; 6], pw: usize, ph: usize) -> Option<ImageMap> {
        let det = m[0] * m[3] - m[1] * m[2];
        if det.abs() < 1e-12 {
            return None;
        }
        let (ia, ib, ic, id) = (m[3] / det, -m[1] / det, -m[2] / det, m[0] / det);
        let ie = -(ia * m[4] + ic * m[5]);
        let if_ = -(ib * m[4] + id * m[5]);
        let (sw, sh) = (pw as f64 * FIX, ph as f64 * FIX);
        // u = (ia X + ic Y + ie) * pw - 0.5 with X = x + 0.5
        Some(ImageMap { ua: ia * sw, ub: ic * sw, uc: (ie + 0.5 * ia + 0.5 * ic) * sw - 0.5 * FIX, va: ib * sh, vb: id * sh, vc: (if_ + 0.5 * ib + 0.5 * id) * sh - 0.5 * FIX })
    }

    #[inline]
    fn start(&self, x: i32, y: i32) -> (i64, i64, i64, i64) {
        let yf = y as f64;
        let (du, dv) = (self.ua.round() as i64, self.va.round() as i64);
        ((self.ub * yf + self.uc).floor() as i64 + du * x as i64, (self.vb * yf + self.vc).floor() as i64 + dv * x as i64, du, dv)
    }
}

struct Target {
    area: IRect,
    w: usize,
    layers: Vec<(Vec<u8>, u8)>,
}

impl Target {
    #[inline]
    fn span(&mut self, y: i32, x: i32, n: usize) -> &mut [u8] {
        let o = ((y - self.area.y0) as usize * self.w + (x - self.area.x0) as usize) * 4;
        let layer = &mut self.layers.last_mut().unwrap().0;
        &mut layer[o..o + n * 4]
    }
}

fn snap(v0: f32, v1: f32) -> (i32, i32) {
    let (lo, hi) = if v0 <= v1 { (v0, v1) } else { (v1, v0) };
    let a = lo.round() as i32;
    let b = hi.round() as i32;
    if b > a {
        (a, b)
    } else {
        let a = lo.floor() as i32;
        (a, a + 1)
    }
}

fn pixel_bounds(r: &Rect, scale: f32) -> IRect {
    let c = |v: f32| v.clamp(-1.0e7, 1.0e7);
    IRect::new(c((r.x0 * scale).floor()) as i32, c((r.y0 * scale).floor()) as i32, c((r.x1 * scale).ceil()) as i32, c((r.y1 * scale).ceil()) as i32)
}

struct Ctx<'a> {
    dl: &'a DisplayList,
    scale: f32,
    area: IRect,
    raster: Raster,
    clips: HashMap<u32, Rc<Clip>>,
    clip_bytes: usize,
}

impl<'a> Ctx<'a> {
    fn clip(&mut self, id: u32) -> Rc<Clip> {
        if id == NO_CLIP {
            return Rc::new(Clip { rect: self.area, mask: None });
        }
        if let Some(c) = self.clips.get(&id) {
            return c.clone();
        }
        // Walk up to the nearest cached ancestor, then resolve downwards (no recursion).
        let mut chain = vec![id];
        let mut cur = self.dl.clips[id as usize].parent;
        let mut base: Rc<Clip> = loop {
            if cur == NO_CLIP {
                break Rc::new(Clip { rect: self.area, mask: None });
            }
            if let Some(c) = self.clips.get(&cur) {
                break c.clone();
            }
            chain.push(cur);
            cur = self.dl.clips[cur as usize].parent;
        };
        if self.clip_bytes > 48 << 20 {
            self.clips.clear();
            self.clip_bytes = 0;
        }
        let s = self.scale;
        for &cid in chain.iter().rev() {
            let node = &self.dl.clips[cid as usize];
            let mut rect = base.rect.intersect(&pixel_bounds(&node.bbox, s));
            let next = if rect.is_empty() {
                Clip { rect: IRect::new(0, 0, 0, 0), mask: None }
            } else if let Some(r) = node.rect {
                let (x0, x1) = snap(r.x0 * s, r.x1 * s);
                let (y0, y1) = snap(r.y0 * s, r.y1 * s);
                rect = base.rect.intersect(&IRect::new(x0, y0, x1, y1));
                Clip { rect, mask: base.mask.clone() }
            } else {
                let w = rect.width() as usize;
                let mut data = vec![0u8; w * rect.height() as usize];
                self.raster.begin(rect);
                self.raster.fill_path(&node.path, &[s, 0.0, 0.0, s, 0.0, 0.0]);
                let pm = base.mask.clone();
                self.raster.finish(node.even_odd, |y, x, cov| {
                    let o = (y - rect.y0) as usize * w + (x - rect.x0) as usize;
                    let out = &mut data[o..o + cov.len()];
                    match &pm {
                        None => out.copy_from_slice(cov),
                        Some(pm) => {
                            for ((d, c), m) in out.iter_mut().zip(cov).zip(pm.row(y, x, cov.len())) {
                                *d = div255(*c as u32 * *m as u32) as u8;
                            }
                        }
                    }
                });
                self.clip_bytes += data.len();
                Clip { rect, mask: Some(Rc::new(MaskBuf { rect, data })) }
            };
            base = Rc::new(next);
            self.clips.insert(cid, base.clone());
        }
        base
    }
}

/// Mip level at which an image placed by `m` is sampled at `scale` px/pt: the smallest
/// reduction that still has at least one texel per device pixel.
fn image_level(img: &ImageSource, m: &[f32; 6], scale: f32) -> u8 {
    let (iw, ih) = img.effective_size();
    let sx = m[0].hypot(m[1]) * scale / iw.max(1) as f32;
    let sy = m[2].hypot(m[3]) * scale / ih.max(1) as f32;
    let mut t = sx.max(sy);
    let mut level = 0u8;
    while t <= 0.5 && level < 8 && (iw >> (level + 1)) >= 1 && (ih >> (level + 1)) >= 1 {
        t *= 2.0;
        level += 1;
    }
    level
}

/// Decodes, on up to `max_threads` helper threads, the images `area` needs that are not in the
/// cache yet. Rendering afterwards finds them ready, so a page with many large images shows up
/// after the slowest single decode instead of the sum of all of them.
#[cfg(not(target_arch = "wasm32"))]
pub fn predecode(pdf: &Pdf, dl: &DisplayList, scale: f32, area: IRect, max_threads: usize, cancel: Option<&AtomicBool>) {
    let s = scale;
    let area_f = Rect::new(area.x0 as f32 / s, area.y0 as f32 / s, area.x1 as f32 / s, area.y1 as f32 / s);
    let mut todo: Vec<(&Arc<ImageSource>, u8)> = Vec::new();
    for e in &dl.items {
        if !e.bbox.intersects(&area_f) {
            continue;
        }
        if let Item::Image { img, m, .. } | Item::Stencil { img, m, .. } = &e.item {
            let level = image_level(img, m, s);
            if !pdf.image_cached(img, level) && !todo.iter().any(|(i, l)| i.id == img.id && *l == level) {
                todo.push((img, level));
            }
        }
    }
    if todo.len() < 2 || max_threads < 2 {
        return;
    }
    // Largest first, so the long decodes start immediately.
    todo.sort_by_key(|(i, l)| std::cmp::Reverse((i.width * i.height) >> (2 * *l as usize)));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let todo = &todo;
    std::thread::scope(|sc| {
        for _ in 0..max_threads.min(todo.len()) {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= todo.len() || cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                    break;
                }
                let (img, level) = todo[i];
                let _ = pdf.image_pixmap(img, level);
            });
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub fn predecode(_pdf: &Pdf, _dl: &DisplayList, _scale: f32, _area: IRect, _max_threads: usize, _cancel: Option<&AtomicBool>) {}

/// Renders `area` (device pixels at `scale` px/pt) of a display list to straight RGBA8.
/// Returns `None` when cancelled.
pub fn render(pdf: &Pdf, dl: &DisplayList, scale: f32, area: IRect, cancel: Option<&AtomicBool>) -> Option<Vec<u8>> {
    let w = area.width().max(0) as usize;
    let h = area.height().max(0) as usize;
    if w == 0 || h == 0 {
        return Some(Vec::new());
    }
    let mut tgt = Target { area, w, layers: vec![(vec![255u8; w * h * 4], 255)] };
    let mut cx = Ctx { dl, scale, area, raster: Raster::new(), clips: HashMap::new(), clip_bytes: 0 };
    let s = scale;
    let sm = [s, 0.0, 0.0, s, 0.0, 0.0];
    let area_f = Rect::new(area.x0 as f32 / s, area.y0 as f32 / s, area.x1 as f32 / s, area.y1 as f32 / s);
    let mut pool: Vec<Vec<u8>> = Vec::new();
    let mut i = 0usize;
    let n = dl.items.len();
    while i < n {
        let e = &dl.items[i];
        i += 1;
        if i & 63 == 0 {
            if let Some(c) = cancel {
                if c.load(Ordering::Relaxed) {
                    return None;
                }
            }
        }
        if !e.bbox.intersects(&area_f) {
            if let Item::BeginGroup { end, .. } = &e.item {
                i = *end + 1;
            }
            continue;
        }
        match &e.item {
            Item::BeginGroup { alpha, .. } => {
                let mut buf = pool.pop().unwrap_or_default();
                buf.clear();
                buf.resize(w * h * 4, 0);
                tgt.layers.push((buf, *alpha));
                continue;
            }
            Item::EndGroup => {
                if tgt.layers.len() > 1 {
                    let (src, alpha) = tgt.layers.pop().unwrap();
                    let dst = &mut tgt.layers.last_mut().unwrap().0;
                    let ga = alpha as u32;
                    for (d, sp) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                        if sp[3] == 0 {
                            continue;
                        }
                        let ia = 255 - div255(sp[3] as u32 * ga);
                        for c in 0..4 {
                            d[c] = (div255(sp[c] as u32 * ga) + div255(d[c] as u32 * ia)).min(255) as u8;
                        }
                    }
                    pool.push(src);
                }
                continue;
            }
            _ => {}
        }
        let clip = cx.clip(e.clip);
        let win = clip.rect.intersect(&pixel_bounds(&e.bbox, s));
        if win.is_empty() {
            continue;
        }
        let mask = clip.mask.as_deref();
        match &e.item {
            Item::Fill { path, even_odd, color } => {
                if let Some(r) = path.as_rect() {
                    let (x0, x1) = snap(r.x0 * s, r.x1 * s);
                    let (y0, y1) = snap(r.y0 * s, r.y1 * s);
                    let rr = clip.rect.intersect(&IRect::new(x0, y0, x1, y1));
                    if !rr.is_empty() {
                        let nn = rr.width() as usize;
                        let full = vec![255u8; nn];
                        for y in rr.y0..rr.y1 {
                            blend_solid(tgt.span(y, rr.x0, nn), &full, mask.map(|m| m.row(y, rr.x0, nn)), *color);
                        }
                    }
                } else {
                    cx.raster.begin(win);
                    cx.raster.fill_path(path, &sm);
                    cx.raster.finish(*even_odd, |y, x, cov| {
                        blend_solid(tgt.span(y, x, cov.len()), cov, mask.map(|m| m.row(y, x, cov.len())), *color);
                    });
                }
            }
            Item::Stroke { path, style, color, exact_width } => {
                cx.raster.begin(win);
                let min_w = if *exact_width { 0.0 } else { MIN_STROKE };
                stroke_path(&mut cx.raster, path, &sm, style, s, min_w);
                cx.raster.finish(false, |y, x, cov| {
                    blend_solid(tgt.span(y, x, cov.len()), cov, mask.map(|m| m.row(y, x, cov.len())), *color);
                });
            }
            Item::Glyphs { run, color } => {
                let l = run.lin;
                for (g, ox, oy) in &run.glyphs {
                    let b = g.bounds;
                    let mut gb = Rect::EMPTY;
                    for (gx, gy) in [(b.x0, b.y0), (b.x1, b.y0), (b.x0, b.y1), (b.x1, b.y1)] {
                        gb.add(l[0] * gx + l[2] * gy + ox, l[1] * gx + l[3] * gy + oy);
                    }
                    let gw = win.intersect(&pixel_bounds(&gb, s));
                    if gw.is_empty() {
                        continue;
                    }
                    cx.raster.begin(gw);
                    cx.raster.fill_path(&g.path, &[l[0] * s, l[1] * s, l[2] * s, l[3] * s, ox * s, oy * s]);
                    cx.raster.finish(false, |y, x, cov| {
                        blend_solid(tgt.span(y, x, cov.len()), cov, mask.map(|m| m.row(y, x, cov.len())), *color);
                    });
                }
            }
            Item::Image { img, m, .. } | Item::Stencil { img, m, .. } => {
                let level = image_level(img, m, s);
                let pm = pdf.image_pixmap(img, level);
                let dm = [m[0] as f64 * s as f64, m[1] as f64 * s as f64, m[2] as f64 * s as f64, m[3] as f64 * s as f64, m[4] as f64 * s as f64, m[5] as f64 * s as f64];
                let Some(map) = ImageMap::new(&dm, pm.w, pm.h) else { continue };
                let sampler = Sampler::new(&pm);
                let (alpha, color) = match &e.item {
                    Item::Image { alpha, .. } => (*alpha as u32, [0u8; 4]),
                    Item::Stencil { color, .. } => (color[3] as u32, *color),
                    _ => unreachable!(),
                };
                let stencil = pm.alpha_only;
                let opaque = pm.opaque && alpha == 255;
                let row = |tgt: &mut Target, y: i32, x: i32, cov: Option<&[u8]>, nn: usize| {
                    let (mut u, mut v, du, dv) = map.start(x, y);
                    let mrow = mask.map(|m| m.row(y, x, nn));
                    let dst = tgt.span(y, x, nn);
                    if opaque && cov.is_none() && mrow.is_none() {
                        for d in dst.chunks_exact_mut(4) {
                            let p = sampler.rgba(u >> 8, v >> 8);
                            d[0] = p[0] as u8;
                            d[1] = p[1] as u8;
                            d[2] = p[2] as u8;
                            d[3] = 255;
                            u += du;
                            v += dv;
                        }
                        return;
                    }
                    for (k, d) in dst.chunks_exact_mut(4).enumerate() {
                        let mut a = alpha;
                        if let Some(c) = cov {
                            a = div255(a * c[k] as u32);
                        }
                        if let Some(mr) = mrow {
                            a = div255(a * mr[k] as u32);
                        }
                        if a != 0 {
                            if stencil {
                                let sa = div255(sampler.alpha(u >> 8, v >> 8) * a);
                                if sa != 0 {
                                    let ia = 255 - sa;
                                    d[0] = div255(color[0] as u32 * sa + d[0] as u32 * ia) as u8;
                                    d[1] = div255(color[1] as u32 * sa + d[1] as u32 * ia) as u8;
                                    d[2] = div255(color[2] as u32 * sa + d[2] as u32 * ia) as u8;
                                    d[3] = (sa + div255(d[3] as u32 * ia)) as u8;
                                }
                            } else {
                                let p = sampler.rgba(u >> 8, v >> 8);
                                if p[3] != 0 {
                                    let ia = 255 - div255(p[3] * a);
                                    for c in 0..4 {
                                        d[c] = (div255(p[c] * a) + div255(d[c] as u32 * ia)).min(255) as u8;
                                    }
                                }
                            }
                        }
                        u += du;
                        v += dv;
                    }
                };
                let axis = (dm[1].abs() < 1e-4 && dm[2].abs() < 1e-4) || (dm[0].abs() < 1e-4 && dm[3].abs() < 1e-4);
                if axis {
                    let xs = [dm[4], dm[4] + dm[0] + dm[2]];
                    let ys = [dm[5], dm[5] + dm[1] + dm[3]];
                    let (x0, x1) = snap(xs[0] as f32, xs[1] as f32);
                    let (y0, y1) = snap(ys[0] as f32, ys[1] as f32);
                    let rr = clip.rect.intersect(&IRect::new(x0, y0, x1, y1));
                    if !rr.is_empty() {
                        let nn = rr.width() as usize;
                        let mut lerp = (opaque && mask.is_none() && !stencil).then(|| RowLerp::new(&pm));
                        for y in rr.y0..rr.y1 {
                            if y & 31 == 0 {
                                if let Some(c) = cancel {
                                    if c.load(Ordering::Relaxed) {
                                        return None;
                                    }
                                }
                            }
                            if let Some(l) = lerp.as_mut() {
                                let (u, v, du, dv) = map.start(rr.x0, y);
                                if dv == 0 {
                                    l.row(u, du, v, tgt.span(y, rr.x0, nn));
                                    continue;
                                }
                            }
                            row(&mut tgt, y, rr.x0, None, nn);
                        }
                    }
                } else {
                    let p = |u: f64, v: f64| [(dm[0] * u + dm[2] * v + dm[4]) as f32, (dm[1] * u + dm[3] * v + dm[5]) as f32];
                    cx.raster.begin(win);
                    cx.raster.convex(&[p(0.0, 0.0), p(1.0, 0.0), p(1.0, 1.0), p(0.0, 1.0)]);
                    cx.raster.finish(false, |y, x, cov| {
                        row(&mut tgt, y, x, Some(cov), cov.len());
                    });
                }
            }
            Item::BeginGroup { .. } | Item::EndGroup => {}
        }
    }
    // Flatten any unterminated groups.
    while tgt.layers.len() > 1 {
        let (src, alpha) = tgt.layers.pop().unwrap();
        let dst = &mut tgt.layers.last_mut().unwrap().0;
        let ga = alpha as u32;
        for (d, sp) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            let ia = 255 - div255(sp[3] as u32 * ga);
            for c in 0..4 {
                d[c] = (div255(sp[c] as u32 * ga) + div255(d[c] as u32 * ia)).min(255) as u8;
            }
        }
    }
    let mut out = tgt.layers.pop().unwrap().0;
    for px in out.chunks_exact_mut(4) {
        px[3] = 255;
    }
    Some(out)
}

/// Renders a whole page; returns (width, height, RGBA).
pub fn render_page(pdf: &Pdf, dl: &DisplayList, scale: f32) -> (usize, usize, Vec<u8>) {
    let w = ((dl.width * scale).round() as i32).max(1);
    let h = ((dl.height * scale).round() as i32).max(1);
    let data = render(pdf, dl, scale, IRect::new(0, 0, w, h), None).unwrap_or_default();
    (w as usize, h as usize, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *seed >> 33
    }

    /// The axis-aligned fast path gives exactly the pixels of the general bilinear sampler,
    /// for magnification, minification, mirrored images and coordinates outside the image.
    #[test]
    fn row_lerp_matches_sampler() {
        let mut seed = 1u64;
        for case in 0..400 {
            let (w, h) = (1 + lcg(&mut seed) as usize % 40, 1 + lcg(&mut seed) as usize % 40);
            let mut data: Vec<u8> = (0..w * h * 4).map(|_| lcg(&mut seed) as u8).collect();
            data.chunks_exact_mut(4).for_each(|p| p[3] = 255);
            let pm = Pixmap { w, h, alpha_only: false, opaque: true, data };
            let sampler = Sampler::new(&pm);
            let mut lerp = RowLerp::new(&pm);
            // 40.24 fixed point: steps from 1/16 to 4 texels per pixel, either direction.
            let du = ((lcg(&mut seed) % (4 << 24)) as i64 + (1 << 20)) * if case % 3 == 0 { -1 } else { 1 };
            let u = (lcg(&mut seed) as i64 % ((w as i64 + 4) << 24)) - (2 << 24);
            let n = 1 + lcg(&mut seed) as usize % 120;
            for _ in 0..6 {
                let v = (lcg(&mut seed) as i64 % ((h as i64 + 4) << 24)) - (2 << 24);
                let mut row = vec![0u8; n * 4];
                lerp.row(u, du, v, &mut row);
                for (k, px) in row.chunks_exact(4).enumerate() {
                    let p = sampler.rgba((u + du * k as i64) >> 8, v >> 8);
                    assert_eq!(px, [p[0] as u8, p[1] as u8, p[2] as u8, 255], "case {case} ({w}x{h}) pixel {k}");
                }
            }
        }
    }
}
