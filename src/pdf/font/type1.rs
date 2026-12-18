//! Adobe Type 1 (`FontFile` / PFB / PFA) font parser and Type 1 charstring interpreter.

use std::collections::HashMap;

use super::encoding::{standard_encoding_sid, STD_STRINGS};
use crate::pdf::geom::Path;

pub struct Type1 {
    pub font_matrix: [f32; 6],
    /// Indexed by gid (gid 0 is always `.notdef`).
    names: Vec<String>,
    /// Decrypted Type 1 charstrings, indexed by gid.
    charstrings: Vec<Vec<u8>>,
    /// Decrypted Type 1 subroutines, indexed by subr number.
    subrs: Vec<Vec<u8>>,
    /// Glyph name -> gid.
    name_to_gid: HashMap<String, u16>,
    /// Built-in font `/Encoding` (code 0..256 -> gid).
    encoding: [u16; 256],
}

fn decrypt(data: &[u8], mut r: u16, skip: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().saturating_sub(skip));
    for (i, &cipher) in data.iter().enumerate() {
        let plain = cipher ^ ((r >> 8) as u8);
        r = ((cipher as u32 + r as u32).wrapping_mul(52845).wrapping_add(22719)) as u16;
        if i >= skip {
            out.push(plain);
        }
    }
    out
}

fn is_ps_ws(b: u8) -> bool {
    matches!(b, 0 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_ps_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Checks if `data` starts with ASCII hex encoding (PFA eexec) rather than binary.
fn is_ascii_hex_eexec(data: &[u8]) -> bool {
    let mut checked = 0usize;
    for &b in data {
        if is_ps_ws(b) {
            continue;
        }
        if hex_val(b).is_none() {
            return false;
        }
        checked += 1;
        if checked >= 32 {
            return true;
        }
    }
    checked >= 8
}

fn decode_hex_eexec(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut hi: Option<u8> = None;
    for &b in data {
        if is_ps_ws(b) {
            continue;
        }
        let Some(v) = hex_val(b) else { break };
        match hi {
            None => hi = Some(v),
            Some(h) => {
                out.push((h << 4) | v);
                hi = None;
            }
        }
    }
    out
}

/// Splits a raw Type 1 stream (PFB, PFA, or PDF `/FontFile`) into `(ascii_header, binary_eexec)`.
fn split_sections(data: &[u8], length1: Option<usize>, length2: Option<usize>) -> Option<(Vec<u8>, Vec<u8>)> {
    // 1. PFB container: segments starting with 0x80 0x01 (ASCII), 0x80 0x02 (binary), 0x80 0x03 (EOF).
    if data.len() >= 6 && data[0] == 0x80 && (data[1] == 1 || data[1] == 2) {
        let mut ascii = Vec::new();
        let mut binary = Vec::new();
        let mut pos = 0;
        let mut seen_bin = false;
        while pos + 2 <= data.len() && data[pos] == 0x80 {
            let kind = data[pos + 1];
            if kind == 3 {
                break;
            }
            if pos + 6 > data.len() {
                break;
            }
            let len = u32::from_le_bytes([data[pos + 2], data[pos + 3], data[pos + 4], data[pos + 5]]) as usize;
            pos += 6;
            let end = (pos + len).min(data.len());
            match kind {
                1 if !seen_bin => ascii.extend_from_slice(&data[pos..end]),
                2 => {
                    seen_bin = true;
                    binary.extend_from_slice(&data[pos..end]);
                }
                _ => {}
            }
            pos = end;
        }
        if !binary.is_empty() {
            return Some((ascii, binary));
        }
    }

    // 2. PDF /FontFile or raw PFA: locate `eexec` boundary.
    let eexec_start = find_eexec_start(data, length1)?;
    let ascii = data[..eexec_start].to_vec();
    let rest = &data[eexec_start..];
    let slice = match length2 {
        Some(l2) if l2 > 0 && l2 <= rest.len() => &rest[..l2],
        _ => rest,
    };
    let binary = if is_ascii_hex_eexec(slice) {
        decode_hex_eexec(slice)
    } else {
        slice.to_vec()
    };
    Some((ascii, binary))
}

fn find_eexec_start(data: &[u8], length1: Option<usize>) -> Option<usize> {
    // If Length1 is valid and right after `eexec`, trust it directly.
    if let Some(l1) = length1 {
        if l1 >= 5 && l1 < data.len() {
            let win_start = l1.saturating_sub(32);
            if find_eexec_keyword(&data[win_start..l1]).is_some() {
                return Some(l1);
            }
        }
    }
    let pos = find_eexec_keyword(data)?;
    let mut p = pos + 5;
    if data.get(p) == Some(&b'\r') && data.get(p + 1) == Some(&b'\n') {
        p += 2;
    } else if data.get(p).copied().is_some_and(is_ps_ws) {
        p += 1;
    }
    (p < data.len()).then_some(p)
}

fn find_eexec_keyword(data: &[u8]) -> Option<usize> {
    if data.len() < 5 {
        return None;
    }
    let mut i = 0;
    while i + 5 <= data.len() {
        if &data[i..i + 5] == b"eexec" {
            let before_ok = i == 0 || is_ps_ws(data[i - 1]) || is_ps_delim(data[i - 1]);
            let after_ok = i + 5 == data.len() || is_ps_ws(data[i + 5]);
            if before_ok && after_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

#[derive(Debug, PartialEq)]
enum PsTok<'a> {
    Name(&'a [u8]),
    Word(&'a [u8]),
    Delim(u8),
}

struct PsScanner<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PsScanner<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_ps_ws(b) {
                self.pos += 1;
            } else if b == b'%' {
                while self.pos < self.data.len() && self.data[self.pos] != b'\n' && self.data[self.pos] != b'\r' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn next(&mut self) -> Option<PsTok<'a>> {
        self.skip_ws_and_comments();
        if self.pos >= self.data.len() {
            return None;
        }
        let b = self.data[self.pos];
        match b {
            b'/' => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < self.data.len() && !is_ps_ws(self.data[self.pos]) && !is_ps_delim(self.data[self.pos]) {
                    self.pos += 1;
                }
                Some(PsTok::Name(&self.data[start..self.pos]))
            }
            b'(' => {
                // Skip literal string with balanced parentheses.
                self.pos += 1;
                let mut depth = 1usize;
                while self.pos < self.data.len() && depth > 0 {
                    match self.data[self.pos] {
                        b'\\' => self.pos = (self.pos + 2).min(self.data.len()),
                        b'(' => {
                            depth += 1;
                            self.pos += 1;
                        }
                        b')' => {
                            depth -= 1;
                            self.pos += 1;
                        }
                        _ => self.pos += 1,
                    }
                }
                self.next()
            }
            b'[' | b']' | b'{' | b'}' | b'<' | b'>' | b')' => {
                self.pos += 1;
                Some(PsTok::Delim(b))
            }
            _ => {
                let start = self.pos;
                while self.pos < self.data.len() && !is_ps_ws(self.data[self.pos]) && !is_ps_delim(self.data[self.pos]) {
                    self.pos += 1;
                }
                Some(PsTok::Word(&self.data[start..self.pos]))
            }
        }
    }

    fn read_binary(&mut self, len: usize) -> Option<&'a [u8]> {
        // Exactly one whitespace byte separates RD / -| from the binary payload.
        if self.pos < self.data.len() && is_ps_ws(self.data[self.pos]) {
            self.pos += 1;
        }
        if self.pos + len > self.data.len() {
            return None;
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Some(slice)
    }
}

fn parse_i32(tok: PsTok<'_>) -> Option<i32> {
    match tok {
        PsTok::Word(w) => std::str::from_utf8(w).ok()?.parse().ok(),
        _ => None,
    }
}

fn parse_f32(tok: PsTok<'_>) -> Option<f32> {
    match tok {
        PsTok::Word(w) => std::str::from_utf8(w).ok()?.parse().ok(),
        _ => None,
    }
}

impl Type1 {
    /// Parses a Type 1 font program (`FontFile` stream, PFB, or PFA).
    pub fn parse(data: &[u8], length1: Option<usize>, length2: Option<usize>) -> Option<Type1> {
        let (ascii, eexec_bin) = split_sections(data, length1, length2)?;

        // 1. Parse cleartext header for /FontMatrix and /Encoding.
        let mut font_matrix = [0.001f32, 0.0, 0.0, 0.001, 0.0, 0.0];
        let mut use_standard_enc = true;
        let mut enc_names: Vec<Option<String>> = vec![None; 256];
        {
            let mut sc = PsScanner::new(&ascii);
            while let Some(tok) = sc.next() {
                match tok {
                    PsTok::Name(b"FontMatrix") => {
                        if matches!(sc.next(), Some(PsTok::Delim(b'[' | b'{'))) {
                            let mut nums = [0.0f32; 6];
                            let mut count = 0;
                            while let Some(t) = sc.next() {
                                if matches!(t, PsTok::Delim(b']' | b'}')) {
                                    break;
                                }
                                if count < 6 {
                                    if let Some(v) = parse_f32(t) {
                                        nums[count] = v;
                                        count += 1;
                                    }
                                }
                            }
                            if count == 6 {
                                font_matrix = nums;
                            }
                        }
                    }
                    PsTok::Name(b"Encoding") => {
                        if let Some(t) = sc.next() {
                            if t == PsTok::Word(b"StandardEncoding") {
                                use_standard_enc = true;
                            } else {
                                use_standard_enc = false;
                                // Scan `dup <code> /<name> put` entries until `def` or `readonly`.
                                while let Some(et) = sc.next() {
                                    match et {
                                        PsTok::Word(b"dup") => {
                                            let Some(code) = sc.next().and_then(parse_i32) else { continue };
                                            let Some(PsTok::Name(gname)) = sc.next() else { continue };
                                            if (0..256).contains(&code) {
                                                enc_names[code as usize] = Some(String::from_utf8_lossy(gname).into_owned());
                                            }
                                        }
                                        PsTok::Word(b"def") | PsTok::Word(b"readonly") => break,
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // 2. Decrypt eexec section and parse /lenIV, /Subrs, and /CharStrings.
        let plain = decrypt(&eexec_bin, 55665, 4);
        let mut len_iv: i32 = 4;
        let mut subrs: Vec<Vec<u8>> = Vec::new();
        let mut names: Vec<String> = vec![".notdef".to_string()];
        let mut charstrings: Vec<Vec<u8>> = vec![Vec::new()];
        let mut name_to_gid: HashMap<String, u16> = HashMap::new();
        name_to_gid.insert(".notdef".to_string(), 0);

        let decrypt_cs = |raw: &[u8], len_iv: i32| -> Vec<u8> {
            if len_iv < 0 {
                raw.to_vec()
            } else {
                decrypt(raw, 4330, len_iv as usize)
            }
        };

        let mut sc = PsScanner::new(&plain);
        while let Some(tok) = sc.next() {
            match tok {
                PsTok::Name(b"lenIV") => {
                    if let Some(v) = sc.next().and_then(parse_i32) {
                        len_iv = v;
                    }
                }
                PsTok::Name(b"Subrs") => {
                    let count = sc.next().and_then(parse_i32).unwrap_or(0).clamp(0, 65536) as usize;
                    if subrs.len() < count {
                        subrs.resize(count, Vec::new());
                    }
                    loop {
                        let saved_pos = sc.pos;
                        let Some(st) = sc.next() else { break };
                        match st {
                            PsTok::Word(b"dup") => {
                                let Some(idx) = sc.next().and_then(parse_i32) else { continue };
                                let Some(blen) = sc.next().and_then(parse_i32) else { continue };
                                // Next token is RD / -| (or similar binary-read proc).
                                let Some(PsTok::Word(_)) = sc.next() else { continue };
                                if blen >= 0 {
                                    if let Some(raw) = sc.read_binary(blen as usize) {
                                        if idx >= 0 && (idx as usize) < 65536 {
                                            let u = idx as usize;
                                            if u >= subrs.len() {
                                                subrs.resize(u + 1, Vec::new());
                                            }
                                            subrs[u] = decrypt_cs(raw, len_iv);
                                        }
                                    }
                                }
                            }
                            PsTok::Name(b"CharStrings") => {
                                sc.pos = saved_pos;
                                break;
                            }
                            PsTok::Word(b"def") | PsTok::Word(b"ND") | PsTok::Word(b"|-") => break,
                            _ => {}
                        }
                    }
                }
                PsTok::Name(b"CharStrings") => {
                    // Advance past `<count> dict dup begin`
                    while let Some(ct) = sc.next() {
                        if ct == PsTok::Word(b"begin") {
                            break;
                        }
                    }
                    while let Some(ct) = sc.next() {
                        match ct {
                            PsTok::Word(b"end") => break,
                            PsTok::Name(gname) => {
                                let Some(blen) = sc.next().and_then(parse_i32) else { continue };
                                let Some(PsTok::Word(_)) = sc.next() else { continue };
                                if blen < 0 {
                                    continue;
                                }
                                let Some(raw) = sc.read_binary(blen as usize) else { break };
                                let dec = decrypt_cs(raw, len_iv);
                                let name = String::from_utf8_lossy(gname).into_owned();
                                if name == ".notdef" {
                                    charstrings[0] = dec;
                                } else if let Some(&existing) = name_to_gid.get(&name) {
                                    charstrings[existing as usize] = dec;
                                } else if names.len() < u16::MAX as usize {
                                    let gid = names.len() as u16;
                                    name_to_gid.insert(name.clone(), gid);
                                    names.push(name);
                                    charstrings.push(dec);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                PsTok::Word(b"closefile") => break,
                _ => {}
            }
        }

        if names.len() <= 1 && charstrings[0].is_empty() {
            return None;
        }

        // 3. Build built-in encoding table (code 0..256 -> gid).
        let mut encoding = [0u16; 256];
        if use_standard_enc {
            for code in 0..256usize {
                let sid = standard_encoding_sid(code) as usize;
                if sid != 0 && sid < STD_STRINGS.len() {
                    if let Some(&gid) = name_to_gid.get(STD_STRINGS[sid]) {
                        encoding[code] = gid;
                    }
                }
            }
        } else {
            for (code, slot) in enc_names.iter().enumerate() {
                if let Some(name) = slot {
                    if let Some(&gid) = name_to_gid.get(name) {
                        encoding[code] = gid;
                    }
                }
            }
        }

        Some(Type1 {
            font_matrix,
            names,
            charstrings,
            subrs,
            name_to_gid,
            encoding,
        })
    }

    pub fn builtin_encoding(&self) -> [u16; 256] {
        self.encoding
    }

    pub fn gid_for_name(&self, name: &str) -> Option<u16> {
        self.name_to_gid.get(name).copied()
    }

    pub fn glyph_name(&self, gid: u16) -> Option<&str> {
        self.names.get(gid as usize).map(|s| s.as_str())
    }

    /// Executes the Type 1 charstring for `gid`, returning `(path, advance_width)` in glyph units.
    pub fn glyph(&self, gid: u16) -> Option<(Path, f32)> {
        let cs = self.charstrings.get(gid as usize)?;
        if cs.is_empty() {
            return None;
        }
        let mut st = T1Exec {
            font: self,
            stack: Vec::with_capacity(24),
            ps_stack: Vec::with_capacity(8),
            x: 0.0,
            y: 0.0,
            sbx: 0.0,
            width: 0.0,
            offset_x: 0.0,
            offset_y: 0.0,
            flex: false,
            flex_pts: Vec::new(),
            path: Path::new(),
            budget: 100_000,
            seac: None,
        };
        st.run(cs, 0);
        let width = st.width;
        let sbx = st.sbx;
        let mut path = st.path;
        if let Some((asb, adx, ady, bchar, achar)) = st.seac {
            // Composite accented glyph: draw base at (0, 0), then accent shifted by (adx + sbx - asb, ady).
            let bsid = standard_encoding_sid(bchar as usize) as usize;
            let asid = standard_encoding_sid(achar as usize) as usize;
            if bsid < STD_STRINGS.len() {
                if let Some(bgid) = self.gid_for_name(STD_STRINGS[bsid]) {
                    if let Some(bcs) = self.charstrings.get(bgid as usize) {
                        let mut bst = T1Exec::new(self, 0.0, 0.0);
                        bst.run(bcs, 0);
                        path.verbs.extend_from_slice(&bst.path.verbs);
                        path.pts.extend_from_slice(&bst.path.pts);
                    }
                }
            }
            if asid < STD_STRINGS.len() {
                if let Some(agid) = self.gid_for_name(STD_STRINGS[asid]) {
                    if let Some(acs) = self.charstrings.get(agid as usize) {
                        let mut ast = T1Exec::new(self, adx + sbx - asb, ady);
                        ast.run(acs, 0);
                        path.verbs.extend_from_slice(&ast.path.verbs);
                        path.pts.extend_from_slice(&ast.path.pts);
                    }
                }
            }
        }
        Some((path, width))
    }
}

struct T1Exec<'a> {
    font: &'a Type1,
    stack: Vec<f32>,
    ps_stack: Vec<f32>,
    x: f32,
    y: f32,
    sbx: f32,
    width: f32,
    offset_x: f32,
    offset_y: f32,
    flex: bool,
    flex_pts: Vec<[f32; 2]>,
    path: Path,
    budget: u32,
    seac: Option<(f32, f32, f32, u8, u8)>,
}

impl<'a> T1Exec<'a> {
    fn new(font: &'a Type1, offset_x: f32, offset_y: f32) -> Self {
        Self {
            font,
            stack: Vec::with_capacity(24),
            ps_stack: Vec::with_capacity(8),
            x: 0.0,
            y: 0.0,
            sbx: 0.0,
            width: 0.0,
            offset_x,
            offset_y,
            flex: false,
            flex_pts: Vec::new(),
            path: Path::new(),
            budget: 100_000,
            seac: None,
        }
    }

    fn move_rel(&mut self, dx: f32, dy: f32) {
        self.x += dx;
        self.y += dy;
        if self.flex {
            self.flex_pts.push([self.x, self.y]);
        } else {
            self.path.move_to(self.x + self.offset_x, self.y + self.offset_y);
        }
    }

    fn line_rel(&mut self, dx: f32, dy: f32) {
        self.x += dx;
        self.y += dy;
        self.path.line_to(self.x + self.offset_x, self.y + self.offset_y);
    }

    fn curve_rel(&mut self, dx1: f32, dy1: f32, dx2: f32, dy2: f32, dx3: f32, dy3: f32) {
        let x1 = self.x + dx1;
        let y1 = self.y + dy1;
        let x2 = x1 + dx2;
        let y2 = y1 + dy2;
        let x3 = x2 + dx3;
        let y3 = y2 + dy3;
        self.x = x3;
        self.y = y3;
        self.path.cubic_to(
            x1 + self.offset_x,
            y1 + self.offset_y,
            x2 + self.offset_x,
            y2 + self.offset_y,
            x3 + self.offset_x,
            y3 + self.offset_y,
        );
    }

    fn run(&mut self, cs: &[u8], depth: u32) -> bool {
        if depth > 32 {
            return false;
        }
        let mut i = 0;
        while i < cs.len() {
            if self.budget == 0 {
                return true;
            }
            self.budget -= 1;
            let b0 = cs[i];
            i += 1;
            match b0 {
                32..=246 => self.stack.push(b0 as f32 - 139.0),
                247..=250 => {
                    let b1 = cs.get(i).copied().unwrap_or(0) as f32;
                    i += 1;
                    self.stack.push((b0 as f32 - 247.0) * 256.0 + b1 + 108.0);
                }
                251..=254 => {
                    let b1 = cs.get(i).copied().unwrap_or(0) as f32;
                    i += 1;
                    self.stack.push(-(b0 as f32 - 251.0) * 256.0 - b1 - 108.0);
                }
                255 => {
                    if i + 4 <= cs.len() {
                        let v = i32::from_be_bytes([cs[i], cs[i + 1], cs[i + 2], cs[i + 3]]);
                        self.stack.push(v as f32);
                    }
                    i += 4;
                }
                // hstem, vstem
                1 | 3 => self.stack.clear(),
                // vmoveto
                4 => {
                    if let Some(&dy) = self.stack.first() {
                        self.move_rel(0.0, dy);
                    }
                    self.stack.clear();
                }
                // rlineto
                5 => {
                    if self.stack.len() >= 2 {
                        let (dx, dy) = (self.stack[0], self.stack[1]);
                        self.line_rel(dx, dy);
                    }
                    self.stack.clear();
                }
                // hlineto
                6 => {
                    if let Some(&dx) = self.stack.first() {
                        self.line_rel(dx, 0.0);
                    }
                    self.stack.clear();
                }
                // vlineto
                7 => {
                    if let Some(&dy) = self.stack.first() {
                        self.line_rel(0.0, dy);
                    }
                    self.stack.clear();
                }
                // rrcurveto
                8 => {
                    if self.stack.len() >= 6 {
                        let s = &self.stack;
                        self.curve_rel(s[0], s[1], s[2], s[3], s[4], s[5]);
                    }
                    self.stack.clear();
                }
                // closepath
                9 => {
                    self.path.close();
                    self.stack.clear();
                }
                // callsubr
                10 => {
                    if let Some(n) = self.stack.pop() {
                        let idx = n.round() as i32;
                        if idx >= 0 {
                            if let Some(sub) = self.font.subrs.get(idx as usize) {
                                if self.run(sub, depth + 1) {
                                    return true;
                                }
                            }
                        }
                    }
                }
                // return
                11 => return false,
                // escape (two-byte operator)
                12 => {
                    let b1 = cs.get(i).copied().unwrap_or(0);
                    i += 1;
                    match b1 {
                        // dotsection, vstem3, hstem3
                        0 | 1 | 2 => self.stack.clear(),
                        // seac: asb adx ady bchar achar
                        6 => {
                            if self.stack.len() >= 5 {
                                let s = &self.stack;
                                self.seac = Some((s[0], s[1], s[2], s[3] as u8, s[4] as u8));
                            }
                            self.stack.clear();
                            return true;
                        }
                        // sbw: sbx sby wx wy
                        7 => {
                            if self.stack.len() >= 4 {
                                self.sbx = self.stack[0];
                                self.x = self.stack[0];
                                self.y = self.stack[1];
                                self.width = self.stack[2];
                            }
                            self.stack.clear();
                        }
                        // div: num1 num2 -> num1 / num2
                        12 => {
                            if self.stack.len() >= 2 {
                                let b = self.stack.pop().unwrap();
                                let a = self.stack.pop().unwrap();
                                self.stack.push(if b.abs() > 1e-12 { a / b } else { 0.0 });
                            }
                        }
                        // callothersubr: arg1 ... argn n othersubr#
                        16 => {
                            if self.stack.len() >= 2 {
                                let other = self.stack.pop().unwrap().round() as i32;
                                let n = (self.stack.pop().unwrap().round() as usize).min(self.stack.len());
                                let start = self.stack.len() - n;
                                let args: Vec<f32> = self.stack.drain(start..).collect();
                                match other {
                                    // Begin Flex
                                    1 => {
                                        self.flex = true;
                                        self.flex_pts.clear();
                                    }
                                    // Flex point marker
                                    2 => {}
                                    // End Flex: args = [fd, x_end, y_end]
                                    0 => {
                                        if self.flex && self.flex_pts.len() >= 7 {
                                            let p = &self.flex_pts;
                                            let (ox, oy) = (self.offset_x, self.offset_y);
                                            self.path.cubic_to(
                                                p[1][0] + ox,
                                                p[1][1] + oy,
                                                p[2][0] + ox,
                                                p[2][1] + oy,
                                                p[3][0] + ox,
                                                p[3][1] + oy,
                                            );
                                            self.path.cubic_to(
                                                p[4][0] + ox,
                                                p[4][1] + oy,
                                                p[5][0] + ox,
                                                p[5][1] + oy,
                                                p[6][0] + ox,
                                                p[6][1] + oy,
                                            );
                                            self.x = p[6][0];
                                            self.y = p[6][1];
                                        }
                                        self.flex = false;
                                        self.flex_pts.clear();
                                        // Push y then x so `pop pop setcurrentpoint` pops x first, then y.
                                        let ex = args.get(1).copied().unwrap_or(self.x);
                                        let ey = args.get(2).copied().unwrap_or(self.y);
                                        self.ps_stack.push(ey);
                                        self.ps_stack.push(ex);
                                    }
                                    // Hint replacement (3): pass through subr# on ps_stack.
                                    _ => {
                                        for &v in args.iter().rev() {
                                            self.ps_stack.push(v);
                                        }
                                    }
                                }
                            }
                        }
                        // pop
                        17 => {
                            let v = self.ps_stack.pop().unwrap_or(0.0);
                            self.stack.push(v);
                        }
                        // setcurrentpoint
                        33 => {
                            if self.stack.len() >= 2 {
                                self.x = self.stack[0];
                                self.y = self.stack[1];
                            }
                            self.stack.clear();
                        }
                        _ => self.stack.clear(),
                    }
                }
                // hsbw: sbx wx
                13 => {
                    if self.stack.len() >= 2 {
                        self.sbx = self.stack[0];
                        self.x = self.stack[0];
                        self.y = 0.0;
                        self.width = self.stack[1];
                    }
                    self.stack.clear();
                }
                // endchar
                14 => {
                    self.stack.clear();
                    return true;
                }
                // rmoveto
                21 => {
                    if self.stack.len() >= 2 {
                        let (dx, dy) = (self.stack[0], self.stack[1]);
                        self.move_rel(dx, dy);
                    }
                    self.stack.clear();
                }
                // hmoveto
                22 => {
                    if let Some(&dx) = self.stack.first() {
                        self.move_rel(dx, 0.0);
                    }
                    self.stack.clear();
                }
                // vhcurveto: dy1 dx2 dy2 dx3
                30 => {
                    if self.stack.len() >= 4 {
                        let s = &self.stack;
                        self.curve_rel(0.0, s[0], s[1], s[2], s[3], 0.0);
                    }
                    self.stack.clear();
                }
                // hvcurveto: dx1 dx2 dy2 dy3
                31 => {
                    if self.stack.len() >= 4 {
                        let s = &self.stack;
                        self.curve_rel(s[0], 0.0, s[1], s[2], 0.0, s[3]);
                    }
                    self.stack.clear();
                }
                _ => self.stack.clear(),
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encrypt(data: &[u8], mut r: u16, salt: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(salt.len() + data.len());
        for &plain in salt.iter().chain(data.iter()) {
            let cipher = plain ^ ((r >> 8) as u8);
            r = ((cipher as u32 + r as u32).wrapping_mul(52845).wrapping_add(22719)) as u16;
            out.push(cipher);
        }
        out
    }

    fn t1_int(v: i32) -> Vec<u8> {
        if (-107..=107).contains(&v) {
            vec![(v + 139) as u8]
        } else if (108..=1131).contains(&v) {
            let n = v - 108;
            vec![(n / 256 + 247) as u8, (n % 256) as u8]
        } else if (-1131..=-108).contains(&v) {
            let n = -v - 108;
            vec![(n / 256 + 251) as u8, (n % 256) as u8]
        } else {
            let mut b = vec![255];
            b.extend_from_slice(&v.to_be_bytes());
            b
        }
    }

    #[test]
    fn parses_type1_pfa_and_binary_with_subrs_and_leniv_zero() {
        // Subr 0: draw 100x200 rectangle relative to current point, closepath, return.
        let mut subr0 = Vec::new();
        subr0.extend(t1_int(100));
        subr0.push(6); // hlineto
        subr0.extend(t1_int(200));
        subr0.push(7); // vlineto
        subr0.extend(t1_int(-100));
        subr0.push(6); // hlineto
        subr0.push(9); // closepath
        subr0.push(11); // return

        // CharString /box: 50 600 hsbw, 0 0 rmoveto, 0 callsubr, endchar.
        let mut box_cs = Vec::new();
        box_cs.extend(t1_int(50));
        box_cs.extend(t1_int(600));
        box_cs.push(13); // hsbw
        box_cs.extend(t1_int(0));
        box_cs.extend(t1_int(0));
        box_cs.push(21); // rmoveto
        box_cs.extend(t1_int(0));
        box_cs.push(10); // callsubr
        box_cs.push(14); // endchar

        for len_iv in [4usize, 0usize] {
            let salt = &b"ABCD"[..len_iv];
            let enc_subr = encrypt(&subr0, 4330, salt);
            let enc_cs = encrypt(&box_cs, 4330, salt);

            let header = b"%!PS-AdobeFont-1.0: TestT1\n/FontMatrix [0.001 0 0 0.001 0 0] def\n/Encoding 256 array dup 65 /box put readonly def\ncurrentfile eexec\n";
            let mut private = Vec::new();
            private.extend_from_slice(format!("dup /Private 8 dict dup begin\n/lenIV {len_iv} def\n/Subrs 1 array\ndup 0 {} -| ", enc_subr.len()).as_bytes());
            private.extend_from_slice(&enc_subr);
            private.extend_from_slice(b" |\n|-\n/CharStrings 1 dict dup begin\n/box ");
            private.extend_from_slice(format!("{} -| ", enc_cs.len()).as_bytes());
            private.extend_from_slice(&enc_cs);
            private.extend_from_slice(b" |-\nend\nend\n");

            let enc_eexec = encrypt(&private, 55665, b"1234");
            let mut stream = Vec::new();
            stream.extend_from_slice(header);
            stream.extend_from_slice(&enc_eexec);

            let t1 = Type1::parse(&stream, Some(header.len()), Some(enc_eexec.len())).expect("parse binary Type 1");
            let gid = t1.gid_for_name("box").expect("box gid");
            assert_eq!(t1.builtin_encoding()[65], gid);
            let (path, w) = t1.glyph(gid).expect("box outline");
            assert!((w - 600.0).abs() < 1e-3);
            let b = path.bounds();
            assert!((b.x0 - 50.0).abs() < 1e-3 && (b.x1 - 150.0).abs() < 1e-3);
            assert!((b.y0 - 0.0).abs() < 1e-3 && (b.y1 - 200.0).abs() < 1e-3);

            // Also test PFA ASCII-hex variant with standard 512-zero trailer padding + cleartomark.
            let mut pfa = header.to_vec();
            for byte in &enc_eexec {
                pfa.extend_from_slice(format!("{byte:02X}").as_bytes());
            }
            pfa.push(b'\n');
            for _ in 0..8 {
                pfa.extend_from_slice(&[b'0'; 64]);
                pfa.push(b'\n');
            }
            pfa.extend_from_slice(b"cleartomark\n");
            let t1_pfa = Type1::parse(&pfa, None, None).expect("parse PFA Type 1 with padding");
            assert!(t1_pfa.gid_for_name("box").is_some());
        }
    }
}
