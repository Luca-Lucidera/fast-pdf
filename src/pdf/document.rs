//! File structure: cross-reference tables/streams, object streams, lazy object loading,
//! stream decoding and the page tree.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use super::ccitt;
use super::crypto::{Cipher, SecurityHandler};
use super::filters::{self, PredictorParams};
use super::geom::Matrix;
use super::inflate;
use super::object::{Dict, Lexer, Obj, Stream, Token};

/// Where an indirect object lives in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XrefEntry {
    Free,
    /// An object stored at a file offset. The generation number takes part in the derivation
    /// of the per-object decryption key.
    Offset { offset: usize, gen: u16 },
    Compressed { stm: u32, idx: u32 },
}

/// Why a document could not be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// The document is encrypted and its user password is not empty.
    PasswordRequired,
    /// The supplied password is neither the user nor the owner password.
    WrongPassword,
    /// The document uses a security handler or algorithm this engine does not implement.
    UnsupportedEncryption(String),
    /// The file is not a valid PDF or is too damaged/truncated to recover consistently.
    InvalidFormat(String),
    /// Any other failure (I/O, ...).
    Other(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::PasswordRequired => f.write_str("il documento è protetto da password"),
            OpenError::WrongPassword => f.write_str("password errata"),
            OpenError::UnsupportedEncryption(what) => write!(f, "cifratura non supportata ({what})"),
            OpenError::InvalidFormat(msg) => f.write_str(msg),
            OpenError::Other(msg) => f.write_str(msg),
        }
    }
}

impl From<String> for OpenError {
    fn from(msg: String) -> OpenError {
        OpenError::Other(msg)
    }
}

impl From<&str> for OpenError {
    fn from(msg: &str) -> OpenError {
        OpenError::Other(msg.to_string())
    }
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
    /// Unresolved `/Resources` entry (own or inherited from ancestor `/Pages`).
    pub resources: Option<Obj>,
    pub media_box: [f64; 4],
    pub crop_box: [f64; 4],
    pub rotate: i32,
    pub user_unit: f64,
    /// Object number and generation of the page dictionary (`None` when it sits directly
    /// inside its parent's `/Kids`).
    pub obj_ref: Option<(u32, u16)>,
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
    /// Authenticated security handler of an encrypted document.
    crypt: Option<Arc<SecurityHandler>>,
    /// Object number of the `/Encrypt` dictionary, whose strings are never encrypted.
    encrypt_obj: Option<u32>,
}

fn find_last(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).rev().find(|&i| &hay[i..i + needle.len()] == needle)
}

/// True for a signature dictionary, whose `/Contents` (the signature value covered by
/// `/ByteRange`) is stored unencrypted even in an encrypted document.
pub fn is_signature_dict(d: &Dict) -> bool {
    d.get("ByteRange").is_some() && matches!(d.get("Contents"), Some(Obj::Str(_))) && matches!(d.name("Type"), None | Some("Sig") | Some("DocTimeStamp"))
}

/// Returns `obj` with every string decrypted with the key of object `num gen`.
fn decrypt_value(crypt: &SecurityHandler, num: u32, gen: u16, obj: &Obj) -> Obj {
    let dict = |d: &Dict| -> Dict {
        let plain_contents = is_signature_dict(d);
        Dict(d.0.iter().map(|(k, v)| if plain_contents && &**k == "Contents" { (k.clone(), v.clone()) } else { (k.clone(), decrypt_value(crypt, num, gen, v)) }).collect())
    };
    match obj {
        Obj::Str(s) if crypt.string_cipher != Cipher::Identity => Obj::Str(Arc::from(crypt.decrypt(crypt.string_cipher, num, gen, s))),
        Obj::Array(a) => Obj::Array(Arc::new(a.iter().map(|o| decrypt_value(crypt, num, gen, o)).collect())),
        Obj::Dict(d) => Obj::Dict(Arc::new(dict(d))),
        Obj::Stream(s) => Obj::Stream(Arc::new(Stream { dict: dict(&s.dict), start: s.start, len: s.len, crypt_id: Some((num, gen)) })),
        other => other.clone(),
    }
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

fn is_valid_root_entry(d: &Dict) -> bool {
    matches!(d.get("Root"), Some(Obj::Ref(_, _) | Obj::Dict(_)))
}

fn merge_missing_entries(target: &mut Dict, fallback: &Dict) {
    for (k, v) in &fallback.0 {
        if target.get(k).is_none() {
            target.0.push((k.clone(), v.clone()));
        }
    }
}

/// Scans backwards for closed `trailer << ... >>` dictionaries, returning the latest one
/// that names `/Root` (with any missing entries filled from earlier trailers) and its offset.
fn find_rebuild_trailer(data: &[u8]) -> Option<(usize, Dict)> {
    let mut end = data.len();
    let mut primary: Option<(usize, Dict)> = None;
    while let Some(tp) = find_last(&data[..end], b"trailer") {
        end = tp;
        if tp > 0 && super::object::is_regular(data[tp - 1]) {
            continue;
        }
        if tp + 7 >= data.len() || super::object::is_regular(data[tp + 7]) {
            continue;
        }
        let mut lx = Lexer::new(data, tp + 7);
        let Some(d) = lx.parse_closed_dict(true) else { continue };
        if let Some((_, ref mut t)) = primary {
            merge_missing_entries(t, &d);
        } else if is_valid_root_entry(&d) {
            primary = Some((tp, d));
        }
    }
    primary
}

#[derive(Clone, Default)]
struct PageInherit {
    resources: Option<Obj>,
    media: Option<[f64; 4]>,
    crop: Option<[f64; 4]>,
    rotate: i32,
}

impl Document {
    /// Opens an unencrypted document, or an encrypted one whose user password is empty.
    pub fn open(data: Vec<u8>) -> Result<Document, String> {
        Document::open_with_password(data, None).map_err(|e| e.to_string())
    }

    /// Opens a document, decrypting it with `password` (user or owner password) when it is
    /// encrypted. With `None` the empty password is tried, which transparently unlocks
    /// documents that only carry an owner password; otherwise `OpenError::PasswordRequired`
    /// asks the caller to prompt.
    pub fn open_with_password(data: Vec<u8>, password: Option<&str>) -> Result<Document, OpenError> {
        let hdr = find_first(&data[..data.len().min(1024)], b"%PDF-", 0)
            .ok_or_else(|| OpenError::InvalidFormat("not a PDF file (missing %PDF- header)".into()))?;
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
            crypt: None,
            encrypt_obj: None,
        };
        let mut ok = doc.load_xref().is_ok() && is_valid_root_entry(&doc.trailer);
        if ok {
            // Authentication failures are final: rebuilding the xref cannot fix a password.
            match doc.setup_encryption(password) {
                Ok(()) => ok = doc.load_pages().is_ok() && !doc.pages.is_empty(),
                Err(e @ (OpenError::PasswordRequired | OpenError::WrongPassword | OpenError::UnsupportedEncryption(_))) => return Err(e),
                Err(_) => ok = false,
            }
        }
        if !ok {
            doc.crypt = None;
            doc.encrypt_obj = None;
            doc.rebuild_xref(password)?;
            doc.cache.lock().unwrap().clear();
            doc.objstms.lock().unwrap().clear();
            doc.pages.clear();
            doc.load_pages()?;
            doc.rebuilt = true;
        }
        if doc.pages.is_empty() {
            return Err(OpenError::InvalidFormat("document has no pages".into()));
        }
        Ok(doc)
    }

    // ------------------------------------------------------------ encryption

    /// Reads the trailer's `/Encrypt` dictionary (if any) and authenticates `password`.
    /// On success every object loaded from now on is decrypted transparently.
    fn setup_encryption(&mut self, password: Option<&str>) -> Result<(), OpenError> {
        self.crypt = None;
        self.encrypt_obj = None;
        let Some(entry) = self.trailer.get("Encrypt").cloned() else { return Ok(()) };
        let enc = self.resolve(&entry);
        if enc.is_null() {
            return Ok(());
        }
        let Obj::Dict(enc) = enc else {
            return Err(OpenError::Other("invalid /Encrypt dictionary".into()));
        };
        let id0: Vec<u8> = match self.get(&self.trailer, "ID") {
            Obj::Array(a) => a.first().map(|o| self.resolve(o)).and_then(|o| o.as_str().map(|s| s.to_vec())).unwrap_or_default(),
            _ => Vec::new(),
        };
        let handler = SecurityHandler::open(&enc, &id0, password, &|o: &Obj| self.resolve(o))?;
        // Whatever was cached while bootstrapping was parsed without decryption.
        self.cache.lock().unwrap().clear();
        self.objstms.lock().unwrap().clear();
        if let Obj::Ref(n, _) = entry {
            self.encrypt_obj = Some(n);
        }
        self.crypt = Some(Arc::new(handler));
        Ok(())
    }

    /// The security handler of an encrypted document (`None` when the file is not encrypted).
    pub fn encryption(&self) -> Option<&SecurityHandler> {
        self.crypt.as_deref()
    }

    /// Decrypts the strings of a freshly parsed top-level object and tags its stream (if any)
    /// with the object identity needed to decrypt the stream data lazily.
    fn decrypt_object(&self, num: u32, gen: u16, obj: Obj) -> Obj {
        let Some(crypt) = &self.crypt else { return obj };
        // Never encrypted: the /Encrypt dictionary itself and cross-reference streams.
        if self.encrypt_obj == Some(num) || obj.as_stream().is_some_and(|s| s.dict.name("Type") == Some("XRef")) {
            return obj;
        }
        decrypt_value(crypt, num, gen, &obj)
    }

    /// Decides how the raw bytes of `s` are encrypted: the cipher plus, when the stream names
    /// an explicit `/Crypt` filter that is not the first of its chain, that filter's index.
    fn stream_crypt(&self, s: &Stream) -> Option<(Cipher, (u32, u16), usize)> {
        let crypt = self.crypt.as_ref()?;
        let id = s.crypt_id?;
        if s.dict.name("Type") == Some("XRef") {
            return None;
        }
        let filter = s.dict.get("Filter").or_else(|| s.dict.get("F")).map(|f| self.resolve(f)).unwrap_or(Obj::Null);
        let names: Vec<Obj> = match &filter {
            Obj::Array(a) => a.iter().map(|o| self.resolve(o)).collect(),
            Obj::Null => Vec::new(),
            other => vec![other.clone()],
        };
        if let Some(pos) = names.iter().position(|n| n.as_name() == Some("Crypt")) {
            let parms = s.dict.get("DecodeParms").or_else(|| s.dict.get("DP")).map(|f| self.resolve(f)).unwrap_or(Obj::Null);
            let parm = match &parms {
                Obj::Array(a) => a.get(pos).map(|o| self.resolve(o)).unwrap_or(Obj::Null),
                other if names.len() == 1 || pos == 0 => other.clone(),
                _ => Obj::Null,
            };
            // A /Crypt filter without a /Name selects the /Identity filter.
            let cipher = parm.as_dict().and_then(|d| self.get_name(d, "Name")).map(|n| crypt.named_cipher(&n)).unwrap_or(Cipher::Identity);
            return Some((cipher, id, pos));
        }
        if !crypt.encrypt_metadata && s.dict.name("Type") == Some("Metadata") {
            return None;
        }
        Some((crypt.stream_cipher, id, 0))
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
            let parse_uint = |d: &[u8], pos: &mut usize| -> Option<i64> {
                while *pos < d.len() && super::object::is_white(d[*pos]) {
                    *pos += 1;
                }
                let start = *pos;
                let mut v = 0i64;
                while *pos < d.len() && d[*pos].is_ascii_digit() {
                    v = v.saturating_mul(10).saturating_add((d[*pos] - b'0') as i64);
                    *pos += 1;
                }
                (*pos > start).then_some(v)
            };
            loop {
                lx.skip_ws();
                if data[lx.pos..].starts_with(b"trailer") {
                    lx.pos += 7;
                    return lx.parse_closed_dict(true).ok_or_else(|| "bad trailer".into());
                }
                let Some(start) = parse_uint(data, &mut lx.pos) else {
                    return Err("unexpected token in xref table".into());
                };
                let Some(count) = parse_uint(data, &mut lx.pos) else {
                    return Err("bad xref subsection".into());
                };
                let end_num = (start + count) as usize;
                if end_num <= 10_000_000 && self.xref.len() < end_num {
                    self.xref.resize(end_num, XrefEntry::Free);
                }
                for i in 0..count {
                    let Some(off) = parse_uint(data, &mut lx.pos) else {
                        return Err("bad xref entry".into());
                    };
                    let gen = parse_uint(data, &mut lx.pos).unwrap_or(0).clamp(0, 65535) as u16;
                    while lx.pos < data.len() && super::object::is_white(data[lx.pos]) {
                        lx.pos += 1;
                    }
                    let kind = data.get(lx.pos).copied();
                    match kind {
                        Some(b'n') => {
                            lx.pos += 1;
                            if off > 0 {
                                self.set_entry((start + i) as usize, XrefEntry::Offset { offset: off as usize, gen });
                            }
                        }
                        Some(b'f') => {
                            lx.pos += 1;
                        }
                        _ => return Err("bad xref entry kind".into()),
                    }
                }
            }
        }
        // Cross-reference stream.
        let (_, _, obj) = self.parse_indirect_at(offset).ok_or("bad xref stream object")?;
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
                    1 => self.set_entry(num, XrefEntry::Offset { offset: f2 as usize, gen: f3.min(65535) as u16 }),
                    2 => self.set_entry(num, XrefEntry::Compressed { stm: f2 as u32, idx: f3 as u32 }),
                    _ => {}
                }
            }
        }
        Ok(stream.dict.clone())
    }

    /// Fallback for damaged files: scan the whole file for `N G obj` markers.
    ///
    /// Recovery requires a real trailer dictionary naming `/Root` (either after a `trailer`
    /// keyword or in an `/Type /XRef` stream). Scanning for a bare `/Type /Catalog` object
    /// without a trailer is rejected so truncated files fail rather than opening half-broken.
    fn rebuild_xref(&mut self, password: Option<&str>) -> Result<(), OpenError> {
        let data = self.data.clone();
        self.xref.clear();
        let mut offsets: HashMap<u32, (usize, u16)> = HashMap::new();
        let mut i = 0;
        let n = data.len();
        while let Some(p) = find_first(&data, b"obj", i) {
            i = p + 3;
            if p >= 3 && &data[p - 3..p] == b"end" {
                continue;
            }
            if p + 3 < n && super::object::is_regular(data[p + 3]) {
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
            let gen = std::str::from_utf8(&data[q..gen_end]).unwrap_or("").parse::<u16>().unwrap_or(0);
            if !back_ws(&mut q) {
                continue;
            }
            let num_end = q;
            if !back_digits(&mut q) {
                continue;
            }
            if q > 0 && super::object::is_regular(data[q - 1]) {
                continue;
            }
            if let Ok(num) = std::str::from_utf8(&data[q..num_end]).unwrap_or("").parse::<u32>() {
                if num <= 10_000_000 {
                    offsets.insert(num, (q, gen));
                }
            }
            if i >= n {
                break;
            }
        }
        if offsets.is_empty() {
            return Err(OpenError::InvalidFormat("no objects found while rebuilding xref".into()));
        }
        let max = *offsets.keys().max().unwrap() as usize;
        self.xref = vec![XrefEntry::Free; max + 1];
        for (&num, &(offset, gen)) in &offsets {
            self.xref[num as usize] = XrefEntry::Offset { offset, gen };
        }
        // First pass (dictionaries only, in file-offset order): locate cross-reference stream
        // trailers and object streams.
        let mut by_offset: Vec<(usize, u32)> = offsets.iter().map(|(&num, &(off, _))| (off, num)).collect();
        by_offset.sort_unstable();
        let mut xref_trailers: Vec<(usize, Dict)> = Vec::new();
        let mut objstm_entries: Vec<(usize, u32)> = Vec::new();
        for (off, num) in by_offset {
            let obj = match self.parse_indirect_at(off) {
                Some((parsed_num, _, o)) if parsed_num == num => o,
                _ => continue,
            };
            let Some(d) = obj.as_dict() else { continue };
            match d.name("Type") {
                Some("XRef") if obj.as_stream().is_some() => xref_trailers.push((off, d.clone())),
                Some("ObjStm") if obj.as_stream().is_some() => objstm_entries.push((off, num)),
                _ => {}
            }
        }
        let mut xref_trailer: Option<(usize, Dict)> = None;
        for (off, d) in xref_trailers.into_iter().rev() {
            if let Some((_, ref mut t)) = xref_trailer {
                merge_missing_entries(t, &d);
            } else if is_valid_root_entry(&d) {
                xref_trailer = Some((off, d));
            }
        }
        let classic_trailer = find_rebuild_trailer(&data);
        let trailer = match (classic_trailer, xref_trailer) {
            (Some((tc, mut c)), Some((tx, mut x))) => {
                if tc >= tx {
                    merge_missing_entries(&mut c, &x);
                    c
                } else {
                    merge_missing_entries(&mut x, &c);
                    x
                }
            }
            (Some((_, c)), None) => c,
            (None, Some((_, x))) => x,
            (None, None) => {
                return Err(OpenError::InvalidFormat("damaged PDF: missing trailer dictionary with /Root".into()));
            }
        };
        // Object streams of an encrypted file can only be read once the key is known.
        self.trailer = trailer;
        self.setup_encryption(password)?;
        // Second pass (newest object streams first): register objects living inside object streams.
        for (stm_off, num) in objstm_entries.into_iter().rev() {
            let Obj::Stream(s) = self.get_object(num) else { continue };
            let Some(os) = self.parse_objstm(&s) else { continue };
            for (idx, (onum, _)) in os.index.iter().enumerate() {
                let onum = *onum as usize;
                if onum > 10_000_000 {
                    continue;
                }
                if self.xref.len() <= onum {
                    self.xref.resize(onum + 1, XrefEntry::Free);
                }
                let replace = match self.xref[onum] {
                    XrefEntry::Free => true,
                    XrefEntry::Offset { offset, .. } => stm_off > offset,
                    XrefEntry::Compressed { .. } => false,
                };
                if replace {
                    self.xref[onum] = XrefEntry::Compressed { stm: num, idx: idx as u32 };
                }
            }
        }
        Ok(())
    }

    // --------------------------------------------------------------- objects

    /// Parses `N G obj ... endobj` at a file offset. Nothing is decrypted here.
    fn parse_indirect_at(&self, offset: usize) -> Option<(u32, u16, Obj)> {
        let data = &self.data[..];
        if offset >= data.len() {
            return None;
        }
        let mut lx = Lexer::new(data, offset);
        let num = match lx.next() {
            Token::Int(n) if n >= 0 => n as u32,
            _ => return None,
        };
        let gen = match lx.next() {
            Token::Int(g) => g.clamp(0, 65535) as u16,
            _ => return None,
        };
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
                return Some((num, gen, Obj::Stream(Arc::new(Stream { dict: (**d).clone(), start, len: len as usize, crypt_id: None }))));
            }
        }
        let _ = save;
        Some((num, gen, obj))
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
            // The object key is derived from the number and generation the xref table lists.
            XrefEntry::Offset { offset, gen } => match self.parse_indirect_at(offset) {
                Some((parsed_num, _, o)) if parsed_num == num => self.decrypt_object(num, gen, o),
                _ => Obj::Null,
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

    /// Cross-reference entry of object `num` (`Free` when unknown).
    pub fn xref_entry(&self, num: u32) -> XrefEntry {
        self.xref.get(num as usize).copied().unwrap_or(XrefEntry::Free)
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

    /// The stream's bytes as stored in the file, without any decryption.
    fn file_stream<'a>(&'a self, s: &Stream) -> &'a [u8] {
        let end = (s.start + s.len).min(self.data.len());
        &self.data[s.start.min(end)..end]
    }

    /// The still filter-encoded bytes of a stream, decrypted when the document is encrypted
    /// (borrowed straight from the file buffer otherwise).
    pub fn raw_stream<'a>(&'a self, s: &Stream) -> Cow<'a, [u8]> {
        let raw = self.file_stream(s);
        match (&self.crypt, self.stream_crypt(s)) {
            // An explicit /Crypt filter further down the chain is applied by `decode_stream`.
            (Some(crypt), Some((cipher, (num, gen), 0))) if cipher != Cipher::Identity => Cow::Owned(crypt.decrypt(cipher, num, gen, raw)),
            _ => Cow::Borrowed(raw),
        }
    }

    /// Applies the stream's filter chain. A trailing image codec (DCTDecode, JPXDecode,
    /// JBIG2Decode) is left encoded for the image decoder; CCITTFaxDecode is decoded here to
    /// packed 1-bit scan lines.
    pub fn decode_stream(&self, s: &Stream) -> Vec<u8> {
        let raw_bytes = self.raw_stream(s);
        let raw: &[u8] = &raw_bytes;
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
                    ccitt::decode(input, &cp)
                }
                // Position 0 was already handled by `raw_stream`.
                "Crypt" => match (&self.crypt, self.stream_crypt(s)) {
                    (Some(crypt), Some((cipher, (num, gen), pos))) if pos == i && i > 0 => crypt.decrypt(cipher, num, gen, input),
                    _ => input.to_vec(),
                },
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

    fn load_pages(&mut self) -> Result<(), OpenError> {
        let root = self
            .get_dict(&self.trailer, "Root")
            .ok_or_else(|| OpenError::InvalidFormat("missing document catalog".into()))?;
        let pages_ref = root
            .get("Pages")
            .cloned()
            .ok_or_else(|| OpenError::InvalidFormat("catalog has no /Pages".into()))?;
        let mut out = Vec::new();
        let mut ancestors: HashSet<u32> = HashSet::new();
        let mut visited_pages: HashSet<u32> = HashSet::new();
        self.collect_pages(
            &pages_ref,
            PageInherit::default(),
            0,
            true,
            &mut ancestors,
            &mut visited_pages,
            &mut out,
        )?;
        if out.is_empty() {
            return Err(OpenError::InvalidFormat("document has no pages".into()));
        }
        self.pages = out;
        Ok(())
    }

    fn collect_pages(
        &self,
        node: &Obj,
        mut inh: PageInherit,
        depth: u32,
        is_root: bool,
        ancestors: &mut HashSet<u32>,
        visited_pages: &mut HashSet<u32>,
        out: &mut Vec<PageInfo>,
    ) -> Result<usize, OpenError> {
        if depth > 64 {
            return Err(OpenError::InvalidFormat("page tree exceeds maximum depth".into()));
        }
        let obj_num = match node {
            Obj::Ref(n, _) => {
                if !ancestors.insert(*n) {
                    return Err(OpenError::InvalidFormat(format!("cycle in page tree at object {n}")));
                }
                Some(*n)
            }
            _ => None,
        };
        let res = (|| {
            let Obj::Dict(d) = self.resolve(node) else {
                return Err(OpenError::InvalidFormat("missing or invalid page tree object".into()));
            };
            if let Some(r) = d.get("Resources") {
                inh.resources = Some(r.clone());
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
            if is_root && !is_pages {
                return Err(OpenError::InvalidFormat("invalid /Pages root node".into()));
            }
            if is_pages {
                if let Some(n) = obj_num {
                    if !visited_pages.insert(n) {
                        return Err(OpenError::InvalidFormat(format!("duplicate /Pages node at object {n}")));
                    }
                }
                let Some(k) = kids.as_array() else {
                    return Err(OpenError::InvalidFormat("page tree node is missing /Kids array".into()));
                };
                let declared_count = match d.get("Count") {
                    Some(c) => match self.resolve(c).as_int() {
                        Some(v) if v >= 0 => Some(v as usize),
                        _ => return Err(OpenError::InvalidFormat("invalid /Count in page tree node".into())),
                    },
                    None => None,
                };
                let mut resolved_leaves = 0usize;
                for kid in k {
                    resolved_leaves += self.collect_pages(kid, inh.clone(), depth + 1, false, ancestors, visited_pages, out)?;
                }
                if let Some(expected) = declared_count {
                    if resolved_leaves != expected {
                        return Err(OpenError::InvalidFormat(format!(
                            "page tree /Count mismatch: declared {expected}, resolved {resolved_leaves}"
                        )));
                    }
                }
                Ok(resolved_leaves)
            } else {
                match d.name("Type") {
                    Some("Page") => {}
                    Some(other) => {
                        return Err(OpenError::InvalidFormat(format!("unexpected /Type /{other} in page tree")));
                    }
                    None => {
                        if d.get("Parent").is_none()
                            && d.get("MediaBox").is_none()
                            && d.get("Contents").is_none()
                            && d.get("Resources").is_none()
                        {
                            return Err(OpenError::InvalidFormat("invalid page dictionary".into()));
                        }
                    }
                }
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
                let obj_ref = match node {
                    Obj::Ref(n, g) => Some((*n, *g)),
                    _ => None,
                };
                out.push(PageInfo {
                    dict: d.clone(),
                    resources: inh.resources.clone(),
                    media_box: media,
                    crop_box: crop,
                    rotate: inh.rotate,
                    user_unit,
                    obj_ref,
                });
                Ok(1)
            }
        })();
        if let Some(n) = obj_num {
            ancestors.remove(&n);
        }
        res
    }

    /// Lazily resolves a page's `/Resources` dictionary (own or inherited).
    pub fn page_resources(&self, page: &PageInfo) -> Option<Arc<Dict>> {
        let obj = page.resources.as_ref()?;
        match self.resolve(obj) {
            Obj::Dict(d) => Some(d),
            _ => None,
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn build_classic_pdf(objects: &[(u32, String)], root: u32) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let max_num = objects.iter().map(|(n, _)| *n).max().unwrap_or(0);
        let mut offsets = vec![None; max_num as usize + 1];
        for (num, body) in objects {
            offsets[*num as usize] = Some(out.len());
            out.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", max_num + 1).as_bytes());
        for off in &offsets[1..] {
            match off {
                Some(o) => out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes()),
                None => out.extend_from_slice(b"0000000000 65535 f \n"),
            }
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} /Root {root} 0 R >>\nstartxref\n{xref}\n%%EOF\n", max_num + 1).as_bytes(),
        );
        out
    }

    /// Builds a valid `pages`-page PDF where objects 3..=pages+2 are `/Page` dicts
    /// followed by content streams (matching the layout of Marco's 100-page fixture).
    fn multi_page_pdf(pages: usize) -> Vec<u8> {
        let mut objects = Vec::with_capacity(2 + pages * 2);
        objects.push((1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()));
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 3 + i)).collect();
        objects.push((2, format!("<< /Type /Pages /Count {pages} /Kids [{}] >>", kids.join(" "))));
        let first_stream = 3 + pages;
        for i in 0..pages {
            objects.push((
                (3 + i) as u32,
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> /Contents {} 0 R >>",
                    first_stream + i
                ),
            ));
        }
        for i in 0..pages {
            let content = format!("0 0 0 rg 10 10 50 50 re f % page {}\n", i + 1);
            objects.push((
                (first_stream + i) as u32,
                format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
            ));
        }
        build_classic_pdf(&objects, 1)
    }

    #[test]
    fn truncated_100_page_pdf_fails_instead_of_returning_blank_pages() {
        let full = multi_page_pdf(100);
        assert_eq!(Document::open_with_password(full.clone(), None).unwrap().pages.len(), 100);

        // First 3,000 bytes: contains catalog, /Pages (/Count 100), and ~13 page dicts,
        // while the remaining page objects, streams, xref, and trailer are cut off.
        let truncated_3k = full[..3000].to_vec();
        assert!(matches!(
            Document::open_with_password(truncated_3k, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Truncated right after /Pages (no page objects at all).
        let after_pages = find_first(&full, b"3 0 obj", 0).unwrap();
        assert!(matches!(
            Document::open_with_password(full[..after_pages].to_vec(), None),
            Err(OpenError::InvalidFormat(_))
        ));
    }

    #[test]
    fn rebuild_requires_closed_trailer_with_root() {
        let full = multi_page_pdf(2);
        let trailer_pos = find_last(&full, b"trailer").unwrap();

        // All objects present, but trailer and xref are stripped completely.
        let no_trailer = full[..trailer_pos].to_vec();
        assert!(matches!(
            Document::open_with_password(no_trailer, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Trailer dictionary truncated before closing `>>` (both without and with a valid `startxref`).
        let mut half_trailer = full[..trailer_pos].to_vec();
        half_trailer.extend_from_slice(b"trailer\n<< /Size 7 /Root 1 0 R");
        assert!(matches!(
            Document::open_with_password(half_trailer, None),
            Err(OpenError::InvalidFormat(_))
        ));

        let mut unclosed_with_startxref = full.clone();
        let close_pos = find_last(&unclosed_with_startxref, b">>").unwrap();
        unclosed_with_startxref.splice(close_pos..close_pos + 2, *b"  ");
        assert!(matches!(
            Document::open_with_password(unclosed_with_startxref, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Trailer present and closed, but missing `/Root`.
        let mut no_root_trailer = full[..trailer_pos].to_vec();
        no_root_trailer.extend_from_slice(b"trailer\n<< /Size 7 >>\nstartxref\n0\n%%EOF\n");
        assert!(matches!(
            Document::open_with_password(no_root_trailer, None),
            Err(OpenError::InvalidFormat(_))
        ));
    }

    #[test]
    fn missing_page_objects_and_count_mismatches_are_rejected() {
        // Valid trailer, but `/Kids` references object 4 which does not exist anywhere in the file.
        let missing_kid = build_classic_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
                (2, "<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>".to_string()),
                (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string()),
            ],
            1,
        );
        assert!(matches!(
            Document::open_with_password(missing_kid, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Valid trailer and every kid resolves, but `/Count` disagrees with the resolved leaves.
        let wrong_count = build_classic_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
                (2, "<< /Type /Pages /Count 5 /Kids [3 0 R 4 0 R] >>".to_string()),
                (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string()),
                (4, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string()),
            ],
            1,
        );
        assert!(matches!(
            Document::open_with_password(wrong_count, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Kid points to a non-page dictionary (`/Type /Font`).
        let wrong_type = build_classic_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
                (2, "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_string()),
                (3, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string()),
            ],
            1,
        );
        assert!(matches!(
            Document::open_with_password(wrong_type, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Cycle in page tree.
        let cyclic = build_classic_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
                (2, "<< /Type /Pages /Count 1 /Kids [2 0 R] >>".to_string()),
            ],
            1,
        );
        assert!(matches!(
            Document::open_with_password(cyclic, None),
            Err(OpenError::InvalidFormat(_))
        ));
    }

    #[test]
    fn truncated_linearized_style_pdf_with_early_trailer_still_fails() {
        // Simulates a linearized PDF truncated after page 1: a complete trailer with /Root
        // already appeared early in the file, but /Pages declares 100 pages and 99 are missing.
        let mut data = b"%PDF-1.4\n".to_vec();
        data.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let kids: Vec<String> = (3..=102).map(|n| format!("{n} 0 R")).collect();
        data.extend_from_slice(format!("2 0 obj\n<< /Type /Pages /Count 100 /Kids [{}] >>\nendobj\n", kids.join(" ")).as_bytes());
        data.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");
        data.extend_from_slice(b"trailer\n<< /Size 103 /Root 1 0 R /Prev 999999 >>\nstartxref\n0\n%%EOF\n");
        assert!(matches!(
            Document::open_with_password(data, None),
            Err(OpenError::InvalidFormat(_))
        ));
    }

    #[test]
    fn bad_xref_offsets_still_repair_with_rebuilt_true() {
        let full = multi_page_pdf(3);

        // Case 1: wrong startxref offset, trailer intact.
        let sx_pos = find_last(&full, b"startxref").unwrap();
        let mut bad_startxref = full[..sx_pos].to_vec();
        bad_startxref.extend_from_slice(b"startxref\n12\n%%EOF\n");
        let doc = Document::open_with_password(bad_startxref, None).expect("repairs bad startxref");
        assert!(doc.rebuilt);
        assert_eq!(doc.pages.len(), 3);

        // Case 2: valid startxref and xref syntax, but shifted/wrong offsets inside the xref table.
        let mut shifted = b"   garbage prefix   ".to_vec();
        shifted.extend_from_slice(&full);
        let doc = Document::open_with_password(shifted, None).expect("repairs shifted xref offsets");
        assert!(doc.rebuilt);
        assert_eq!(doc.pages.len(), 3);
        assert!(!doc.page_content(&doc.pages[0]).is_empty());

        // Case 3: xref-stream PDF (no `trailer` keyword) with corrupted startxref.
        let mut xpdf = b"%PDF-1.5\n".to_vec();
        let o1 = xpdf.len();
        xpdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let o2 = xpdf.len();
        xpdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Count 1 /Kids [3 0 R] >>\nendobj\n");
        let o3 = xpdf.len();
        xpdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");
        let _ = (o1, o2, o3);
        // XRef stream with dummy bytes (startxref points to garbage so rebuild must recover from its dict).
        let stream_body = [0u8; 4];
        xpdf.extend_from_slice(
            format!(
                "4 0 obj\n<< /Type /XRef /Size 5 /W [1 2 1] /Root 1 0 R /Length {} >>\nstream\n",
                stream_body.len()
            )
            .as_bytes(),
        );
        xpdf.extend_from_slice(&stream_body);
        xpdf.extend_from_slice(b"\nendstream\nendobj\nstartxref\n7\n%%EOF\n");
        let doc = Document::open_with_password(xpdf, None).expect("repairs xref-stream PDF");
        assert!(doc.rebuilt);
        assert_eq!(doc.pages.len(), 1);
    }

    #[test]
    fn object_stream_pdf_fails_when_truncated_and_repairs_when_startxref_corrupted() {
        // Mirrors issue #13 (`qpdf --object-streams=generate`): Catalog, /Pages, and all /Page
        // dicts live inside a single ObjStm near the start of the file, followed by content
        // streams and a trailing /Type /XRef stream.
        let pages = 20usize;
        let mut stm_index = String::new();
        let mut stm_bodies = String::new();
        let mut push_compressed = |num: u32, body: &str| {
            let off = stm_bodies.len();
            stm_index.push_str(&format!("{num} {off} "));
            stm_bodies.push_str(body);
            stm_bodies.push('\n');
        };
        push_compressed(1, "<< /Type /Catalog /Pages 2 0 R >>");
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 3 + i)).collect();
        push_compressed(2, &format!("<< /Type /Pages /Count {pages} /Kids [{}] >>", kids.join(" ")));
        let first_content = 3 + pages;
        for i in 0..pages {
            push_compressed(
                (3 + i) as u32,
                &format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> /Contents {} 0 R >>",
                    first_content + i
                ),
            );
        }
        let objstm_num = (first_content + pages) as u32;
        let xref_num = objstm_num + 1;
        let first = stm_index.len();
        let objstm_payload = format!("{stm_index}{stm_bodies}");

        let mut out = b"%PDF-1.5\n".to_vec();
        out.extend_from_slice(
            format!(
                "{objstm_num} 0 obj\n<< /Type /ObjStm /N {} /First {first} /Length {} >>\nstream\n{objstm_payload}endstream\nendobj\n",
                2 + pages,
                objstm_payload.len()
            )
            .as_bytes(),
        );
        for i in 0..pages {
            let content = format!("0 0 0 rg 10 10 50 50 re f % page {}\n", i + 1);
            out.extend_from_slice(
                format!(
                    "{} 0 obj\n<< /Length {} >>\nstream\n{content}endstream\nendobj\n",
                    first_content + i,
                    content.len()
                )
                .as_bytes(),
            );
        }
        let xref_pos = out.len();
        let dummy_xref = [0u8; 4];
        out.extend_from_slice(
            format!(
                "{xref_num} 0 obj\n<< /Type /XRef /Size {} /W [1 2 1] /Root 1 0 R /Length {} >>\nstream\n",
                xref_num + 1,
                dummy_xref.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&dummy_xref);
        out.extend_from_slice(b"\nendstream\nendobj\nstartxref\n123\n%%EOF\n");

        // Truncated before the trailing /Type /XRef stream: even though the ObjStm has all 20
        // page dicts, there is no trailer so open must fail with InvalidFormat.
        let truncated = out[..xref_pos - 20].to_vec();
        assert!(matches!(
            Document::open_with_password(truncated, None),
            Err(OpenError::InvalidFormat(_))
        ));

        // Complete file with corrupted startxref (`123`): rebuild finds the /Type /XRef dict,
        // unpacks the ObjStm, and recovers all 20 pages with their content streams intact.
        let doc = Document::open_with_password(out, None).expect("repairs ObjStm PDF with bad startxref");
        assert!(doc.rebuilt);
        assert_eq!(doc.pages.len(), pages);
        assert!(!doc.page_content(&doc.pages[pages - 1]).is_empty());
    }
}
