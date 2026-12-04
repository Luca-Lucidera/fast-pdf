//! TrueType / OpenType (glyf) font parser: tables, cmaps, metrics and glyph outlines.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::pdf::geom::Path;

#[derive(Clone, Copy, Debug)]
struct CmapSub {
    platform: u16,
    encoding: u16,
    offset: usize,
    format: u16,
}

pub struct TrueType {
    data: Vec<u8>,
    tables: HashMap<[u8; 4], (usize, usize)>,
    pub units_per_em: u16,
    pub num_glyphs: u16,
    loca_long: bool,
    num_h_metrics: u16,
    cmaps: Vec<CmapSub>,
    names: OnceLock<HashMap<String, u16>>,
}

#[inline]
fn u16be(d: &[u8], o: usize) -> u16 {
    match d.get(o..o + 2) {
        Some(b) => u16::from_be_bytes([b[0], b[1]]),
        None => 0,
    }
}
#[inline]
fn i16be(d: &[u8], o: usize) -> i16 {
    u16be(d, o) as i16
}
#[inline]
fn u32be(d: &[u8], o: usize) -> u32 {
    match d.get(o..o + 4) {
        Some(b) => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

impl TrueType {
    pub fn parse(data: Vec<u8>) -> Option<TrueType> {
        let mut base = 0usize;
        if data.get(0..4)? == b"ttcf" {
            base = u32be(&data, 12) as usize;
        }
        let num_tables = u16be(&data, base + 4) as usize;
        let mut tables = HashMap::new();
        for i in 0..num_tables {
            let e = base + 12 + i * 16;
            let tag: [u8; 4] = data.get(e..e + 4)?.try_into().ok()?;
            let off = u32be(&data, e + 8) as usize;
            let len = u32be(&data, e + 12) as usize;
            if off <= data.len() {
                tables.insert(tag, (off, len.min(data.len() - off)));
            }
        }
        let head = tables.get(b"head").copied();
        let maxp = tables.get(b"maxp").copied();
        let units_per_em = head.map(|(o, _)| u16be(&data, o + 18)).filter(|u| *u > 0).unwrap_or(1000);
        let loca_long = head.map(|(o, _)| i16be(&data, o + 50) != 0).unwrap_or(false);
        let mut num_glyphs = maxp.map(|(o, _)| u16be(&data, o + 4)).unwrap_or(0);
        if num_glyphs == 0 {
            if let Some((_, len)) = tables.get(b"loca") {
                num_glyphs = (len / if loca_long { 4 } else { 2 }).saturating_sub(1).min(65535) as u16;
            }
        }
        let num_h_metrics = tables.get(b"hhea").map(|(o, _)| u16be(&data, o + 34)).unwrap_or(0);
        let mut cmaps = Vec::new();
        if let Some(&(o, len)) = tables.get(b"cmap") {
            let n = u16be(&data, o + 2) as usize;
            for i in 0..n.min(64) {
                let e = o + 4 + i * 8;
                let off = u32be(&data, e + 4) as usize;
                if off < len {
                    cmaps.push(CmapSub { platform: u16be(&data, e), encoding: u16be(&data, e + 2), offset: o + off, format: u16be(&data, o + off) });
                }
            }
        }
        Some(TrueType { data, tables, units_per_em, num_glyphs, loca_long, num_h_metrics, cmaps, names: OnceLock::new() })
    }

    pub fn table(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        self.tables.get(tag).map(|&(o, l)| &self.data[o..o + l])
    }

    pub fn has_glyf(&self) -> bool {
        self.tables.contains_key(b"glyf") && self.tables.contains_key(b"loca")
    }

    pub fn has_any_cmap(&self) -> bool {
        !self.cmaps.is_empty()
    }

    fn lookup_sub(&self, c: &CmapSub, code: u32) -> u16 {
        let d = &self.data;
        let o = c.offset;
        match c.format {
            0 => {
                if code < 256 {
                    d.get(o + 6 + code as usize).copied().unwrap_or(0) as u16
                } else {
                    0
                }
            }
            4 => {
                if code > 0xFFFF {
                    return 0;
                }
                let segx2 = u16be(d, o + 6) as usize;
                let end_o = o + 14;
                let start_o = end_o + segx2 + 2;
                let delta_o = start_o + segx2;
                let range_o = delta_o + segx2;
                // binary search over end codes
                let (mut lo, mut hi) = (0usize, segx2 / 2);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if (u16be(d, end_o + mid * 2) as u32) < code {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo >= segx2 / 2 {
                    return 0;
                }
                let start = u16be(d, start_o + lo * 2) as u32;
                if code < start {
                    return 0;
                }
                let delta = u16be(d, delta_o + lo * 2);
                let ro = u16be(d, range_o + lo * 2) as usize;
                if ro == 0 {
                    (code as u16).wrapping_add(delta)
                } else {
                    let g = u16be(d, range_o + lo * 2 + ro + (code - start) as usize * 2);
                    if g == 0 { 0 } else { g.wrapping_add(delta) }
                }
            }
            6 => {
                let first = u16be(d, o + 6) as u32;
                let count = u16be(d, o + 8) as u32;
                if code >= first && code < first + count {
                    u16be(d, o + 10 + (code - first) as usize * 2)
                } else {
                    0
                }
            }
            12 | 13 => {
                let n = u32be(d, o + 12) as usize;
                let (mut lo, mut hi) = (0usize, n);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let g = o + 16 + mid * 12;
                    if u32be(d, g + 4) < code {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo < n {
                    let g = o + 16 + lo * 12;
                    let start = u32be(d, g);
                    if code >= start {
                        let gid = u32be(d, g + 8);
                        return if c.format == 12 { (gid + (code - start)) as u16 } else { gid as u16 };
                    }
                }
                0
            }
            _ => 0,
        }
    }

    /// Looks a character code up in the given (platform, encoding) cmap; 0 when missing.
    pub fn lookup(&self, platform: u16, encoding: u16, code: u32) -> u16 {
        for c in &self.cmaps {
            if c.platform == platform && c.encoding == encoding {
                let g = self.lookup_sub(c, code);
                if g != 0 {
                    return g;
                }
            }
        }
        0
    }

    /// Unicode lookup across all Unicode-capable cmaps.
    pub fn lookup_unicode(&self, u: u32) -> u16 {
        for &(p, e) in &[(3u16, 10u16), (3, 1), (0, 4), (0, 3), (0, 6), (0, 1), (0, 0), (0, 2)] {
            let g = self.lookup(p, e, u);
            if g != 0 {
                return g;
            }
        }
        0
    }

    pub fn advance(&self, gid: u16) -> u16 {
        let Some(&(o, len)) = self.tables.get(b"hmtx") else { return self.units_per_em };
        if self.num_h_metrics == 0 {
            return self.units_per_em;
        }
        let i = (gid as usize).min(self.num_h_metrics as usize - 1);
        if i * 4 + 2 > len {
            return self.units_per_em;
        }
        u16be(&self.data, o + i * 4)
    }

    pub fn gid_by_name(&self, name: &str) -> Option<u16> {
        self.names
            .get_or_init(|| {
                let mut m = HashMap::new();
                let Some(post) = self.table(b"post") else { return m };
                if u32be(post, 0) != 0x0002_0000 {
                    return m;
                }
                let n = u16be(post, 32) as usize;
                let mut strings: Vec<&[u8]> = Vec::new();
                let mut p = 34 + n * 2;
                while p < post.len() {
                    let l = post[p] as usize;
                    if p + 1 + l > post.len() {
                        break;
                    }
                    strings.push(&post[p + 1..p + 1 + l]);
                    p += 1 + l;
                }
                for g in 0..n {
                    let idx = u16be(post, 34 + g * 2) as usize;
                    if idx >= 258 {
                        if let Some(s) = strings.get(idx - 258) {
                            m.entry(String::from_utf8_lossy(s).into_owned()).or_insert(g as u16);
                        }
                    } else if (3..=97).contains(&idx) {
                        // Standard Macintosh order: indices 3..=97 are ASCII 0x20..=0x7E.
                        if let Some(nm) = super::encoding::unicode_to_glyph_name((idx + 29) as u32) {
                            m.entry(nm.to_string()).or_insert(g as u16);
                        }
                    }
                }
                m
            })
            .get(name)
            .copied()
    }

    fn glyph_range(&self, gid: u16) -> Option<(usize, usize)> {
        let &(lo, ll) = self.tables.get(b"loca")?;
        let &(go, gl) = self.tables.get(b"glyf")?;
        let g = gid as usize;
        let (a, b) = if self.loca_long {
            if (g + 2) * 4 > ll {
                return None;
            }
            (u32be(&self.data, lo + g * 4) as usize, u32be(&self.data, lo + g * 4 + 4) as usize)
        } else {
            if (g + 2) * 2 > ll {
                return None;
            }
            (u16be(&self.data, lo + g * 2) as usize * 2, u16be(&self.data, lo + g * 2 + 2) as usize * 2)
        };
        if b <= a || b > gl {
            return None;
        }
        Some((go + a, go + b))
    }

    /// Glyph outline in font units (y up). `None` for empty glyphs.
    pub fn glyph_path(&self, gid: u16) -> Option<Path> {
        let mut path = Path::new();
        self.build_glyph(gid, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0], &mut path, 0);
        if path.is_empty() { None } else { Some(path) }
    }

    fn build_glyph(&self, gid: u16, m: &[f32; 6], path: &mut Path, depth: u32) {
        if depth > 8 {
            return;
        }
        let Some((start, end)) = self.glyph_range(gid) else { return };
        let d = &self.data[start..end];
        if d.len() < 10 {
            return;
        }
        let ncont = i16be(d, 0);
        if ncont >= 0 {
            self.simple_glyph(d, ncont as usize, m, path);
        } else {
            let mut p = 10;
            loop {
                if p + 4 > d.len() {
                    break;
                }
                let flags = u16be(d, p);
                let comp = u16be(d, p + 2);
                p += 4;
                let (dx, dy);
                if flags & 1 != 0 {
                    if flags & 2 != 0 {
                        dx = i16be(d, p) as f32;
                        dy = i16be(d, p + 2) as f32;
                    } else {
                        dx = 0.0;
                        dy = 0.0;
                    }
                    p += 4;
                } else {
                    if flags & 2 != 0 {
                        dx = d.get(p).copied().unwrap_or(0) as i8 as f32;
                        dy = d.get(p + 1).copied().unwrap_or(0) as i8 as f32;
                    } else {
                        dx = 0.0;
                        dy = 0.0;
                    }
                    p += 2;
                }
                let f2 = |o: usize| i16be(d, o) as f32 / 16384.0;
                let (mut a, mut b, mut c, mut dd) = (1.0, 0.0, 0.0, 1.0);
                if flags & 0x8 != 0 {
                    a = f2(p);
                    dd = a;
                    p += 2;
                } else if flags & 0x40 != 0 {
                    a = f2(p);
                    dd = f2(p + 2);
                    p += 4;
                } else if flags & 0x80 != 0 {
                    a = f2(p);
                    b = f2(p + 2);
                    c = f2(p + 4);
                    dd = f2(p + 6);
                    p += 8;
                }
                // component matrix then parent matrix
                let cm = [a * m[0] + b * m[2], a * m[1] + b * m[3], c * m[0] + dd * m[2], c * m[1] + dd * m[3], dx * m[0] + dy * m[2] + m[4], dx * m[1] + dy * m[3] + m[5]];
                self.build_glyph(comp, &cm, path, depth + 1);
                if flags & 0x20 == 0 {
                    break;
                }
            }
        }
    }

    fn simple_glyph(&self, d: &[u8], ncont: usize, m: &[f32; 6], path: &mut Path) {
        if ncont == 0 || 10 + ncont * 2 + 2 > d.len() {
            return;
        }
        let mut ends = Vec::with_capacity(ncont);
        for i in 0..ncont {
            ends.push(u16be(d, 10 + i * 2) as usize);
        }
        let npts = ends[ncont - 1] + 1;
        let ilen = u16be(d, 10 + ncont * 2) as usize;
        let mut p = 10 + ncont * 2 + 2 + ilen;
        let mut flags = Vec::with_capacity(npts);
        while flags.len() < npts {
            let Some(&f) = d.get(p) else { return };
            p += 1;
            flags.push(f);
            if f & 8 != 0 {
                let Some(&r) = d.get(p) else { return };
                p += 1;
                for _ in 0..r {
                    if flags.len() < npts {
                        flags.push(f);
                    }
                }
            }
        }
        let mut xs = Vec::with_capacity(npts);
        let mut v = 0i32;
        for &f in &flags {
            if f & 2 != 0 {
                let Some(&b) = d.get(p) else { return };
                p += 1;
                v += if f & 16 != 0 { b as i32 } else { -(b as i32) };
            } else if f & 16 == 0 {
                if p + 2 > d.len() {
                    return;
                }
                v += i16be(d, p) as i32;
                p += 2;
            }
            xs.push(v);
        }
        let mut ys = Vec::with_capacity(npts);
        v = 0;
        for &f in &flags {
            if f & 4 != 0 {
                let Some(&b) = d.get(p) else { return };
                p += 1;
                v += if f & 32 != 0 { b as i32 } else { -(b as i32) };
            } else if f & 32 == 0 {
                if p + 2 > d.len() {
                    return;
                }
                v += i16be(d, p) as i32;
                p += 2;
            }
            ys.push(v);
        }
        let pt = |i: usize| -> (f32, f32) {
            let (x, y) = (xs[i] as f32, ys[i] as f32);
            (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
        };
        let mut s = 0usize;
        for &e in &ends {
            if e < s || e >= npts {
                break;
            }
            let n = e - s + 1;
            if n >= 2 {
                let on = |i: usize| flags[s + i % n] & 1 != 0;
                let p_at = |i: usize| pt(s + i % n);
                // Find the starting point.
                let (start, first) = if on(0) {
                    (p_at(0), 1)
                } else if on(n - 1) {
                    (p_at(n - 1), 0)
                } else {
                    let (a, b) = (p_at(0), p_at(n - 1));
                    (((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5), 0)
                };
                let count = if on(0) { n - 1 } else if on(n - 1) { n - 1 } else { n };
                path.move_to(start.0, start.1);
                let mut prev_off: Option<(f32, f32)> = None;
                for k in 0..count {
                    let i = first + k;
                    let q = p_at(i);
                    if on(i) {
                        match prev_off.take() {
                            Some(c) => path.quad_to(c.0, c.1, q.0, q.1),
                            None => path.line_to(q.0, q.1),
                        }
                    } else {
                        if let Some(c) = prev_off {
                            let mid = ((c.0 + q.0) * 0.5, (c.1 + q.1) * 0.5);
                            path.quad_to(c.0, c.1, mid.0, mid.1);
                        }
                        prev_off = Some(q);
                    }
                }
                if let Some(c) = prev_off {
                    path.quad_to(c.0, c.1, start.0, start.1);
                }
                path.close();
            }
            s = e + 1;
        }
    }
}
