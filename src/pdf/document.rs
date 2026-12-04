//! File structure: cross-reference tables/streams, object streams, lazy object loading,
//! stream decoding and the page tree.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use super::ccitt;
use super::filters::{self, PredictorParams};
use super::geom::Matrix;
use super::inflate;
use super::object::{Dict, Lexer, Obj, Stream, Token};

#[derive(Clone, Copy, Debug)]
enum XrefEntry {
    Free,
    Offset(usize),
    Compressed { stm: u32, idx: u32 },
}

struct ObjStm {
    data: Vec<u8>,
    first: usize,
    /// (object number, offset relative to `first`)
    index: Vec<(u32, usize)>,
}

#[derive(Clone)]
pub struct PageInfo {
    pub dict: Arc<Dict>,
    pub resources: Option<Arc<Dict>>,
    pub crop_box: [f64; 4],
    pub rotate: i32,
    pub user_unit: f64,
}

impl PageInfo {
    /// Visible page size in points (after rotation).
    pub fn size(&self) -> (f64, f64) {
        let w = (self.crop_box[2] - self.crop_box[0]) * self.user_unit;
        let h = (self.crop_box[3] - self.crop_box[1]) * self.user_unit;
        if self.rotate % 180 != 0 { (h, w) } else { (w, h) }
    }

    /// Maps default user space to a y-down device space at 72 dpi (1 unit = 1 point),
    /// with the crop box origin at (0,0) and /Rotate applied.
    pub fn base_matrix(&self) -> Matrix {
        let [x0, y0, x1, y1] = self.crop_box;
        let u = self.user_unit;
        let (w, h) = ((x1 - x0) * u, (y1 - y0) * u);
        // translate to origin, scale by user unit
        let m = Matrix::new(u, 0.0, 0.0, u, -x0 * u, -y0 * u);
        let rot = match self.rotate.rem_euclid(360) {
            // device = (x, h - y)
            0 => Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, h),
            // 90 clockwise: device = (y, x)
            90 => Matrix::new(0.0, 1.0, 1.0, 0.0, 0.0, 0.0),
            180 => Matrix::new(-1.0, 0.0, 0.0, 1.0, w, 0.0),
            _ => Matrix::new(0.0, -1.0, -1.0, 0.0, h, w),
        };
        m.then(&rot)
    }
}

pub struct Document {
    pub data: Arc<Vec<u8>>,
    xref: Vec<XrefEntry>,
    pub trailer: Dict,
    cache: Mutex<HashMap<u32, Obj>>,
    objstms: Mutex<HashMap<u32, Arc<ObjStm>>>,
    pub pages: Vec<PageInfo>,
    pub version: String,
    pub rebuilt: bool,
}

fn find_last(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).rev().find(|&i| &hay[i..i + needle.len()] == needle)
}

pub fn find_first(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if hay.len() < needle.len() || from > hay.len() - needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = from;
    let last = hay.len() - needle.len();
    while i <= last {
        match hay[i..=last].iter().position(|&b| b == first) {
            Some(p) => {
                i += p;
                if &hay[i..i + needle.len()] == needle {
                    return Some(i);
                }
                i += 1;
            }
            None => return None,
        }
    }
    None
}

impl Document {
    pub fn open(data: Vec<u8>) -> Result<Document, String> {
        let hdr = find_first(&data[..data.len().min(1024)], b"%PDF-", 0).ok_or("not a PDF file (missing %PDF- header)")?;
        let version = String::from_utf8_lossy(&data[hdr + 5..(hdr + 8).min(data.len())]).trim().to_string();
        let mut doc = Document {
            data: Arc::new(data),
            xref: Vec::new(),
            trailer: Dict::default(),
            cache: Mutex::new(HashMap::new()),
            objstms: Mutex::new(HashMap::new()),
            pages: Vec::new(),
            version,
            rebuilt: false,
        };
        let ok = doc.load_xref().is_ok() && doc.trailer.get("Root").is_some() && doc.load_pages().is_ok() && !doc.pages.is_empty();
        if !ok {
            doc.rebuild_xref()?;
            doc.cache.lock().unwrap().clear();
            doc.objstms.lock().unwrap().clear();
            doc.pages.clear();
            doc.load_pages()?;
            doc.rebuilt = true;
        }
        if doc.trailer.get("Encrypt").map(|e| !doc.resolve(e).is_null()).unwrap_or(false) {
            return Err("encrypted PDF files are not supported".into());
        }
        if doc.pages.is_empty() {
            return Err("document has no pages".into());
        }
        Ok(doc)
    }

    // ------------------------------------------------------------------ xref

    fn set_entry(&mut self, num: usize, e: XrefEntry) {
        if num > 10_000_000 {
            return;
        }
        if self.xref.len() <= num {
            self.xref.resize(num + 1, XrefEntry::Free);
        }
        if matches!(self.xref[num], XrefEntry::Free) {
            self.xref[num] = e;
        }
    }

    fn load_xref(&mut self) -> Result<(), String> {
        let data = self.data.clone();
        let tail_start = data.len().saturating_sub(2048);
        let sx = find_last(&data[tail_start..], b"startxref").ok_or("no startxref")? + tail_start;
        let mut lx = Lexer::new(&data, sx + 9);
        let mut offset = match lx.next() {
            Token::Int(i) if i >= 0 => i as usize,
            _ => return Err("bad startxref".into()),
        };
        let mut seen = HashSet::new();
        let mut first = true;
        let mut pending: Vec<usize> = Vec::new();
        loop {
            if !seen.insert(offset) || offset >= data.len() {
                if first {
                    return Err("bad xref offset".into());
                }
            } else {
                let trailer = self.parse_xref_section(&data, offset)?;
                if let Some(x) = trailer.int("XRefStm") {
                    if x > 0 {
                        pending.push(x as usize);
                    }
                }
                if let Some(p) = trailer.int("Prev") {
                    if p > 0 {
                        pending.push(p as usize);
                    }
                }
                if first {
                    self.trailer = trailer;
                    first = false;
                } else {
                    for (k, v) in trailer.0 {
                        if self.trailer.get(&k).is_none() {
                            self.trailer.0.push((k, v));
                        }
                    }
                }
            }
            match pending.pop() {
                Some(o) => offset = o,
                None => break,
            }
        }
        Ok(())
    }

    fn parse_xref_section(&mut self, data: &[u8], offset: usize) -> Result<Dict, String> {
        let mut lx = Lexer::new(data, offset);
        lx.skip_ws();
        if data[lx.pos..].starts_with(b"xref") {
            lx.pos += 4;
            loop {
                let t = lx.next();
                match t {
                    Token::Int(start) => {
                        let count = match lx.next() {
                            Token::Int(c) => c,
                            _ => return Err("bad xref subsection".into()),
                        };
                        for i in 0..count {
                            let off = match lx.next() {
                                Token::Int(o) => o,
                                _ => return Err("bad xref entry".into()),
                            };
                            let _gen = lx.next();
                            let kind = lx.next();
                            if let Token::Keyword(k) = kind {
                                if k == b"n" && off > 0 {
                                    self.set_entry((start + i) as usize, XrefEntry::Offset(off as usize));
                                }
                            } else {
                                return Err("bad xref entry kind".into());
                            }
                        }
                    }
                    Token::Keyword(k) if k == b"trailer" => {
                        return match lx.parse_object(true) {
                            Some(Obj::Dict(d)) => Ok((*d).clone()),
                            _ => Err("bad trailer".into()),
                        };
                    }
                    _ => return Err("unexpected token in xref table".into()),
                }
            }
        }
        // Cross-reference stream.
        let (_, obj) = self.parse_indirect_at(offset).ok_or("bad xref stream object")?;
        let stream = match obj {
            Obj::Stream(s) => s,
            _ => return Err("xref offset does not point to a stream".into()),
        };
        let d = &stream.dict;
        let w: Vec<usize> = d.get("W").and_then(|o| o.as_array()).map(|a| a.iter().map(|x| x.as_int().unwrap_or(0).max(0) as usize).collect()).unwrap_or_default();
        if w.len() < 3 {
            return Err("bad xref stream /W".into());
        }
        let size = d.int("Size").unwrap_or(0);
        let index: Vec<i64> = match d.get("Index").and_then(|o| o.as_array()) {
            Some(a) => a.iter().map(|x| x.as_int().unwrap_or(0)).collect(),
            None => vec![0, size],
        };
        let bytes = self.decode_stream(&stream);
        let entry_len = w[0] + w[1] + w[2];
        if entry_len == 0 {
            return Err("bad xref stream entry size".into());
        }
        let mut p = 0;
        let rd = |p: &mut usize, n: usize, bytes: &[u8]| -> u64 {
            let mut v = 0u64;
            for _ in 0..n {
                v = (v << 8) | bytes.get(*p).copied().unwrap_or(0) as u64;
                *p += 1;
            }
            v
        };
        for pair in index.chunks(2) {
            if pair.len() < 2 {
                break;
            }
            for i in 0..pair[1] {
                if p + entry_len > bytes.len() {
                    break;
                }
                let t = if w[0] == 0 { 1 } else { rd(&mut p, w[0], &bytes) };
                let f2 = rd(&mut p, w[1], &bytes);
                let f3 = rd(&mut p, w[2], &bytes);
                let num = (pair[0] + i) as usize;
                match t {
                    1 => self.set_entry(num, XrefEntry::Offset(f2 as usize)),
                    2 => self.set_entry(num, XrefEntry::Compressed { stm: f2 as u32, idx: f3 as u32 }),
                    _ => {}
                }
            }
        }
        Ok(stream.dict.clone())
    }

    /// Fallback for damaged files: scan the whole file for `N G obj` markers.
    fn rebuild_xref(&mut self) -> Result<(), String> {
        let data = self.data.clone();
        self.xref.clear();
        let mut offsets: HashMap<u32, usize> = HashMap::new();
        let mut i = 0;
        let n = data.len();
        while let Some(p) = find_first(&data, b"obj", i) {
            i = p + 3;
            if p >= 3 && &data[p - 3..p] == b"end" {
                continue;
            }
            // Walk backwards: ws, gen digits, ws, num digits.
            let mut q = p;
            let back_ws = |q: &mut usize| {
                let s = *q;
                while *q > 0 && super::object::is_white(data[*q - 1]) {
                    *q -= 1;
                }
                s != *q
            };
            let back_digits = |q: &mut usize| {
                let s = *q;
                while *q > 0 && data[*q - 1].is_ascii_digit() {
                    *q -= 1;
                }
                s != *q
            };
            if !back_ws(&mut q) {
                continue;
            }
            let gen_end = q;
            if !back_digits(&mut q) {
                continue;
            }
            let _ = gen_end;
            if !back_ws(&mut q) {
                continue;
            }
            let num_end = q;
            if !back_digits(&mut q) {
                continue;
            }
            if let Ok(num) = std::str::from_utf8(&data[q..num_end]).unwrap_or("").parse::<u32>() {
                offsets.insert(num, q);
            }
            if i >= n {
                break;
            }
        }
        if offsets.is_empty() {
            return Err("no objects found while rebuilding xref".into());
        }
        let max = *offsets.keys().max().unwrap() as usize;
        self.xref = vec![XrefEntry::Free; max + 1];
        for (&num, &off) in &offsets {
            self.xref[num as usize] = XrefEntry::Offset(off);
        }
        // Register objects living inside object streams and look for the catalog.
        let mut root: Option<u32> = None;
        let mut info: Option<u32> = None;
        let mut nums: Vec<u32> = offsets.keys().copied().collect();
        nums.sort_unstable();
        let mut trailer_from_xref: Option<Dict> = None;
        for num in nums {
            let obj = match self.parse_indirect_at(offsets[&num]) {
                Some((_, o)) => o,
                None => continue,
            };
            let Some(d) = obj.as_dict() else { continue };
            match d.name("Type") {
                Some("Catalog") => root = Some(num),
                Some("XRef") => trailer_from_xref = Some(d.clone()),
                Some("ObjStm") => {
                    if let Obj::Stream(s) = &obj {
                        if let Some(os) = self.parse_objstm(s) {
                            for (idx, (onum, _)) in os.index.iter().enumerate() {
                                let onum = *onum as usize;
                                if self.xref.len() <= onum {
                                    self.xref.resize(onum + 1, XrefEntry::Free);
                                }
                                if matches!(self.xref[onum], XrefEntry::Free) {
                                    self.xref[onum] = XrefEntry::Compressed { stm: num, idx: idx as u32 };
                                }
                            }
                        }
                    }
                }
                _ => {
                    if d.get("Producer").is_some() || d.get("Creator").is_some() {
                        info = Some(num);
                    }
                }
            }
        }
        let mut trailer = Dict::default();
        // Prefer an explicit trailer dictionary when present.
        if let Some(tp) = find_last(&data, b"trailer") {
            let mut lx = Lexer::new(&data, tp + 7);
            if let Some(Obj::Dict(d)) = lx.parse_object(true) {
                trailer = (*d).clone();
            }
        }
        if trailer.get("Root").is_none() {
            if let Some(t) = trailer_from_xref {
                trailer = t;
            }
        }
        if trailer.get("Root").is_none() {
            // Catalog may live in an object stream.
            if root.is_none() {
                for num in 0..self.xref.len() as u32 {
                    if let XrefEntry::Compressed { .. } = self.xref[num as usize] {
                        if let Some(d) = self.get_object(num).as_dict() {
                            if d.name("Type") == Some("Catalog") {
                                root = Some(num);
                                break;
                            }
                        }
                    }
                }
            }
            let root = root.ok_or("no catalog found")?;
            trailer.insert("Root", Obj::Ref(root, 0));
            if let Some(i) = info {
                trailer.insert("Info", Obj::Ref(i, 0));
            }
        }
        self.trailer = trailer;
        Ok(())
    }

    // --------------------------------------------------------------- objects

    /// Parses `N G obj ... endobj` at a file offset.
    fn parse_indirect_at(&self, offset: usize) -> Option<(u32, Obj)> {
        let data = &self.data[..];
        if offset >= data.len() {
            return None;
        }
        let mut lx = Lexer::new(data, offset);
        let num = match lx.next() {
            Token::Int(n) if n >= 0 => n as u32,
            _ => return None,
        };
        match lx.next() {
            Token::Int(_) => {}
            _ => return None,
        }
        match lx.next() {
            Token::Keyword(k) if k == b"obj" => {}
            _ => return None,
        }
        let obj = lx.parse_object(true).unwrap_or(Obj::Null);
        let save = lx.pos;
        if let (Obj::Dict(d), Token::Keyword(k)) = (&obj, lx.next()) {
            if k == b"stream" {
                let mut start = lx.pos;
                if data.get(start) == Some(&b'\r') {
                    start += 1;
                }
                if data.get(start) == Some(&b'\n') {
                    start += 1;
                }
                let mut len = d.get("Length").map(|l| self.resolve(l)).and_then(|l| l.as_int()).unwrap_or(-1);
                let valid = len >= 0 && {
                    let end = start + len as usize;
                    end <= data.len() && {
                        let mut e = end;
                        while e < data.len() && super::object::is_white(data[e]) {
                            e += 1;
                        }
                        data[e..].starts_with(b"endstream")
                    }
                };
                if !valid {
                    let end = find_first(data, b"endstream", start).unwrap_or(data.len());
                    let mut e = end;
                    if e > start && data[e - 1] == b'\n' {
                        e -= 1;
                    }
                    if e > start && data[e - 1] == b'\r' {
                        e -= 1;
                    }
                    len = (e - start) as i64;
                }
                return Some((num, Obj::Stream(Arc::new(Stream { dict: (**d).clone(), start, len: len as usize }))));
            }
        }
        let _ = save;
        Some((num, obj))
    }

    fn parse_objstm(&self, s: &Stream) -> Option<ObjStm> {
        let n = s.dict.int("N")?.max(0) as usize;
        let first = s.dict.int("First")?.max(0) as usize;
        let data = self.decode_stream(s);
        let mut lx = Lexer::new(&data, 0);
        let mut index = Vec::with_capacity(n);
        for _ in 0..n {
            let (Token::Int(num), Token::Int(off)) = (lx.next(), lx.next()) else { break };
            index.push((num as u32, off as usize));
        }
        Some(ObjStm { data, first, index })
    }

    fn load_object(&self, num: u32) -> Obj {
        let entry = self.xref.get(num as usize).copied().unwrap_or(XrefEntry::Free);
        match entry {
            XrefEntry::Free => Obj::Null,
            XrefEntry::Offset(off) => match self.parse_indirect_at(off) {
                Some((_, o)) => o,
                None => Obj::Null,
            },
            XrefEntry::Compressed { stm, idx } => {
                let cached = self.objstms.lock().unwrap().get(&stm).cloned();
                let os = match cached {
                    Some(o) => o,
                    None => {
                        let Obj::Stream(s) = self.get_object(stm) else { return Obj::Null };
                        let Some(os) = self.parse_objstm(&s) else { return Obj::Null };
                        let os = Arc::new(os);
                        self.objstms.lock().unwrap().insert(stm, os.clone());
                        os
                    }
                };
                // Prefer lookup by object number (robust against wrong indices).
                let slot = os.index.get(idx as usize).filter(|(n, _)| *n == num).or_else(|| os.index.iter().find(|(n, _)| *n == num));
                match slot {
                    Some(&(_, off)) => {
                        let mut lx = Lexer::new(&os.data, os.first + off);
                        lx.parse_object(true).unwrap_or(Obj::Null)
                    }
                    None => Obj::Null,
                }
            }
        }
    }

    pub fn get_object(&self, num: u32) -> Obj {
        if let Some(o) = self.cache.lock().unwrap().get(&num) {
            return o.clone();
        }
        let o = self.load_object(num);
        self.cache.lock().unwrap().insert(num, o.clone());
        o
    }

    pub fn object_count(&self) -> usize {
        self.xref.len()
    }

    /// Follows indirect references until a direct object is reached.
    pub fn resolve(&self, obj: &Obj) -> Obj {
        let mut cur = obj.clone();
        for _ in 0..32 {
            match cur {
                Obj::Ref(n, _) => cur = self.get_object(n),
                other => return other,
            }
        }
        Obj::Null
    }

    /// Resolved dictionary entry (Null when missing).
    pub fn get(&self, d: &Dict, key: &str) -> Obj {
        match d.get(key) {
            Some(o) => self.resolve(o),
            None => Obj::Null,
        }
    }
    pub fn get_dict(&self, d: &Dict, key: &str) -> Option<Arc<Dict>> {
        match self.get(d, key) {
            Obj::Dict(d) => Some(d),
            Obj::Stream(s) => Some(Arc::new(s.dict.clone())),
            _ => None,
        }
    }
    pub fn get_num(&self, d: &Dict, key: &str) -> Option<f64> {
        self.get(d, key).as_num()
    }
    pub fn get_int(&self, d: &Dict, key: &str) -> Option<i64> {
        self.get(d, key).as_int()
    }
    pub fn get_name(&self, d: &Dict, key: &str) -> Option<String> {
        self.get(d, key).as_name().map(|s| s.to_string())
    }
    /// Resolved array of numbers.
    pub fn get_nums(&self, d: &Dict, key: &str) -> Option<Vec<f64>> {
        match self.get(d, key) {
            Obj::Array(a) => Some(a.iter().map(|o| self.resolve(o).as_num().unwrap_or(0.0)).collect()),
            _ => None,
        }
    }

    // --------------------------------------------------------------- streams

    pub fn raw_stream<'a>(&'a self, s: &Stream) -> &'a [u8] {
        let end = (s.start + s.len).min(self.data.len());
        &self.data[s.start.min(end)..end]
    }

    /// Applies the stream's filter chain. A trailing image codec (DCTDecode, JPXDecode,
    /// JBIG2Decode) is left encoded for the image decoder; CCITTFaxDecode is decoded here to
    /// packed 1-bit scan lines.
    pub fn decode_stream(&self, s: &Stream) -> Vec<u8> {
        let raw = self.raw_stream(s);
        let filter = s.dict.get("Filter").or_else(|| s.dict.get("F")).map(|f| self.resolve(f)).unwrap_or(Obj::Null);
        let parms = s.dict.get("DecodeParms").or_else(|| s.dict.get("DP")).map(|f| self.resolve(f)).unwrap_or(Obj::Null);
        let filters: Vec<String> = match &filter {
            Obj::Name(n) => vec![n.to_string()],
            Obj::Array(a) => a.iter().filter_map(|o| self.resolve(o).as_name().map(|s| s.to_string())).collect(),
            _ => Vec::new(),
        };
        if filters.is_empty() {
            return raw.to_vec();
        }
        let parm_at = |i: usize| -> Option<Arc<Dict>> {
            match &parms {
                Obj::Dict(d) if i == 0 || filters.len() == 1 => Some(d.clone()),
                Obj::Array(a) => match a.get(i).map(|o| self.resolve(o)) {
                    Some(Obj::Dict(d)) => Some(d),
                    _ => None,
                },
                _ => None,
            }
        };
        let mut cur: Option<Vec<u8>> = None;
        for (i, f) in filters.iter().enumerate() {
            let input: &[u8] = cur.as_deref().unwrap_or(raw);
            let p = parm_at(i);
            let out = match f.as_str() {
                "FlateDecode" | "Fl" => {
                    let pp = PredictorParams::from_dict(p.as_deref());
                    filters::apply_predictor(inflate::zlib_decompress(input, 0), &pp)
                }
                "LZWDecode" | "LZW" => {
                    let pp = PredictorParams::from_dict(p.as_deref());
                    filters::apply_predictor(filters::lzw_decode(input, pp.early_change != 0), &pp)
                }
                "ASCII85Decode" | "A85" => filters::ascii85_decode(input),
                "ASCIIHexDecode" | "AHx" => filters::ascii_hex_decode(input),
                "RunLengthDecode" | "RL" => filters::run_length_decode(input),
                "CCITTFaxDecode" | "CCF" => {
                    let cp = self.ccitt_params(p.as_deref());
                    let max_rows = self
                        .get_int(&s.dict, "Height")
                        .or_else(|| self.get_int(&s.dict, "H"))
                        .filter(|&h| h > 0)
                        .map(|h| h as usize);
                    ccitt::decode(input, &cp, max_rows)
                }
                "Crypt" => input.to_vec(),
                _ => return cur.unwrap_or_else(|| raw.to_vec()),
            };
            cur = Some(out);
        }
        cur.unwrap_or_default()
    }

    fn ccitt_params(&self, d: Option<&Dict>) -> ccitt::CcittParams {
        let mut p = ccitt::CcittParams::default();
        let Some(d) = d else { return p };
        if let Some(v) = self.get_int(d, "K") {
            p.k = v;
        }
        if let Some(v) = self.get(d, "EndOfLine").as_bool() {
            p.end_of_line = v;
        }
        if let Some(v) = self.get(d, "EncodedByteAlign").as_bool() {
            p.encoded_byte_align = v;
        }
        if let Some(v) = self.get_int(d, "Columns") {
            p.columns = v.clamp(1, 1 << 20) as usize;
        }
        if let Some(v) = self.get_int(d, "Rows") {
            p.rows = v.clamp(0, 1 << 20) as usize;
        }
        if let Some(v) = self.get(d, "EndOfBlock").as_bool() {
            p.end_of_block = v;
        }
        if let Some(v) = self.get(d, "BlackIs1").as_bool() {
            p.black_is_1 = v;
        }
        if let Some(v) = self.get_int(d, "DamagedRowsBeforeError") {
            p.damaged_rows_before_error = v.max(0) as usize;
        }
        p
    }

    pub fn stream_bytes(&self, s: &Stream) -> Vec<u8> {
        self.decode_stream(s)
    }

    // ----------------------------------------------------------------- pages

    fn rect(&self, o: &Obj) -> Option<[f64; 4]> {
        let a = self.resolve(o);
        let a = a.as_array()?;
        if a.len() < 4 {
            return None;
        }
        let v: Vec<f64> = a.iter().take(4).map(|x| self.resolve(x).as_num().unwrap_or(0.0)).collect();
        Some([v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])])
    }

    fn load_pages(&mut self) -> Result<(), String> {
        let root = self.get_dict(&self.trailer, "Root").ok_or("missing document catalog")?;
        let pages_ref = root.get("Pages").cloned().ok_or("catalog has no /Pages")?;
        #[derive(Clone)]
        struct Inherit {
            resources: Option<Arc<Dict>>,
            media: Option<[f64; 4]>,
            crop: Option<[f64; 4]>,
            rotate: i32,
        }
        let mut out = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut stack: Vec<(Obj, Inherit, u32)> = vec![(pages_ref, Inherit { resources: None, media: None, crop: None, rotate: 0 }, 0)];
        while let Some((node, mut inh, depth)) = stack.pop() {
            if let Obj::Ref(n, _) = &node {
                if !visited.insert(*n) {
                    continue;
                }
            }
            if depth > 64 {
                continue;
            }
            let Obj::Dict(d) = self.resolve(&node) else { continue };
            if let Some(r) = self.get_dict(&d, "Resources") {
                inh.resources = Some(r);
            }
            if let Some(r) = d.get("MediaBox").and_then(|o| self.rect(o)) {
                inh.media = Some(r);
            }
            if let Some(r) = d.get("CropBox").and_then(|o| self.rect(o)) {
                inh.crop = Some(r);
            }
            if let Some(r) = self.get_int(&d, "Rotate") {
                inh.rotate = (r as i32).rem_euclid(360) / 90 * 90;
            }
            let kids = self.get(&d, "Kids");
            let is_pages = d.name("Type") == Some("Pages") || (kids.as_array().is_some() && d.name("Type") != Some("Page"));
            if is_pages {
                if let Some(k) = kids.as_array() {
                    for kid in k.iter().rev() {
                        stack.push((kid.clone(), inh.clone(), depth + 1));
                    }
                }
            } else {
                let media = inh.media.unwrap_or([0.0, 0.0, 612.0, 792.0]);
                let mut crop = inh.crop.unwrap_or(media);
                // Crop box is clipped to the media box.
                crop = [crop[0].max(media[0]), crop[1].max(media[1]), crop[2].min(media[2]), crop[3].min(media[3])];
                if crop[2] - crop[0] < 1.0 || crop[3] - crop[1] < 1.0 {
                    crop = media;
                }
                if crop[2] - crop[0] < 1.0 || crop[3] - crop[1] < 1.0 {
                    crop = [0.0, 0.0, 612.0, 792.0];
                }
                let user_unit = self.get_num(&d, "UserUnit").filter(|u| *u > 0.0).unwrap_or(1.0);
                out.push(PageInfo { dict: d.clone(), resources: inh.resources.clone(), crop_box: crop, rotate: inh.rotate, user_unit });
            }
        }
        self.pages = out;
        Ok(())
    }

    /// Concatenated, decoded content streams of a page.
    pub fn page_content(&self, page: &PageInfo) -> Vec<u8> {
        match self.get(&page.dict, "Contents") {
            Obj::Stream(s) => self.stream_bytes(&s),
            Obj::Array(a) => {
                let mut out = Vec::new();
                for o in a.iter() {
                    if let Obj::Stream(s) = self.resolve(o) {
                        out.extend_from_slice(&self.stream_bytes(&s));
                        out.push(b'\n');
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    pub fn info_string(&self, key: &str) -> Option<String> {
        let info = self.get_dict(&self.trailer, "Info")?;
        self.get(&info, key).as_str().map(super::object::text_string)
    }
}
