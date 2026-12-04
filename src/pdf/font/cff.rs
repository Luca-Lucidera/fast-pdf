//! Compact Font Format (CFF / Type1C / CIDFontType0C) parser and Type 2 charstring interpreter.

use super::encoding::{standard_encoding_sid, STD_STRINGS};
use crate::pdf::geom::Path;

#[derive(Clone, Copy, Default, Debug)]
struct Index {
    count: usize,
    off_size: usize,
    /// Offset of the offset array.
    offsets: usize,
    /// Offset of the data area minus 1 (CFF offsets are 1-based).
    data: usize,
    end: usize,
}

fn be(d: &[u8], o: usize, n: usize) -> usize {
    let mut v = 0usize;
    for i in 0..n {
        v = (v << 8) | d.get(o + i).copied().unwrap_or(0) as usize;
    }
    v
}

impl Index {
    fn parse(d: &[u8], o: usize) -> Option<Index> {
        let count = be(d, o, 2);
        if count == 0 {
            return Some(Index { count: 0, off_size: 1, offsets: o + 2, data: o + 1, end: o + 2 });
        }
        let off_size = *d.get(o + 2)? as usize;
        if !(1..=4).contains(&off_size) {
            return None;
        }
        let offsets = o + 3;
        let data = offsets + (count + 1) * off_size - 1;
        let last = be(d, offsets + count * off_size, off_size);
        let end = data + last;
        if end > d.len() {
            return None;
        }
        Some(Index { count, off_size, offsets, data, end })
    }
    fn get<'a>(&self, d: &'a [u8], i: usize) -> Option<&'a [u8]> {
        if i >= self.count {
            return None;
        }
        let a = be(d, self.offsets + i * self.off_size, self.off_size);
        let b = be(d, self.offsets + (i + 1) * self.off_size, self.off_size);
        if b < a {
            return None;
        }
        d.get(self.data + a..self.data + b)
    }
}

/// Parses a DICT into (operator, operands) pairs. Two-byte operators are 0x0C00 | b1.
fn parse_dict(d: &[u8]) -> Vec<(u16, Vec<f64>)> {
    let mut out = Vec::new();
    let mut ops: Vec<f64> = Vec::new();
    let mut i = 0;
    while i < d.len() {
        let b0 = d[i];
        i += 1;
        match b0 {
            0..=21 => {
                let op = if b0 == 12 {
                    let b1 = d.get(i).copied().unwrap_or(0);
                    i += 1;
                    0x0C00 | b1 as u16
                } else {
                    b0 as u16
                };
                out.push((op, std::mem::take(&mut ops)));
            }
            28 => {
                ops.push(be(d, i, 2) as u16 as i16 as f64);
                i += 2;
            }
            29 => {
                ops.push(be(d, i, 4) as u32 as i32 as f64);
                i += 4;
            }
            30 => {
                let mut s = String::new();
                'outer: while i < d.len() {
                    let b = d[i];
                    i += 1;
                    for nib in [b >> 4, b & 15] {
                        match nib {
                            0..=9 => s.push((b'0' + nib) as char),
                            10 => s.push('.'),
                            11 => s.push('E'),
                            12 => s.push_str("E-"),
                            14 => s.push('-'),
                            15 => break 'outer,
                            _ => {}
                        }
                    }
                }
                ops.push(s.parse().unwrap_or(0.0));
            }
            32..=246 => ops.push(b0 as f64 - 139.0),
            247..=250 => {
                ops.push((b0 as f64 - 247.0) * 256.0 + d.get(i).copied().unwrap_or(0) as f64 + 108.0);
                i += 1;
            }
            251..=254 => {
                ops.push(-(b0 as f64 - 251.0) * 256.0 - d.get(i).copied().unwrap_or(0) as f64 - 108.0);
                i += 1;
            }
            _ => {}
        }
    }
    out
}

#[derive(Default, Clone)]
struct Private {
    subrs: Option<Index>,
    default_width: f32,
    nominal_width: f32,
}

pub struct Cff {
    data: Vec<u8>,
    charstrings: Index,
    gsubrs: Index,
    strings: Index,
    privs: Vec<Private>,
    fdselect: Vec<u8>,
    /// gid -> SID (name-keyed) or CID (CID-keyed)
    charset: Vec<u16>,
    encoding: [u16; 256],
    pub is_cid: bool,
    pub font_matrix: [f32; 6],
    pub num_glyphs: usize,
}

fn dict_get(d: &[(u16, Vec<f64>)], op: u16) -> Option<&Vec<f64>> {
    d.iter().find(|(o, _)| *o == op).map(|(_, v)| v)
}

fn parse_private(d: &[u8], size: usize, off: usize) -> Private {
    let mut p = Private::default();
    let Some(bytes) = d.get(off..off + size) else { return p };
    let dict = parse_dict(bytes);
    if let Some(v) = dict_get(&dict, 20).and_then(|v| v.first()) {
        p.default_width = *v as f32;
    }
    if let Some(v) = dict_get(&dict, 21).and_then(|v| v.first()) {
        p.nominal_width = *v as f32;
    }
    if let Some(v) = dict_get(&dict, 19).and_then(|v| v.first()) {
        p.subrs = Index::parse(d, off + *v as usize);
    }
    p
}

impl Cff {
    pub fn parse(data: Vec<u8>) -> Option<Cff> {
        let d = &data[..];
        let hdr = *d.get(2)? as usize;
        let names = Index::parse(d, hdr)?;
        let tops = Index::parse(d, names.end)?;
        let strings = Index::parse(d, tops.end)?;
        let gsubrs = Index::parse(d, strings.end)?;
        let top = parse_dict(tops.get(d, 0)?);
        let cs_off = dict_get(&top, 17)?.first().copied()? as usize;
        let charstrings = Index::parse(d, cs_off)?;
        let num_glyphs = charstrings.count;
        let is_cid = dict_get(&top, 0x0C1E).is_some();
        let mut font_matrix = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0];
        if let Some(m) = dict_get(&top, 0x0C07) {
            if m.len() == 6 {
                for i in 0..6 {
                    font_matrix[i] = m[i] as f32;
                }
            }
        }
        let mut privs = Vec::new();
        let mut fdselect = Vec::new();
        if is_cid {
            if let Some(fa) = dict_get(&top, 0x0C24).and_then(|v| v.first()) {
                if let Some(fdarray) = Index::parse(d, *fa as usize) {
                    for i in 0..fdarray.count {
                        let fd = parse_dict(fdarray.get(d, i).unwrap_or(&[]));
                        let p = match dict_get(&fd, 18) {
                            Some(v) if v.len() == 2 => parse_private(d, v[0] as usize, v[1] as usize),
                            _ => Private::default(),
                        };
                        privs.push(p);
                        // A FontMatrix in the FD (when the top dict has none) is common for CID fonts.
                        if dict_get(&top, 0x0C07).is_none() && i == 0 {
                            if let Some(m) = dict_get(&fd, 0x0C07) {
                                if m.len() == 6 {
                                    for k in 0..6 {
                                        font_matrix[k] = m[k] as f32;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(fs) = dict_get(&top, 0x0C25).and_then(|v| v.first()) {
                let o = *fs as usize;
                fdselect = vec![0u8; num_glyphs];
                match d.get(o).copied() {
                    Some(0) => {
                        for (g, v) in fdselect.iter_mut().enumerate() {
                            *v = d.get(o + 1 + g).copied().unwrap_or(0);
                        }
                    }
                    Some(3) => {
                        let n = be(d, o + 1, 2);
                        for r in 0..n {
                            let first = be(d, o + 3 + r * 3, 2);
                            let fd = d.get(o + 5 + r * 3).copied().unwrap_or(0);
                            let next = be(d, o + 6 + r * 3, 2);
                            for g in first..next.min(num_glyphs) {
                                fdselect[g] = fd;
                            }
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let p = match dict_get(&top, 18) {
                Some(v) if v.len() == 2 => parse_private(d, v[0] as usize, v[1] as usize),
                _ => Private::default(),
            };
            privs.push(p);
        }
        if privs.is_empty() {
            privs.push(Private::default());
        }
        // Charset
        let mut charset = vec![0u16; num_glyphs];
        let cso = dict_get(&top, 15).and_then(|v| v.first()).copied().unwrap_or(0.0) as usize;
        if cso <= 2 {
            for (g, v) in charset.iter_mut().enumerate() {
                *v = g as u16;
            }
        } else {
            let fmt = d.get(cso).copied().unwrap_or(0);
            let mut p = cso + 1;
            let mut g = 1;
            match fmt {
                0 => {
                    while g < num_glyphs {
                        charset[g] = be(d, p, 2) as u16;
                        p += 2;
                        g += 1;
                    }
                }
                1 | 2 => {
                    while g < num_glyphs && p + 2 < d.len() {
                        let first = be(d, p, 2);
                        let nleft = if fmt == 1 { be(d, p + 2, 1) } else { be(d, p + 2, 2) };
                        p += if fmt == 1 { 3 } else { 4 };
                        for k in 0..=nleft {
                            if g < num_glyphs {
                                charset[g] = (first + k) as u16;
                                g += 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        // Built-in encoding (code -> gid)
        let mut encoding = [0u16; 256];
        if !is_cid {
            let eo = dict_get(&top, 16).and_then(|v| v.first()).copied().unwrap_or(0.0) as usize;
            if eo <= 1 {
                for (code, e) in encoding.iter_mut().enumerate() {
                    let sid = standard_encoding_sid(code);
                    if sid != 0 {
                        if let Some(g) = charset.iter().position(|s| *s == sid) {
                            *e = g as u16;
                        }
                    }
                }
            } else {
                let fmt = d.get(eo).copied().unwrap_or(0);
                let mut p = eo + 1;
                match fmt & 0x7F {
                    0 => {
                        let n = be(d, p, 1);
                        p += 1;
                        for i in 0..n {
                            let code = be(d, p + i, 1);
                            encoding[code] = (i + 1) as u16;
                        }
                        p += n;
                    }
                    1 => {
                        let n = be(d, p, 1);
                        p += 1;
                        let mut g = 1;
                        for i in 0..n {
                            let first = be(d, p + i * 2, 1);
                            let nleft = be(d, p + i * 2 + 1, 1);
                            for k in 0..=nleft {
                                if first + k < 256 {
                                    encoding[first + k] = g;
                                }
                                g += 1;
                            }
                        }
                        p += n * 2;
                    }
                    _ => {}
                }
                if fmt & 0x80 != 0 {
                    let n = be(d, p, 1);
                    p += 1;
                    for i in 0..n {
                        let code = be(d, p + i * 3, 1);
                        let sid = be(d, p + i * 3 + 1, 2) as u16;
                        if let Some(g) = charset.iter().position(|s| *s == sid) {
                            encoding[code] = g as u16;
                        }
                    }
                }
            }
        }
        Some(Cff { charstrings, gsubrs, strings, privs, fdselect, charset, encoding, is_cid, font_matrix, num_glyphs, data })
    }

    pub fn builtin_encoding(&self) -> &[u16; 256] {
        &self.encoding
    }

    fn sid_name(&self, sid: u16) -> Option<String> {
        let sid = sid as usize;
        if sid < STD_STRINGS.len() {
            return Some(STD_STRINGS[sid].to_string());
        }
        if sid < 391 {
            return None;
        }
        self.strings.get(&self.data, sid - 391).map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn glyph_name(&self, gid: u16) -> Option<String> {
        if self.is_cid {
            return None;
        }
        self.sid_name(*self.charset.get(gid as usize)?)
    }

    pub fn gid_for_name(&self, name: &str) -> Option<u16> {
        if self.is_cid {
            return None;
        }
        // Standard names first (cheap), then custom strings.
        let sid = match STD_STRINGS.iter().position(|s| *s == name) {
            Some(s) => Some(s as u16),
            None => (0..self.strings.count).find(|&i| self.strings.get(&self.data, i) == Some(name.as_bytes())).map(|i| (i + 391) as u16),
        }?;
        if sid == 0 {
            return Some(0);
        }
        self.charset.iter().position(|s| *s == sid).map(|g| g as u16)
    }

    pub fn gid_for_cid(&self, cid: u32) -> Option<u16> {
        if !self.is_cid {
            return if (cid as usize) < self.num_glyphs { Some(cid as u16) } else { None };
        }
        if cid == 0 {
            return Some(0);
        }
        self.charset.iter().position(|s| *s as u32 == cid).map(|g| g as u16)
    }

    /// Returns the outline (font units, y up) and the advance width from the charstring.
    pub fn glyph(&self, gid: u16) -> Option<(Path, f32)> {
        let cs = self.charstrings.get(&self.data, gid as usize)?;
        let fd = if self.is_cid { self.fdselect.get(gid as usize).copied().unwrap_or(0) as usize } else { 0 };
        let private = self.privs.get(fd).or_else(|| self.privs.first())?;
        let mut it = Interp { cff: self, private, stack: Vec::with_capacity(48), x: 0.0, y: 0.0, path: Path::new(), nstems: 0, width: None, width_done: false, open: false, done: false, steps: 0 };
        it.run(cs, 0);
        if it.open {
            it.path.close();
        }
        let w = it.width.map(|w| w + private.nominal_width).unwrap_or(private.default_width);
        Some((it.path, w))
    }
}

struct Interp<'a> {
    cff: &'a Cff,
    private: &'a Private,
    stack: Vec<f32>,
    x: f32,
    y: f32,
    path: Path,
    nstems: usize,
    width: Option<f32>,
    width_done: bool,
    open: bool,
    done: bool,
    steps: u32,
}

fn bias(count: usize) -> i32 {
    if count < 1240 {
        107
    } else if count < 33900 {
        1131
    } else {
        32768
    }
}

impl<'a> Interp<'a> {
    /// The optional advance width is the first operand of the first stack-clearing operator.
    fn width_check(&mut self, even: bool, min: usize) {
        if self.width_done {
            return;
        }
        self.width_done = true;
        let n = self.stack.len();
        let has = if even { n % 2 == 1 } else { n > min };
        if has {
            self.width = Some(self.stack.remove(0));
        }
    }

    fn mv(&mut self, dx: f32, dy: f32) {
        if self.open {
            self.path.close();
        }
        self.x += dx;
        self.y += dy;
        self.path.move_to(self.x, self.y);
        self.open = true;
    }
    fn line(&mut self, dx: f32, dy: f32) {
        self.x += dx;
        self.y += dy;
        self.path.line_to(self.x, self.y);
    }
    fn curve(&mut self, d: [f32; 6]) {
        let x1 = self.x + d[0];
        let y1 = self.y + d[1];
        let x2 = x1 + d[2];
        let y2 = y1 + d[3];
        self.x = x2 + d[4];
        self.y = y2 + d[5];
        self.path.cubic_to(x1, y1, x2, y2, self.x, self.y);
    }

    fn run(&mut self, code: &[u8], depth: u32) {
        if depth > 10 {
            return;
        }
        let mut i = 0;
        while i < code.len() && !self.done {
            self.steps += 1;
            if self.steps > 200_000 {
                self.done = true;
                return;
            }
            let b0 = code[i];
            i += 1;
            match b0 {
                28 => {
                    self.stack.push(be(code, i, 2) as u16 as i16 as f32);
                    i += 2;
                }
                32..=246 => self.stack.push(b0 as f32 - 139.0),
                247..=250 => {
                    self.stack.push((b0 as f32 - 247.0) * 256.0 + code.get(i).copied().unwrap_or(0) as f32 + 108.0);
                    i += 1;
                }
                251..=254 => {
                    self.stack.push(-(b0 as f32 - 251.0) * 256.0 - code.get(i).copied().unwrap_or(0) as f32 - 108.0);
                    i += 1;
                }
                255 => {
                    self.stack.push(be(code, i, 4) as u32 as i32 as f32 / 65536.0);
                    i += 4;
                }
                1 | 3 | 18 | 23 => {
                    self.width_check(true, 0);
                    self.nstems += self.stack.len() / 2;
                    self.stack.clear();
                }
                19 | 20 => {
                    self.width_check(true, 0);
                    self.nstems += self.stack.len() / 2;
                    self.stack.clear();
                    i += (self.nstems + 7) / 8;
                }
                21 => {
                    self.width_check(false, 2);
                    let n = self.stack.len();
                    if n >= 2 {
                        let (dx, dy) = (self.stack[n - 2], self.stack[n - 1]);
                        self.mv(dx, dy);
                    }
                    self.stack.clear();
                }
                22 => {
                    self.width_check(false, 1);
                    if let Some(&dx) = self.stack.last() {
                        self.mv(dx, 0.0);
                    }
                    self.stack.clear();
                }
                4 => {
                    self.width_check(false, 1);
                    if let Some(&dy) = self.stack.last() {
                        self.mv(0.0, dy);
                    }
                    self.stack.clear();
                }
                5 => {
                    let s = std::mem::take(&mut self.stack);
                    for c in s.chunks_exact(2) {
                        self.line(c[0], c[1]);
                    }
                }
                6 | 7 => {
                    let s = std::mem::take(&mut self.stack);
                    let mut horiz = b0 == 6;
                    for &v in &s {
                        if horiz {
                            self.line(v, 0.0);
                        } else {
                            self.line(0.0, v);
                        }
                        horiz = !horiz;
                    }
                }
                8 => {
                    let s = std::mem::take(&mut self.stack);
                    for c in s.chunks_exact(6) {
                        self.curve([c[0], c[1], c[2], c[3], c[4], c[5]]);
                    }
                }
                24 => {
                    let s = std::mem::take(&mut self.stack);
                    let n = s.len();
                    if n >= 2 {
                        let curves = (n - 2) / 6;
                        for c in s[..curves * 6].chunks_exact(6) {
                            self.curve([c[0], c[1], c[2], c[3], c[4], c[5]]);
                        }
                        self.line(s[n - 2], s[n - 1]);
                    }
                }
                25 => {
                    let s = std::mem::take(&mut self.stack);
                    let n = s.len();
                    if n >= 6 {
                        let lines = (n - 6) / 2;
                        for c in s[..lines * 2].chunks_exact(2) {
                            self.line(c[0], c[1]);
                        }
                        let c = &s[n - 6..];
                        self.curve([c[0], c[1], c[2], c[3], c[4], c[5]]);
                    }
                }
                26 => {
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    let mut dx1 = 0.0;
                    if s.len() % 4 == 1 {
                        dx1 = s[0];
                        k = 1;
                    }
                    while k + 4 <= s.len() {
                        self.curve([dx1, s[k], s[k + 1], s[k + 2], 0.0, s[k + 3]]);
                        dx1 = 0.0;
                        k += 4;
                    }
                }
                27 => {
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    let mut dy1 = 0.0;
                    if s.len() % 4 == 1 {
                        dy1 = s[0];
                        k = 1;
                    }
                    while k + 4 <= s.len() {
                        self.curve([s[k], dy1, s[k + 1], s[k + 2], s[k + 3], 0.0]);
                        dy1 = 0.0;
                        k += 4;
                    }
                }
                30 | 31 => {
                    let s = std::mem::take(&mut self.stack);
                    let mut horiz = b0 == 31;
                    let mut k = 0;
                    while k + 4 <= s.len() {
                        let last = s.len() - k == 5;
                        if horiz {
                            let d5 = if last { s[k + 4] } else { 0.0 };
                            self.curve([s[k], 0.0, s[k + 1], s[k + 2], d5, s[k + 3]]);
                        } else {
                            let d5 = if last { s[k + 4] } else { 0.0 };
                            self.curve([0.0, s[k], s[k + 1], s[k + 2], s[k + 3], d5]);
                        }
                        horiz = !horiz;
                        k += 4;
                    }
                }
                10 | 29 => {
                    let Some(n) = self.stack.pop() else { continue };
                    let idx = if b0 == 10 { self.private.subrs } else { Some(self.cff.gsubrs) };
                    if let Some(idx) = idx {
                        let k = n as i32 + bias(idx.count);
                        if k >= 0 {
                            if let Some(sub) = idx.get(&self.cff.data, k as usize) {
                                self.run(sub, depth + 1);
                            }
                        }
                    }
                }
                11 => return,
                14 => {
                    self.width_check(true, 0);
                    self.done = true;
                }
                12 => {
                    let b1 = code.get(i).copied().unwrap_or(0);
                    i += 1;
                    let s = &mut self.stack;
                    match b1 {
                        34 => {
                            // hflex
                            let v = std::mem::take(s);
                            if v.len() >= 7 {
                                self.curve([v[0], 0.0, v[1], v[2], v[3], 0.0]);
                                self.curve([v[4], 0.0, v[5], -v[2], v[6], 0.0]);
                            }
                        }
                        35 => {
                            let v = std::mem::take(s);
                            if v.len() >= 12 {
                                self.curve([v[0], v[1], v[2], v[3], v[4], v[5]]);
                                self.curve([v[6], v[7], v[8], v[9], v[10], v[11]]);
                            }
                        }
                        36 => {
                            let v = std::mem::take(s);
                            if v.len() >= 9 {
                                self.curve([v[0], v[1], v[2], v[3], v[4], 0.0]);
                                self.curve([v[5], 0.0, v[6], v[7], v[8], -(v[1] + v[3] + v[7])]);
                            }
                        }
                        37 => {
                            let v = std::mem::take(s);
                            if v.len() >= 11 {
                                let dx = v[0] + v[2] + v[4] + v[6] + v[8];
                                let dy = v[1] + v[3] + v[5] + v[7] + v[9];
                                self.curve([v[0], v[1], v[2], v[3], v[4], v[5]]);
                                if dx.abs() > dy.abs() {
                                    self.curve([v[6], v[7], v[8], v[9], v[10], -dy]);
                                } else {
                                    self.curve([v[6], v[7], v[8], v[9], -dx, v[10]]);
                                }
                            }
                        }
                        9 => {
                            if let Some(a) = s.last_mut() {
                                *a = a.abs();
                            }
                        }
                        10 | 11 | 12 | 24 => {
                            if s.len() >= 2 {
                                let b = s.pop().unwrap();
                                let a = s.pop().unwrap();
                                s.push(match b1 {
                                    10 => a + b,
                                    11 => a - b,
                                    12 => {
                                        if b != 0.0 {
                                            a / b
                                        } else {
                                            0.0
                                        }
                                    }
                                    _ => a * b,
                                });
                            }
                        }
                        14 => {
                            if let Some(a) = s.last_mut() {
                                *a = -*a;
                            }
                        }
                        18 => {
                            s.pop();
                        }
                        26 => {
                            if let Some(a) = s.last_mut() {
                                *a = a.max(0.0).sqrt();
                            }
                        }
                        27 => {
                            if let Some(&a) = s.last() {
                                s.push(a);
                            }
                        }
                        28 => {
                            let n = s.len();
                            if n >= 2 {
                                s.swap(n - 1, n - 2);
                            }
                        }
                        _ => s.clear(),
                    }
                }
                _ => self.stack.clear(),
            }
            if self.stack.len() > 96 {
                self.stack.clear();
            }
        }
    }
}
