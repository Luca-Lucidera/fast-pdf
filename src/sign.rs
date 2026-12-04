//! Signatures ("Firmare un documento"): data model, smooth vector geometry, an anti-aliased
//! RGBA rasterizer and the on-disk signature library.
//!
//! A [`SignatureAsset`] is nothing but pen strokes: both hand-drawn ("Disegna") and typed
//! ("Digita") signatures end up as normalized polylines that are smoothed into cubic Béziers
//! by [`smooth_path`]. The very same curves feed the on-screen rasterizer
//! ([`rasterize_signature`]) and the PDF content stream (`pdf::sign_write`), so what the user
//! places is exactly what gets embedded, at any zoom.

use std::path::{Path, PathBuf};

use crate::sign_font::{self, TypedStyle};

pub type Pt = (f32, f32);

pub const INK_NERO: [u8; 3] = [0x11, 0x18, 0x27];
pub const INK_BLU: [u8; 3] = [0x1D, 0x4E, 0xD8];
pub const INK_ROSSO: [u8; 3] = [0xB9, 0x1C, 0x1C];
/// The pen colours offered by the signature creator.
pub const INKS: [([u8; 3], &str); 3] = [(INK_NERO, "Nero"), (INK_BLU, "Blu inchiostro"), (INK_ROSSO, "Rosso")];

/// Turning angle above which a typed glyph vertex is a real corner (kept sharp) rather than
/// a facet of a polygonal curve (smoothed).
const CORNER_DEG: f32 = 58.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Thickness {
    Sottile,
    Media,
    Spessa,
}

impl Thickness {
    pub const ALL: [Thickness; 3] = [Thickness::Sottile, Thickness::Media, Thickness::Spessa];

    pub fn label(self) -> &'static str {
        match self {
            Thickness::Sottile => "Sottile",
            Thickness::Media => "Media",
            Thickness::Spessa => "Spessa",
        }
    }

    /// Pen diameter on the drawing pad, in pad points.
    pub fn pad_width(self) -> f32 {
        match self {
            Thickness::Sottile => 1.7,
            Thickness::Media => 2.8,
            Thickness::Spessa => 4.4,
        }
    }
}

/// One pen stroke. Inside a [`SignatureAsset`] the points are normalized to `0.0..=1.0` on
/// both axes of the signature box and `width` is the pen diameter as a fraction of the box
/// height; while a signature is being captured or laid out the same struct carries source
/// units (pad points, font units, pixels).
///
/// A stroke with one point is a dot, with two a straight line; three or more points are a
/// smooth curve through all of them (see [`smooth_path`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Stroke {
    pub points: Vec<Pt>,
    pub color: [u8; 3],
    pub width: f32,
}

/// A reusable signature: normalized pen strokes plus the aspect ratio of their box.
#[derive(Clone, Debug, PartialEq)]
pub struct SignatureAsset {
    pub id: u64,
    pub name: String,
    pub strokes: Vec<Stroke>,
    /// Width / height of the signature box.
    pub aspect: f32,
}

/// A signature dropped on a page. The rectangle is in page display coordinates: points from
/// the top-left corner of the page as shown (after `/Rotate`, `/CropBox` and `/UserUnit`),
/// matching `PageInfo::size()`. The PDF writer converts it to user space on save.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedSignature {
    pub id: u64,
    pub page: usize,
    pub asset_id: u64,
    pub x_pt: f32,
    pub y_pt: f32,
    pub w_pt: f32,
    pub h_pt: f32,
}

// ============================================================================
// Geometry helpers
// ============================================================================

#[inline]
fn sub(a: Pt, b: Pt) -> Pt {
    (a.0 - b.0, a.1 - b.1)
}
#[inline]
fn add(a: Pt, b: Pt) -> Pt {
    (a.0 + b.0, a.1 + b.1)
}
#[inline]
fn mul(a: Pt, k: f32) -> Pt {
    (a.0 * k, a.1 * k)
}
#[inline]
fn len(a: Pt) -> f32 {
    (a.0 * a.0 + a.1 * a.1).sqrt()
}
#[inline]
fn dist(a: Pt, b: Pt) -> f32 {
    len(sub(a, b))
}

/// Distance from `p` to the segment `a`-`b`.
fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let d = sub(b, a);
    let l2 = d.0 * d.0 + d.1 * d.1;
    if l2 <= 1e-12 {
        return dist(p, a);
    }
    let t = (((p.0 - a.0) * d.0 + (p.1 - a.1) * d.1) / l2).clamp(0.0, 1.0);
    dist(p, (a.0 + d.0 * t, a.1 + d.1 * t))
}

/// Ramer-Douglas-Peucker simplification: drops the points that lie within `eps` of the
/// polyline through the ones that are kept. End points always survive.
pub fn simplify(points: &[Pt], eps: f32) -> Vec<Pt> {
    let n = points.len();
    if n < 3 {
        return points.to_vec();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack = vec![(0usize, n - 1)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let (mut worst, mut idx) = (0.0f32, a);
        for i in a + 1..b {
            let d = seg_dist(points[i], points[a], points[b]);
            if d > worst {
                worst = d;
                idx = i;
            }
        }
        if worst > eps {
            keep[idx] = true;
            stack.push((a, idx));
            stack.push((idx, b));
        }
    }
    points.iter().zip(keep).filter(|(_, k)| *k).map(|(p, _)| *p).collect()
}

/// Cleans up one mouse-drawn stroke (pad points): removes stacked samples, relaxes pixel
/// jitter and keeps only the points that carry the shape, ready for [`smooth_path`].
pub fn clean_freehand(points: &[Pt]) -> Vec<Pt> {
    let mut pts: Vec<Pt> = Vec::with_capacity(points.len());
    for &p in points {
        if !(p.0.is_finite() && p.1.is_finite()) {
            continue;
        }
        match pts.last() {
            Some(&q) if dist(p, q) < 0.35 => {}
            _ => pts.push(p),
        }
    }
    if pts.len() < 3 {
        return pts;
    }
    let mut relaxed = pts.clone();
    for i in 1..pts.len() - 1 {
        relaxed[i] = ((pts[i - 1].0 + 2.0 * pts[i].0 + pts[i + 1].0) * 0.25, (pts[i - 1].1 + 2.0 * pts[i].1 + pts[i + 1].1) * 0.25);
    }
    simplify(&relaxed, 0.4)
}

/// Splits a polyline at the vertices where it turns by more than `max_turn_deg`, so real
/// corners stay sharp while the runs between them can be smoothed.
pub fn split_corners(points: &[Pt], max_turn_deg: f32) -> Vec<Vec<Pt>> {
    if points.len() < 3 {
        return vec![points.to_vec()];
    }
    let cos_limit = max_turn_deg.to_radians().cos();
    let mut out = Vec::new();
    let mut cur = vec![points[0]];
    for i in 1..points.len() {
        cur.push(points[i]);
        if i + 1 < points.len() {
            let a = sub(points[i], points[i - 1]);
            let b = sub(points[i + 1], points[i]);
            let (la, lb) = (len(a), len(b));
            if la > 1e-6 && lb > 1e-6 && (a.0 * b.0 + a.1 * b.1) / (la * lb) < cos_limit {
                out.push(std::mem::replace(&mut cur, vec![points[i]]));
            }
        }
    }
    out.push(cur);
    out
}

/// One segment of a [`SmoothPath`], starting where the previous one ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seg {
    /// Straight line to the point.
    Line(Pt),
    /// Cubic Bézier: two control points and the end point.
    Cubic(Pt, Pt, Pt),
}

impl Seg {
    pub fn end(&self) -> Pt {
        match *self {
            Seg::Line(p) => p,
            Seg::Cubic(_, _, p) => p,
        }
    }
}

/// A stroke as drawing instructions. No segments means a dot at `start`.
#[derive(Clone, Debug, PartialEq)]
pub struct SmoothPath {
    pub start: Pt,
    pub segs: Vec<Seg>,
}

/// Outgoing tangent of a centripetal Catmull-Rom spline at `p1`, for the span `p1`-`p2`
/// (already scaled to that span's parameter length).
fn cr_tangent(p0: Pt, p1: Pt, p2: Pt) -> Pt {
    let d1 = dist(p0, p1).sqrt();
    let d2 = dist(p1, p2).sqrt();
    if d1 < 1e-6 || d2 < 1e-6 {
        return sub(p2, p1);
    }
    let m = add(sub(mul(sub(p1, p0), 1.0 / d1), mul(sub(p2, p0), 1.0 / (d1 + d2))), mul(sub(p2, p1), 1.0 / d2));
    mul(m, d2)
}

/// Smooths a polyline into a curve through all of its points: a centripetal Catmull-Rom
/// spline expressed as cubic Béziers (no overshoot or loops on uneven spacing). Two points
/// give a straight line, a single point a dot; a polyline whose ends coincide is closed
/// smoothly. Coordinates must be isotropic (same unit on both axes). Returns `None` when
/// there are no points.
pub fn smooth_path(points: &[Pt]) -> Option<SmoothPath> {
    let mut pts: Vec<Pt> = Vec::with_capacity(points.len());
    for &p in points {
        if !(p.0.is_finite() && p.1.is_finite()) {
            continue;
        }
        match pts.last() {
            Some(&q) if dist(p, q) < 1e-6 => {}
            _ => pts.push(p),
        }
    }
    let n = pts.len();
    let start = *pts.first()?;
    if n == 1 {
        return Some(SmoothPath { start, segs: Vec::new() });
    }
    if n == 2 {
        return Some(SmoothPath { start, segs: vec![Seg::Line(pts[1])] });
    }
    // `pts` was de-duplicated, so a closed outline shows up as an end point landing back on
    // the first one within rounding.
    let extent = pts.iter().fold(0.0f32, |m, p| m.max(dist(*p, start)));
    let closed = n >= 4 && dist(pts[n - 1], start) <= extent * 1e-4;
    let mut segs = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let (p1, p2) = (pts[i], pts[i + 1]);
        let before = if i > 0 {
            Some(pts[i - 1])
        } else if closed {
            Some(pts[n - 2])
        } else {
            None
        };
        let after = if i + 2 < n {
            Some(pts[i + 2])
        } else if closed {
            Some(pts[1])
        } else {
            None
        };
        let t1 = match before {
            Some(p0) => cr_tangent(p0, p1, p2),
            None => sub(p2, p1),
        };
        // The incoming tangent at p2 is the outgoing tangent of the reversed span.
        let t2 = match after {
            Some(p3) => mul(cr_tangent(p3, p2, p1), -1.0),
            None => sub(p2, p1),
        };
        segs.push(Seg::Cubic(add(p1, mul(t1, 1.0 / 3.0)), sub(p2, mul(t2, 1.0 / 3.0)), p2));
    }
    Some(SmoothPath { start, segs })
}

/// Flattens a path into a polyline that stays within `tol` of the curve.
pub fn flatten(path: &SmoothPath, tol: f32) -> Vec<Pt> {
    let mut out = vec![path.start];
    let mut cur = path.start;
    for seg in &path.segs {
        match *seg {
            Seg::Line(p) => out.push(p),
            Seg::Cubic(c1, c2, p) => {
                let dd1 = len((cur.0 - 2.0 * c1.0 + c2.0, cur.1 - 2.0 * c1.1 + c2.1));
                let dd2 = len((c1.0 - 2.0 * c2.0 + p.0, c1.1 - 2.0 * c2.1 + p.1));
                let n = ((0.75 * dd1.max(dd2) / tol.max(1e-4)).sqrt().ceil() as usize).clamp(1, 64);
                for k in 1..=n {
                    let t = k as f32 / n as f32;
                    let u = 1.0 - t;
                    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    out.push((a * cur.0 + b * c1.0 + c * c2.0 + d * p.0, a * cur.1 + b * c1.1 + c * c2.1 + d * p.1));
                }
            }
        }
        cur = seg.end();
    }
    out
}

/// Bounding box `(x0, y0, x1, y1)` of the ink of `strokes`, pen radius included.
pub fn ink_bounds(strokes: &[Stroke]) -> Option<(f32, f32, f32, f32)> {
    let mut b: Option<(f32, f32, f32, f32)> = None;
    for s in strokes {
        let r = s.width.max(0.0) * 0.5;
        for p in &s.points {
            if !(p.0.is_finite() && p.1.is_finite()) {
                continue;
            }
            let e = (p.0 - r, p.1 - r, p.0 + r, p.1 + r);
            b = Some(match b {
                Some(o) => (o.0.min(e.0), o.1.min(e.1), o.2.max(e.2), o.3.max(e.3)),
                None => e,
            });
        }
    }
    b
}

/// Normalizes strokes in arbitrary source units to the unit box: tight around the ink (pen
/// radius included) plus a small padding so round caps never touch the edge. Returns the
/// normalized strokes and the aspect ratio (width / height) of the box.
pub fn normalize(raw: &[Stroke]) -> Option<(Vec<Stroke>, f32)> {
    let (mut x0, mut y0, mut x1, mut y1) = ink_bounds(raw)?;
    let pad = 0.035 * (x1 - x0).max(y1 - y0).max(1e-3);
    x0 -= pad;
    y0 -= pad;
    x1 += pad;
    y1 += pad;
    // Keep degenerate ink (a dot, a perfectly flat line) inside a usable box.
    const MAX_RATIO: f32 = 12.0;
    let (w, h) = (x1 - x0, y1 - y0);
    if h < w / MAX_RATIO {
        let grow = (w / MAX_RATIO - h) * 0.5;
        y0 -= grow;
        y1 += grow;
    } else if w < h / MAX_RATIO {
        let grow = (h / MAX_RATIO - w) * 0.5;
        x0 -= grow;
        x1 += grow;
    }
    let (w, h) = (x1 - x0, y1 - y0);
    let strokes = raw
        .iter()
        .filter(|s| !s.points.is_empty())
        .map(|s| Stroke {
            points: s.points.iter().filter(|p| p.0.is_finite() && p.1.is_finite()).map(|p| ((p.0 - x0) / w, (p.1 - y0) / h)).collect(),
            color: s.color,
            width: s.width.max(0.0) / h,
        })
        .collect();
    Some((strokes, w / h))
}

// ============================================================================
// Typed signatures
// ============================================================================

/// Pen strokes of one line of text: font units scaled by `scale` and moved to `(ox, oy)`
/// (`oy` is where font y = 0 lands). Glyph corners stay sharp, curves get smoothed.
fn text_strokes(text: &str, style: TypedStyle, color: [u8; 3], scale: f32, ox: f32, oy: f32) -> Vec<Stroke> {
    let layout = sign_font::layout_text(text, style);
    let width = style.pen_width() * scale;
    let mut out = Vec::new();
    for poly in &layout.strokes {
        for run in split_corners(poly, CORNER_DEG) {
            out.push(Stroke { points: run.iter().map(|p| (ox + p.0 * scale, oy + p.1 * scale)).collect(), color, width });
        }
    }
    out
}

/// Adds a small "Firmato il GG/MM/AAAA" line in Stampatello under the given strokes
/// (source units), left-aligned with the ink and sized relative to it.
pub fn append_date_line(raw: &mut Vec<Stroke>, date: &str) {
    let Some((x0, y0, x1, y1)) = ink_bounds(raw) else { return };
    let Some(color) = raw.iter().find(|s| !s.points.is_empty()).map(|s| s.color) else { return };
    let advance = sign_font::layout_text(date, TypedStyle::Stampatello).advance;
    if advance <= 0.0 {
        return;
    }
    let (w, h) = (x1 - x0, y1 - y0);
    let reference = h.max(w * 0.22).max(1e-3);
    let mut scale = 0.17 * reference / sign_font::CAP_HEIGHT;
    let max_w = w.max(2.4 * reference);
    if advance * scale > max_w {
        scale = max_w / advance;
    }
    let top = y1 + 0.16 * reference;
    raw.extend(text_strokes(date, TypedStyle::Stampatello, color, scale, x0, top - sign_font::CAP_TOP * scale));
}

/// "Firmato il GG/MM/AAAA".
pub fn date_line(year: i32, month: u32, day: u32) -> String {
    format!("Firmato il {day:02}/{month:02}/{year:04}")
}

/// Civil date of a day count since 1970-01-01 (proleptic Gregorian calendar).
pub fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    (year as i32, month, day)
}

/// Today's date `(year, month, day)`: local time where the OS exposes it, UTC otherwise.
pub fn today() -> (i32, u32, u32) {
    crate::sys::local_date().unwrap_or_else(|| {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        civil_from_days((secs / 86_400) as i64)
    })
}

impl SignatureAsset {
    /// Builds a signature from strokes drawn on the pad (pad points, pen width in pad
    /// points). Returns `None` when nothing was drawn.
    pub fn from_freehand(id: u64, name: impl Into<String>, raw: &[Stroke], date: Option<&str>) -> Option<SignatureAsset> {
        let mut cleaned: Vec<Stroke> = raw
            .iter()
            .map(|s| Stroke { points: clean_freehand(&s.points), color: s.color, width: s.width })
            .filter(|s| !s.points.is_empty())
            .collect();
        if cleaned.is_empty() {
            return None;
        }
        if let Some(d) = date {
            append_date_line(&mut cleaned, d);
        }
        let (strokes, aspect) = normalize(&cleaned)?;
        Some(SignatureAsset { id, name: name.into(), strokes, aspect })
    }

    /// Builds a typed signature from `text` in the given stroke-font style. Returns `None`
    /// when the text has no drawable character.
    pub fn typed(id: u64, text: &str, style: TypedStyle, color: [u8; 3], date: Option<&str>) -> Option<SignatureAsset> {
        let text = text.trim();
        let mut raw = text_strokes(text, style, color, 1.0, 0.0, 0.0);
        if raw.is_empty() {
            return None;
        }
        if let Some(d) = date {
            append_date_line(&mut raw, d);
        }
        let (strokes, aspect) = normalize(&raw)?;
        Some(SignatureAsset { id, name: text.chars().take(64).collect(), strokes, aspect })
    }

    /// The strokes mapped into the box `(x, y, w, h)` (y down): aspect-preserving, centred,
    /// with absolute pen widths. Both the rasterizer and the PDF writer draw from this.
    pub fn strokes_in(&self, x: f32, y: f32, w: f32, h: f32) -> Vec<Stroke> {
        let aspect = if self.aspect.is_finite() && self.aspect > 1e-3 { self.aspect } else { 1.0 };
        let sh = (w / aspect).min(h).max(0.0);
        let sw = sh * aspect;
        let (ox, oy) = (x + (w - sw) * 0.5, y + (h - sh) * 0.5);
        self.strokes
            .iter()
            .filter(|s| !s.points.is_empty())
            .map(|s| Stroke { points: s.points.iter().map(|p| (ox + p.0 * sw, oy + p.1 * sh)).collect(), color: s.color, width: s.width * sh })
            .collect()
    }

    /// A comfortable size in points for dropping the signature on a page of the given size.
    pub fn default_size_pt(&self, page_w: f32, page_h: f32) -> (f32, f32) {
        let aspect = if self.aspect.is_finite() && self.aspect > 1e-3 { self.aspect } else { 1.0 };
        let mut w = 170.0f32;
        let mut h = w / aspect;
        if h > 76.0 {
            h = 76.0;
            w = h * aspect;
        }
        let k = (page_w * 0.6 / w).min(page_h * 0.3 / h).min(1.0);
        ((w * k).max(1.0), (h * k).max(1.0))
    }
}

// ============================================================================
// Rasterizer
// ============================================================================

/// Composites smooth strokes given in pixel coordinates (absolute pen widths) over a
/// straight-alpha RGBA8 buffer of `w` x `h` pixels, with coverage-based anti-aliasing and
/// round caps and joins.
pub fn draw_strokes(buf: &mut [u8], w: usize, h: usize, strokes: &[Stroke]) {
    if w == 0 || h == 0 || buf.len() < w * h * 4 {
        return;
    }
    let mut mask: Vec<f32> = Vec::new();
    for s in strokes {
        let Some(path) = smooth_path(&s.points) else { continue };
        let poly = flatten(&path, 0.1);
        let width = s.width.max(0.0);
        if width <= 0.0 {
            continue;
        }
        // Hairlines keep a one pixel footprint and fade instead of breaking up.
        let r = (width * 0.5).max(0.5);
        let gain = (width / (2.0 * r)).min(1.0);
        let reach = r + 1.0;
        let (mut bx0, mut by0, mut bx1, mut by1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &poly {
            bx0 = bx0.min(p.0);
            by0 = by0.min(p.1);
            bx1 = bx1.max(p.0);
            by1 = by1.max(p.1);
        }
        let x0 = ((bx0 - reach).floor().max(0.0)) as usize;
        let y0 = ((by0 - reach).floor().max(0.0)) as usize;
        let x1 = ((bx1 + reach).ceil().max(0.0) as usize).min(w);
        let y1 = ((by1 + reach).ceil().max(0.0) as usize).min(h);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (mw, mh) = (x1 - x0, y1 - y0);
        mask.clear();
        mask.resize(mw * mh, 0.0);
        let mut cover = |a: Pt, b: Pt| {
            let sx0 = ((a.0.min(b.0) - reach).floor().max(x0 as f32)) as usize;
            let sy0 = ((a.1.min(b.1) - reach).floor().max(y0 as f32)) as usize;
            let sx1 = ((a.0.max(b.0) + reach).ceil().max(0.0) as usize).min(x1);
            let sy1 = ((a.1.max(b.1) + reach).ceil().max(0.0) as usize).min(y1);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let l2 = dx * dx + dy * dy;
            let inv = if l2 > 1e-12 { 1.0 / l2 } else { 0.0 };
            for py in sy0..sy1 {
                let cy = py as f32 + 0.5;
                let row = (py - y0) * mw;
                for px in sx0..sx1 {
                    let cx = px as f32 + 0.5;
                    let t = (((cx - a.0) * dx + (cy - a.1) * dy) * inv).clamp(0.0, 1.0);
                    let (ex, ey) = (a.0 + dx * t - cx, a.1 + dy * t - cy);
                    let c = r + 0.5 - (ex * ex + ey * ey).sqrt();
                    if c > 0.0 {
                        let m = &mut mask[row + px - x0];
                        let c = c.min(1.0);
                        if c > *m {
                            *m = c;
                        }
                    }
                }
            }
        };
        if poly.len() == 1 {
            cover(poly[0], poly[0]);
        } else {
            for pair in poly.windows(2) {
                cover(pair[0], pair[1]);
            }
        }
        let (sr, sg, sb) = (s.color[0] as f32, s.color[1] as f32, s.color[2] as f32);
        for my in 0..mh {
            for mx in 0..mw {
                let a = mask[my * mw + mx] * gain;
                if a <= 0.0 {
                    continue;
                }
                let o = ((y0 + my) * w + x0 + mx) * 4;
                let da = buf[o + 3] as f32 / 255.0;
                let rest = da * (1.0 - a);
                let oa = a + rest;
                if oa * 255.0 < 0.5 {
                    continue;
                }
                buf[o] =((sr * a + buf[o] as f32 * rest) / oa).round().clamp(0.0, 255.0) as u8;
                buf[o + 1] = ((sg * a + buf[o + 1] as f32 * rest) / oa).round().clamp(0.0, 255.0) as u8;
                buf[o + 2] = ((sb * a + buf[o + 2] as f32 * rest) / oa).round().clamp(0.0, 255.0) as u8;
                buf[o + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Renders a signature into a transparent straight-alpha RGBA8 image of `width` x `height`
/// pixels (rows top first), fitted and centred. Suitable for `rune::Pixels`.
pub fn rasterize_signature(asset: &SignatureAsset, width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut buf = vec![0u8; w * h * 4];
    draw_strokes(&mut buf, w, h, &asset.strokes_in(0.0, 0.0, width as f32, height as f32));
    buf
}

// ============================================================================
// Persistence (`%LOCALAPPDATA%\fast-pdf\signatures.dat`)
// ============================================================================
//
// Little-endian binary file:
//   "FPSG" | version u8 | count u32
//   per signature: id u64 | name_len u32 | name utf-8 | aspect f32 | strokes u32
//   per stroke:    r g b u8 | width f32 | points u32 | (x f32, y f32)*
//   crc32 u32 of everything before it

const MAGIC: &[u8; 4] = b"FPSG";
const VERSION: u8 = 1;

pub fn encode_signatures(list: &[SignatureAsset]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&(list.len() as u32).to_le_bytes());
    for a in list {
        out.extend_from_slice(&a.id.to_le_bytes());
        out.extend_from_slice(&(a.name.len() as u32).to_le_bytes());
        out.extend_from_slice(a.name.as_bytes());
        out.extend_from_slice(&a.aspect.to_le_bytes());
        out.extend_from_slice(&(a.strokes.len() as u32).to_le_bytes());
        for s in &a.strokes {
            out.extend_from_slice(&s.color);
            out.extend_from_slice(&s.width.to_le_bytes());
            out.extend_from_slice(&(s.points.len() as u32).to_le_bytes());
            for p in &s.points {
                out.extend_from_slice(&p.0.to_le_bytes());
                out.extend_from_slice(&p.1.to_le_bytes());
            }
        }
    }
    let crc = crate::png::crc32(&[&out]);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.data.len()).ok_or("file delle firme troncato")?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> Result<f32, String> {
        let v = f32::from_le_bytes(self.take(4)?.try_into().unwrap());
        if v.is_finite() {
            Ok(v)
        } else {
            Err("valore non valido nel file delle firme".into())
        }
    }
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

pub fn decode_signatures(data: &[u8]) -> Result<Vec<SignatureAsset>, String> {
    if data.len() < MAGIC.len() + 1 + 4 + 4 || &data[..4] != MAGIC {
        return Err("file delle firme non riconosciuto".into());
    }
    let (body, tail) = data.split_at(data.len() - 4);
    if crate::png::crc32(&[body]) != u32::from_le_bytes(tail.try_into().unwrap()) {
        return Err("file delle firme danneggiato (checksum)".into());
    }
    let mut r = Reader { data: body, pos: 4 };
    let version = r.u8()?;
    if version != VERSION {
        return Err(format!("versione {version} del file delle firme non supportata"));
    }
    let count = r.u32()? as usize;
    let mut out = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let id = r.u64()?;
        let name_len = r.u32()? as usize;
        let name = String::from_utf8(r.take(name_len)?.to_vec()).map_err(|_| "nome della firma non valido")?;
        let aspect = r.f32()?;
        if aspect <= 0.0 {
            return Err("proporzioni della firma non valide".into());
        }
        let n_strokes = r.u32()? as usize;
        let mut strokes = Vec::with_capacity(n_strokes.min(r.remaining() / 11));
        for _ in 0..n_strokes {
            let c = r.take(3)?;
            let color = [c[0], c[1], c[2]];
            let width = r.f32()?;
            let n_points = r.u32()? as usize;
            if n_points > r.remaining() / 8 {
                return Err("file delle firme troncato".into());
            }
            let mut points = Vec::with_capacity(n_points);
            for _ in 0..n_points {
                points.push((r.f32()?, r.f32()?));
            }
            strokes.push(Stroke { points, color, width });
        }
        out.push(SignatureAsset { id, name, strokes, aspect });
    }
    if r.remaining() != 0 {
        return Err("dati in eccesso nel file delle firme".into());
    }
    Ok(out)
}

/// Location of the signature library: `%LOCALAPPDATA%\fast-pdf\signatures.dat`
/// (`PDFRS_SIGNATURES` overrides it, e.g. for tests).
pub fn store_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PDFRS_SIGNATURES").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").filter(|p| !p.is_empty()).map(|h| PathBuf::from(h).join("AppData").join("Local")))
        .or_else(|| std::env::var_os("XDG_DATA_HOME").filter(|p| !p.is_empty()).map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").filter(|p| !p.is_empty()).map(|h| PathBuf::from(h).join(".local").join("share")))?;
    Some(base.join("fast-pdf").join("signatures.dat"))
}

/// Loads the saved signatures. A missing file is an empty library, not an error.
pub fn load_signatures(path: &Path) -> Result<Vec<SignatureAsset>, String> {
    match std::fs::read(path) {
        Ok(data) => decode_signatures(&data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes the library atomically (temporary file, then rename).
pub fn save_signatures(path: &Path, list: &[SignatureAsset]) -> Result<(), String> {
    write_store(path, &encode_signatures(list))
}

/// Writes already encoded library bytes atomically.
pub fn write_store(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        err(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(n: usize, color: [u8; 3], width: f32) -> Stroke {
        let points = (0..n).map(|i| {
            let t = i as f32 / (n - 1) as f32;
            (40.0 + 300.0 * t, 110.0 + 45.0 * (t * 9.0).sin())
        });
        Stroke { points: points.collect(), color, width }
    }

    fn sample() -> SignatureAsset {
        SignatureAsset::from_freehand(7, "Firma 1", &[wave(160, INK_BLU, 2.8), wave(40, INK_NERO, 1.7)], None).unwrap()
    }

    fn ink_pixels(rgba: &[u8]) -> usize {
        rgba.chunks_exact(4).filter(|p| p[3] > 0).count()
    }

    #[test]
    fn normalization_is_tight_padded_and_keeps_proportions() {
        let raw = [
            Stroke { points: vec![(100.0, 50.0), (300.0, 50.0), (300.0, 150.0)], color: INK_NERO, width: 4.0 },
            Stroke { points: vec![(150.0, 100.0)], color: INK_ROSSO, width: 2.0 },
        ];
        let (strokes, aspect) = normalize(&raw).unwrap();
        assert_eq!(strokes.len(), 2);
        let pts: Vec<Pt> = strokes.iter().flat_map(|s| s.points.iter().copied()).collect();
        assert!(pts.iter().all(|p| p.0 > 0.0 && p.0 < 1.0 && p.1 > 0.0 && p.1 < 1.0), "ink stays strictly inside the box: {pts:?}");
        // Ink is 204 x 104 (pen radius included) plus 3.5% of 204 on every side.
        let pad = 0.035 * 204.0;
        let (w, h) = (204.0 + 2.0 * pad, 104.0 + 2.0 * pad);
        assert!((aspect - w / h).abs() < 1e-4, "aspect {aspect}");
        let min_x = pts.iter().map(|p| p.0).fold(f32::MAX, f32::min);
        let max_x = pts.iter().map(|p| p.0).fold(f32::MIN, f32::max);
        assert!((min_x - (2.0 + pad) / w).abs() < 1e-4 && (1.0 - max_x - (2.0 + pad) / w).abs() < 1e-4, "tight on both sides");
        assert!((strokes[0].width - 4.0 / h).abs() < 1e-5, "pen width is a fraction of the box height");
        assert_eq!(strokes[1].color, INK_ROSSO);
        assert!(normalize(&[]).is_none());
        assert!(normalize(&[Stroke { points: vec![], color: INK_NERO, width: 1.0 }]).is_none());
    }

    #[test]
    fn degenerate_ink_still_gets_a_usable_box() {
        let flat = [Stroke { points: vec![(0.0, 10.0), (600.0, 10.0)], color: INK_NERO, width: 1.0 }];
        let (_, aspect) = normalize(&flat).unwrap();
        assert!(aspect <= 12.0 + 1e-3, "a flat line is not an endless strip: {aspect}");
        let dot = [Stroke { points: vec![(5.0, 5.0)], color: INK_NERO, width: 3.0 }];
        let (s, aspect) = normalize(&dot).unwrap();
        assert!((aspect - 1.0).abs() < 1e-3);
        assert!((s[0].points[0].0 - 0.5).abs() < 1e-3 && (s[0].points[0].1 - 0.5).abs() < 1e-3);
    }

    #[test]
    fn simplification_drops_redundant_points_and_keeps_corners() {
        let line: Vec<Pt> = (0..50).map(|i| (i as f32, 2.0 * i as f32)).collect();
        assert_eq!(simplify(&line, 0.01), vec![(0.0, 0.0), (49.0, 98.0)]);
        let corner = vec![(0.0, 0.0), (5.0, 0.0), (10.0, 0.0), (10.0, 5.0), (10.0, 10.0)];
        assert_eq!(simplify(&corner, 0.1), vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)]);
        // Every dropped point stays within eps of the simplified polyline.
        let wavy = wave(200, INK_NERO, 1.0).points;
        let simple = simplify(&wavy, 0.5);
        assert!(simple.len() < wavy.len() / 3);
        for p in &wavy {
            let d = simple.windows(2).map(|s| seg_dist(*p, s[0], s[1])).fold(f32::MAX, f32::min);
            assert!(d <= 0.5 + 1e-3, "point {p:?} is {d} away");
        }
    }

    #[test]
    fn freehand_cleanup_removes_jitter_but_follows_the_hand() {
        // A dense, pixel-quantised diagonal with repeated samples.
        let mut raw = Vec::new();
        for i in 0..400 {
            let t = i as f32 * 0.25;
            raw.push((t.round(), (t * 0.5).round()));
        }
        let clean = clean_freehand(&raw);
        assert!(clean.len() <= 12, "stair steps collapse: {} points", clean.len());
        assert_eq!(clean.first(), raw.first());
        for p in &clean {
            let d = (p.1 - p.0 * 0.5).abs();
            assert!(d < 1.0, "{p:?} strays from the stroke");
        }
        assert_eq!(clean_freehand(&[(3.0, 4.0), (3.0, 4.0), (3.1, 4.0)]), vec![(3.0, 4.0)]);
        assert!(clean_freehand(&[(f32::NAN, 1.0)]).is_empty());
    }

    #[test]
    fn smoothing_passes_through_every_point_with_continuous_tangents() {
        let pts = vec![(0.0, 0.0), (10.0, 8.0), (30.0, -4.0), (34.0, 10.0), (60.0, 12.0)];
        let path = smooth_path(&pts).unwrap();
        assert_eq!(path.start, pts[0]);
        assert_eq!(path.segs.len(), pts.len() - 1);
        for (seg, p) in path.segs.iter().zip(&pts[1..]) {
            assert!(matches!(seg, Seg::Cubic(..)));
            assert_eq!(seg.end(), *p, "the curve interpolates the input");
        }
        // At every inner knot the incoming and outgoing control arms are collinear and
        // point the same way: no kinks.
        for i in 0..path.segs.len() - 1 {
            let (Seg::Cubic(_, c2, p), Seg::Cubic(c1, _, _)) = (path.segs[i], path.segs[i + 1]) else { unreachable!() };
            let (a, b) = (sub(p, c2), sub(c1, p));
            let cross = a.0 * b.1 - a.1 * b.0;
            let dot = a.0 * b.0 + a.1 * b.1;
            assert!(cross.abs() < 1e-3 * len(a) * len(b) + 1e-4 && dot > 0.0, "kink at knot {i}: cross {cross}, dot {dot}");
        }
        // The flattened curve never strays far from the control polyline.
        let poly = flatten(&path, 0.05);
        assert!(poly.len() > pts.len() * 3);
        for q in &poly {
            let d = pts.windows(2).map(|s| seg_dist(*q, s[0], s[1])).fold(f32::MAX, f32::min);
            assert!(d < 4.0, "overshoot of {d} at {q:?}");
        }
    }

    #[test]
    fn smoothing_handles_dots_lines_and_closed_outlines() {
        assert!(smooth_path(&[]).is_none());
        assert_eq!(smooth_path(&[(1.0, 2.0)]).unwrap(), SmoothPath { start: (1.0, 2.0), segs: vec![] });
        assert_eq!(smooth_path(&[(1.0, 2.0), (1.0, 2.0)]).unwrap().segs.len(), 0, "repeated samples collapse");
        assert_eq!(smooth_path(&[(0.0, 0.0), (4.0, 3.0)]).unwrap().segs, vec![Seg::Line((4.0, 3.0))]);
        // A closed square becomes a smooth loop: the tangent at the seam is continuous.
        let square = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)];
        let path = smooth_path(&square).unwrap();
        let (Seg::Cubic(first_c1, _, _), Seg::Cubic(_, last_c2, end)) = (path.segs[0], path.segs[3]) else { unreachable!() };
        assert_eq!(end, path.start);
        let (a, b) = (sub(end, last_c2), sub(first_c1, path.start));
        assert!((a.0 * b.1 - a.1 * b.0).abs() < 1e-3 && a.0 * b.0 + a.1 * b.1 > 0.0, "seam is smooth: {a:?} {b:?}");
    }

    #[test]
    fn corners_split_but_gentle_bends_do_not() {
        let l_shape = vec![(0.0, 0.0), (0.0, 10.0), (8.0, 10.0)];
        assert_eq!(split_corners(&l_shape, CORNER_DEG), vec![vec![(0.0, 0.0), (0.0, 10.0)], vec![(0.0, 10.0), (8.0, 10.0)]]);
        let arc: Vec<Pt> = (0..=12).map(|i| {
            let a = i as f32 * 0.26;
            (10.0 * a.cos(), 10.0 * a.sin())
        })
        .collect();
        assert_eq!(split_corners(&arc, CORNER_DEG).len(), 1, "a polygonal arc stays one smooth run");
    }

    #[test]
    fn typed_signatures_generate_strokes_in_both_styles() {
        let corsivo = SignatureAsset::typed(1, "  Luca Lucidera ", TypedStyle::Corsivo, INK_BLU, None).unwrap();
        let stampatello = SignatureAsset::typed(2, "Luca Lucidera", TypedStyle::Stampatello, INK_NERO, None).unwrap();
        assert_eq!(corsivo.name, "Luca Lucidera");
        for a in [&corsivo, &stampatello] {
            assert!(a.strokes.len() >= 12, "{} strokes", a.strokes.len());
            assert!(a.aspect > 2.5 && a.aspect < 12.0, "a name is a wide box: {}", a.aspect);
            assert!(a.strokes.iter().all(|s| s.width > 0.0 && s.width < 0.2));
            assert!(a.strokes.iter().flat_map(|s| &s.points).all(|p| (0.0..=1.0).contains(&p.0) && (0.0..=1.0).contains(&p.1)));
        }
        assert!(corsivo.strokes.iter().all(|s| s.color == INK_BLU));
        assert_ne!(corsivo.strokes, stampatello.strokes, "the two styles are different designs");
        // The cursive hand has long flowing runs, the print style short clean ones.
        let longest = |a: &SignatureAsset| a.strokes.iter().map(|s| s.points.len()).max().unwrap();
        assert!(longest(&corsivo) > longest(&stampatello));

        assert!(SignatureAsset::typed(3, "   ", TypedStyle::Corsivo, INK_NERO, None).is_none());
        assert!(SignatureAsset::typed(3, "\u{4E2D}\u{6587}", TypedStyle::Corsivo, INK_NERO, None).is_none(), "unsupported glyphs draw nothing");
    }

    #[test]
    fn stroke_font_covers_the_italian_character_set() {
        let required = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789\u{E0}\u{E8}\u{E9}\u{EC}\u{F2}\u{F9} .-'";
        for style in TypedStyle::ALL {
            for ch in required.chars() {
                assert!(sign_font::is_supported(ch), "{ch:?} is supported");
                let l = sign_font::layout_text(&ch.to_string(), style);
                assert!(l.advance > 0.0, "{ch:?} advances in {style:?}");
                if ch != ' ' {
                    assert!(!l.strokes.is_empty(), "{ch:?} has ink in {style:?}");
                    assert!(l.strokes.iter().flatten().all(|p| p.0.is_finite() && p.1.is_finite()));
                }
            }
            // An accented vowel is its base letter plus the accent stroke, above the letter.
            for (accented, base) in [('\u{E0}', 'a'), ('\u{E8}', 'e'), ('\u{E9}', 'e'), ('\u{F2}', 'o'), ('\u{F9}', 'u')] {
                let a = sign_font::layout_text(&accented.to_string(), style);
                let b = sign_font::layout_text(&base.to_string(), style);
                assert_eq!(a.strokes.len(), b.strokes.len() + 1, "{accented:?} in {style:?}");
                assert_eq!(a.advance, b.advance);
                let base_top = b.strokes.iter().flatten().map(|p| p.1).fold(f32::MAX, f32::min);
                assert!(a.strokes.last().unwrap().iter().all(|p| p.1 < base_top), "accent sits above {base:?}");
            }
            // Grave and acute lean opposite ways.
            let slope = |ch: char| {
                let l = sign_font::layout_text(&ch.to_string(), style);
                let s = l.strokes.last().unwrap().clone();
                (s[1].1 - s[0].1) / (s[1].0 - s[0].0)
            };
            assert!(slope('\u{E8}') > 0.0 && slope('\u{E9}') < 0.0);
            // The accent replaces the dot of the i.
            let i_grave = sign_font::layout_text("\u{EC}", style);
            let i = sign_font::layout_text("i", style);
            assert_eq!(i_grave.strokes.len(), i.strokes.len());
        }
        let l = sign_font::layout_text("a\u{4E2D}b", TypedStyle::Stampatello);
        assert_eq!(l.advance, sign_font::layout_text("ab", TypedStyle::Stampatello).advance, "unsupported characters are skipped");
    }

    #[test]
    fn date_line_extends_the_signature_downwards() {
        let date = date_line(2026, 12, 4);
        assert_eq!(date, "Firmato il 04/12/2026");
        let plain = SignatureAsset::typed(1, "Mario Rossi", TypedStyle::Corsivo, INK_NERO, None).unwrap();
        let dated = SignatureAsset::typed(1, "Mario Rossi", TypedStyle::Corsivo, INK_NERO, Some(&date)).unwrap();
        assert!(dated.strokes.len() > plain.strokes.len() + 20);
        assert!(dated.aspect < plain.aspect, "the box grows taller: {} vs {}", dated.aspect, plain.aspect);
        // The date line is smaller than the name and lies entirely below it.
        let name_bottom = dated.strokes[..plain.strokes.len()].iter().flat_map(|s| &s.points).map(|p| p.1).fold(f32::MIN, f32::max);
        let date_strokes = &dated.strokes[plain.strokes.len()..];
        assert!(date_strokes.iter().flat_map(|s| &s.points).all(|p| p.1 > name_bottom));
        assert!(date_strokes[0].width < dated.strokes[0].width);

        let drawn = SignatureAsset::from_freehand(2, "Firma", &[wave(120, INK_ROSSO, 2.8)], Some(&date)).unwrap();
        let bare = SignatureAsset::from_freehand(2, "Firma", &[wave(120, INK_ROSSO, 2.8)], None).unwrap();
        assert!(drawn.strokes.len() > bare.strokes.len());
        assert!(drawn.strokes.iter().all(|s| s.color == INK_ROSSO));
    }

    #[test]
    fn calendar_conversion_is_exact() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_791), (2026, 12, 4));
        let (y, m, d) = today();
        assert!(y >= 2024 && (1..=12).contains(&m) && (1..=31).contains(&d));
    }

    #[test]
    fn freehand_signatures_survive_capture() {
        assert!(SignatureAsset::from_freehand(1, "x", &[], None).is_none());
        assert!(SignatureAsset::from_freehand(1, "x", &[Stroke { points: vec![], color: INK_NERO, width: 2.0 }], None).is_none());
        let a = sample();
        assert_eq!(a.strokes.len(), 2);
        assert!(a.strokes[0].points.len() < 160, "capture noise is simplified away");
        assert!(a.strokes[0].points.len() >= 12, "but the wave keeps its shape: {}", a.strokes[0].points.len());
        assert_eq!((a.strokes[0].color, a.strokes[1].color), (INK_BLU, INK_NERO));
        assert!(a.strokes[0].width > a.strokes[1].width);
        // A single click is a dot signature.
        let dot = SignatureAsset::from_freehand(1, "x", &[Stroke { points: vec![(9.0, 9.0)], color: INK_NERO, width: 4.4 }], None).unwrap();
        assert_eq!(dot.strokes[0].points.len(), 1);
        assert!(ink_pixels(&rasterize_signature(&dot, 40, 40)) > 20);
    }

    #[test]
    fn rasterization_draws_antialiased_ink_on_a_transparent_background() {
        let a = sample();
        let (w, h) = (360u32, 120u32);
        let px = rasterize_signature(&a, w, h);
        assert_eq!(px.len(), (w * h * 4) as usize);
        let ink = ink_pixels(&px);
        assert!(ink > 800, "visible ink: {ink} pixels");
        assert!(ink < (w * h / 3) as usize, "but mostly transparent: {ink} pixels");
        // Background is fully transparent, including every corner.
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            assert_eq!(px[((y * w + x) * 4 + 3) as usize], 0);
        }
        // Solid ink carries the exact pen colours; edges are partially covered.
        let solid: Vec<&[u8]> = px.chunks_exact(4).filter(|p| p[3] == 255).collect();
        assert!(solid.iter().any(|p| p[..3] == INK_BLU) && solid.iter().any(|p| p[..3] == INK_NERO));
        let soft = px.chunks_exact(4).filter(|p| p[3] > 0 && p[3] < 255).count();
        assert!(soft > ink / 6, "anti-aliased edges: {soft} of {ink}");
        // Straight alpha: a single-colour signature never mixes its ink with the background,
        // whatever the coverage of the pixel.
        let mono = SignatureAsset::from_freehand(1, "x", &[wave(160, INK_ROSSO, 2.8)], None).unwrap();
        let mono_px = rasterize_signature(&mono, w, h);
        assert!(mono_px.chunks_exact(4).filter(|p| p[3] > 0).all(|p| p[..3] == INK_ROSSO));
        assert!(mono_px.chunks_exact(4).filter(|p| p[3] == 0).all(|p| p[..3] == [0, 0, 0]));

        // Ink scales with resolution (crisp at any zoom) and stays inside a letterboxed target.
        let big = rasterize_signature(&a, w * 2, h * 2);
        let ratio = ink_pixels(&big) as f32 / ink as f32;
        assert!(ratio > 3.2 && ratio < 4.8, "ink area scales with the square of the zoom: {ratio}");
        let tall = rasterize_signature(&a, 200, 400);
        let rows: Vec<usize> = tall.chunks_exact(200 * 4).enumerate().filter(|(_, r)| r.chunks_exact(4).any(|p| p[3] > 0)).map(|(i, _)| i).collect();
        let band = 200.0 / a.aspect;
        assert!(*rows.first().unwrap() as f32 >= 200.0 - band * 0.5 - 1.0 && *rows.last().unwrap() as f32 <= 200.0 + band * 0.5 + 1.0, "centred, aspect preserved");
        assert!(rasterize_signature(&a, 0, 10).is_empty());
    }

    #[test]
    fn typed_signatures_rasterize_with_ink() {
        for style in TypedStyle::ALL {
            let a = SignatureAsset::typed(1, "Citt\u{E0} di Pap\u{E0} - 2026", style, INK_ROSSO, Some("Firmato il 04/12/2026")).unwrap();
            let (w, h) = (480u32, (480.0 / a.aspect).round() as u32);
            let px = rasterize_signature(&a, w, h);
            let ink = ink_pixels(&px);
            assert!(ink > 1500 && ink < (w * h / 3) as usize, "{style:?}: {ink} ink pixels");
            // Ink spreads over the whole width: every tenth of the image has some.
            for col in 0..10u32 {
                let x0 = col * w / 10;
                let any = (0..h).any(|y| (x0..x0 + w / 10).any(|x| px[((y * w + x) * 4 + 3) as usize] > 0));
                assert!(any, "{style:?}: column band {col} is empty");
            }
        }
    }

    #[test]
    fn placement_size_is_sensible() {
        let a = sample();
        let (w, h) = a.default_size_pt(595.0, 842.0);
        assert!((w / h - a.aspect).abs() < 1e-3);
        assert!(w <= 170.0 + 1e-3 && h <= 76.0 + 1e-3 && w > 60.0);
        let (w, h) = a.default_size_pt(120.0, 90.0);
        assert!(w <= 72.0 + 1e-3 && h <= 27.0 + 1e-3, "shrinks on tiny pages: {w} x {h}");
        // strokes_in keeps the aspect inside a non-matching box and scales the pen.
        let s = a.strokes_in(10.0, 20.0, 300.0, 300.0);
        let b = ink_bounds(&s).unwrap();
        assert!(b.0 >= 10.0 && b.2 <= 310.0 && b.1 >= 20.0 + 150.0 - 150.0 / a.aspect - 1e-3 && b.3 <= 20.0 + 150.0 + 150.0 / a.aspect + 1e-3);
        assert!((s[0].width - a.strokes[0].width * 300.0 / a.aspect).abs() < 1e-3);
    }

    #[test]
    fn library_round_trips_through_bytes() {
        let list = vec![
            sample(),
            SignatureAsset::typed(u64::MAX, "Perch\u{E9} no \u{2014} Niccol\u{F2}", TypedStyle::Corsivo, INK_ROSSO, Some("Firmato il 01/01/2027")).unwrap(),
            SignatureAsset { id: 3, name: String::new(), strokes: vec![], aspect: 2.0 },
        ];
        let bytes = encode_signatures(&list);
        assert_eq!(decode_signatures(&bytes).unwrap(), list);
        assert_eq!(decode_signatures(&encode_signatures(&[])).unwrap(), vec![]);

        // Any corruption is detected instead of yielding garbage strokes.
        for i in [0usize, 5, 20, bytes.len() / 2, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[i] ^= 0x40;
            assert!(decode_signatures(&bad).is_err(), "flipped byte {i} goes unnoticed");
        }
        assert!(decode_signatures(&bytes[..bytes.len() - 9]).is_err(), "truncation");
        assert!(decode_signatures(b"").is_err());
        assert!(decode_signatures(b"%PDF-1.7 not a signature file").is_err());
        // A consistent checksum over a lying point count must not allocate or panic.
        let mut lying = encode_signatures(&[sample()]);
        let n = lying.len();
        lying.truncate(n - 4);
        let at = 4 + 1 + 4 + 8 + 4 + "Firma 1".len() + 4 + 4 + 3 + 4;
        lying[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let crc = crate::png::crc32(&[&lying]);
        lying.extend_from_slice(&crc.to_le_bytes());
        assert!(decode_signatures(&lying).is_err());
    }

    #[test]
    fn library_round_trips_through_the_file_system() {
        let dir = std::env::temp_dir().join(format!("fast-pdf-sign-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("signatures.dat");
        assert_eq!(load_signatures(&path).unwrap(), vec![], "a missing library is empty");

        let first = vec![sample()];
        save_signatures(&path, &first).unwrap();
        assert_eq!(load_signatures(&path).unwrap(), first);
        // Saving again replaces the file (survives restarts with the latest state).
        let second = vec![sample(), SignatureAsset::typed(9, "Anna B.", TypedStyle::Stampatello, INK_NERO, None).unwrap()];
        save_signatures(&path, &second).unwrap();
        assert_eq!(load_signatures(&path).unwrap(), second);
        assert!(!dir.join("nested").join("signatures.dat.tmp").exists(), "no temporary file is left behind");

        std::fs::write(&path, b"garbage").unwrap();
        assert!(load_signatures(&path).is_err(), "a damaged library is reported, not silently emptied");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_lives_under_the_local_app_data_folder() {
        if std::env::var_os("PDFRS_SIGNATURES").is_some() {
            return;
        }
        let p = store_path().expect("a per-user data folder exists");
        assert!(p.ends_with(Path::new("fast-pdf").join("signatures.dat")), "{}", p.display());
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            assert!(p.starts_with(local));
        }
    }

    /// Writes PNG specimens of both stroke fonts and a freehand sample when
    /// `PDFRS_SIGN_SPECIMEN` names a directory (visual check, not an assertion).
    #[test]
    fn specimen() {
        let Some(dir) = std::env::var_os("PDFRS_SIGN_SPECIMEN") else { return };
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lines = [
            "Luca Lucidera",
            "Mario Rossi - Niccol\u{F2} Papp\u{E0}",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "abcdefghijklmnopqrstuvwxyz",
            "0123456789 \u{E0}\u{E8}\u{E9}\u{EC}\u{F2}\u{F9} . - ' D'Annunzio",
        ];
        for style in TypedStyle::ALL {
            let (w, row) = (1400usize, 150usize);
            let mut img = vec![255u8; w * row * lines.len() * 4];
            for (i, line) in lines.iter().enumerate() {
                let a = SignatureAsset::typed(1, line, style, INKS[i % 3].0, (i == 0).then_some("Firmato il 04/12/2026")).unwrap();
                let strokes = a.strokes_in(10.0, (i * row) as f32 + 5.0, w as f32 - 20.0, row as f32 - 10.0);
                draw_strokes(&mut img, w, row * lines.len(), &strokes);
            }
            crate::png::write(dir.join(format!("{}.png", style.label().to_lowercase())).to_str().unwrap(), w, row * lines.len(), &img).unwrap();
        }
        let a = sample();
        let mut img = vec![255u8; 720 * 240 * 4];
        draw_strokes(&mut img, 720, 240, &a.strokes_in(0.0, 0.0, 720.0, 240.0));
        crate::png::write(dir.join("freehand.png").to_str().unwrap(), 720, 240, &img).unwrap();
    }
}
