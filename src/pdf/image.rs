//! Image XObjects: lazy decoding (DCT / raw samples), /Decode, colour conversion, soft masks,
//! stencil masks, colour-key masks, mip levels and a bounded, de-duplicating LRU cache.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::ccitt;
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
    ccitt_black_is_1: bool,
    smask_in_data: u8,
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

/// Upper bound on decoded sample/RGBA buffer size (256 MiB = 64 MP RGBA).
const MAX_IMAGE_BYTES: usize = 256 << 20;

fn within_budget(w: usize, h: usize, n: usize) -> bool {
    w.checked_mul(h).and_then(|px| px.checked_mul(n.max(4))).map_or(false, |b| b <= MAX_IMAGE_BYTES)
}

/// `/Decode [0 1 0 1 ...]` (or longer) for `n` components.
fn is_default_decode(d: &[f32], n: usize) -> bool {
    d.len() >= 2 * n && (0..n).all(|i| d[2 * i].abs() <= 1e-3 && (d[2 * i + 1] - 1.0).abs() <= 1e-3)
}

struct Samples {
    w: usize,
    h: usize,
    n: usize,
    /// `n` bytes per pixel, or RGBA (`R G B 255`) when `rgba` is set.
    data: Vec<u8>,
    rgba: bool,
    /// Optional alpha channel decoded directly from the image container (e.g. JP2 `cdef`).
    alpha: Option<Vec<u8>>,
    alpha_premultiplied: bool,
    unpremultiplied: bool,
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
        let mut ccitt_black_is_1 = false;
        if dct || ccitt {
            let parms = d.get("DecodeParms").or_else(|| d.get("DP")).map(|p| doc.resolve(p));
            let pd = match parms {
                Some(Obj::Dict(pd)) => Some(pd),
                Some(Obj::Array(a)) => a.last().map(|o| doc.resolve(o)).and_then(|o| if let Obj::Dict(pd) = o { Some(pd) } else { None }),
                _ => None,
            };
            if let Some(pd) = pd {
                if dct {
                    color_transform = doc.get_int(&pd, "ColorTransform").map(|v| v != 0);
                } else {
                    ccitt_black_is_1 = doc.get(&pd, "BlackIs1").as_bool().unwrap_or(false);
                }
            }
        }
        let smask_in_data = doc.get_int(d, "SMaskInData").unwrap_or(0).clamp(0, 2) as u8;
        let cs = if stencil { None } else { d.get("ColorSpace").or_else(|| d.get("CS")).map(|o| ColorSpace::parse(doc, o, cs_res, cs_cache, 0)) };
        let decode = doc.get_nums(d, "Decode").or_else(|| doc.get_nums(d, "D")).map(|v| v.iter().map(|x| *x as f32).collect());
        let mut smask = None;
        let mut mask = None;
        let mut color_key = None;
        if depth == 0 && !stencil {
            // PDF Table 89: ignore external /SMask on JPX images when /SMaskInData is nonzero.
            if !(jpx && smask_in_data != 0) {
                if let Obj::Stream(s) = doc.get(d, "SMask") {
                    smask = Some(Arc::new(ImageSource::new(doc, &s, 0, None, cs_cache, depth + 1)));
                }
            }
            match doc.get(d, "Mask") {
                Obj::Stream(s) => mask = Some(Arc::new(ImageSource::new(doc, &s, 0, None, cs_cache, depth + 1))),
                Obj::Array(a) => color_key = Some(a.iter().map(|o| doc.resolve(o).as_int().unwrap_or(0)).collect()),
                _ => {}
            }
        }
        ImageSource { id, width, height, stream: stream.clone(), dct, jpx, ccitt, ccitt_black_is_1, smask_in_data, unsupported, color_transform, bpc, stencil, cs, decode, smask, mask, color_key }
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

    /// True when samples with `n` components need no per-sample work before display: no colour
    /// key, default /Decode, and a colour space that maps them to RGB unchanged (DeviceGray,
    /// DeviceRGB or the implicit space). Such images can be decoded straight to RGBA.
    fn plain(&self, n: usize) -> bool {
        if self.stencil || self.color_key.is_some() || self.decode.as_deref().is_some_and(|d| d.len() >= 2 * n && !is_default_decode(d, n)) {
            return false;
        }
        match self.cs.as_deref() {
            Some(cs) if cs.ncomp() == n => matches!(cs, ColorSpace::Gray | ColorSpace::Rgb(None)),
            _ => n == 1 || n == 3,
        }
    }

    fn samples(&self, doc: &Document, level: u8, layout: jpeg::Layout) -> Option<Samples> {
        if self.unsupported || self.width == 0 || self.height == 0 {
            return None;
        }
        if self.dct {
            let ds = doc.decode_stream(&self.stream);
            let shift = level.min(3) as u32;
            let layout = match layout {
                jpeg::Layout::Rgba if jpeg::probe(&ds).is_some_and(|i| self.plain(i.ncomp)) => jpeg::Layout::Rgba,
                _ => jpeg::Layout::Interleaved,
            };
            let j = jpeg::decode_with(&ds, shift, self.color_transform, layout).ok()?;
            if !within_budget(j.width, j.height, j.ncomp) {
                return None;
            }
            return Some(Samples { w: j.width, h: j.height, n: j.ncomp, data: j.data, rgba: j.rgba, alpha: None, alpha_premultiplied: false, unpremultiplied: false, jpx_cs: None, jpx_icc: None, level_done: shift as u8 });
        }
        if self.jpx {
            let ds = doc.decode_stream(&self.stream);
            let indexed = matches!(self.cs.as_deref(), Some(ColorSpace::Indexed { .. }));
            let opts = jpx::DecodeOptions {
                use_container_cs: self.cs.is_none(),
                indexed,
                smask_in_data: self.smask_in_data,
                expected_color_comps: self.cs.as_ref().map(|c| c.ncomp()),
            };
            let j = jpx::decode(&ds, opts).ok()?;
            if !within_budget(j.width, j.height, j.ncomp) {
                return None;
            }
            return Some(Samples { w: j.width, h: j.height, n: j.ncomp, data: j.data, rgba: false, alpha: j.alpha, alpha_premultiplied: j.alpha_premultiplied, unpremultiplied: j.unpremultiplied, jpx_cs: Some(j.color_space), jpx_icc: j.icc_profile, level_done: 0 });
        }
        let n = if self.stencil { 1 } else { self.cs.as_ref().map(|c| c.ncomp()).unwrap_or(1).max(1) };
        if !within_budget(self.width, self.height, n) {
            return None;
        }
        let mut raw = doc.stream_bytes(&self.stream);
        if self.ccitt {
            let row_bytes = (self.width + 7) / 8;
            if let Some(need) = row_bytes.checked_mul(self.height) {
                if need <= ccitt::MAX_DECODED_BYTES && raw.len() < need {
                    raw.resize(need, if self.ccitt_black_is_1 { 0x00 } else { 0xFF });
                }
            }
        }
        let indexed = matches!(self.cs.as_deref(), Some(ColorSpace::Indexed { .. }));
        let data = unpack(&raw, self.width, self.height, n, self.bpc, indexed);
        Some(Samples { w: self.width, h: self.height, n, data, rgba: false, alpha: None, alpha_premultiplied: false, unpremultiplied: false, jpx_cs: None, jpx_icc: None, level_done: 0 })
    }

    /// Timing breakdown for diagnostics: (description, stream/entropy decode ms, total decode ms).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn profile(&self, doc: &Document) -> (String, f64, f64) {
        let t = std::time::Instant::now();
        let s = self.samples(doc, 0, jpeg::Layout::Rgba);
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
        let s = self.samples(doc, level, jpeg::Layout::Interleaved)?;
        // ISO 32000-1 §7.4.9 / Table 89: JPX soft masks ignore /Decode; only stencil ImageMasks honor it.
        let inverted = (!self.jpx || self.stencil) && matches!(self.decode.as_deref(), Some([a, b, ..]) if a > b);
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
        let Some(s) = self.samples(doc, level, jpeg::Layout::Rgba) else { return empty() };
        let Samples { mut w, mut h, n, data: mut samples, rgba: samples_rgba, alpha: jpx_alpha, alpha_premultiplied, unpremultiplied: jpx_unpremultiplied, jpx_cs, jpx_icc, level_done } = s;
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
        if let (Some(key), false) = (&self.color_key, samples_rgba) {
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
        // /Decode (ISO 32000-1 §7.4.9: ignored for ordinary JPXDecode images; masks are handled in decode_alpha).
        if let (Some(dec), false) = (&self.decode, samples_rgba) {
            if !self.jpx && !indexed && !matches!(&*cs, ColorSpace::Lab { .. }) && dec.len() >= 2 * n {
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
        // ISO 32000-1 Table 89: honor JPX opacity only when /SMaskInData is 1 or 2;
        // undo preblending (/SMaskInData 2 or JP2 premultiplied opacity) in the source colour space.
        let use_jpx_alpha = self.smask_in_data != 0;
        if use_jpx_alpha && !jpx_unpremultiplied && (self.smask_in_data == 2 || alpha_premultiplied) {
            if let Some(ja) = &jpx_alpha {
                for (px, &a) in samples.chunks_exact_mut(n).zip(ja) {
                    let a = a as u32;
                    if a != 0 && a != 255 {
                        for v in px.iter_mut() {
                            *v = ((*v as u32 * 255 + a / 2) / a).min(255) as u8;
                        }
                    }
                }
            }
        }
        // Colour conversion (already done by the decoder for plain RGBA samples).
        let mut rgba = if samples_rgba {
            samples.resize(w * h * 4, 255);
            samples
        } else {
            let mut rgba = vec![0u8; w * h * 4];
            if samples.len() < w * h * n {
                samples.resize(w * h * n, 0);
            }
            for (src, dst) in samples.chunks_exact(w * n).zip(rgba.chunks_exact_mut(w * 4)) {
                cs.convert_row(src, dst);
            }
            rgba
        };
        if let Some(a) = &alpha {
            for (px, a) in rgba.chunks_exact_mut(4).zip(a) {
                px[3] = *a;
            }
        }
        let mut has_alpha = alpha.is_some();
        if use_jpx_alpha {
            if let Some(ja) = &jpx_alpha {
                for (px, &a) in rgba.chunks_exact_mut(4).zip(ja) {
                    px[3] = if has_alpha { ((px[3] as u32 * a as u32 + 127) / 255) as u8 } else { a };
                }
                has_alpha = true;
            }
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
            if tw.checked_mul(th).and_then(|px| px.checked_mul(4)).map_or(true, |b| b > MAX_IMAGE_BYTES) {
                return empty();
            }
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

/// Cache key: (namespace, image id, mip level). The namespace separates documents sharing one
/// cache (see `Pdf::image_key`).
pub type CacheKey = (u128, u64, u8);

struct Entry {
    slot: Arc<OnceLock<Arc<Pixmap>>>,
    used: u64,
    bytes: usize,
}

struct Inner {
    map: HashMap<CacheKey, Entry>,
    tick: u64,
    bytes: usize,
}

impl Inner {
    /// Evicts least recently used decoded entries until within `budget` (never `keep`).
    fn evict(&mut self, budget: usize, keep: Option<CacheKey>) {
        while self.bytes > budget {
            let victim = self.map.iter().filter(|(k, e)| Some(**k) != keep && e.bytes > 0).min_by_key(|(_, e)| e.used).map(|(k, _)| *k);
            match victim {
                Some(k) => {
                    if let Some(e) = self.map.remove(&k) {
                        self.bytes -= e.bytes;
                    }
                }
                None => break,
            }
        }
    }
}

/// Decoded-image cache, shared by all pages of a document (and, in the WebAssembly build, by
/// all documents): bounded by bytes with LRU eviction, and concurrent requests for the same
/// image wait for a single decode. The most recent image is always kept, even when it alone
/// exceeds the budget, so that it can be drawn.
pub struct ImageCache {
    inner: Mutex<Inner>,
    budget: AtomicUsize,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub decode_nanos: AtomicU64,
}

impl ImageCache {
    pub fn new(budget: usize) -> ImageCache {
        ImageCache { inner: Mutex::new(Inner { map: HashMap::new(), tick: 0, bytes: 0 }), budget: AtomicUsize::new(budget), hits: AtomicU64::new(0), misses: AtomicU64::new(0), decode_nanos: AtomicU64::new(0) }
    }

    /// Returns the pixmap cached under `key`, running `decode` (once, even when called
    /// concurrently) on a miss.
    pub fn get(&self, key: CacheKey, decode: impl FnOnce() -> Pixmap) -> Arc<Pixmap> {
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
                #[cfg(not(target_arch = "wasm32"))]
                let t = std::time::Instant::now();
                let p = Arc::new(decode());
                #[cfg(not(target_arch = "wasm32"))]
                self.decode_nanos.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                p
            })
            .clone();
        if decoded {
            self.misses.fetch_add(1, Ordering::Relaxed);
            let mut g = self.inner.lock().unwrap();
            let bytes = pm.data.len().max(1);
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
            g.evict(self.budget(), Some(key));
        } else {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        pm
    }

    pub fn bytes(&self) -> usize {
        self.inner.lock().unwrap().bytes
    }

    pub fn budget(&self) -> usize {
        self.budget.load(Ordering::Relaxed)
    }

    /// Changes the byte budget, evicting least recently used images right away if needed.
    pub fn set_budget(&self, budget: usize) {
        self.budget.store(budget, Ordering::Relaxed);
        self.inner.lock().unwrap().evict(budget, None);
    }

    /// Drops every decoded image; decodes still in flight are left alone and land normally.
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.map.retain(|_, e| e.bytes == 0);
        g.bytes = 0;
    }

    /// Drops the decoded images of the namespaces in `ns`.
    pub fn clear_namespaces(&self, ns: &[u128]) {
        let mut g = self.inner.lock().unwrap();
        let mut freed = 0;
        g.map.retain(|k, e| {
            let drop = e.bytes > 0 && ns.contains(&k.0);
            if drop {
                freed += e.bytes;
            }
            !drop
        });
        g.bytes -= freed;
    }

    /// True when the image is decoded (or being decoded) under `key`.
    pub fn contains(&self, key: CacheKey) -> bool {
        self.inner.lock().unwrap().map.contains_key(&key)
    }

    /// Number of entries (decoded or in flight).
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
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

    #[test]
    fn jpx_smask_in_data_decode_and_explicit_colorspace() {
        // 1x1 red JP2 with zero opacity (OpenJPEG-encoded).
        const RED_ALPHA0_JP2: &[u8] = &[
            0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00,
            0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x4F, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x04, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x22, 0x63, 0x64, 0x65,
            0x66, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x99, 0x6A, 0x70, 0x32, 0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07,
            0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00,
            0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69,
            0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1E, 0x00, 0x01, 0xFF, 0x93, 0xCF, 0xB4, 0x04, 0x00, 0xDF, 0x80,
            0x08, 0x07, 0xDF, 0x80, 0x08, 0x07, 0xDF, 0x80, 0x08, 0x07, 0xFF, 0xD9,
        ];
        // 1x1 premultiplied red (128, 0, 0) with alpha=128 (OpenJPEG-encoded).
        const RED_PRE_JP2: &[u8] = &[
            0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00,
            0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x4F, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x04, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x22, 0x63, 0x64, 0x65,
            0x66, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x93, 0x6A, 0x70, 0x32, 0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07,
            0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00,
            0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69,
            0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x00, 0x01, 0xFF, 0x93, 0x80, 0xDF, 0x80, 0x08, 0x07, 0xDF,
            0x80, 0x08, 0x07, 0x80, 0xFF, 0xD9,
        ];
        // 1x1 gray=32 JP2 (OpenJPEG-encoded).
        const GRAY32_JP2: &[u8] = &[
            0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00,
            0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x2D, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x84, 0x6A, 0x70, 0x32,
            0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x29, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4F,
            0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x12, 0x00, 0x01, 0xFF, 0x93, 0xCF, 0xB4, 0x04, 0x08, 0xFF, 0xD9,
        ];
        // 1x1 sYCC (96, 120, 164) JP2 (OpenJPEG-encoded).
        const SYCC_JP2: &[u8] = &[
            0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00,
            0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x2D, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x03, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x93, 0x6A, 0x70, 0x32,
            0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65,
            0x64, 0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF,
            0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1B, 0x00, 0x01, 0xFF, 0x93, 0xC7, 0xD4, 0x02, 0x07, 0xC1, 0xF2, 0x01, 0x07, 0xC7, 0xD4, 0x04, 0x04, 0x5F, 0xFF, 0xD9,
        ];

        let render_one = |dict: &str, bytes: &[u8], content: &str| -> [u8; 3] {
            let pdf = crate::pdf::Pdf::from_bytes(build_minimal_pdf(dict, bytes, content)).expect("pdf opens");
            let dl = pdf.display_list(0, false);
            let (_, _, rgba) = crate::pdf::render::render_page(&pdf, &dl, 1.0);
            [rgba[0], rgba[1], rgba[2]]
        };

        // Green background under red JP2 with zero opacity:
        // /SMaskInData absent or 0 -> opacity ignored -> renders opaque red (255,0,0).
        let over_green = "0 1 0 rg 0 0 8 8 re f 8 0 0 8 0 0 cm /Im0 Do";
        assert_eq!(render_one("/Width 1 /Height 1 /Filter /JPXDecode", RED_ALPHA0_JP2, over_green), [255, 0, 0]);
        assert_eq!(render_one("/Width 1 /Height 1 /SMaskInData 0 /Filter /JPXDecode", RED_ALPHA0_JP2, over_green), [255, 0, 0]);
        // /SMaskInData 1 -> zero opacity reveals green background (0,255,0).
        assert_eq!(render_one("/Width 1 /Height 1 /SMaskInData 1 /Filter /JPXDecode", RED_ALPHA0_JP2, over_green), [0, 255, 0]);
        // /SMaskInData 2 -> premultiplied (128,0,0) with alpha 128 unpremultiplies to full red (255,0,0) blended 50% over black -> (~128,0,0).
        let over_black = "0 0 0 rg 0 0 8 8 re f 8 0 0 8 0 0 cm /Im0 Do";
        let pre_rgb = render_one("/Width 1 /Height 1 /SMaskInData 2 /Filter /JPXDecode", RED_PRE_JP2, over_black);
        assert!(pre_rgb[0].abs_diff(128) <= 1 && pre_rgb[1] == 0 && pre_rgb[2] == 0, "got {pre_rgb:?}");

        // /Decode [1 0] must be ignored on ordinary JPXDecode images (gray 32 stays 32, not 223).
        assert_eq!(render_one("/Width 1 /Height 1 /Decode [1 0] /Filter /JPXDecode", GRAY32_JP2, "8 0 0 8 0 0 cm /Im0 Do"), [32, 32, 32]);

        // Explicit PDF /ColorSpace /DeviceRGB overrides JP2 sYCC colr box.
        assert_eq!(
            render_one("/Width 1 /Height 1 /ColorSpace /DeviceRGB /Filter /JPXDecode", SYCC_JP2, "8 0 0 8 0 0 cm /Im0 Do"),
            [96, 120, 164]
        );

        // JPX soft mask (/SMask) must ignore /Decode [1 0] (only JPX stencils honor /Decode).
        let mut smask_pdf = Vec::new();
        let mut offs = vec![0usize];
        smask_pdf.extend_from_slice(b"%PDF-1.4\n");
        let push_obj = |pdf: &mut Vec<u8>, offs: &mut Vec<usize>, num: usize, body: &[u8]| {
            offs.push(pdf.len());
            pdf.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        };
        push_obj(&mut smask_pdf, &mut offs, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push_obj(&mut smask_pdf, &mut offs, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
        push_obj(&mut smask_pdf, &mut offs, 3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 6 0 R >>");
        push_obj(&mut smask_pdf, &mut offs, 4, b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB /SMask 5 0 R /Length 3 >>\nstream\n\x00\x00\x00\nendstream");
        let mut sm_obj = Vec::new();
        sm_obj.extend_from_slice(format!("<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Decode [1 0] /Filter /JPXDecode /Length {} >>\nstream\n", GRAY32_JP2.len()).as_bytes());
        sm_obj.extend_from_slice(GRAY32_JP2);
        sm_obj.extend_from_slice(b"\nendstream");
        push_obj(&mut smask_pdf, &mut offs, 5, &sm_obj);
        let c = b"8 0 0 8 0 0 cm /Im0 Do";
        let c_obj = format!("<< /Length {} >>\nstream\n{}\nendstream", c.len(), std::str::from_utf8(c).unwrap());
        push_obj(&mut smask_pdf, &mut offs, 6, c_obj.as_bytes());
        let xref = smask_pdf.len();
        smask_pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len()).as_bytes());
        for &o in &offs[1..] {
            smask_pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        smask_pdf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offs.len()).as_bytes());
        let pdf = crate::pdf::Pdf::from_bytes(smask_pdf).expect("smask pdf");
        let dl = pdf.display_list(0, false);
        let (_, _, rgba) = crate::pdf::render::render_page(&pdf, &dl, 1.0);
        // Black image with alpha=32/255 over white background -> ~223 on all 3 channels (neither blank white 255 nor inverted 32).
        assert!(
            rgba[0..3].iter().all(|&c| c.abs_diff(223) <= 2),
            "JPX SMask should ignore /Decode [1 0], got rgb={:?}",
            &rgba[0..3]
        );

        // Oversized CCITT image dimensions (65536x65536) must be rejected safely without OOM.
        let huge_pdf = crate::pdf::Pdf::from_bytes(build_minimal_pdf(
            "/Width 65536 /Height 65536 /BitsPerComponent 1 /ImageMask true /Filter /CCITTFaxDecode /DecodeParms << /K -1 /Columns 65536 >>",
            &[],
            "8 0 0 8 0 0 cm /Im0 Do",
        ))
        .expect("huge pdf opens");
        let dl = huge_pdf.display_list(0, false);
        let (w, h, _) = crate::pdf::render::render_page(&huge_pdf, &dl, 1.0);
        assert_eq!((w, h), (8, 8));
    }

    // ----- DCT images: plain RGBA fast path vs the general path -----

    const RGB420: &[u8] = include_bytes!("testdata/jpeg/rgb420.jpg");
    const GRAY: &[u8] = include_bytes!("testdata/jpeg/gray.jpg");
    const CMYK: &[u8] = include_bytes!("testdata/jpeg/cmyk.jpg");

    /// A one-page PDF whose objects 1.. are `objects`; object 3 must be the page.
    fn pdf_with(objects: &[Vec<u8>]) -> crate::pdf::Pdf {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offs = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offs.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
        for o in &offs {
            pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offs.len() + 1).as_bytes());
        crate::pdf::Pdf::from_bytes(pdf).expect("pdf opens")
    }

    fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
        let mut o = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        o.extend_from_slice(data);
        o.extend_from_slice(b"\nendstream");
        o
    }

    /// A page drawing image object 4 (`dict` + `jpeg`), plus `extra` objects from 6 on.
    fn dct_pdf(dict: &str, jpeg: &[u8], extra: &[Vec<u8>]) -> crate::pdf::Pdf {
        let content = "64 0 0 48 0 0 cm /Im0 Do";
        let mut objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 48] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            stream(&format!("/Type /XObject /Subtype /Image /Width 64 /Height 48 /BitsPerComponent 8 /Filter /DCTDecode {dict}"), jpeg),
            stream("", content.as_bytes()),
        ];
        objects.extend_from_slice(extra);
        pdf_with(&objects)
    }

    fn first_image(pdf: &crate::pdf::Pdf) -> Arc<ImageSource> {
        let dl = pdf.display_list(0, false);
        dl.items
            .iter()
            .find_map(|e| match &e.item {
                crate::pdf::content::Item::Image { img, .. } => Some(img.clone()),
                _ => None,
            })
            .expect("page draws an image")
    }

    /// RGBA expected from the JPEG decoder's interleaved samples, gray replicated.
    fn expanded(jpeg: &[u8]) -> Vec<u8> {
        let j = jpeg::decode(jpeg, 0, None).unwrap();
        j.data.chunks_exact(j.ncomp).flat_map(|p| [p[0], p[p.len().min(2) / 2], p[p.len() - 1], 255]).collect()
    }

    #[test]
    fn plain_dct_images_decode_straight_to_rgba() {
        for (cs, jpeg, n) in [("/DeviceRGB", RGB420, 3), ("/DeviceGray", GRAY, 1)] {
            let pdf = dct_pdf(&format!("/ColorSpace {cs}"), jpeg, &[]);
            let img = first_image(&pdf);
            assert!(img.plain(n), "{cs}");
            let samples = img.samples(&pdf.doc, 0, jpeg::Layout::Rgba).unwrap();
            assert!(samples.rgba, "{cs}");
            let pm = img.decode(&pdf.doc, 0);
            assert!(pm.opaque && (pm.w, pm.h) == (64, 48));
            assert!(pm.data == expanded(jpeg), "{cs}: RGBA fast path differs from the general conversion");
            // Soft masks always read samples one per pixel.
            assert!(!img.samples(&pdf.doc, 0, jpeg::Layout::Interleaved).unwrap().rgba);
        }
    }

    #[test]
    fn inverted_decode_array_takes_the_general_path() {
        for (dict, jpeg, n) in [("/ColorSpace /DeviceRGB /Decode [1 0 1 0 1 0]", RGB420, 3), ("/ColorSpace /DeviceGray /Decode [1 0]", GRAY, 1)] {
            let pdf = dct_pdf(dict, jpeg, &[]);
            let img = first_image(&pdf);
            assert!(!img.plain(n));
            let pm = img.decode(&pdf.doc, 0);
            let expected: Vec<u8> = expanded(jpeg).chunks_exact(4).flat_map(|p| [255 - p[0], 255 - p[1], 255 - p[2], 255]).collect();
            assert!(pm.data == expected, "{dict}");
        }
        // A default /Decode array keeps the fast path.
        let pdf = dct_pdf("/ColorSpace /DeviceRGB /Decode [0 1 0 1 0 1]", RGB420, &[]);
        assert!(first_image(&pdf).plain(3));
    }

    #[test]
    fn color_key_mask_applies_to_dct_images() {
        // Every sample lies in the key range, so the whole image is masked out.
        let pdf = dct_pdf("/ColorSpace /DeviceRGB /Mask [0 255 0 255 0 255]", RGB420, &[]);
        let img = first_image(&pdf);
        assert!(!img.plain(3));
        let pm = img.decode(&pdf.doc, 0);
        assert!(!pm.opaque && pm.data.chunks_exact(4).all(|p| p[3] == 0));
    }

    #[test]
    fn soft_mask_combines_with_rgba_samples() {
        let smask = stream("/Type /XObject /Subtype /Image /Width 64 /Height 48 /BitsPerComponent 8 /ColorSpace /DeviceGray /Filter /DCTDecode", GRAY);
        let pdf = dct_pdf("/ColorSpace /DeviceRGB /SMask 6 0 R", RGB420, &[smask]);
        let img = first_image(&pdf);
        assert!(img.plain(3));
        let pm = img.decode(&pdf.doc, 0);
        assert!(!pm.opaque);
        let alpha = jpeg::decode(GRAY, 0, None).unwrap().data;
        for ((px, rgb), &a) in pm.data.chunks_exact(4).zip(expanded(RGB420).chunks_exact(4)).zip(&alpha) {
            let pre = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
            assert_eq!(px, [pre(rgb[0]), pre(rgb[1]), pre(rgb[2]), a]);
        }
    }

    #[test]
    fn cmyk_dct_images_convert_through_the_colour_space() {
        // ImageMagick stores Adobe (inverted) CMYK; /Decode [1 0 ...] restores it.
        let pdf = dct_pdf("/ColorSpace /DeviceCMYK /Decode [1 0 1 0 1 0 1 0]", CMYK, &[]);
        let img = first_image(&pdf);
        assert!(!img.plain(4));
        assert!(!img.samples(&pdf.doc, 0, jpeg::Layout::Rgba).unwrap().rgba);
        let pm = img.decode(&pdf.doc, 0);
        let px = |x: usize, y: usize| &pm.data[(y * 64 + x) * 4..(y * 64 + x) * 4 + 4];
        // Gradient corners: (0, 0, 128) top left, (255, 255, 128) bottom right.
        let (tl, br) = (px(2, 2), px(61, 45));
        assert!(tl[2] > tl[0] + 40 && tl[2] > tl[1] + 40, "top left should be blue: {tl:?}");
        assert!(br[0] > br[2] + 40 && br[1] > br[2] + 40, "bottom right should be yellow: {br:?}");
    }

    // ----- Cache -----

    fn pixmap(bytes: usize) -> Pixmap {
        Pixmap { w: bytes / 4, h: 1, alpha_only: false, opaque: true, data: vec![0; bytes] }
    }

    #[test]
    fn cache_evicts_least_recently_used() {
        let cache = ImageCache::new(250);
        let decodes = AtomicUsize::new(0);
        let get = |id: u64| {
            cache.get((1, id, 0), || {
                decodes.fetch_add(1, Ordering::Relaxed);
                pixmap(100)
            })
        };
        get(1);
        get(2);
        get(1); // hit: 1 becomes the most recently used
        get(3); // over budget: evicts 2
        assert_eq!(decodes.load(Ordering::Relaxed), 3);
        assert!(cache.contains((1, 1, 0)) && !cache.contains((1, 2, 0)) && cache.contains((1, 3, 0)));
        assert_eq!(cache.bytes(), 200);
        assert_eq!((cache.hits.load(Ordering::Relaxed), cache.misses.load(Ordering::Relaxed)), (1, 3));
        get(2);
        assert_eq!(decodes.load(Ordering::Relaxed), 4);
        assert!(!cache.contains((1, 1, 0)));
    }

    #[test]
    fn cache_budget_changes_apply_immediately() {
        let cache = ImageCache::new(1000);
        for id in 0..5 {
            cache.get((1, id, 0), || pixmap(100));
        }
        assert_eq!(cache.bytes(), 500);
        cache.set_budget(250);
        assert_eq!((cache.budget(), cache.bytes(), cache.len()), (250, 200, 2));
        assert!(cache.contains((1, 3, 0)) && cache.contains((1, 4, 0)));
        // An image larger than the whole budget is still kept (it is being drawn).
        cache.set_budget(0);
        assert!(cache.is_empty());
        let pm = cache.get((1, 9, 0), || pixmap(400));
        assert_eq!(pm.data.len(), 400);
        assert!(cache.contains((1, 9, 0)));
        assert_eq!(cache.bytes(), 400);
        // ... until the next image replaces it.
        cache.get((1, 10, 0), || pixmap(100));
        assert!(!cache.contains((1, 9, 0)));
        assert_eq!(cache.bytes(), 100);
    }

    #[test]
    fn cache_clears_by_namespace() {
        let cache = ImageCache::new(1 << 20);
        for ns in 1..=3u128 {
            for level in 0..2 {
                cache.get((ns, 7, level), || pixmap(64));
            }
        }
        cache.clear_namespaces(&[1, 3]);
        assert_eq!((cache.len(), cache.bytes()), (2, 128));
        assert!(cache.contains((2, 7, 0)) && cache.contains((2, 7, 1)));
        cache.clear();
        assert_eq!((cache.len(), cache.bytes()), (0, 0));
    }

    #[test]
    fn concurrent_requests_decode_once() {
        let cache = ImageCache::new(1 << 20);
        let decodes = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let pm = cache.get((5, 1, 0), || {
                        decodes.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        pixmap(64)
                    });
                    assert_eq!(pm.data.len(), 64);
                });
            }
        });
        assert_eq!(decodes.load(Ordering::Relaxed), 1);
        assert_eq!(cache.bytes(), 64);
    }
}
