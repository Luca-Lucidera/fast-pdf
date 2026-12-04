//! Colour spaces and conversion to sRGB, including a small ICC profile engine
//! (lut8/lut16 CMYK tables with black point compensation, matrix/TRC RGB profiles).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use super::document::Document;
use super::function::Function;
use super::object::{Dict, Obj};

// ------------------------------------------------------------------------------------------
// sRGB helpers
// ------------------------------------------------------------------------------------------

fn srgb_encode(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

const D50: [f32; 3] = [0.9642, 1.0, 0.8249];

/// XYZ (D50) -> linear sRGB (Bradford adapted).
fn xyz_d50_to_linear_srgb(x: f32, y: f32, z: f32) -> [f32; 3] {
    [3.1338561 * x - 1.6168667 * y - 0.4906146 * z, -0.9787684 * x + 1.9161415 * y + 0.0334540 * z, 0.0719453 * x - 0.2289914 * y + 1.4052427 * z]
}

fn lab_to_xyz(l: f32, a: f32, b: f32, white: [f32; 3]) -> [f32; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inv = |t: f32| if t > 6.0 / 29.0 { t * t * t } else { 3.0 * (6.0f32 / 29.0).powi(2) * (t - 4.0 / 29.0) };
    [white[0] * inv(fx), white[1] * inv(fy), white[2] * inv(fz)]
}

fn xyz_to_rgb8(xyz: [f32; 3]) -> [u8; 3] {
    let l = xyz_d50_to_linear_srgb(xyz[0], xyz[1], xyz[2]);
    [(srgb_encode(l[0]) * 255.0 + 0.5) as u8, (srgb_encode(l[1]) * 255.0 + 0.5) as u8, (srgb_encode(l[2]) * 255.0 + 0.5) as u8]
}

// ------------------------------------------------------------------------------------------
// CMYK lookup table
// ------------------------------------------------------------------------------------------

const GRID: usize = 17;

/// CMYK -> sRGB conversion table (17^4 grid, quadrilinear interpolation).
pub struct CmykLut {
    data: Vec<u8>,
    idx: [u8; 256],
    frac: [u16; 256],
}

impl CmykLut {
    fn from_fn(f: impl Fn(f32, f32, f32, f32) -> [u8; 3]) -> CmykLut {
        let mut data = vec![0u8; GRID * GRID * GRID * GRID * 3];
        let g = (GRID - 1) as f32;
        let mut o = 0;
        for c in 0..GRID {
            for m in 0..GRID {
                for y in 0..GRID {
                    for k in 0..GRID {
                        let rgb = f(c as f32 / g, m as f32 / g, y as f32 / g, k as f32 / g);
                        data[o..o + 3].copy_from_slice(&rgb);
                        o += 3;
                    }
                }
            }
        }
        let mut idx = [0u8; 256];
        let mut frac = [0u16; 256];
        for v in 0..256usize {
            let t = v * (GRID - 1);
            let mut i = t / 255;
            let mut fr = ((t % 255) * 256 + 127) / 255;
            if i >= GRID - 1 {
                i = GRID - 2;
                fr = 256;
            }
            idx[v] = i as u8;
            frac[v] = fr as u16;
        }
        CmykLut { data, idx, frac }
    }

    /// Approximation of a generic coated-paper CMYK (US Web Coated SWOP-like) used for DeviceCMYK
    /// when no profile is available.
    fn device_default() -> CmykLut {
        CmykLut::from_fn(|c, m, y, k| {
            let r = 255.0
                + c * (-4.387332384609988 * c + 54.48615194189176 * m + 18.82290502165302 * y + 212.25662451639585 * k - 285.2331026137004)
                + m * (1.7149763477362134 * m - 5.6096736904047315 * y - 17.873870861415444 * k - 5.497006427196366)
                + y * (-2.5217340131683033 * y - 21.248923337353073 * k + 17.5119270841813)
                + k * (-21.86122147463605 * k - 189.48180835922747);
            let g = 255.0
                + c * (8.841041422036149 * c + 60.118027045597366 * m + 6.871425592049007 * y + 31.159100130055922 * k - 79.2970844816548)
                + m * (-15.310361306967817 * m + 17.575251261109482 * y + 131.35250912493976 * k - 190.9453302588951)
                + y * (4.444339102852739 * y + 9.8632861493405 * k - 24.86741582555878)
                + k * (-20.737325471181034 * k - 187.80453709719578);
            let b = 255.0
                + c * (0.8842522430003296 * c + 8.078677503112928 * m + 30.89978309703729 * y - 0.23883238689178934 * k - 14.183576799673286)
                + m * (10.49593273432072 * m + 63.02378494754052 * y + 50.606957656360734 * k - 112.23884253719248)
                + y * (0.03296041114873217 * y + 115.60384449646641 * k - 193.58209356861505)
                + k * (-22.33816807309886 * k - 180.12613974708367);
            [r.clamp(0.0, 255.0) as u8, g.clamp(0.0, 255.0) as u8, b.clamp(0.0, 255.0) as u8]
        })
    }

    /// Simplex (pentatope) interpolation in the 4-D grid: 5 table lookups per pixel.
    #[inline(always)]
    pub fn convert(&self, c: u8, m: u8, y: u8, k: u8) -> [u8; 3] {
        const SK: usize = 3;
        const SY: usize = GRID * 3;
        const SM: usize = GRID * GRID * 3;
        const SC: usize = GRID * GRID * GRID * 3;
        let base = self.idx[c as usize] as usize * SC + self.idx[m as usize] as usize * SM + self.idx[y as usize] as usize * SY + self.idx[k as usize] as usize * SK;
        // (fraction << 16 | stride) keys sorted descending with a branchless 5-comparator network.
        #[inline(always)]
        fn cswap(x: &mut u32, y: &mut u32) {
            let (hi, lo) = ((*x).max(*y), (*x).min(*y));
            *x = hi;
            *y = lo;
        }
        let mut ka = ((self.frac[c as usize] as u32) << 16) | SC as u32;
        let mut kb = ((self.frac[m as usize] as u32) << 16) | SM as u32;
        let mut kc = ((self.frac[y as usize] as u32) << 16) | SY as u32;
        let mut kd = ((self.frac[k as usize] as u32) << 16) | SK as u32;
        cswap(&mut ka, &mut kb);
        cswap(&mut kc, &mut kd);
        cswap(&mut ka, &mut kc);
        cswap(&mut kb, &mut kd);
        cswap(&mut kb, &mut kc);
        let a = (ka >> 16, (ka & 0xFFFF) as usize);
        let b = (kb >> 16, (kb & 0xFFFF) as usize);
        let cc = (kc >> 16, (kc & 0xFFFF) as usize);
        let d = (kd >> 16, (kd & 0xFFFF) as usize);
        let p0 = base;
        let p1 = p0 + a.1;
        let p2 = p1 + b.1;
        let p3 = p2 + cc.1;
        let p4 = p3 + d.1;
        let (w0, w1, w2, w3, w4) = (256 - a.0, a.0 - b.0, b.0 - cc.0, cc.0 - d.0, d.0);
        let t = &self.data[p0..p4 + 3];
        let (o1, o2, o3, o4) = (p1 - p0, p2 - p0, p3 - p0, p4 - p0);
        let mut out = [0u8; 3];
        for ch in 0..3 {
            let v = t[ch] as u32 * w0 + t[o1 + ch] as u32 * w1 + t[o2 + ch] as u32 * w2 + t[o3 + ch] as u32 * w3 + t[o4 + ch] as u32 * w4;
            out[ch] = ((v + 128) >> 8) as u8;
        }
        out
    }
}

pub fn default_cmyk() -> Arc<CmykLut> {
    static LUT: OnceLock<Arc<CmykLut>> = OnceLock::new();
    LUT.get_or_init(|| Arc::new(CmykLut::device_default())).clone()
}

// ------------------------------------------------------------------------------------------
// ICC profiles
// ------------------------------------------------------------------------------------------

fn be16(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as u32).unwrap_or(0)
}
fn be32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}
fn s15f16(d: &[u8], o: usize) -> f32 {
    be32(d, o) as i32 as f32 / 65536.0
}

fn icc_tag<'a>(d: &'a [u8], sig: &[u8; 4]) -> Option<&'a [u8]> {
    let n = be32(d, 128) as usize;
    for i in 0..n.min(200) {
        let e = 132 + i * 12;
        if d.get(e..e + 4)? == sig {
            let off = be32(d, e + 4) as usize;
            let size = be32(d, e + 8) as usize;
            return d.get(off..(off + size).min(d.len()));
        }
    }
    None
}

/// A parsed lut8/lut16 A2B table.
struct IccLut {
    n_in: usize,
    n_out: usize,
    grid: usize,
    in_tables: Vec<Vec<f32>>,
    clut: Vec<f32>,
    out_tables: Vec<Vec<f32>>,
    lut16: bool,
}

impl IccLut {
    fn parse(t: &[u8]) -> Option<IccLut> {
        let sig = t.get(0..4)?;
        let lut16 = match sig {
            b"mft2" => true,
            b"mft1" => false,
            _ => return None,
        };
        let n_in = *t.get(8)? as usize;
        let n_out = *t.get(9)? as usize;
        let grid = *t.get(10)? as usize;
        if n_in == 0 || n_in > 4 || n_out == 0 || n_out > 4 || grid < 2 {
            return None;
        }
        let (n_in_e, n_out_e, mut p) = if lut16 { (be16(t, 48) as usize, be16(t, 50) as usize, 52usize) } else { (256, 256, 48usize) };
        if n_in_e < 2 || n_out_e < 2 {
            return None;
        }
        let rd = |p: &mut usize| -> Option<f32> {
            if lut16 {
                let v = t.get(*p..*p + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as f32 / 65535.0)?;
                *p += 2;
                Some(v)
            } else {
                let v = *t.get(*p)? as f32 / 255.0;
                *p += 1;
                Some(v)
            }
        };
        let mut in_tables = Vec::new();
        for _ in 0..n_in {
            let mut tb = Vec::with_capacity(n_in_e);
            for _ in 0..n_in_e {
                tb.push(rd(&mut p)?);
            }
            in_tables.push(tb);
        }
        let total = grid.pow(n_in as u32) * n_out;
        let mut clut = Vec::with_capacity(total);
        for _ in 0..total {
            clut.push(rd(&mut p)?);
        }
        let mut out_tables = Vec::new();
        for _ in 0..n_out {
            let mut tb = Vec::with_capacity(n_out_e);
            for _ in 0..n_out_e {
                tb.push(rd(&mut p)?);
            }
            out_tables.push(tb);
        }
        Some(IccLut { n_in, n_out, grid, in_tables, clut, out_tables, lut16 })
    }

    fn curve(tb: &[f32], v: f32) -> f32 {
        let t = v.clamp(0.0, 1.0) * (tb.len() - 1) as f32;
        let i = (t as usize).min(tb.len() - 2);
        let f = t - i as f32;
        tb[i] + (tb[i + 1] - tb[i]) * f
    }

    /// Evaluates the table: device values in 0..1 -> encoded PCS values in 0..1.
    fn eval(&self, input: &[f32]) -> [f32; 4] {
        let n = self.n_in;
        let mut idx = [0usize; 4];
        let mut frac = [0f32; 4];
        for i in 0..n {
            let v = Self::curve(&self.in_tables[i], input[i]) * (self.grid - 1) as f32;
            let i0 = (v as usize).min(self.grid - 2);
            idx[i] = i0;
            frac[i] = v - i0 as f32;
        }
        // strides: first input channel varies slowest
        let mut stride = [0usize; 4];
        let mut s = self.n_out;
        for i in (0..n).rev() {
            stride[i] = s;
            s *= self.grid;
        }
        let mut out = [0f32; 4];
        for corner in 0..(1usize << n) {
            let mut w = 1.0f32;
            let mut off = 0usize;
            for i in 0..n {
                if (corner >> i) & 1 == 1 {
                    w *= frac[i];
                    off += (idx[i] + 1) * stride[i];
                } else {
                    w *= 1.0 - frac[i];
                    off += idx[i] * stride[i];
                }
            }
            if w > 0.0 {
                for (o, v) in out.iter_mut().enumerate().take(self.n_out) {
                    *v += w * self.clut[off + o];
                }
            }
        }
        for o in 0..self.n_out {
            out[o] = Self::curve(&self.out_tables[o], out[o]);
        }
        out
    }

    /// Device -> XYZ (D50 relative).
    fn to_xyz(&self, input: &[f32], pcs_lab: bool) -> [f32; 3] {
        let e = self.eval(input);
        if pcs_lab {
            let (l, a, b) = if self.lut16 { (e[0] * 65535.0 / 65280.0 * 100.0, e[1] * 65535.0 / 256.0 - 128.0, e[2] * 65535.0 / 256.0 - 128.0) } else { (e[0] * 100.0, e[1] * 255.0 - 128.0, e[2] * 255.0 - 128.0) };
            lab_to_xyz(l, a, b, D50)
        } else {
            let k = 65535.0 / 32768.0;
            [e[0] * k, e[1] * k, e[2] * k]
        }
    }
}

/// Matrix/TRC transform for RGB profiles that are not sRGB.
pub struct RgbXform {
    lin: [Vec<f32>; 3],
    m: [f32; 9],
    enc: Vec<u8>,
}

impl RgbXform {
    #[inline]
    pub fn convert(&self, r: u8, g: u8, b: u8) -> [u8; 3] {
        let (lr, lg, lb) = (self.lin[0][r as usize], self.lin[1][g as usize], self.lin[2][b as usize]);
        let m = &self.m;
        let o = [m[0] * lr + m[1] * lg + m[2] * lb, m[3] * lr + m[4] * lg + m[5] * lb, m[6] * lr + m[7] * lg + m[8] * lb];
        let n = (self.enc.len() - 1) as f32;
        let e = |v: f32| self.enc[(v.clamp(0.0, 1.0) * n + 0.5) as usize];
        [e(o[0]), e(o[1]), e(o[2])]
    }
}

fn parse_trc(t: &[u8]) -> Option<Vec<f32>> {
    let mut out = Vec::with_capacity(256);
    match t.get(0..4)? {
        b"curv" => {
            let n = be32(t, 8) as usize;
            for i in 0..256 {
                let x = i as f32 / 255.0;
                let v = if n == 0 {
                    x
                } else if n == 1 {
                    x.powf(be16(t, 12) as f32 / 256.0)
                } else {
                    let p = x * (n - 1) as f32;
                    let i0 = (p as usize).min(n - 2);
                    let f = p - i0 as f32;
                    let a = be16(t, 12 + i0 * 2) as f32 / 65535.0;
                    let b = be16(t, 14 + i0 * 2) as f32 / 65535.0;
                    a + (b - a) * f
                };
                out.push(v);
            }
        }
        b"para" => {
            let ft = be16(t, 8);
            let p = |i: usize| s15f16(t, 12 + i * 4);
            let g = p(0);
            for i in 0..256 {
                let x = i as f32 / 255.0;
                let v = match ft {
                    0 => x.powf(g),
                    1 => {
                        let (a, b) = (p(1), p(2));
                        if x >= -b / a { (a * x + b).max(0.0).powf(g) } else { 0.0 }
                    }
                    2 => {
                        let (a, b, c) = (p(1), p(2), p(3));
                        if x >= -b / a { (a * x + b).max(0.0).powf(g) + c } else { c }
                    }
                    3 => {
                        let (a, b, c, d) = (p(1), p(2), p(3), p(4));
                        if x >= d { (a * x + b).max(0.0).powf(g) } else { c * x }
                    }
                    _ => {
                        let (a, b, c, d, e, f) = (p(1), p(2), p(3), p(4), p(5), p(6));
                        if x >= d { (a * x + b).max(0.0).powf(g) + e } else { c * x + f }
                    }
                };
                out.push(v);
            }
        }
        _ => return None,
    }
    Some(out)
}

pub enum IccProfile {
    Gray,
    /// RGB; `None` when the profile is (close to) sRGB.
    Rgb(Option<Arc<RgbXform>>),
    Cmyk(Arc<CmykLut>),
}

pub fn parse_icc(d: &[u8]) -> Option<IccProfile> {
    if d.len() < 132 {
        return None;
    }
    let space = &d[16..20];
    let pcs_lab = &d[20..24] == b"Lab ";
    match space {
        b"GRAY" => Some(IccProfile::Gray),
        b"RGB " => {
            let (Some(rx), Some(gx), Some(bx)) = (icc_tag(d, b"rXYZ"), icc_tag(d, b"gXYZ"), icc_tag(d, b"bXYZ")) else {
                return Some(IccProfile::Rgb(None));
            };
            let (Some(rt), Some(gt), Some(bt)) = (icc_tag(d, b"rTRC").and_then(parse_trc), icc_tag(d, b"gTRC").and_then(parse_trc), icc_tag(d, b"bTRC").and_then(parse_trc)) else {
                return Some(IccProfile::Rgb(None));
            };
            let col = |t: &[u8]| [s15f16(t, 8), s15f16(t, 12), s15f16(t, 16)];
            let (r, g, b) = (col(rx), col(gx), col(bx));
            // linear src RGB -> XYZ D50 -> linear sRGB
            let mut m = [0f32; 9];
            for (i, c) in [r, g, b].iter().enumerate() {
                let o = xyz_d50_to_linear_srgb(c[0], c[1], c[2]);
                m[i] = o[0];
                m[3 + i] = o[1];
                m[6 + i] = o[2];
            }
            // Is it effectively sRGB?
            let ident = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
            let mat_ok = m.iter().zip(ident.iter()).all(|(a, b): (&f32, &f32)| (a - b).abs() < 0.02);
            let srgb_lin = |x: f32| if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) };
            let trc_ok = [&rt, &gt, &bt].iter().all(|t| [32usize, 96, 160, 224].iter().all(|&i| (t[i] - srgb_lin(i as f32 / 255.0)).abs() < 0.012));
            if mat_ok && trc_ok {
                return Some(IccProfile::Rgb(None));
            }
            let enc: Vec<u8> = (0..=4095).map(|i| (srgb_encode(i as f32 / 4095.0) * 255.0 + 0.5) as u8).collect();
            Some(IccProfile::Rgb(Some(Arc::new(RgbXform { lin: [rt, gt, bt], m, enc }))))
        }
        b"CMYK" => {
            // Relative colorimetric table first, then perceptual.
            let lut = icc_tag(d, b"A2B1").and_then(IccLut::parse).or_else(|| icc_tag(d, b"A2B0").and_then(IccLut::parse))?;
            if lut.n_in != 4 || lut.n_out < 3 {
                return None;
            }
            // Black point compensation: map the darkest printable colour to black.
            let bp = lut.to_xyz(&[1.0, 1.0, 1.0, 1.0], pcs_lab);
            let ybp = (bp[1] / D50[1]).clamp(0.0, 0.18);
            let scale = 1.0 / (1.0 - ybp);
            Some(IccProfile::Cmyk(Arc::new(CmykLut::from_fn(|c, m, y, k| {
                let xyz = lut.to_xyz(&[c, m, y, k], pcs_lab);
                xyz_to_rgb8([(xyz[0] - ybp * D50[0]) * scale, (xyz[1] - ybp * D50[1]) * scale, (xyz[2] - ybp * D50[2]) * scale])
            }))))
        }
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------
// Colour spaces
// ------------------------------------------------------------------------------------------

pub enum ColorSpace {
    Gray,
    Rgb(Option<Arc<RgbXform>>),
    Cmyk(Arc<CmykLut>),
    Lab { white: [f32; 3], range: [f32; 4] },
    Indexed { hival: usize, rgb: Vec<[u8; 3]> },
    /// Separation / DeviceN through a tint transform into an alternate space.
    Tint { n: usize, alt: Arc<ColorSpace>, func: Arc<Function>, lut: Option<Vec<[u8; 3]>>, none: bool },
    Pattern(Option<Arc<ColorSpace>>),
}

pub type CsCache = Mutex<HashMap<u32, Arc<ColorSpace>>>;

impl ColorSpace {
    pub fn ncomp(&self) -> usize {
        match self {
            ColorSpace::Gray | ColorSpace::Indexed { .. } => 1,
            ColorSpace::Rgb(_) | ColorSpace::Lab { .. } => 3,
            ColorSpace::Cmyk(_) => 4,
            ColorSpace::Tint { n, .. } => *n,
            ColorSpace::Pattern(b) => b.as_ref().map(|b| b.ncomp()).unwrap_or(0),
        }
    }

    pub fn initial_color(&self) -> Vec<f32> {
        match self {
            ColorSpace::Cmyk(_) => vec![0.0, 0.0, 0.0, 1.0],
            ColorSpace::Tint { n, .. } => vec![1.0; *n],
            ColorSpace::Lab { range, .. } => vec![0.0, range[0].max(0.0).min(range[1]), range[2].max(0.0).min(range[3])],
            other => vec![0.0; other.ncomp()],
        }
    }

    /// Default /Decode array for images in this space.
    pub fn default_decode(&self, bpc: u32) -> Vec<[f32; 2]> {
        match self {
            ColorSpace::Indexed { .. } => vec![[0.0, ((1u32 << bpc) - 1) as f32]],
            ColorSpace::Lab { range, .. } => vec![[0.0, 100.0], [range[0], range[1]], [range[2], range[3]]],
            other => vec![[0.0, 1.0]; other.ncomp()],
        }
    }

    pub fn to_rgb(&self, c: &[f32]) -> [u8; 3] {
        let g = |i: usize| c.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        let b8 = |v: f32| (v * 255.0 + 0.5) as u8;
        match self {
            ColorSpace::Gray => {
                let v = b8(g(0));
                [v, v, v]
            }
            ColorSpace::Rgb(x) => match x {
                Some(x) => x.convert(b8(g(0)), b8(g(1)), b8(g(2))),
                None => [b8(g(0)), b8(g(1)), b8(g(2))],
            },
            ColorSpace::Cmyk(lut) => lut.convert(b8(g(0)), b8(g(1)), b8(g(2)), b8(g(3))),
            ColorSpace::Lab { white, range } => {
                let l = c.first().copied().unwrap_or(0.0).clamp(0.0, 100.0);
                let a = c.get(1).copied().unwrap_or(0.0).clamp(range[0], range[1]);
                let b = c.get(2).copied().unwrap_or(0.0).clamp(range[2], range[3]);
                xyz_to_rgb8(lab_to_xyz(l, a, b, *white))
            }
            ColorSpace::Indexed { rgb, hival, .. } => {
                let i = (c.first().copied().unwrap_or(0.0).max(0.0) as usize).min(*hival);
                rgb.get(i).copied().unwrap_or([0, 0, 0])
            }
            ColorSpace::Tint { alt, func, lut, n, none } => {
                if *none {
                    return [255, 255, 255];
                }
                if let (Some(l), 1) = (lut, *n) {
                    return l[(g(0) * 255.0 + 0.5) as usize];
                }
                let mut out = Vec::with_capacity(4);
                let inp: Vec<f32> = (0..*n).map(g).collect();
                func.eval(&inp, &mut out);
                alt.to_rgb(&out)
            }
            ColorSpace::Pattern(_) => [128, 128, 128],
        }
    }

    /// Converts 8-bit samples (ncomp per pixel, /Decode already applied) to RGBA (alpha = 255).
    pub fn convert_row(&self, src: &[u8], dst: &mut [u8]) {
        match self {
            ColorSpace::Gray => {
                for (s, d) in src.iter().zip(dst.chunks_exact_mut(4)) {
                    d[0] = *s;
                    d[1] = *s;
                    d[2] = *s;
                    d[3] = 255;
                }
            }
            ColorSpace::Rgb(None) => {
                for (s, d) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
            ColorSpace::Rgb(Some(x)) => {
                for (s, d) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                    let c = x.convert(s[0], s[1], s[2]);
                    d[..3].copy_from_slice(&c);
                    d[3] = 255;
                }
            }
            ColorSpace::Cmyk(lut) => {
                let mut last_in = [0u8, 0, 0, 0];
                let mut last_out = lut.convert(0, 0, 0, 0);
                for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                    if s != last_in {
                        last_in.copy_from_slice(s);
                        last_out = lut.convert(s[0], s[1], s[2], s[3]);
                    }
                    d[..3].copy_from_slice(&last_out);
                    d[3] = 255;
                }
            }
            ColorSpace::Indexed { rgb, .. } => {
                for (s, d) in src.iter().zip(dst.chunks_exact_mut(4)) {
                    let c = rgb.get(*s as usize).copied().unwrap_or([0, 0, 0]);
                    d[..3].copy_from_slice(&c);
                    d[3] = 255;
                }
            }
            ColorSpace::Tint { n: 1, lut: Some(l), .. } => {
                for (s, d) in src.iter().zip(dst.chunks_exact_mut(4)) {
                    d[..3].copy_from_slice(&l[*s as usize]);
                    d[3] = 255;
                }
            }
            ColorSpace::Lab { range, .. } => {
                for (s, d) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                    let c = [s[0] as f32 / 255.0 * 100.0, range[0] + s[1] as f32 / 255.0 * (range[1] - range[0]), range[2] + s[2] as f32 / 255.0 * (range[3] - range[2])];
                    d[..3].copy_from_slice(&self.to_rgb(&c));
                    d[3] = 255;
                }
            }
            other => {
                let n = other.ncomp().max(1);
                let mut c = vec![0f32; n];
                let mut last: Vec<u8> = Vec::new();
                let mut last_out = [0u8; 3];
                for (s, d) in src.chunks_exact(n).zip(dst.chunks_exact_mut(4)) {
                    if s != &last[..] {
                        for (v, b) in c.iter_mut().zip(s) {
                            *v = *b as f32 / 255.0;
                        }
                        last_out = other.to_rgb(&c);
                        last.clear();
                        last.extend_from_slice(s);
                    }
                    d[..3].copy_from_slice(&last_out);
                    d[3] = 255;
                }
            }
        }
    }

    pub fn device(name: &str) -> Option<Arc<ColorSpace>> {
        Some(Arc::new(match name {
            "DeviceGray" | "G" | "CalGray" => ColorSpace::Gray,
            "DeviceRGB" | "RGB" | "CalRGB" => ColorSpace::Rgb(None),
            "DeviceCMYK" | "CMYK" => ColorSpace::Cmyk(default_cmyk()),
            "Pattern" => ColorSpace::Pattern(None),
            _ => return None,
        }))
    }

    /// Parses a colour space object. `res` is the /ColorSpace resource dictionary for named lookups.
    pub fn parse(doc: &Document, obj: &Obj, res: Option<&Dict>, cache: &CsCache, depth: u32) -> Arc<ColorSpace> {
        let fallback = || Arc::new(ColorSpace::Gray);
        if depth > 8 {
            return fallback();
        }
        let key = if let Obj::Ref(n, _) = obj { Some(*n) } else { None };
        if let Some(k) = key {
            if let Some(cs) = cache.lock().unwrap().get(&k) {
                return cs.clone();
            }
        }
        let o = doc.resolve(obj);
        let cs = match &o {
            Obj::Name(n) => match ColorSpace::device(n) {
                Some(cs) => cs,
                None => match res.and_then(|r| r.get(n)) {
                    Some(inner) if depth < 8 => ColorSpace::parse(doc, inner, None, cache, depth + 1),
                    _ => fallback(),
                },
            },
            Obj::Array(a) if !a.is_empty() => {
                let kind = doc.resolve(&a[0]);
                let kind = kind.as_name().unwrap_or("");
                match kind {
                    "ICCBased" => Self::parse_icc_based(doc, a.get(1), res, cache, depth),
                    "Indexed" | "I" => {
                        let base = a.get(1).map(|b| ColorSpace::parse(doc, b, res, cache, depth + 1)).unwrap_or_else(fallback);
                        let hival = a.get(2).map(|h| doc.resolve(h)).and_then(|h| h.as_int()).unwrap_or(255).clamp(0, 255) as usize;
                        let table: Vec<u8> = match a.get(3).map(|t| doc.resolve(t)) {
                            Some(Obj::Str(s)) => s.to_vec(),
                            Some(Obj::Stream(s)) => doc.stream_bytes(&s),
                            _ => Vec::new(),
                        };
                        let n = base.ncomp().max(1);
                        let dec = base.default_decode(8);
                        let mut rgb = Vec::with_capacity(hival + 1);
                        let mut comps = vec![0f32; n];
                        for i in 0..=hival {
                            for (c, v) in comps.iter_mut().enumerate() {
                                let b = table.get(i * n + c).copied().unwrap_or(0) as f32 / 255.0;
                                let d = dec.get(c).copied().unwrap_or([0.0, 1.0]);
                                *v = d[0] + b * (d[1] - d[0]);
                            }
                            rgb.push(base.to_rgb(&comps));
                        }
                        Arc::new(ColorSpace::Indexed { hival, rgb })
                    }
                    "Separation" | "DeviceN" => {
                        let (n, none) = if kind == "Separation" {
                            (1, doc.resolve(&a.get(1).cloned().unwrap_or(Obj::Null)).as_name() == Some("None"))
                        } else {
                            let names = doc.resolve(&a.get(1).cloned().unwrap_or(Obj::Null));
                            let names = names.as_array().map(|n| n.to_vec()).unwrap_or_default();
                            let all_none = !names.is_empty() && names.iter().all(|x| doc.resolve(x).as_name() == Some("None"));
                            (names.len().max(1), all_none)
                        };
                        let alt = a.get(2).map(|b| ColorSpace::parse(doc, b, res, cache, depth + 1)).unwrap_or_else(fallback);
                        match a.get(3).and_then(|f| Function::parse(doc, f)) {
                            Some(func) => {
                                let func = Arc::new(func);
                                let lut = if n == 1 {
                                    let mut out = Vec::with_capacity(4);
                                    Some(
                                        (0..256)
                                            .map(|i| {
                                                func.eval(&[i as f32 / 255.0], &mut out);
                                                alt.to_rgb(&out)
                                            })
                                            .collect(),
                                    )
                                } else {
                                    None
                                };
                                Arc::new(ColorSpace::Tint { n, alt, func, lut, none })
                            }
                            None => alt,
                        }
                    }
                    "Lab" => {
                        let d = a.get(1).map(|d| doc.resolve(d));
                        let d = d.as_ref().and_then(|d| d.as_dict());
                        let wp = d.and_then(|d| doc.get_nums(d, "WhitePoint")).unwrap_or_else(|| vec![0.9642, 1.0, 0.8249]);
                        let r = d.and_then(|d| doc.get_nums(d, "Range")).unwrap_or_else(|| vec![-100.0, 100.0, -100.0, 100.0]);
                        let g = |v: &Vec<f64>, i: usize, def: f32| v.get(i).map(|x| *x as f32).unwrap_or(def);
                        Arc::new(ColorSpace::Lab { white: [g(&wp, 0, 0.9642), g(&wp, 1, 1.0), g(&wp, 2, 0.8249)], range: [g(&r, 0, -100.0), g(&r, 1, 100.0), g(&r, 2, -100.0), g(&r, 3, 100.0)] })
                    }
                    "CalGray" | "DeviceGray" | "G" => Arc::new(ColorSpace::Gray),
                    "CalRGB" | "DeviceRGB" | "RGB" => Arc::new(ColorSpace::Rgb(None)),
                    "DeviceCMYK" | "CMYK" => Arc::new(ColorSpace::Cmyk(default_cmyk())),
                    "Pattern" => Arc::new(ColorSpace::Pattern(a.get(1).map(|b| ColorSpace::parse(doc, b, res, cache, depth + 1)))),
                    _ => fallback(),
                }
            }
            _ => fallback(),
        };
        if let Some(k) = key {
            cache.lock().unwrap().insert(k, cs.clone());
        }
        cs
    }

    fn parse_icc_based(doc: &Document, stream: Option<&Obj>, res: Option<&Dict>, cache: &CsCache, depth: u32) -> Arc<ColorSpace> {
        let key = match stream {
            Some(Obj::Ref(n, _)) => Some(*n | 0x8000_0000),
            _ => None,
        };
        if let Some(k) = key {
            if let Some(cs) = cache.lock().unwrap().get(&k) {
                return cs.clone();
            }
        }
        let s = stream.map(|s| doc.resolve(s));
        let Some(Obj::Stream(s)) = s else { return Arc::new(ColorSpace::Gray) };
        let n = doc.get_int(&s.dict, "N").unwrap_or(3);
        let bytes = doc.stream_bytes(&s);
        let parsed = parse_icc(&bytes);
        let cs = match (n, parsed) {
            (1, _) => Arc::new(ColorSpace::Gray),
            (3, Some(IccProfile::Rgb(x))) => Arc::new(ColorSpace::Rgb(x)),
            (4, Some(IccProfile::Cmyk(l))) => Arc::new(ColorSpace::Cmyk(l)),
            _ => {
                // Unusable profile: fall back to /Alternate or the device space with N components.
                match s.dict.get("Alternate") {
                    Some(alt) if depth < 8 => {
                        let a = ColorSpace::parse(doc, alt, res, cache, depth + 1);
                        if a.ncomp() as i64 == n { a } else { Self::by_n(n) }
                    }
                    _ => Self::by_n(n),
                }
            }
        };
        if let Some(k) = key {
            cache.lock().unwrap().insert(k, cs.clone());
        }
        cs
    }

    fn by_n(n: i64) -> Arc<ColorSpace> {
        Arc::new(match n {
            1 => ColorSpace::Gray,
            4 => ColorSpace::Cmyk(default_cmyk()),
            _ => ColorSpace::Rgb(None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_cmyk_extremes() {
        let lut = default_cmyk();
        assert_eq!(lut.convert(0, 0, 0, 0), [255, 255, 255]);
        let k = lut.convert(0, 0, 0, 255);
        assert!(k[0] < 60 && k[1] < 60 && k[2] < 60, "{k:?}");
        let c = lut.convert(255, 0, 0, 0);
        assert!(c[0] < 40 && c[2] > 200, "{c:?}");
        // Interpolation between grid points stays monotone for K.
        let g1 = lut.convert(0, 0, 0, 100);
        let g2 = lut.convert(0, 0, 0, 101);
        assert!(g2[0] <= g1[0]);
    }

    #[test]
    fn lab_white_and_gray() {
        let cs = ColorSpace::Lab { white: D50, range: [-128.0, 127.0, -128.0, 127.0] };
        assert_eq!(cs.to_rgb(&[100.0, 0.0, 0.0]), [255, 255, 255]);
        let mid = cs.to_rgb(&[50.0, 0.0, 0.0]);
        assert!((mid[0] as i32 - 119).abs() <= 2 && (mid[0] as i32 - mid[2] as i32).abs() <= 2, "{mid:?}");
    }
}

#[cfg(test)]
mod perf_probe {
    use super::*;

    #[test]
    #[ignore]
    fn cmyk_convert_speed() {
        let n = 4_000_000usize;
        let mut src = vec![0u8; n * 4];
        let mut x = 12345u32;
        for (i, v) in src.iter_mut().enumerate() {
            // smooth-ish data: slowly varying with noise, like a photo
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = (((i / 4) / 37) as u32 * 3 + (x >> 28)) as u8;
        }
        let mut dst = vec![0u8; n * 4];
        let cs = ColorSpace::Cmyk(default_cmyk());
        let t = std::time::Instant::now();
        cs.convert_row(&src, &mut dst);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        eprintln!("cmyk convert: {ms:.1} ms for 4 MP = {:.0} MP/s", 4.0 / (ms / 1000.0));
    }
}
