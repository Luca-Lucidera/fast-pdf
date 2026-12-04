//! Anti-aliased scanline rasterizer (signed-area accumulation) plus path flattening and stroking.
//!
//! The rasterizer works on a window (a device-pixel rectangle). Edges are clipped exactly
//! against the window so that adjacent tiles produce identical coverage along their seams.

use super::geom::{IRect, Path, Verb};

pub struct Raster {
    w: usize,
    h: usize,
    stride: usize,
    acc: Vec<f32>,
    row_min: Vec<u32>,
    row_max: Vec<u32>,
    ymin: usize,
    ymax: usize,
    ox: f32,
    oy: f32,
    ix: i32,
    iy: i32,
    cov: Vec<u8>,
}

const UNTOUCHED: u32 = u32::MAX;

impl Default for Raster {
    fn default() -> Self {
        Raster::new()
    }
}

impl Raster {
    pub fn new() -> Raster {
        Raster { w: 0, h: 0, stride: 2, acc: Vec::new(), row_min: Vec::new(), row_max: Vec::new(), ymin: usize::MAX, ymax: 0, ox: 0.0, oy: 0.0, ix: 0, iy: 0, cov: Vec::new() }
    }

    /// Starts a new shape restricted to `window` (device pixels).
    pub fn begin(&mut self, window: IRect) {
        let w = window.width() as usize;
        let h = window.height() as usize;
        self.w = w;
        self.h = h;
        self.stride = w + 2;
        let need = self.stride * h;
        if self.acc.len() < need {
            self.acc.resize(need, 0.0);
        }
        if self.row_min.len() < h {
            self.row_min.resize(h, UNTOUCHED);
            self.row_max.resize(h, 0);
        }
        if self.cov.len() < w + 2 {
            self.cov.resize(w + 2, 0);
        }
        self.ymin = usize::MAX;
        self.ymax = 0;
        self.ox = window.x0 as f32;
        self.oy = window.y0 as f32;
        self.ix = window.x0;
        self.iy = window.y0;
    }

    #[inline]
    fn touch(&mut self, y: usize, x0: u32, x1: u32) {
        if self.row_min[y] == UNTOUCHED {
            self.row_min[y] = x0;
            self.row_max[y] = x1;
            if y < self.ymin {
                self.ymin = y;
            }
            if y + 1 > self.ymax {
                self.ymax = y + 1;
            }
        } else {
            if x0 < self.row_min[y] {
                self.row_min[y] = x0;
            }
            if x1 > self.row_max[y] {
                self.row_max[y] = x1;
            }
        }
    }

    /// Vertical edge on the left window border covering rows [ya, yb).
    fn vert(&mut self, ya: f32, yb: f32, dir: f32) {
        if yb <= ya {
            return;
        }
        let y0 = ya as usize;
        let y1 = (yb.ceil() as usize).min(self.h);
        for y in y0..y1 {
            let dy = ((y + 1) as f32).min(yb) - (y as f32).max(ya);
            self.acc[y * self.stride] += dy * dir;
            self.touch(y, 0, 0);
        }
    }

    /// Edge fully inside the window (0 <= x <= w, 0 <= ya < yb <= h).
    fn seg(&mut self, xa: f32, ya: f32, xb: f32, yb: f32, dir: f32) {
        if yb <= ya {
            return;
        }
        let dxdy = (xb - xa) / (yb - ya);
        let mut x = xa;
        let y0 = ya as usize;
        let y1 = (yb.ceil() as usize).min(self.h);
        let wf = self.w as f32;
        for y in y0..y1 {
            let ls = y * self.stride;
            let dy = ((y + 1) as f32).min(yb) - (y as f32).max(ya);
            let xnext = (x + dxdy * dy).clamp(0.0, wf);
            let d = dy * dir;
            let (x0, x1) = if x < xnext { (x, xnext) } else { (xnext, x) };
            let x0floor = x0.floor();
            let x0i = x0floor as usize;
            let x1ceil = x1.ceil();
            let x1i = x1ceil as usize;
            if x1i <= x0i + 1 {
                let xmf = 0.5 * (x + xnext) - x0floor;
                self.acc[ls + x0i] += d - d * xmf;
                self.acc[ls + x0i + 1] += d * xmf;
                self.touch(y, x0i as u32, x0i as u32 + 1);
            } else {
                let s = 1.0 / (x1 - x0);
                let x0f = x0 - x0floor;
                let a0 = 0.5 * s * (1.0 - x0f) * (1.0 - x0f);
                let x1f = x1 - x1ceil + 1.0;
                let am = 0.5 * s * x1f * x1f;
                self.acc[ls + x0i] += d * a0;
                if x1i == x0i + 2 {
                    self.acc[ls + x0i + 1] += d * (1.0 - a0 - am);
                } else {
                    let a1 = s * (1.5 - x0f);
                    self.acc[ls + x0i + 1] += d * (a1 - a0);
                    let ds = d * s;
                    for v in &mut self.acc[ls + x0i + 2..ls + x1i - 1] {
                        *v += ds;
                    }
                    let a2 = a1 + (x1i - x0i - 3) as f32 * s;
                    self.acc[ls + x1i - 1] += d * (1.0 - a2 - am);
                }
                self.acc[ls + x1i] += d * am;
                self.touch(y, x0i as u32, x1i as u32);
            }
            x = xnext;
        }
    }

    /// Adds an edge in device coordinates.
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        if y0 == y1 || !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return;
        }
        let (x0, y0, x1, y1) = (x0 - self.ox, y0 - self.oy, x1 - self.ox, y1 - self.oy);
        let (dir, mut xa, mut ya, mut xb, mut yb) = if y0 < y1 { (1.0, x0, y0, x1, y1) } else { (-1.0, x1, y1, x0, y0) };
        let hf = self.h as f32;
        let wf = self.w as f32;
        if yb <= 0.0 || ya >= hf {
            return;
        }
        let dxdy = (xb - xa) / (yb - ya);
        if ya < 0.0 {
            xa -= ya * dxdy;
            ya = 0.0;
        }
        if yb > hf {
            xb -= (yb - hf) * dxdy;
            yb = hf;
        }
        if xa <= 0.0 && xb <= 0.0 {
            self.vert(ya, yb, dir);
            return;
        }
        if xa >= wf && xb >= wf {
            return;
        }
        if xa < 0.0 {
            let yc = (ya - xa / dxdy).clamp(ya, yb);
            self.vert(ya, yc, dir);
            xa = 0.0;
            ya = yc;
        } else if xb < 0.0 {
            let yc = (ya - xa / dxdy).clamp(ya, yb);
            self.vert(yc, yb, dir);
            xb = 0.0;
            yb = yc;
        }
        if xa > wf {
            let yc = (ya + (wf - xa) / dxdy).clamp(ya, yb);
            xa = wf;
            ya = yc;
        } else if xb > wf {
            let yc = (ya + (wf - xa) / dxdy).clamp(ya, yb);
            xb = wf;
            yb = yc;
        }
        self.seg(xa.clamp(0.0, wf), ya, xb.clamp(0.0, wf), yb, dir);
    }

    /// Adds a closed polygon, forcing a positive orientation (used by the stroker so that
    /// overlapping pieces accumulate instead of cancelling).
    pub fn convex(&mut self, pts: &[[f32; 2]]) {
        let n = pts.len();
        if n < 3 {
            return;
        }
        let mut area = 0.0f32;
        for i in 0..n {
            let p = pts[i];
            let q = pts[(i + 1) % n];
            area += p[0] * q[1] - q[0] * p[1];
        }
        if area >= 0.0 {
            for i in 0..n {
                let p = pts[i];
                let q = pts[(i + 1) % n];
                self.line(p[0], p[1], q[0], q[1]);
            }
        } else {
            for i in (0..n).rev() {
                let p = pts[(i + 1) % n];
                let q = pts[i];
                self.line(p[0], p[1], q[0], q[1]);
            }
        }
    }

    /// Adds a path for filling. `m` maps path coordinates to device pixels.
    pub fn fill_path(&mut self, path: &Path, m: &[f32; 6]) {
        let mut sink = |a: [f32; 2], b: [f32; 2]| self.line(a[0], a[1], b[0], b[1]);
        flatten(path, m, true, &mut sink);
    }

    /// Emits coverage rows and clears the accumulation buffer.
    /// `f(y, x, coverage)` receives device coordinates.
    pub fn finish(&mut self, even_odd: bool, mut f: impl FnMut(i32, i32, &[u8])) {
        if self.ymin == usize::MAX {
            return;
        }
        let w = self.w;
        for y in self.ymin..self.ymax {
            let rmin = self.row_min[y];
            if rmin == UNTOUCHED {
                continue;
            }
            let xs = rmin as usize;
            let xe = (self.row_max[y] as usize + 1).min(w + 2);
            self.row_min[y] = UNTOUCHED;
            let ls = y * self.stride;
            let mut acc = 0.0f32;
            let row = &mut self.acc[ls + xs..ls + xe];
            let cov = &mut self.cov;
            let visible = xe.min(w);
            let mut n = 0;
            if even_odd {
                for (i, v) in row.iter_mut().enumerate() {
                    acc += *v;
                    *v = 0.0;
                    if xs + i < visible {
                        let t = acc.abs() % 2.0;
                        let c = if t > 1.0 { 2.0 - t } else { t };
                        cov[n] = (c * 255.0 + 0.5) as u8;
                        n += 1;
                    }
                }
            } else {
                for (i, v) in row.iter_mut().enumerate() {
                    acc += *v;
                    *v = 0.0;
                    if xs + i < visible {
                        cov[n] = (acc.abs().min(1.0) * 255.0 + 0.5) as u8;
                        n += 1;
                    }
                }
            }
            // Shapes continuing past the right window border keep their coverage up to it.
            if xe < w {
                let c = if even_odd {
                    let t = acc.abs() % 2.0;
                    if t > 1.0 { 2.0 - t } else { t }
                } else {
                    acc.abs().min(1.0)
                };
                let tail = (c * 255.0 + 0.5) as u8;
                if tail != 0 {
                    for v in &mut cov[n..n + (w - xe)] {
                        *v = tail;
                    }
                    n += w - xe;
                }
            }
            if n > 0 && xs < w {
                f(self.iy + y as i32, self.ix + xs as i32, &cov[..n]);
            }
        }
        self.ymin = usize::MAX;
        self.ymax = 0;
    }
}

/// Curve flattening tolerance in device pixels.
const TOL: f32 = 0.15;

#[inline]
fn tp(m: &[f32; 6], p: [f32; 2]) -> [f32; 2] {
    [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]]
}

/// Flattens `path` (transformed by `m`) into line segments. With `close_all`, open subpaths are
/// implicitly closed (fill semantics).
pub fn flatten(path: &Path, m: &[f32; 6], close_all: bool, sink: &mut impl FnMut([f32; 2], [f32; 2])) {
    let mut start = [0.0f32; 2];
    let mut cur = [0.0f32; 2];
    let mut open = false;
    let mut pi = 0;
    for v in &path.verbs {
        match v {
            Verb::Move => {
                if open && close_all && cur != start {
                    sink(cur, start);
                }
                cur = tp(m, path.pts[pi]);
                pi += 1;
                start = cur;
                open = true;
            }
            Verb::Line => {
                let p = tp(m, path.pts[pi]);
                pi += 1;
                sink(cur, p);
                cur = p;
            }
            Verb::Quad => {
                let p1 = tp(m, path.pts[pi]);
                let p2 = tp(m, path.pts[pi + 1]);
                pi += 2;
                let ddx = cur[0] - 2.0 * p1[0] + p2[0];
                let ddy = cur[1] - 2.0 * p1[1] + p2[1];
                let dev = (ddx * ddx + ddy * ddy).sqrt();
                let n = ((dev / (4.0 * TOL)).sqrt().ceil() as usize).clamp(1, 64);
                let mut prev = cur;
                for i in 1..=n {
                    let t = i as f32 / n as f32;
                    let mt = 1.0 - t;
                    let q = [mt * mt * cur[0] + 2.0 * mt * t * p1[0] + t * t * p2[0], mt * mt * cur[1] + 2.0 * mt * t * p1[1] + t * t * p2[1]];
                    sink(prev, q);
                    prev = q;
                }
                cur = p2;
            }
            Verb::Cubic => {
                let p1 = tp(m, path.pts[pi]);
                let p2 = tp(m, path.pts[pi + 1]);
                let p3 = tp(m, path.pts[pi + 2]);
                pi += 3;
                let d1x = cur[0] - 2.0 * p1[0] + p2[0];
                let d1y = cur[1] - 2.0 * p1[1] + p2[1];
                let d2x = p1[0] - 2.0 * p2[0] + p3[0];
                let d2y = p1[1] - 2.0 * p2[1] + p3[1];
                let dev = (d1x * d1x + d1y * d1y).max(d2x * d2x + d2y * d2y).sqrt();
                let n = ((0.75 * dev / TOL).sqrt().ceil() as usize).clamp(1, 96);
                let mut prev = cur;
                for i in 1..=n {
                    let t = i as f32 / n as f32;
                    let mt = 1.0 - t;
                    let (b0, b1, b2, b3) = (mt * mt * mt, 3.0 * mt * mt * t, 3.0 * mt * t * t, t * t * t);
                    let q = [b0 * cur[0] + b1 * p1[0] + b2 * p2[0] + b3 * p3[0], b0 * cur[1] + b1 * p1[1] + b2 * p2[1] + b3 * p3[1]];
                    sink(prev, q);
                    prev = q;
                }
                cur = p3;
            }
            Verb::Close => {
                if cur != start {
                    sink(cur, start);
                }
                cur = start;
            }
        }
    }
    if open && close_all && cur != start {
        sink(cur, start);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StrokeStyle {
    pub width: f32,
    /// 0 butt, 1 round, 2 square
    pub cap: u8,
    /// 0 miter, 1 round, 2 bevel
    pub join: u8,
    pub miter: f32,
    pub dash: Vec<f32>,
    pub dash_phase: f32,
}

struct Poly {
    pts: Vec<[f32; 2]>,
    closed: bool,
}

fn collect_polylines(path: &Path, m: &[f32; 6]) -> Vec<Poly> {
    let mut out: Vec<Poly> = Vec::new();
    let mut cur: Vec<[f32; 2]> = Vec::new();
    let mut pi = 0;
    let mut tmp = Path::new();
    // Reuse `flatten` per subpath to keep curve handling in one place.
    let flush = |tmp: &mut Path, closed: bool, out: &mut Vec<Poly>, cur: &mut Vec<[f32; 2]>| {
        if tmp.verbs.len() < 1 {
            return;
        }
        cur.clear();
        let first = tp(m, tmp.pts[0]);
        cur.push(first);
        flatten(tmp, m, false, &mut |_a, b| {
            if cur.last().map(|l| (l[0] - b[0]).abs() + (l[1] - b[1]).abs() > 1e-4).unwrap_or(true) {
                cur.push(b);
            }
        });
        let mut closed = closed;
        if closed && cur.len() > 1 {
            let l = *cur.last().unwrap();
            if (l[0] - first[0]).abs() + (l[1] - first[1]).abs() <= 1e-4 {
                cur.pop();
            }
        }
        if cur.len() < 3 {
            closed = false;
        }
        out.push(Poly { pts: std::mem::take(cur), closed });
        tmp.clear();
    };
    for v in &path.verbs {
        match v {
            Verb::Move => {
                flush(&mut tmp, false, &mut out, &mut cur);
                tmp.verbs.push(Verb::Move);
                tmp.pts.push(path.pts[pi]);
                pi += 1;
            }
            Verb::Line => {
                tmp.verbs.push(Verb::Line);
                tmp.pts.push(path.pts[pi]);
                pi += 1;
            }
            Verb::Quad => {
                tmp.verbs.push(Verb::Quad);
                tmp.pts.extend_from_slice(&path.pts[pi..pi + 2]);
                pi += 2;
            }
            Verb::Cubic => {
                tmp.verbs.push(Verb::Cubic);
                tmp.pts.extend_from_slice(&path.pts[pi..pi + 3]);
                pi += 3;
            }
            Verb::Close => {
                let start = tmp.pts.first().copied();
                flush(&mut tmp, true, &mut out, &mut cur);
                if let Some(s) = start {
                    tmp.verbs.push(Verb::Move);
                    tmp.pts.push(s);
                }
            }
        }
    }
    // A trailing lone move produces nothing.
    if tmp.verbs.len() > 1 {
        flush(&mut tmp, false, &mut out, &mut cur);
    }
    out
}

fn apply_dash(polys: Vec<Poly>, dash: &[f32], phase: f32) -> Vec<Poly> {
    let total: f32 = dash.iter().sum();
    if dash.is_empty() || !(total > 1e-3) || dash.iter().any(|d| *d < 0.0) {
        return polys;
    }
    let mut out = Vec::new();
    for poly in polys {
        let mut pts = poly.pts;
        if poly.closed {
            let f = pts[0];
            pts.push(f);
        }
        // Start state from the phase.
        let mut idx = 0usize;
        let mut on = true;
        let mut rem = dash[0];
        let mut ph = phase.max(0.0) % (total * if dash.len() % 2 == 1 { 2.0 } else { 1.0 });
        while ph > 0.0 {
            if ph >= rem {
                ph -= rem;
                idx = (idx + 1) % dash.len();
                rem = dash[idx];
                on = !on;
                if rem <= 0.0 && ph <= 0.0 {
                    break;
                }
            } else {
                rem -= ph;
                ph = 0.0;
            }
        }
        let mut cur: Vec<[f32; 2]> = Vec::new();
        if on {
            cur.push(pts[0]);
        }
        let mut guard = 0u32;
        for wdw in pts.windows(2) {
            let (a, b) = (wdw[0], wdw[1]);
            let len = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
            if len <= 0.0 {
                continue;
            }
            let mut pos = 0.0f32;
            while pos < len {
                guard += 1;
                if guard > 200_000 {
                    break;
                }
                let step = rem.min(len - pos);
                pos += step;
                rem -= step;
                let t = pos / len;
                let p = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
                if on {
                    cur.push(p);
                }
                if rem <= 1e-6 {
                    if on && cur.len() >= 2 {
                        out.push(Poly { pts: std::mem::take(&mut cur), closed: false });
                    }
                    cur.clear();
                    idx = (idx + 1) % dash.len();
                    rem = dash[idx].max(1e-4);
                    on = !on;
                    if on {
                        cur.push(p);
                    }
                }
            }
        }
        if on && cur.len() >= 2 {
            out.push(Poly { pts: cur, closed: false });
        }
    }
    out
}

fn circle(r: &mut Raster, c: [f32; 2], rad: f32) {
    let n = ((rad.max(0.5) * 2.2).sqrt() * 4.0).ceil().clamp(8.0, 48.0) as usize;
    let mut pts = [[0.0f32; 2]; 48];
    for (i, p) in pts.iter_mut().enumerate().take(n) {
        let a = i as f32 / n as f32 * std::f32::consts::TAU;
        *p = [c[0] + rad * a.cos(), c[1] + rad * a.sin()];
    }
    r.convex(&pts[..n]);
}

/// Adds the outline of a stroked path to the rasterizer (finish with non-zero rule).
/// `scale` converts user-space lengths (width, dashes) to device pixels.
pub fn stroke_path(r: &mut Raster, path: &Path, m: &[f32; 6], style: &StrokeStyle, scale: f32, min_width: f32) {
    let mut polys = collect_polylines(path, m);
    if !style.dash.is_empty() {
        let dash: Vec<f32> = style.dash.iter().map(|d| d * scale).collect();
        polys = apply_dash(polys, &dash, style.dash_phase * scale);
    }
    let hw = (style.width * scale).max(min_width) * 0.5;
    let thin = hw <= 0.55;
    for poly in &polys {
        let pts = &poly.pts;
        let n = pts.len();
        if n == 0 {
            continue;
        }
        if n == 1 {
            if style.cap == 1 {
                circle(r, pts[0], hw);
            } else if style.cap == 2 {
                let p = pts[0];
                r.convex(&[[p[0] - hw, p[1] - hw], [p[0] + hw, p[1] - hw], [p[0] + hw, p[1] + hw], [p[0] - hw, p[1] + hw]]);
            }
            continue;
        }
        let segs = if poly.closed { n } else { n - 1 };
        let mut prev_n: Option<[f32; 2]> = None;
        let mut first_n: Option<[f32; 2]> = None;
        for i in 0..segs {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = (dx * dx + dy * dy).sqrt();
            if len < 1e-6 {
                continue;
            }
            let ux = dx / len;
            let uy = dy / len;
            let nx = -uy * hw;
            let ny = ux * hw;
            let (mut a2, mut b2) = (a, b);
            if !poly.closed && style.cap == 2 {
                if i == 0 {
                    a2 = [a[0] - ux * hw, a[1] - uy * hw];
                }
                if i == segs - 1 {
                    b2 = [b[0] + ux * hw, b[1] + uy * hw];
                }
            }
            r.convex(&[[a2[0] + nx, a2[1] + ny], [b2[0] + nx, b2[1] + ny], [b2[0] - nx, b2[1] - ny], [a2[0] - nx, a2[1] - ny]]);
            if let Some(pn) = prev_n {
                if !thin {
                    join(r, a, pn, [nx, ny], hw, style);
                }
            } else {
                first_n = Some([nx, ny]);
            }
            prev_n = Some([nx, ny]);
        }
        if poly.closed {
            if let (Some(pn), Some(fnm)) = (prev_n, first_n) {
                if !thin {
                    join(r, pts[0], pn, fnm, hw, style);
                }
            }
        } else if style.cap == 1 && !thin {
            circle(r, pts[0], hw);
            circle(r, pts[n - 1], hw);
        }
    }
}

fn join(r: &mut Raster, p: [f32; 2], n0: [f32; 2], n1: [f32; 2], hw: f32, style: &StrokeStyle) {
    let cross = n0[0] * n1[1] - n0[1] * n1[0];
    let dot = (n0[0] * n1[0] + n0[1] * n1[1]) / (hw * hw);
    if cross.abs() < 1e-6 * hw * hw && dot > 0.0 {
        return;
    }
    if style.join == 1 {
        // Skip the circle for nearly straight joins (flattened curves).
        if dot < 0.995 {
            circle(r, p, hw);
        } else {
            let s = if cross > 0.0 { -1.0 } else { 1.0 };
            r.convex(&[p, [p[0] + s * n0[0], p[1] + s * n0[1]], [p[0] + s * n1[0], p[1] + s * n1[1]]]);
        }
        return;
    }
    // Outer side of the turn.
    let s = if cross > 0.0 { -1.0 } else { 1.0 };
    let a = [p[0] + s * n0[0], p[1] + s * n0[1]];
    let b = [p[0] + s * n1[0], p[1] + s * n1[1]];
    if style.join == 0 {
        let denom = 1.0 + dot;
        if denom > 1e-4 {
            let ratio = (2.0 / denom).sqrt();
            if ratio <= style.miter.max(1.0) {
                let k = 1.0 / denom;
                let tip = [p[0] + s * (n0[0] + n1[0]) * k, p[1] + s * (n0[1] + n1[1]) * k];
                r.convex(&[p, a, tip, b]);
                return;
            }
        }
    }
    r.convex(&[p, a, b]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_cov(path: &Path, w: i32, h: i32, eo: bool) -> Vec<u8> {
        let mut r = Raster::new();
        r.begin(IRect::new(0, 0, w, h));
        r.fill_path(path, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let mut out = vec![0u8; (w * h) as usize];
        r.finish(eo, |y, x, c| {
            let o = (y * w + x) as usize;
            out[o..o + c.len()].copy_from_slice(c);
        });
        out
    }

    #[test]
    fn rect_coverage_is_exact() {
        let mut p = Path::new();
        p.move_to(1.0, 1.0);
        p.line_to(5.5, 1.0);
        p.line_to(5.5, 4.0);
        p.line_to(1.0, 4.0);
        p.close();
        let c = fill_cov(&p, 8, 6, false);
        assert_eq!(c[1 * 8 + 1], 255);
        assert_eq!(c[1 * 8 + 4], 255);
        assert_eq!(c[1 * 8 + 5], 128);
        assert_eq!(c[1 * 8 + 6], 0);
        assert_eq!(c[0], 0);
        assert_eq!(c[4 * 8 + 2], 0);
    }

    #[test]
    fn window_clipping_matches_full_render() {
        // A triangle rendered whole and through a sub-window must agree on shared pixels.
        let mut p = Path::new();
        p.move_to(-3.0, 2.0);
        p.line_to(30.0, 9.0);
        p.line_to(7.0, 28.0);
        p.close();
        let full = fill_cov(&p, 32, 32, false);
        let mut r = Raster::new();
        let win = IRect::new(8, 4, 24, 20);
        r.begin(win);
        r.fill_path(&p, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let mut n = 0;
        r.finish(false, |y, x, c| {
            for (i, v) in c.iter().enumerate() {
                let f = full[(y * 32 + x + i as i32) as usize];
                assert!((f as i32 - *v as i32).abs() <= 1, "mismatch at {},{}: {} vs {}", x + i as i32, y, f, v);
                n += 1;
            }
        });
        assert!(n > 50);
    }

    #[test]
    fn even_odd_hole() {
        let mut p = Path::new();
        for (a, b) in [(0.0, 10.0), (3.0, 7.0)] {
            p.move_to(a, a);
            p.line_to(b, a);
            p.line_to(b, b);
            p.line_to(a, b);
            p.close();
        }
        let eo = fill_cov(&p, 10, 10, true);
        let nz = fill_cov(&p, 10, 10, false);
        assert_eq!(eo[5 * 10 + 5], 0);
        assert_eq!(nz[5 * 10 + 5], 255);
        assert_eq!(eo[1 * 10 + 1], 255);
    }

    #[test]
    fn stroke_covers_line() {
        let mut p = Path::new();
        p.move_to(2.0, 5.0);
        p.line_to(14.0, 5.0);
        let mut r = Raster::new();
        r.begin(IRect::new(0, 0, 16, 10));
        let st = StrokeStyle { width: 2.0, cap: 0, join: 0, miter: 10.0, dash: vec![], dash_phase: 0.0 };
        stroke_path(&mut r, &p, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0], &st, 1.0, 0.0);
        let mut total = 0u32;
        r.finish(false, |_y, _x, c| total += c.iter().map(|v| *v as u32).sum::<u32>());
        // 12 x 2 pixels fully covered
        assert!((total as i32 - 24 * 255).abs() < 16, "total {total}");
    }
}
