//! Image XObjects: lazy decoding (DCT / raw samples), /Decode, colour conversion, soft masks,
//! stencil masks, colour-key masks, mip levels and a bounded, de-duplicating LRU cache.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::color::{default_cmyk, parse_icc, ColorSpace, CsCache, IccProfile};
use super::document::Document;
use super::jpeg;
use super::jpx;
use super::object::{Dict, Obj, Stream};

/// Decoded image. `alpha_only` pixmaps hold one coverage byte per pixel (stencils); others hold
/// premultiplied RGBA.
pub struct Pixmap {
    pub w: usize,
    pub h: usize,
    pub alpha_only: bool,
    pub opaque: bool,
    pub data: Vec<u8>,
}

pub struct ImageSource {
    pub id: u64,
    pub width: usize,
    pub height: usize,
    stream: Arc<Stream>,
    dct: bool,
    jpx: bool,
    ccitt: bool,
    unsupported: bool,
    color_transform: Option<bool>,
    bpc: u32,
    pub stencil: bool,
    cs: Option<Arc<ColorSpace>>,
    decode: Option<Vec<f32>>,
    smask: Option<Arc<ImageSource>>,
    mask: Option<Arc<ImageSource>>,
    color_key: Option<Vec<i64>>,
}

struct Samples {
    w: usize,
    h: usize,
    n: usize,
    data: Vec<u8>,
    /// Optional alpha channel decoded directly from the image container (e.g. JP2 `cdef`).
    alpha: Option<Vec<u8>>,
    alpha_premultiplied: bool,
    /// Implicit colour space & optional ICC profile from JP2 container when PDF omits `/ColorSpace`.
    jpx_cs: Option<jpx::JpxColorSpace>,
    jpx_icc: Option<Vec<u8>>,
    /// Levels already applied by the decoder (DCT-domain scaling).
    level_done: u8,
}

fn filter_names(doc: &Document, d: &Dict) -> Vec<String> {
    match d.get("Filter").or_else(|| d.get("F")).map(|f| doc.resolve(f)) {
        Some(Obj::Name(n)) => vec![n.to_string()],
        Some(Obj::Array(a)) => a.iter().filter_map(|o| doc.resolve(o).as_name().map(|s| s.to_string())).collect(),
        _ => Vec::new(),
    }
}

impl ImageSource {
    pub fn new(doc: &Document, stream: &Arc<Stream>, id: u64, cs_res: Option<&Dict>, cs_cache: &CsCache, depth: u32) -> ImageSource {
        let d = &stream.dict;
        let int = |a: &str, b: &str| doc.get_int(d, a).or_else(|| doc.get_int(d, b));
        let width = int("Width", "W").unwrap_or(0).clamp(0, 1 << 16) as usize;
        let height = int("Height", "H").unwrap_or(0).clamp(0, 1 << 16) as usize;
        let stencil = doc.get(d, "ImageMask").as_bool().or_else(|| doc.get(d, "IM").as_bool()).unwrap_or(false);
        let bpc = if stencil { 1 } else { int("BitsPerComponent", "BPC").unwrap_or(8).clamp(1, 16) as u32 };
        let filters = filter_names(doc, d);
        let last = filters.last().map(|s| s.as_str()).unwrap_or("");
        let dct = matches!(last, "DCTDecode" | "DCT");
        let jpx = last == "JPXDecode";
        let ccitt = matches!(last, "CCITTFaxDecode" | "CCF");
        let unsupported = last == "JBIG2Decode";
        let mut color_transform = None;
        if dct {
            let parms = d.get("DecodeParms").or_else(|| d.get("DP")).map(|p| doc.resolve(p));
            let pd = match parms {
                Some(Obj::Dict(pd)) => Some(pd),
                Some(Obj::Array(a)) => a.last().map(|o| doc.resolve(o)).and_then(|o| if let Obj::Dict(pd) = o { Some(pd) } else { None }),
                _ => None,
            };
            if let Some(pd) = pd {
                color_transform = doc.get_int(&pd, "ColorTransform").map(|v| v != 0);
            }
        }
        let cs = if stencil { None } else { d.get("ColorSpace").or_else(|| d.get("CS")).map(|o| ColorSpace::parse(doc, o, cs_res, cs_cache, 0)) };
        let decode = doc.get_nums(d, "Decode").or_else(|| doc.get_nums(d, "D")).map(|v| v.iter().map(|x| *x as f32).collect());
        let mut smask = None;
        let mut mask = None;
        let mut color_key = None;
        if depth == 0 && !stencil {
            if let Obj::Stream(s) = doc.get(d, "SMask") {
                smask = Some(Arc::new(ImageSource::new(doc, &s, 0, None, cs_cache, depth + 1)));
            }
            match doc.get(d, "Mask") {
                Obj::Stream(s) => mask = Some(Arc::new(ImageSource::new(doc, &s, 0, None, cs_cache, depth + 1))),
                Obj::Array(a) => color_key = Some(a.iter().map(|o| doc.resolve(o).as_int().unwrap_or(0)).collect()),
                _ => {}
            }
        }
        ImageSource { id, width, height, stream: stream.clone(), dct, jpx, ccitt, unsupported, color_transform, bpc, stencil, cs, decode, smask, mask, color_key }
    }

    /// Largest sample grid among the image and its masks (drives mip level selection).
    pub fn effective_size(&self) -> (usize, usize) {
        let (mut w, mut h) = (self.width, self.height);
        for m in [&self.smask, &self.mask].into_iter().flatten() {
            w = w.max(m.width);
            h = h.max(m.height);
        }
        (w, h)
    }

    fn samples(&self, doc: &Document, level: u8) -> Option<Samples> {
        if self.unsupported || self.width == 0 || self.height == 0 {
            return None;
        }
        if self.dct {
            let ds = doc.decode_stream(&self.stream);
            let shift = level.min(3) as u32;
            let j = jpeg::decode(&ds, shift, self.color_transform).ok()?;
            return Some(Samples { w: j.width, h: j.height, n: j.ncomp, data: j.data, alpha: None, alpha_premultiplied: false, jpx_cs: None, jpx_icc: None, level_done: shift as u8 });
        }
        if self.jpx {
            let ds = doc.decode_stream(&self.stream);
            let j = jpx::decode(&ds).ok()?;
            return Some(Samples { w: j.width, h: j.height, n: j.ncomp, data: j.data, alpha: j.alpha, alpha_premultiplied: j.alpha_premultiplied, jpx_cs: Some(j.color_space), jpx_icc: j.icc_profile, level_done: 0 });
        }
        let raw = doc.stream_bytes(&self.stream);
        let n = if self.stencil { 1 } else { self.cs.as_ref().map(|c| c.ncomp()).unwrap_or(1).max(1) };
        let indexed = matches!(self.cs.as_deref(), Some(ColorSpace::Indexed { .. }));
        let data = unpack(&raw, self.width, self.height, n, self.bpc, indexed);
        Some(Samples { w: self.width, h: self.height, n, data, alpha: None, alpha_premultiplied: false, jpx_cs: None, jpx_icc: None, level_done: 0 })
    }

    /// Timing breakdown for diagnostics: (description, stream/entropy decode ms, total decode ms).
    pub fn profile(&self, doc: &Document) -> (String, f64, f64) {
        let t = std::time::Instant::now();
        let s = self.samples(doc, 0);
        let a = t.elapsed().as_secs_f64() * 1000.0;
        let t = std::time::Instant::now();
        let pm = self.decode(doc, 0);
        let b = t.elapsed().as_secs_f64() * 1000.0;
        let kind = if self.dct { "DCT" } else if self.jpx { "JPX" } else if self.ccitt { "CCITT" } else { "Flate" };
        let n = s.as_ref().map(|s| s.n).unwrap_or(0);
        (format!("{kind} {}x{} n={n} bpc={} mask={} -> {}x{}", self.width, self.height, self.bpc, self.smask.is_some() || self.mask.is_some(), pm.w, pm.h), a, b)
    }

    /// Decodes this image as a coverage mask (stencil or soft mask).
    fn decode_alpha(&self, doc: &Document, level: u8) -> Option<(usize, usize, Vec<u8>)> {
        let s = self.samples(doc, level)?;
        let inverted = matches!(self.decode.as_deref(), Some([a, b, ..]) if a > b);
        // Stencil: sample 0 paints (unless /Decode [1 0]); soft mask: sample is the alpha.
        let invert = if self.stencil { !inverted } else { inverted };
        let mut a: Vec<u8> = if s.n == 1 { s.data } else { s.data.chunks_exact(s.n).map(|c| c[0]).collect() };
        if invert {
            for v in &mut a {
                *v = 255 - *v;
            }
        }
        let (mut w, mut h) = (s.w, s.h);
        let mut lv = s.level_done;
        while lv < level && (w > 1 || h > 1) {
            let (nw, nh, nd) = box_half(&a, w, h, 1);
            a = nd;
            w = nw;
            h = nh;
            lv += 1;
        }
        Some((w, h, a))
    }

    /// Decodes the image at mip `level` (each level halves both dimensions).
    pub fn decode(&self, doc: &Document, level: u8) -> Pixmap {
        let empty = || Pixmap { w: 1, h: 1, alpha_only: self.stencil, opaque: false, data: vec![0; if self.stencil { 1 } else { 4 }] };
        if self.stencil {
            return match self.decode_alpha(doc, level) {
                Some((w, h, data)) => Pixmap { w, h, alpha_only: true, opaque: false, data },
                None => empty(),
            };
        }
        // With a mask larger than the image, `level` refers to the larger grid: each part is
        // only reduced as far as the common target size allows.
        let (ew, eh) = self.effective_size();
        let half = |v: usize, l: u8| ((v + (1usize << l) - 1) >> l).max(1);
        let (tw, th) = (half(ew, level), half(eh, level));
        let own_level = |w: usize, h: usize| -> u8 {
            let mut l = 0u8;
            while l < level && half(w, l + 1) >= tw && half(h, l + 1) >= th {
                l += 1;
            }
            l
        };
        let level = own_level(self.width, self.height);
        let Some(s) = self.samples(doc, level) else { return empty() };
        let Samples { mut w, mut h, n, data: mut samples, alpha: jpx_alpha, alpha_premultiplied, jpx_cs, jpx_icc, level_done } = s;
        // Colour space: must agree with the sample layout (ISO 32000 allows JPXDecode to omit /ColorSpace).
        let cs: Arc<ColorSpace> = match &self.cs {
            Some(cs) if cs.ncomp() == n => cs.clone(),
            _ => {
                let icc_cs = jpx_icc.as_deref().and_then(parse_icc).and_then(|prof| match (n, prof) {
                    (3, IccProfile::Rgb(x)) => Some(ColorSpace::Rgb(x)),
                    (4, IccProfile::Cmyk(l)) => Some(ColorSpace::Cmyk(l)),
                    _ => None,
                });
                Arc::new(icc_cs.unwrap_or_else(|| match jpx_cs {
                    Some(jpx::JpxColorSpace::Gray) if n == 1 => ColorSpace::Gray,
                    Some(jpx::JpxColorSpace::Rgb) if n == 3 => ColorSpace::Rgb(None),
                    Some(jpx::JpxColorSpace::Cmyk) if n == 4 => ColorSpace::Cmyk(default_cmyk()),
                    _ => match n {
                        1 => ColorSpace::Gray,
                        3 => ColorSpace::Rgb(None),
                        _ => ColorSpace::Cmyk(default_cmyk()),
                    },
                }))
            }
        };
        let indexed = matches!(&*cs, ColorSpace::Indexed { .. });
        // Colour-key mask (raw sample ranges).
        let mut alpha: Option<Vec<u8>> = None;
        if let Some(key) = &self.color_key {
            if key.len() >= 2 * n {
                let maxv = ((1u32 << self.bpc.min(16)) - 1) as f32;
                let to8 = |v: i64| -> i64 {
                    if indexed || self.bpc == 8 {
                        v
                    } else {
                        (v as f32 * 255.0 / maxv).round() as i64
                    }
                };
                let rng: Vec<(i64, i64)> = (0..n).map(|i| (to8(key[2 * i]), to8(key[2 * i + 1]))).collect();
                alpha = Some(samples.chunks_exact(n).map(|px| if px.iter().zip(&rng).all(|(v, (lo, hi))| (*v as i64) >= *lo && (*v as i64) <= *hi) { 0 } else { 255 }).collect());
            }
        }
        // /Decode
        if let Some(dec) = &self.decode {
            if !indexed && !matches!(&*cs, ColorSpace::Lab { .. }) && dec.len() >= 2 * n {
                let non_default = (0..n).any(|i| (dec[2 * i] - 0.0).abs() > 1e-3 || (dec[2 * i + 1] - 1.0).abs() > 1e-3);
                if non_default {
                    let luts: Vec<[u8; 256]> = (0..n)
                        .map(|i| {
                            let (lo, hi) = (dec[2 * i], dec[2 * i + 1]);
                            let mut t = [0u8; 256];
                            for (v, o) in t.iter_mut().enumerate() {
                                *o = ((lo + v as f32 / 255.0 * (hi - lo)).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                            }
                            t
                        })
                        .collect();
                    for px in samples.chunks_exact_mut(n) {
                        for (v, t) in px.iter_mut().zip(&luts) {
                            *v = t[*v as usize];
                        }
                    }
                }
            }
        }
        // Colour conversion.
        let mut rgba = vec![0u8; w * h * 4];
        if samples.len() < w * h * n {
            samples.resize(w * h * n, 0);
        }
        for (src, dst) in samples.chunks_exact(w * n).zip(rgba.chunks_exact_mut(w * 4)) {
            cs.convert_row(src, dst);
        }
        drop(samples);
        if let Some(a) = &alpha {
            for (px, a) in rgba.chunks_exact_mut(4).zip(a) {
                px[3] = *a;
            }
        }
        let mut has_alpha = alpha.is_some();
        if let Some(ja) = &jpx_alpha {
            for (px, &a) in rgba.chunks_exact_mut(4).zip(ja) {
                px[3] = if has_alpha { ((px[3] as u32 * a as u32 + 127) / 255) as u8 } else { a };
            }
            if alpha_premultiplied {
                unpremultiply(&mut rgba);
            }
            has_alpha = true;
        }
        // Remaining mip levels.
        let mut lv = level_done;
        while lv < level && (w > 1 || h > 1) {
            if has_alpha {
                premultiply(&mut rgba);
            }
            let (nw, nh, nd) = box_half(&rgba, w, h, 4);
            rgba = nd;
            w = nw;
            h = nh;
            lv += 1;
            if has_alpha {
                unpremultiply(&mut rgba);
            }
        }
        // Soft mask / explicit mask.
        let m = self.smask.as_ref().or(self.mask.as_ref()).and_then(|m| m.decode_alpha(doc, own_level(m.width, m.height)));
        if let Some((mw, mh, mut ma)) = m {
            let (tw, th) = (w.max(mw), h.max(mh));
            if (tw, th) != (w, h) {
                rgba = resize(&rgba, w, h, 4, tw, th);
                w = tw;
                h = th;
            }
            if (tw, th) != (mw, mh) {
                ma = resize(&ma, mw, mh, 1, tw, th);
            }
            for (px, a) in rgba.chunks_exact_mut(4).zip(&ma) {
                px[3] = ((px[3] as u32 * *a as u32 + 127) / 255) as u8;
            }
            has_alpha = true;
        }
        if has_alpha {
            premultiply(&mut rgba);
        }
        Pixmap { w, h, alpha_only: false, opaque: !has_alpha, data: rgba }
    }
}

fn premultiply(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a != 255 {
            px[0] = ((px[0] as u32 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u32 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u32 * a + 127) / 255) as u8;
        }
    }
}

fn unpremultiply(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a != 255 && a != 0 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
}

/// Unpacks packed samples to one byte per component. Non-indexed samples are scaled to 0..255.
fn unpack(raw: &[u8], w: usize, h: usize, n: usize, bpc: u32, indexed: bool) -> Vec<u8> {
    let count = w * h * n;
    let mut out = vec![0u8; count];
    match bpc {
        8 => {
            let m = count.min(raw.len());
            out[..m].copy_from_slice(&raw[..m]);
        }
        16 => {
            for (o, c) in out.iter_mut().zip(raw.chunks_exact(2)) {
                *o = c[0];
            }
        }
        _ => {
            let row_bytes = (w * n * bpc as usize + 7) / 8;
            let maxv = (1u32 << bpc) - 1;
            let scale: Vec<u8> = (0..=maxv).map(|v| if indexed { v as u8 } else { (v * 255 / maxv) as u8 }).collect();
            for (y, orow) in out.chunks_exact_mut(w * n).enumerate() {
                let start = y * row_bytes;
                if start >= raw.len() {
                    break;
                }
                let irow = &raw[start..(start + row_bytes).min(raw.len())];
                if bpc == 1 {
                    for (x, o) in orow.iter_mut().enumerate() {
                        let byte = irow.get(x >> 3).copied().unwrap_or(0);
                        *o = scale[((byte >> (7 - (x & 7))) & 1) as usize];
                    }
                } else {
                    let mut bit = 0usize;
                    for o in orow.iter_mut() {
                        let byte = irow.get(bit >> 3).copied().unwrap_or(0) as u32;
                        let shift = 8 - bpc as usize - (bit & 7);
                        *o = scale[((byte >> shift) & maxv) as usize];
                        bit += bpc as usize;
                    }
                }
            }
        }
    }
    out
}

/// 2x box downsample of an image with `ch` interleaved channels.
fn box_half(src: &[u8], w: usize, h: usize, ch: usize) -> (usize, usize, Vec<u8>) {
    let nw = (w + 1) / 2;
    let nh = (h + 1) / 2;
    let mut out = vec![0u8; nw * nh * ch];
    for y in 0..nh {
        let y0 = 2 * y;
        let y1 = (2 * y + 1).min(h - 1);
        let r0 = &src[y0 * w * ch..(y0 + 1) * w * ch];
        let r1 = &src[y1 * w * ch..(y1 + 1) * w * ch];
        let orow = &mut out[y * nw * ch..(y + 1) * nw * ch];
        let full = w / 2;
        for x in 0..full {
            let i = 2 * x * ch;
            for c in 0..ch {
                orow[x * ch + c] = ((r0[i + c] as u32 + r0[i + ch + c] as u32 + r1[i + c] as u32 + r1[i + ch + c] as u32 + 2) >> 2) as u8;
            }
        }
        if full < nw {
            let i = 2 * full * ch;
            for c in 0..ch {
                orow[full * ch + c] = ((r0[i + c] as u32 + r1[i + c] as u32 + 1) >> 1) as u8;
            }
        }
    }
    (nw, nh, out)
}

/// Bilinear resize.
fn resize(src: &[u8], w: usize, h: usize, ch: usize, tw: usize, th: usize) -> Vec<u8> {
    let mut out = vec![0u8; tw * th * ch];
    if w == 0 || h == 0 {
        return out;
    }
    let xs: Vec<(usize, usize, u32)> = (0..tw)
        .map(|x| {
            let f = ((x as f32 + 0.5) * w as f32 / tw as f32 - 0.5).clamp(0.0, (w - 1) as f32);
            let x0 = f as usize;
            (x0, (x0 + 1).min(w - 1), ((f - x0 as f32) * 256.0) as u32)
        })
        .collect();
    for (y, orow) in out.chunks_exact_mut(tw * ch).enumerate() {
        let f = ((y as f32 + 0.5) * h as f32 / th as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let y0 = f as usize;
        let y1 = (y0 + 1).min(h - 1);
        let fy = ((f - y0 as f32) * 256.0) as u32;
        let r0 = &src[y0 * w * ch..(y0 + 1) * w * ch];
        let r1 = &src[y1 * w * ch..(y1 + 1) * w * ch];
        for (x, &(x0, x1, fx)) in xs.iter().enumerate() {
            for c in 0..ch {
                let top = r0[x0 * ch + c] as u32 * (256 - fx) + r0[x1 * ch + c] as u32 * fx;
                let bot = r1[x0 * ch + c] as u32 * (256 - fx) + r1[x1 * ch + c] as u32 * fx;
                orow[x * ch + c] = ((top * (256 - fy) + bot * fy + 32768) >> 16) as u8;
            }
        }
    }
    out
}

// ------------------------------------------------------------------------------------------
// Cache
// ------------------------------------------------------------------------------------------

struct Entry {
    slot: Arc<OnceLock<Arc<Pixmap>>>,
    used: u64,
    bytes: usize,
}

struct Inner {
    map: HashMap<(u64, u8), Entry>,
    tick: u64,
    bytes: usize,
}

/// Decoded-image cache shared by all pages of a document: bounded by bytes, LRU eviction, and
/// concurrent requests for the same image wait for a single decode.
pub struct ImageCache {
    inner: Mutex<Inner>,
    budget: usize,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub decode_nanos: AtomicU64,
}

impl ImageCache {
    pub fn new(budget: usize) -> ImageCache {
        ImageCache { inner: Mutex::new(Inner { map: HashMap::new(), tick: 0, bytes: 0 }), budget, hits: AtomicU64::new(0), misses: AtomicU64::new(0), decode_nanos: AtomicU64::new(0) }
    }

    pub fn get(&self, doc: &Document, img: &ImageSource, level: u8) -> Arc<Pixmap> {
        let key = (img.id, level);
        let slot = {
            let mut g = self.inner.lock().unwrap();
            g.tick += 1;
            let tick = g.tick;
            let e = g.map.entry(key).or_insert_with(|| Entry { slot: Arc::new(OnceLock::new()), used: tick, bytes: 0 });
            e.used = tick;
            e.slot.clone()
        };
        if let Some(p) = slot.get() {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return p.clone();
        }
        let mut decoded = false;
        let pm = slot
            .get_or_init(|| {
                decoded = true;
                let t = std::time::Instant::now();
                let p = Arc::new(img.decode(doc, level));
                self.decode_nanos.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                p
            })
            .clone();
        if decoded {
            self.misses.fetch_add(1, Ordering::Relaxed);
            let mut g = self.inner.lock().unwrap();
            let bytes = pm.data.len();
            let mut added = false;
            if let Some(e) = g.map.get_mut(&key) {
                if e.bytes == 0 && Arc::ptr_eq(&e.slot, &slot) {
                    e.bytes = bytes;
                    added = true;
                }
            }
            if added {
                g.bytes += bytes;
            }
            // Evict least recently used entries (never the one just produced).
            while g.bytes > self.budget {
                let victim = g.map.iter().filter(|(k, e)| **k != key && e.bytes > 0).min_by_key(|(_, e)| e.used).map(|(k, _)| *k);
                match victim {
                    Some(k) => {
                        if let Some(e) = g.map.remove(&k) {
                            g.bytes -= e.bytes;
                        }
                    }
                    None => break,
                }
            }
        } else {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        pm
    }

    pub fn bytes(&self) -> usize {
        self.inner.lock().unwrap().bytes
    }

    /// True when the image is decoded (or being decoded) at `level`.
    pub fn contains(&self, id: u64, level: u8) -> bool {
        self.inner.lock().unwrap().map.contains_key(&(id, level))
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_bits() {
        let raw = [0b1010_0000u8, 0b0100_0000];
        let out = unpack(&raw, 3, 2, 1, 1, false);
        assert_eq!(out, vec![255, 0, 255, 0, 255, 0]);
        let out = unpack(&[0b0001_1011], 4, 1, 1, 2, true);
        assert_eq!(out, vec![0, 1, 2, 3]);
        let out = unpack(&[0xF0], 2, 1, 1, 4, false);
        assert_eq!(out, vec![255, 0]);
    }

    #[test]
    fn box_and_resize() {
        let src = vec![0u8, 100, 200, 100, 0, 100, 200, 100, 50, 50, 50, 50];
        let (w, h, d) = box_half(&src, 4, 3, 1);
        assert_eq!((w, h), (2, 2));
        assert_eq!(d, vec![50, 150, 50, 50]);
        let up = resize(&[0, 255], 2, 1, 1, 4, 1);
        assert_eq!(up.len(), 4);
        assert!(up[0] < up[1] && up[1] < up[2] && up[2] <= up[3]);
    }

    fn build_minimal_pdf(img_dict: &str, img_bytes: &[u8], content: &str) -> Vec<u8> {
        let mut pdf = Vec::new();
        let mut offs = vec![0usize];
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let push_obj = |pdf: &mut Vec<u8>, offs: &mut Vec<usize>, num: usize, body: &[u8]| {
            offs.push(pdf.len());
            pdf.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        };
        push_obj(&mut pdf, &mut offs, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push_obj(&mut pdf, &mut offs, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
        push_obj(&mut pdf, &mut offs, 3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>");
        let mut img_obj = Vec::new();
        img_obj.extend_from_slice(format!("<< /Type /XObject /Subtype /Image {img_dict} /Length {} >>\nstream\n", img_bytes.len()).as_bytes());
        img_obj.extend_from_slice(img_bytes);
        img_obj.extend_from_slice(b"\nendstream");
        push_obj(&mut pdf, &mut offs, 4, &img_obj);
        let c_obj = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
        push_obj(&mut pdf, &mut offs, 5, c_obj.as_bytes());
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len()).as_bytes());
        for &o in &offs[1..] {
            pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offs.len()).as_bytes());
        pdf
    }

    #[test]
    fn ccitt_stencil_image_mask_polarity() {
        // Group 4 2x2: row 0 = 1W + 1B, row 1 = 1B + 1W (encoded with Horiz + V(0) + EOFB).
        // Row 0: H(1W=000111, 1B=010) -> 001 000111 010
        // Row 1: ref has change at 1 (W->B). H(0W=00110101, 1B=010), V(0) to 2 (1) -> 001 00110101 010 1
        // EOFB: 000000000001 000000000001
        // Bits: 00100011 10100010 01101010 10100000 00000010 00000000 00100000
        let g4 = [0b0010_0011, 0b1010_0010, 0b0110_1010, 0b1010_0000, 0b0000_0010, 0b0000_0000, 0b0010_0000];
        let pdf_bytes = build_minimal_pdf(
            "/Width 2 /Height 2 /BitsPerComponent 1 /ImageMask true /Filter /CCITTFaxDecode /DecodeParms << /K -1 /Columns 2 >>",
            &g4,
            "1 0 0 rg 8 0 0 8 0 0 cm /Im0 Do",
        );
        let pdf = crate::pdf::Pdf::from_bytes(pdf_bytes).expect("pdf opens");
        let dl = pdf.display_list(0, false);
        let (w, h, rgba) = crate::pdf::render::render_page(&pdf, &dl, 1.0);
        assert_eq!((w, h), (8, 8));
        // Top-left (1,1) is white -> transparent -> page background white (255,255,255).
        let px = |x: usize, y: usize| -> [u8; 3] {
            let o = (y * w + x) * 4;
            [rgba[o], rgba[o + 1], rgba[o + 2]]
        };
        assert_eq!(px(1, 1), [255, 255, 255], "top-left should be transparent white");
        // Top-right (6,1) is black in CCITT -> painted red (255,0,0).
        assert_eq!(px(6, 1), [255, 0, 0], "top-right should paint fill colour");
        // Bottom-left (1,6) is black in CCITT -> painted red (255,0,0).
        assert_eq!(px(1, 6), [255, 0, 0], "bottom-left should paint fill colour");
        // Bottom-right (6,6) is white -> transparent white.
        assert_eq!(px(6, 6), [255, 255, 255], "bottom-right should be transparent white");
    }

    #[test]
    fn jpx_implicit_colorspace_omitted_in_pdf() {
        // Minimal 1x1 lossless RGB J2K (constant pixel = (200, 50, 100), no /ColorSpace in PDF dict).
        // Empty tile packets produce centered value 0 -> +128 -> gray (128,128,128), valid 3-comp RGB.
        let mut j2k = Vec::new();
        j2k.extend_from_slice(&[0xFF, 0x4F]); // SOC
        // SIZ: 1x1, 3 comps 8-bit unsigned
        j2k.extend_from_slice(&[0xFF, 0x51, 0x00, 47, 0x00, 0x00]);
        j2k.extend_from_slice(&1u32.to_be_bytes());
        j2k.extend_from_slice(&1u32.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&1u32.to_be_bytes());
        j2k.extend_from_slice(&1u32.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&0u32.to_be_bytes());
        j2k.extend_from_slice(&3u16.to_be_bytes());
        j2k.extend_from_slice(&[7, 1, 1, 7, 1, 1, 7, 1, 1]);
        // COD: NL=0, 1 layer, MCT=0, 5/3
        j2k.extend_from_slice(&[0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01]);
        // QCD: reversible, G=1, exp=8
        j2k.extend_from_slice(&[0xFF, 0x5C, 0x00, 0x04, 0x20, 0x40]);
        // SOT + SOD + 3 empty packets (0x00, 0x00, 0x00) + EOC
        let psot = (12 + 2 + 3) as u32;
        j2k.extend_from_slice(&[0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00]);
        j2k.extend_from_slice(&psot.to_be_bytes());
        j2k.extend_from_slice(&[0x00, 0x01, 0xFF, 0x93, 0x00, 0x00, 0x00, 0xFF, 0xD9]);

        let pdf_bytes = build_minimal_pdf("/Width 1 /Height 1 /Filter /JPXDecode", &j2k, "8 0 0 8 0 0 cm /Im0 Do");
        let pdf = crate::pdf::Pdf::from_bytes(pdf_bytes).expect("pdf opens");
        let dl = pdf.display_list(0, false);
        let (w, h, rgba) = crate::pdf::render::render_page(&pdf, &dl, 1.0);
        assert_eq!((w, h), (8, 8));
        assert_eq!(&rgba[0..4], &[128, 128, 128, 255]);
    }
}
