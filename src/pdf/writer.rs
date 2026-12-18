//! PDF serialization: rewrites an open document as a password-protected file.
//!
//! Every object reachable from the catalog and the information dictionary is written again as
//! a plain top-level indirect object (objects that lived in `/ObjStm` object streams are
//! expanded), renumbered compactly, followed by a classic cross-reference table and a trailer
//! carrying a fresh `/ID` and the new `/Encrypt` dictionary. Stream data is copied as stored
//! (still filter-encoded) and every string and stream is encrypted with the new handler.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use super::crypto::{Scheme, SecurityHandler};
use super::document::{is_signature_dict, Document};
use super::object::{is_delim, name_to_bytes, Dict, Obj, Stream};

/// Encryption algorithm of an exported document.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EncryptionAlgo {
    /// AES-256 (V=5, R=6, ISO 32000-2): the default.
    Aes256,
    /// AES-128 (V=4, R=4, PDF 1.6): for readers that predate AES-256.
    Aes128,
    /// RC4 128 bit (V=2, R=3): legacy, only produced by the test-suite.
    #[cfg(test)]
    Rc4_128,
    /// RC4 40 bit (V=1, R=2): legacy, only produced by the test-suite.
    #[cfg(test)]
    Rc4_40,
}

impl EncryptionAlgo {
    pub fn label(self) -> &'static str {
        match self {
            EncryptionAlgo::Aes256 => "AES-256",
            EncryptionAlgo::Aes128 => "AES-128",
            #[cfg(test)]
            EncryptionAlgo::Rc4_128 => "RC4-128",
            #[cfg(test)]
            EncryptionAlgo::Rc4_40 => "RC4-40",
        }
    }

    /// Parses a command-line name (`aes256`, `aes-128`, ...).
    pub fn parse(s: &str) -> Option<EncryptionAlgo> {
        match s.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "aes256" | "256" => Some(EncryptionAlgo::Aes256),
            "aes128" | "128" => Some(EncryptionAlgo::Aes128),
            _ => None,
        }
    }

    pub fn scheme(self) -> Scheme {
        match self {
            EncryptionAlgo::Aes256 => Scheme::Aes256,
            EncryptionAlgo::Aes128 => Scheme::Aes128,
            #[cfg(test)]
            EncryptionAlgo::Rc4_128 => Scheme::Rc4_128,
            #[cfg(test)]
            EncryptionAlgo::Rc4_40 => Scheme::Rc4_40,
        }
    }

    /// Lowest PDF version whose readers understand the scheme.
    fn min_version(self) -> f32 {
        match self {
            EncryptionAlgo::Aes256 => 1.7,
            EncryptionAlgo::Aes128 => 1.6,
            #[cfg(test)]
            _ => 1.4,
        }
    }
}

/// What a reader that opened the document with the user password may do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PdfPermissions {
    /// Printing (also at full quality).
    pub allow_print: bool,
    /// Copying or extracting text and graphics.
    pub allow_copy: bool,
    /// Changing the contents and assembling pages.
    pub allow_modify: bool,
    /// Adding or changing annotations and filling in form fields.
    pub allow_annotations: bool,
}

impl Default for PdfPermissions {
    fn default() -> Self {
        PdfPermissions { allow_print: true, allow_copy: true, allow_modify: true, allow_annotations: true }
    }
}

impl PdfPermissions {
    /// The `/P` value (ISO 32000-1 Table 22): bits 1-2 clear, 7-8 and 13-32 set.
    pub fn to_flags(self) -> i32 {
        // Bit 10 (extraction for accessibility) is deprecated and always set.
        let mut p: u32 = 0xFFFF_F0C0 | (1 << 9);
        if self.allow_print {
            p |= (1 << 2) | (1 << 11);
        }
        if self.allow_modify {
            p |= (1 << 3) | (1 << 10);
        }
        if self.allow_copy {
            p |= 1 << 4;
        }
        if self.allow_annotations {
            p |= (1 << 5) | (1 << 8);
        }
        p as i32
    }

    pub fn from_flags(p: i32) -> PdfPermissions {
        let bit = |n: u32| p as u32 & (1 << (n - 1)) != 0;
        PdfPermissions { allow_print: bit(3), allow_modify: bit(4), allow_copy: bit(5), allow_annotations: bit(6) }
    }
}

/// Parameters of a password-protected export.
#[derive(Clone)]
pub struct EncryptOptions {
    /// Password required to open the document (may be empty when only permissions are wanted).
    pub user_password: String,
    /// Password that grants full access. When empty a random one is generated, so that the
    /// permissions cannot be lifted by anybody.
    pub owner_password: String,
    pub permissions: PdfPermissions,
    pub algorithm: EncryptionAlgo,
}

/// Buffers the random source: a document can need one IV per string.
struct Entropy<'a> {
    rng: &'a mut dyn FnMut(&mut [u8]),
    pool: Vec<u8>,
    pos: usize,
}

impl Entropy<'_> {
    fn fill(&mut self, out: &mut [u8]) {
        for b in out.iter_mut() {
            if self.pos == self.pool.len() {
                self.pool.resize(4096, 0);
                (self.rng)(&mut self.pool);
                self.pos = 0;
            }
            *b = self.pool[self.pos];
            // Never keep handed-out randomness around.
            self.pool[self.pos] = 0;
            self.pos += 1;
        }
    }

    fn iv(&mut self) -> [u8; 16] {
        let mut iv = [0u8; 16];
        self.fill(&mut iv);
        iv
    }
}

fn is_structural_stream(obj: &Obj) -> bool {
    matches!(obj, Obj::Stream(s) if matches!(s.dict.name("Type"), Some("XRef") | Some("ObjStm")))
}

/// Indirect references inside `obj`, in document order. The `/Length` of a stream is skipped:
/// it is always rewritten as a direct number.
fn collect_refs(obj: &Obj, out: &mut Vec<u32>) {
    match obj {
        Obj::Ref(n, _) => out.push(*n),
        Obj::Array(a) => a.iter().for_each(|o| collect_refs(o, out)),
        Obj::Dict(d) => d.0.iter().for_each(|(_, v)| collect_refs(v, out)),
        Obj::Stream(s) => s.dict.0.iter().filter(|(k, _)| &**k != "Length").for_each(|(_, v)| collect_refs(v, out)),
        _ => {}
    }
}

fn write_name(buf: &mut Vec<u8>, name: &str) {
    buf.push(b'/');
    for b in name_to_bytes(name) {
        if b <= 32 || b >= 127 || is_delim(b) || b == b'#' {
            buf.extend_from_slice(format!("#{b:02X}").as_bytes());
        } else {
            buf.push(b);
        }
    }
}

fn write_literal_string(buf: &mut Vec<u8>, s: &[u8]) {
    buf.push(b'(');
    for &b in s {
        match b {
            b'(' | b')' | b'\\' => {
                buf.push(b'\\');
                buf.push(b);
            }
            // A bare end-of-line inside a literal string is normalised by readers.
            b'\r' => buf.extend_from_slice(b"\\r"),
            b'\n' => buf.extend_from_slice(b"\\n"),
            _ => buf.push(b),
        }
    }
    buf.push(b')');
}

fn write_hex_string(buf: &mut Vec<u8>, s: &[u8]) {
    buf.push(b'<');
    for b in s {
        buf.extend_from_slice(format!("{b:02X}").as_bytes());
    }
    buf.push(b'>');
}

fn write_real(buf: &mut Vec<u8>, r: f64) {
    if !r.is_finite() {
        buf.push(b'0');
        return;
    }
    // `Display` prints the shortest decimal that round-trips, never in exponent notation.
    let mut s = format!("{r}");
    if !s.contains('.') {
        s.push_str(".0");
    }
    buf.extend_from_slice(s.as_bytes());
}

struct Writer<'a> {
    doc: &'a Document,
    buf: Vec<u8>,
    /// Old object number -> new object number (0 = written as `null`).
    map: HashMap<u32, u32>,
    crypt: Option<(SecurityHandler, Entropy<'a>)>,
}

impl Writer<'_> {
    /// Writes a direct object. With `owner` (the new number of the enclosing indirect object)
    /// strings are encrypted; without it they are written in clear as hexadecimal strings.
    fn value(&mut self, obj: &Obj, owner: Option<u32>) {
        match obj {
            Obj::Null => self.buf.extend_from_slice(b"null"),
            Obj::Bool(b) => self.buf.extend_from_slice(if *b { b"true" } else { b"false" }),
            Obj::Int(i) => self.buf.extend_from_slice(i.to_string().as_bytes()),
            Obj::Real(r) => write_real(&mut self.buf, *r),
            Obj::Str(s) => self.string(s, owner),
            Obj::Name(n) => write_name(&mut self.buf, n),
            Obj::Array(a) => {
                self.buf.push(b'[');
                for (i, o) in a.iter().enumerate() {
                    if i > 0 {
                        self.buf.push(b' ');
                    }
                    self.value(o, owner);
                }
                self.buf.push(b']');
            }
            Obj::Dict(d) => self.dict(d, owner),
            // Streams are always indirect; a nested one can only come from a damaged file.
            Obj::Stream(s) => self.dict(&s.dict, owner),
            Obj::Ref(n, _) => match self.map.get(n).copied().unwrap_or(0) {
                0 => self.buf.extend_from_slice(b"null"),
                m => self.buf.extend_from_slice(format!("{m} 0 R").as_bytes()),
            },
        }
    }

    fn string(&mut self, s: &[u8], owner: Option<u32>) {
        match owner {
            Some(num) => {
                if let Some((crypt, entropy)) = &mut self.crypt {
                    let iv = entropy.iv();
                    let enc = crypt.encrypt(crypt.string_cipher, num, 0, s, &iv);
                    write_literal_string(&mut self.buf, &enc);
                } else {
                    write_literal_string(&mut self.buf, s);
                }
            }
            None => write_hex_string(&mut self.buf, s),
        }
    }

    fn dict(&mut self, d: &Dict, owner: Option<u32>) {
        // The signature value is covered by /ByteRange and stays unencrypted.
        let plain_contents = is_signature_dict(d);
        let mut seen: HashSet<&str> = HashSet::new();
        self.buf.extend_from_slice(b"<<");
        for (k, v) in &d.0 {
            // A dictionary must not repeat a key; readers honour the first occurrence.
            if !seen.insert(&**k) {
                continue;
            }
            write_name(&mut self.buf, k);
            self.buf.push(b' ');
            match v {
                Obj::Str(s) if plain_contents && &**k == "Contents" => write_hex_string(&mut self.buf, s),
                _ => self.value(v, owner),
            }
        }
        self.buf.extend_from_slice(b">>");
    }

    /// Writes `num 0 obj ... endobj` and returns its file offset.
    fn indirect(&mut self, num: u32, obj: &Obj, encrypt: bool) -> Result<usize, String> {
        let offset = self.buf.len();
        self.buf.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        match obj {
            Obj::Stream(s) => self.stream(num, s)?,
            other => self.value(other, encrypt.then_some(num)),
        }
        self.buf.extend_from_slice(b"\nendobj\n");
        Ok(offset)
    }

    fn stream(&mut self, num: u32, s: &Stream) -> Result<(), String> {
        let mut dict = s.dict.clone();
        dict.0.retain(|(k, _)| &**k != "Length");
        // The new handler encrypts every stream implicitly: drop explicit /Crypt filters.
        let filter = self.doc.get(&dict, "Filter");
        let names: Vec<Obj> = match &filter {
            Obj::Array(a) => a.iter().map(|o| self.doc.resolve(o)).collect(),
            Obj::Null => Vec::new(),
            other => vec![other.clone()],
        };
        if let Some(pos) = names.iter().position(|n| n.as_name() == Some("Crypt")) {
            if pos != 0 {
                return Err("filtro /Crypt in posizione non standard: esportazione non supportata".into());
            }
            let parms = match self.doc.get(&dict, "DecodeParms") {
                Obj::Array(a) => a.iter().skip(1).cloned().collect::<Vec<Obj>>(),
                _ => Vec::new(),
            };
            dict.0.retain(|(k, _)| &**k != "Filter" && &**k != "DecodeParms");
            if names.len() > 1 {
                dict.insert("Filter", Obj::Array(Arc::new(names[1..].to_vec())));
                if parms.iter().any(|p| !p.is_null()) {
                    dict.insert("DecodeParms", Obj::Array(Arc::new(parms)));
                }
            }
        }
        // Decrypted (when the source was encrypted) but still filter-encoded bytes.
        let data = self.doc.raw_stream(s);
        let out_bytes: std::borrow::Cow<'_, [u8]> = if let Some((crypt, entropy)) = &mut self.crypt {
            let iv = entropy.iv();
            let enc = crypt.encrypt(crypt.stream_cipher, num, 0, &data, &iv);
            std::borrow::Cow::Owned(enc)
        } else {
            data
        };
        dict.insert("Length", Obj::Int(out_bytes.len() as i64));
        self.dict(&dict, Some(num));
        self.buf.extend_from_slice(b"\nstream\n");
        self.buf.extend_from_slice(&out_bytes);
        self.buf.extend_from_slice(b"\nendstream");
        Ok(())
    }
}

/// The catalog with the Adobe extension level that declares AES-256 (revision 6) in a file
/// whose header version is below 2.0 (ISO 32000-1 §7.12, Adobe Supplement to ISO 32000).
fn with_aes256_extension(doc: &Document, catalog: &Dict) -> Dict {
    let mut ext = doc.get_dict(catalog, "Extensions").map(|d| (*d).clone()).unwrap_or_default();
    let level = doc.get_dict(&ext, "ADBE").and_then(|a| doc.get_int(&a, "ExtensionLevel")).unwrap_or(0);
    if level < 8 {
        let adbe = Dict(vec![(Arc::from("BaseVersion"), Obj::Name(Arc::from("1.7"))), (Arc::from("ExtensionLevel"), Obj::Int(8))]);
        ext.insert("ADBE", Obj::Dict(Arc::new(adbe)));
    }
    let mut out = catalog.clone();
    out.insert("Extensions", Obj::Dict(Arc::new(ext)));
    out
}

/// Serializes `doc` as a password-protected PDF and returns the file bytes.
///
/// `rng` must be a cryptographically secure random source: it provides the file key, the
/// salts, the `/ID` and one initialisation vector per encrypted string and stream.
pub fn write_encrypted(doc: &Document, opts: &EncryptOptions, rng: &mut dyn FnMut(&mut [u8])) -> Result<Vec<u8>, String> {
    if opts.user_password.is_empty() && opts.owner_password.is_empty() {
        return Err("serve almeno una password (utente o proprietario)".into());
    }
    let mut entropy = Entropy { rng, pool: Vec::new(), pos: 0 };

    let root = match doc.trailer.get("Root") {
        Some(Obj::Ref(n, _)) => *n,
        _ => return Err("il catalogo del documento non è un oggetto indiretto".into()),
    };
    let Obj::Dict(catalog) = doc.get_object(root) else {
        return Err("catalogo del documento non valido".into());
    };

    // Header version: at least what the encryption scheme needs.
    let original: f32 = doc.version.trim().parse().unwrap_or(0.0);
    let min = opts.algorithm.min_version();
    let version = if original > min && original < 10.0 { doc.version.trim().to_string() } else { format!("{min:.1}") };
    let catalog: Obj = if opts.algorithm == EncryptionAlgo::Aes256 && original < 2.0 { Obj::Dict(Arc::new(with_aes256_extension(doc, &catalog))) } else { Obj::Dict(catalog) };
    let fetch = |num: u32| if num == root { catalog.clone() } else { doc.get_object(num) };

    // Breadth-first walk from the catalog and the information dictionary, numbering the
    // objects in the order they are met.
    let mut map: HashMap<u32, u32> = HashMap::new();
    let mut order: Vec<u32> = Vec::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    let mut refs = vec![root];
    if let Some(Obj::Ref(n, _)) = doc.trailer.get("Info") {
        refs.push(*n);
    }
    loop {
        for n in refs.drain(..) {
            if map.contains_key(&n) {
                continue;
            }
            let target = fetch(n);
            if target.is_null() || is_structural_stream(&target) {
                map.insert(n, 0);
            } else {
                order.push(n);
                map.insert(n, order.len() as u32);
                queue.push_back(n);
            }
        }
        match queue.pop_front() {
            Some(n) => collect_refs(&fetch(n), &mut refs),
            None => break,
        }
    }
    if map.get(&root).copied().unwrap_or(0) == 0 {
        return Err("catalogo del documento non valido".into());
    }

    // Security handler. A missing owner password becomes a random one.
    let mut id = [0u8; 16];
    entropy.fill(&mut id);
    let owner_password = if opts.owner_password.is_empty() {
        let mut raw = [0u8; 16];
        entropy.fill(&mut raw);
        raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
    } else {
        opts.owner_password.clone()
    };
    let flags = opts.permissions.to_flags();
    let (crypt, encrypt_dict) = SecurityHandler::create(opts.algorithm.scheme(), &opts.user_password, &owner_password, flags, &id, &mut |b: &mut [u8]| entropy.fill(b))?;

    let mut w = Writer { doc, buf: Vec::with_capacity(doc.data.len() + doc.data.len() / 16 + 4096), map, crypt: Some((crypt, entropy)) };
    w.buf.extend_from_slice(format!("%PDF-{version}\n").as_bytes());
    // Four bytes above 127 flag the file as binary for transfer programs.
    w.buf.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");

    let encrypt_num = order.len() as u32 + 1;
    let mut offsets: Vec<usize> = Vec::with_capacity(order.len() + 1);
    for (i, old) in order.iter().enumerate() {
        let obj = fetch(*old);
        offsets.push(w.indirect(i as u32 + 1, &obj, true)?);
    }
    // The strings of the /Encrypt dictionary are never encrypted.
    offsets.push(w.indirect(encrypt_num, &Obj::Dict(Arc::new(encrypt_dict)), false)?);

    let xref_offset = w.buf.len();
    let size = offsets.len() + 1;
    w.buf.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets {
        w.buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    w.buf.extend_from_slice(format!("trailer\n<</Size {size} /Root {} 0 R", w.map[&root]).as_bytes());
    if let Some(Obj::Ref(n, _)) = doc.trailer.get("Info") {
        if let Some(m) = w.map.get(n).copied().filter(|m| *m != 0) {
            w.buf.extend_from_slice(format!(" /Info {m} 0 R").as_bytes());
        }
    }
    w.buf.extend_from_slice(b" /ID [");
    write_hex_string(&mut w.buf, &id);
    write_hex_string(&mut w.buf, &id);
    w.buf.extend_from_slice(format!("] /Encrypt {encrypt_num} 0 R>>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    Ok(w.buf)
}

/// Collects all object numbers belonging to the original `/Pages` tree (intermediate `/Pages` nodes).
fn collect_pages_tree_ids(doc: &Document, out: &mut HashSet<u32>) {
    let Some(root) = doc.get_dict(&doc.trailer, "Root") else { return };
    let Some(pages_ref) = root.get("Pages").cloned() else { return };
    let mut stack = vec![pages_ref];
    let mut seen = HashSet::new();
    while let Some(node) = stack.pop() {
        let Obj::Ref(n, _) = node else { continue };
        if !seen.insert(n) {
            continue;
        }
        let Obj::Dict(d) = doc.get_object(n) else { continue };
        let is_pages = d.name("Type") == Some("Pages") || (d.get("Kids").is_some() && d.name("Type") != Some("Page"));
        if is_pages {
            out.insert(n);
            if let Obj::Array(kids) = doc.get(&d, "Kids") {
                for kid in kids.iter() {
                    stack.push(kid.clone());
                }
            }
        }
    }
}

fn rect_obj(r: [f64; 4]) -> Obj {
    Obj::Array(Arc::new(vec![Obj::Real(r[0]), Obj::Real(r[1]), Obj::Real(r[2]), Obj::Real(r[3])]))
}

/// Extracts the 0-based `page_indices` (in the requested order; duplicates allowed) from `doc`
/// into a standalone, unencrypted PDF document.
///
/// Only objects reachable from the selected pages (plus document `/Info`, if present) are
/// copied; shared fonts/images are deduplicated and inherited `/MediaBox`, `/CropBox`,
/// `/Rotate`, and `/Resources` are materialized onto each extracted page.
pub fn extract_pages(doc: &Document, page_indices: &[usize]) -> Result<Vec<u8>, String> {
    if page_indices.is_empty() {
        return Err("at least one page index is required".into());
    }
    for &idx in page_indices {
        if idx >= doc.pages.len() {
            return Err(format!("page index {idx} out of range (page count: {})", doc.pages.len()));
        }
    }

    // Never pull in the original catalog, original /Pages tree, or unselected /Page objects.
    let mut excluded: HashSet<u32> = HashSet::new();
    if let Some(Obj::Ref(root_n, _)) = doc.trailer.get("Root") {
        excluded.insert(*root_n);
    }
    collect_pages_tree_ids(doc, &mut excluded);
    for page in &doc.pages {
        if let Some((n, _)) = page.obj_ref {
            excluded.insert(n);
        }
    }

    // Object layout in the output PDF:
    //   1          = /Catalog
    //   2          = /Pages
    //   3..=2+k    = extracted /Page objects
    //   3+k..      = reachable dependency objects (and /Info if present)
    let k = page_indices.len();
    let mut map: HashMap<u32, u32> = HashMap::new();
    let mut page_dicts: Vec<Dict> = Vec::with_capacity(k);
    let mut refs: Vec<u32> = Vec::new();

    for (out_idx, &src_idx) in page_indices.iter().enumerate() {
        let new_page_num = 3 + out_idx as u32;
        let page = &doc.pages[src_idx];
        // Remap internal references (e.g. annotation /P) pointing to an extracted page
        // to its new object number without re-queuing the old page object.
        if let Some((orig_n, _)) = page.obj_ref {
            map.entry(orig_n).or_insert(new_page_num);
        }

        let mut d = (*page.dict).clone();
        // Strip entries that reference the original document structure or will be rewritten directly.
        d.0.retain(|(key, _)| !matches!(&**key, "Type" | "Parent" | "StructParents" | "B" | "Tabs"));
        if d.get("Resources").is_none() {
            if let Some(res) = &page.resources {
                d.insert("Resources", res.clone());
            }
        }
        if d.get("MediaBox").is_none() {
            d.insert("MediaBox", rect_obj(page.media_box));
        }
        if d.get("CropBox").is_none() && page.crop_box != page.media_box {
            d.insert("CropBox", rect_obj(page.crop_box));
        }
        if d.get("Rotate").is_none() && page.rotate != 0 {
            d.insert("Rotate", Obj::Int(page.rotate as i64));
        }
        for (_, v) in &d.0 {
            collect_refs(v, &mut refs);
        }
        page_dicts.push(d);
    }

    // Preserve document /Info metadata and optional-content configuration (/OCProperties).
    let oc_props = doc.get_dict(&doc.trailer, "Root").and_then(|root| root.get("OCProperties").cloned());
    if let Some(ocp) = &oc_props {
        collect_refs(ocp, &mut refs);
    }
    let info_old = match doc.trailer.get("Info") {
        Some(Obj::Ref(n, _)) => {
            refs.push(*n);
            Some(*n)
        }
        _ => None,
    };

    // Breadth-first reachability walk over dependency objects.
    let mut order: Vec<u32> = Vec::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    let base_dep_num = 3 + k as u32;
    loop {
        for n in refs.drain(..) {
            if map.contains_key(&n) {
                continue;
            }
            if excluded.contains(&n) {
                map.insert(n, 0);
                continue;
            }
            let target = doc.get_object(n);
            let is_doc_node = target.as_dict().is_some_and(|d| matches!(d.name("Type"), Some("Page" | "Pages" | "Catalog")));
            if target.is_null() || is_structural_stream(&target) || is_doc_node {
                map.insert(n, 0);
            } else {
                let new_num = base_dep_num + order.len() as u32;
                order.push(n);
                map.insert(n, new_num);
                queue.push_back(n);
            }
        }
        match queue.pop_front() {
            Some(n) => collect_refs(&doc.get_object(n), &mut refs),
            None => break,
        }
    }

    let orig_ver: f32 = doc.version.trim().parse().unwrap_or(1.4);
    let version = if (1.0..10.0).contains(&orig_ver) { doc.version.trim().to_string() } else { "1.4".to_string() };

    let mut w = Writer { doc, buf: Vec::with_capacity(16 * 1024), map, crypt: None };
    w.buf.extend_from_slice(format!("%PDF-{version}\n").as_bytes());
    w.buf.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");

    let mut offsets: Vec<usize> = Vec::with_capacity(2 + k + order.len());

    // 1 0 obj: Catalog
    offsets.push(w.buf.len());
    w.buf.extend_from_slice(b"1 0 obj\n<</Type /Catalog /Pages 2 0 R");
    if let Some(ocp) = &oc_props {
        w.buf.extend_from_slice(b" /OCProperties ");
        w.value(ocp, Some(1));
    }
    w.buf.extend_from_slice(b">>\nendobj\n");

    // 2 0 obj: Pages
    offsets.push(w.buf.len());
    w.buf.extend_from_slice(b"2 0 obj\n<</Type /Pages /Kids [");
    for i in 0..k {
        if i > 0 {
            w.buf.push(b' ');
        }
        w.buf.extend_from_slice(format!("{} 0 R", 3 + i).as_bytes());
    }
    w.buf.extend_from_slice(format!("] /Count {k}>>\nendobj\n").as_bytes());

    // 3..=2+k: Page dictionaries
    for (i, d) in page_dicts.iter().enumerate() {
        let num = 3 + i as u32;
        offsets.push(w.buf.len());
        w.buf.extend_from_slice(format!("{num} 0 obj\n<</Type /Page /Parent 2 0 R").as_bytes());
        let mut seen: HashSet<&str> = HashSet::from(["Type", "Parent"]);
        for (key, val) in &d.0 {
            if !seen.insert(&**key) {
                continue;
            }
            w.buf.push(b' ');
            write_name(&mut w.buf, key);
            w.buf.push(b' ');
            w.value(val, Some(num));
        }
        w.buf.extend_from_slice(b">>\nendobj\n");
    }

    // Dependency objects
    for (i, &old) in order.iter().enumerate() {
        let new_num = base_dep_num + i as u32;
        let obj = doc.get_object(old);
        offsets.push(w.indirect(new_num, &obj, false)?);
    }

    let xref_offset = w.buf.len();
    let size = offsets.len() + 1;
    w.buf.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets {
        w.buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    w.buf.extend_from_slice(format!("trailer\n<</Size {size} /Root 1 0 R").as_bytes());
    if let Some(old_info) = info_old {
        if let Some(new_info) = w.map.get(&old_info).copied().filter(|&m| m != 0) {
            w.buf.extend_from_slice(format!(" /Info {new_info} 0 R").as_bytes());
        }
    }
    w.buf.extend_from_slice(format!(">>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    Ok(w.buf)
}

/// Exports `doc` to `path` as a password-protected PDF, using the operating system's CSPRNG.
/// The result is re-opened with the new password before anything is written to disk, and the
/// destination is replaced atomically. Returns the size of the written file.
#[cfg(feature = "desktop")]
pub fn export_encrypted(doc: &Document, path: &str, opts: &EncryptOptions) -> Result<u64, String> {
    let bytes = write_encrypted(doc, opts, &mut |b: &mut [u8]| crate::sys::random_bytes(b))?;
    // Self-check: never leave the user with a protected file that cannot be opened again.
    let check = Document::open_with_password(bytes, Some(&opts.user_password)).map_err(|e| format!("verifica del file protetto non riuscita: {e}"))?;
    if check.pages.len() != doc.pages.len() {
        return Err("verifica del file protetto non riuscita: numero di pagine diverso".into());
    }
    let tmp = format!("{path}.{}.tmp", std::process::id());
    std::fs::write(&tmp, &check.data[..]).map_err(|e| format!("{path}: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{path}: {e}"));
    }
    Ok(check.data.len() as u64)
}

#[doc(hidden)]
#[cfg(any(test, feature = "desktop"))]
pub mod fixtures {
    //! Hand-built sample documents for the encryption tests.

    /// zlib stream made of stored (uncompressed) deflate blocks.
    pub fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01];
        let mut chunks = data.chunks(65535).peekable();
        if chunks.peek().is_none() {
            out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
        }
        while let Some(c) = chunks.next() {
            out.push(chunks.peek().is_none() as u8);
            out.extend_from_slice(&(c.len() as u16).to_le_bytes());
            out.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
            out.extend_from_slice(c);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in data {
            a = (a + x as u32) % 65521;
            b = (b + a) % 65521;
        }
        out.extend_from_slice(&((b << 16) | a).to_be_bytes());
        out
    }

    pub fn stream_object(dict: &str, data: &[u8]) -> Vec<u8> {
        let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\nendstream");
        out
    }

    pub const PAGE1_TEXT: &str = "Documento riservato";
    pub const PAGE2_TEXT: &str = "Seconda pagina";
    pub const TITLE: &str = "Titolo segreto";

    /// Objects of the two-page sample: `(number, body)`. Objects 4, 6 and 9 are streams.
    pub fn sample_objects() -> Vec<(u32, Vec<u8>)> {
        let content1 = format!(
            "0.9 0.2 0.1 rg 20 20 120 80 re f\n0 0.4 0.8 rg 160 30 m 280 30 l 220 110 l h f\n0.1 0.1 0.1 RG 3 w 20 120 m 280 120 l S\nq 64 0 0 64 210 124 cm /Im1 Do Q\nBT /F1 16 Tf 20 150 Td ({PAGE1_TEXT}) Tj ET\n"
        );
        let content2 = format!("0.2 0.6 0.3 rg 40 40 220 60 re f\nBT /F1 20 Tf 30 140 Td ({PAGE2_TEXT}) Tj ET\n");
        let image: Vec<u8> = (0..48u32).map(|i| (i * 53 % 251) as u8).collect();
        vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R /Custom#20Key /Val#E9ue /Lang (it-IT) >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R 8 0 R] /Count 2 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 5 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 4 0 R >>".to_vec()),
            (4, stream_object("/Filter /FlateDecode", &zlib_stored(content1.as_bytes()))),
            (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec()),
            (6, stream_object("/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8", &image)),
            (7, format!("<< /Title ({TITLE}) /Author (Luca \\(test\\)) /Producer (fast-pdf) /Ratio 0.125 /Flag true >>").into_bytes()),
            (8, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Rotate 0 /Resources << /Font << /F1 5 0 R >> >> /Contents 9 0 R >>".to_vec()),
            (9, stream_object("", content2.as_bytes())),
        ]
    }

    /// Classic file: every object at top level, cross-reference table, generation `gen(num)`.
    pub fn classic_pdf(objects: &[(u32, Vec<u8>)], gen: &dyn Fn(u32) -> u16, trailer_extra: &str) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let max = objects.iter().map(|(n, _)| *n).max().unwrap_or(0);
        let mut offsets = vec![None; max as usize + 1];
        for (num, body) in objects {
            offsets[*num as usize] = Some(out.len());
            out.extend_from_slice(format!("{num} {} obj\n", gen(*num)).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", max + 1).as_bytes());
        for (num, off) in offsets.iter().enumerate().skip(1) {
            match off {
                Some(o) => out.extend_from_slice(format!("{o:010} {:05} n \n", gen(num as u32)).as_bytes()),
                None => out.extend_from_slice(b"0000000000 00000 f \n"),
            }
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R /Info 7 0 R {trailer_extra} >>\nstartxref\n{xref}\n%%EOF\n", max + 1).as_bytes());
        out
    }

    /// The two-page sample as a plain PDF 1.4 file.
    pub fn sample_pdf() -> Vec<u8> {
        classic_pdf(&sample_objects(), &|_| 0, "")
    }

    /// The same sample as a PDF 1.5 file: every non-stream object lives in an `/ObjStm`
    /// object stream and the cross-reference is a (Flate-encoded) `/XRef` stream.
    pub fn sample_pdf_objstm() -> Vec<u8> {
        let objects = sample_objects();
        let (streams, plain): (Vec<_>, Vec<_>) = objects.into_iter().partition(|(n, _)| matches!(n, 4 | 6 | 9));
        let mut out = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let (objstm_num, xref_num) = (10u32, 11u32);
        // (type, field 2, field 3) per object number.
        let mut entries = vec![(0u8, 0usize, 0xffusize); 12];
        for (num, body) in &streams {
            entries[*num as usize] = (1, out.len(), 0);
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let (mut index, mut bodies) = (String::new(), Vec::new());
        for (i, (num, body)) in plain.iter().enumerate() {
            index.push_str(&format!("{num} {} ", bodies.len()));
            bodies.extend_from_slice(body);
            bodies.push(b'\n');
            entries[*num as usize] = (2, objstm_num as usize, i);
        }
        let mut payload = index.clone().into_bytes();
        payload.extend_from_slice(&bodies);
        entries[objstm_num as usize] = (1, out.len(), 0);
        out.extend_from_slice(format!("{objstm_num} 0 obj\n").as_bytes());
        out.extend_from_slice(&stream_object(&format!("/Type /ObjStm /N {} /First {} /Filter /FlateDecode", plain.len(), index.len()), &zlib_stored(&payload)));
        out.extend_from_slice(b"\nendobj\n");
        let xref = out.len();
        entries[xref_num as usize] = (1, xref, 0);
        let mut table = Vec::new();
        for (t, a, b) in &entries {
            table.push(*t);
            table.extend_from_slice(&(*a as u32).to_be_bytes()[1..]);
            table.push(*b as u8);
        }
        out.extend_from_slice(format!("{xref_num} 0 obj\n").as_bytes());
        out.extend_from_slice(&stream_object("/Type /XRef /Size 12 /W [1 3 1] /Root 1 0 R /Info 7 0 R /Filter /FlateDecode", &zlib_stored(&table)));
        out.extend_from_slice(format!("\nendobj\nstartxref\n{xref}\n%%EOF\n").as_bytes());
        out
    }

    /// Deterministic stand-in for the system CSPRNG.
    pub fn test_rng(seed: u64) -> impl FnMut(&mut [u8]) {
        let mut state = seed | 1;
        move |buf: &mut [u8]| {
            for b in buf.iter_mut() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *b = (state >> 24) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::pdf::crypto::Cipher;
    use crate::pdf::document::{find_first, OpenError};
    use crate::pdf::render::render_page;
    use crate::pdf::Pdf;

    const ALGOS: [EncryptionAlgo; 4] = [EncryptionAlgo::Aes256, EncryptionAlgo::Aes128, EncryptionAlgo::Rc4_128, EncryptionAlgo::Rc4_40];

    fn options(algorithm: EncryptionAlgo) -> EncryptOptions {
        EncryptOptions {
            user_password: "utente-123".into(),
            owner_password: "proprietario-456".into(),
            permissions: PdfPermissions { allow_print: true, allow_copy: false, allow_modify: false, allow_annotations: true },
            algorithm,
        }
    }

    fn encrypt(src: &Pdf, opts: &EncryptOptions) -> Vec<u8> {
        write_encrypted(&src.doc, opts, &mut test_rng(0xC0FFEE)).expect("export succeeds")
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        find_first(hay, needle, 0).is_some()
    }

    fn open_err(data: Vec<u8>, pw: Option<&str>) -> OpenError {
        match Pdf::from_bytes_with_password(data, pw) {
            Ok(_) => panic!("the document must not open"),
            Err(e) => e,
        }
    }

    /// Text and pixels of every page.
    fn fingerprint(pdf: &Pdf) -> Vec<(String, usize, usize, Vec<u8>)> {
        (0..pdf.page_count())
            .map(|i| {
                let dl = pdf.display_list(i, true);
                let (w, h, px) = render_page(pdf, &dl, 1.5);
                (dl.text.clone(), w, h, px)
            })
            .collect()
    }

    fn assert_same_document(original: &Pdf, reopened: &Pdf, what: &str) {
        assert_eq!(reopened.page_count(), original.page_count(), "{what}: page count");
        let (a, b) = (fingerprint(original), fingerprint(reopened));
        for (i, (pa, pb)) in a.iter().zip(&b).enumerate() {
            assert_eq!(pa.0, pb.0, "{what}: text of page {}", i + 1);
            assert_eq!((pa.1, pa.2), (pb.1, pb.2), "{what}: size of page {}", i + 1);
            assert!(pa.3 == pb.3, "{what}: pixels of page {} differ", i + 1);
        }
        for key in ["Title", "Author", "Producer"] {
            assert_eq!(reopened.doc.info_string(key), original.doc.info_string(key), "{what}: /{key}");
        }
    }

    #[test]
    fn encrypt_decrypt_round_trip_for_every_algorithm() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        for algo in ALGOS {
            let what = algo.label();
            let opts = options(algo);
            let enc = encrypt(&original, &opts);

            // Nothing readable is left in the file.
            for secret in [PAGE1_TEXT, PAGE2_TEXT, TITLE, "Luca", "it-IT"] {
                assert!(!contains(&enc, secret.as_bytes()), "{what}: {secret:?} is still in clear");
            }
            assert!(contains(&sample_pdf(), PAGE1_TEXT.as_bytes()), "the plain sample does contain the text");

            // Without or with a wrong password the document stays closed.
            assert_eq!(open_err(enc.clone(), None), OpenError::PasswordRequired, "{what}");
            assert_eq!(open_err(enc.clone(), Some("sbagliata")), OpenError::WrongPassword, "{what}");
            assert_eq!(open_err(enc.clone(), Some("")), OpenError::WrongPassword, "{what}");
            assert!(Pdf::from_bytes(enc.clone()).is_err(), "{what}: the password-less API reports an error");

            // User password: same text, same pixels, same metadata.
            let user = Pdf::from_bytes_with_password(enc.clone(), Some("utente-123")).unwrap_or_else(|e| panic!("{what}: user password rejected: {e}"));
            assert_same_document(&original, &user, what);
            let h = user.doc.encryption().expect("encrypted");
            assert!(!h.owner_authenticated, "{what}");
            assert_eq!(PdfPermissions::from_flags(h.permissions), opts.permissions, "{what}");
            assert!(!user.doc.rebuilt, "{what}: the written xref table is valid");

            // Owner password.
            let owner = Pdf::from_bytes_with_password(enc, Some("proprietario-456")).unwrap_or_else(|e| panic!("{what}: owner password rejected: {e}"));
            assert!(owner.doc.encryption().unwrap().owner_authenticated, "{what}");
            assert_same_document(&original, &owner, what);
        }
    }

    #[test]
    fn handler_parameters_match_the_requested_algorithm() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        for (algo, v, r, cipher, header) in [
            (EncryptionAlgo::Aes256, 5, 6, Cipher::AesV3, "%PDF-1.7"),
            (EncryptionAlgo::Aes128, 4, 4, Cipher::AesV2, "%PDF-1.6"),
            (EncryptionAlgo::Rc4_128, 2, 3, Cipher::Rc4, "%PDF-1.4"),
            (EncryptionAlgo::Rc4_40, 1, 2, Cipher::Rc4, "%PDF-1.4"),
        ] {
            let enc = encrypt(&original, &options(algo));
            assert!(enc.starts_with(header.as_bytes()), "{}", algo.label());
            let pdf = Pdf::from_bytes_with_password(enc.clone(), Some("utente-123")).unwrap();
            let h = pdf.doc.encryption().unwrap();
            assert_eq!((h.version, h.revision, h.stream_cipher, h.string_cipher), (v, r, cipher, cipher), "{}", algo.label());
            let catalog = pdf.doc.get_dict(&pdf.doc.trailer, "Root").unwrap();
            let level = pdf.doc.get_dict(&catalog, "Extensions").and_then(|e| pdf.doc.get_dict(&e, "ADBE")).and_then(|a| pdf.doc.get_int(&a, "ExtensionLevel"));
            assert_eq!(level, (algo == EncryptionAlgo::Aes256).then_some(8), "{}", algo.label());
        }
    }

    #[test]
    fn object_streams_are_expanded_into_a_classic_file() {
        let original = Pdf::from_bytes(sample_pdf_objstm()).unwrap();
        for algo in [EncryptionAlgo::Aes256, EncryptionAlgo::Aes128] {
            let enc = encrypt(&original, &options(algo));
            assert!(!contains(&enc, b"/ObjStm") && !contains(&enc, b"/XRef"), "no object or xref streams are left");
            assert!(contains(&enc, b"\nxref\n0 11\n0000000000 65535 f \n"), "classic xref table with 9 objects + /Encrypt");
            assert!(contains(&enc, b"/Encrypt 10 0 R") && contains(&enc, b"/ID [<"));
            assert!(enc.ends_with(b"%%EOF\n"));
            let reopened = Pdf::from_bytes_with_password(enc, Some("utente-123")).unwrap();
            assert!(!reopened.doc.rebuilt);
            assert_eq!(reopened.doc.object_count(), 11);
            assert_same_document(&original, &reopened, algo.label());
        }
    }

    #[test]
    fn an_encrypted_document_can_be_protected_again() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        let first = encrypt(&original, &options(EncryptionAlgo::Rc4_128));
        let opened = Pdf::from_bytes_with_password(first, Some("utente-123")).unwrap();
        let mut opts = options(EncryptionAlgo::Aes256);
        opts.user_password = "nuova".into();
        let second = encrypt(&opened, &opts);
        assert_eq!(open_err(second.clone(), Some("utente-123")), OpenError::WrongPassword);
        let reopened = Pdf::from_bytes_with_password(second, Some("nuova")).unwrap();
        assert_same_document(&original, &reopened, "re-encrypted");
    }

    #[test]
    fn owner_only_protection_opens_without_a_prompt() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        for algo in ALGOS {
            let opts = EncryptOptions { user_password: String::new(), owner_password: "solo-proprietario".into(), permissions: PdfPermissions { allow_print: false, allow_copy: false, allow_modify: false, allow_annotations: false }, algorithm: algo };
            let enc = encrypt(&original, &opts);
            assert!(!contains(&enc, TITLE.as_bytes()));
            // The legacy password-less entry points unlock it transparently.
            let pdf = Pdf::from_bytes(enc.clone()).unwrap_or_else(|e| panic!("{}: {e}", algo.label()));
            assert_same_document(&original, &pdf, algo.label());
            let h = pdf.doc.encryption().unwrap();
            assert!(!h.owner_authenticated);
            assert_eq!(PdfPermissions::from_flags(h.permissions), opts.permissions);
            assert!(Pdf::from_bytes_with_password(enc, Some("solo-proprietario")).unwrap().doc.encryption().unwrap().owner_authenticated);
        }
    }

    #[test]
    fn a_missing_owner_password_is_replaced_by_a_random_one() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        for algo in [EncryptionAlgo::Aes256, EncryptionAlgo::Aes128] {
            let opts = EncryptOptions { user_password: "utente".into(), owner_password: String::new(), permissions: PdfPermissions::default(), algorithm: algo };
            let enc = encrypt(&original, &opts);
            let pdf = Pdf::from_bytes_with_password(enc.clone(), Some("utente")).unwrap();
            assert!(!pdf.doc.encryption().unwrap().owner_authenticated, "the user password is not also the owner password");
            assert_eq!(open_err(enc, Some("")), OpenError::WrongPassword);
        }
        let none = EncryptOptions { user_password: String::new(), owner_password: String::new(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
        assert!(write_encrypted(&original.doc, &none, &mut test_rng(1)).is_err(), "at least one password is required");
    }

    #[test]
    fn permission_flags_follow_the_specification() {
        assert_eq!(PdfPermissions::default().to_flags(), -4, "everything allowed");
        let none = PdfPermissions { allow_print: false, allow_copy: false, allow_modify: false, allow_annotations: false };
        assert_eq!(none.to_flags(), -3392);
        for bits in 0..16u32 {
            let p = PdfPermissions { allow_print: bits & 1 != 0, allow_copy: bits & 2 != 0, allow_modify: bits & 4 != 0, allow_annotations: bits & 8 != 0 };
            let flags = p.to_flags() as u32;
            assert_eq!(flags & 0b11, 0, "bits 1-2 are reserved and clear");
            assert_eq!(flags & 0xFFFF_F0C0, 0xFFFF_F0C0, "bits 7-8 and 13-32 are set");
            assert_eq!(PdfPermissions::from_flags(flags as i32), p);
        }
    }

    #[test]
    fn names_strings_and_numbers_survive_serialization() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        let enc = encrypt(&original, &options(EncryptionAlgo::Aes128));
        // Names are not encrypted: the escaped forms are written back byte for byte.
        assert!(contains(&enc, b"/Custom#20Key /Val#E9ue"));
        let pdf = Pdf::from_bytes_with_password(enc, Some("utente-123")).unwrap();
        let catalog = pdf.doc.get_dict(&pdf.doc.trailer, "Root").unwrap();
        assert_eq!(catalog.get("Custom Key").and_then(|o| o.as_name()).map(name_to_bytes), Some(b"Val\xE9ue".to_vec()));
        assert_eq!(pdf.doc.get(&catalog, "Lang").as_str(), Some(&b"it-IT"[..]));
        let info = pdf.doc.get_dict(&pdf.doc.trailer, "Info").unwrap();
        assert_eq!(info.get("Author").and_then(|o| o.as_str()), Some(&b"Luca (test)"[..]));
        assert_eq!(info.get("Ratio").and_then(|o| o.as_num()), Some(0.125));
        assert_eq!(info.get("Flag").and_then(|o| o.as_bool()), Some(true));

        let mut buf = Vec::new();
        write_literal_string(&mut buf, b"a(b)c\\d\r\n\x00\xff");
        assert_eq!(buf, b"(a\\(b\\)c\\\\d\\r\\n\x00\xff)");
        let mut buf = Vec::new();
        write_real(&mut buf, 3.0);
        buf.push(b' ');
        write_real(&mut buf, -0.000001);
        buf.push(b' ');
        write_real(&mut buf, f64::NAN);
        assert_eq!(buf, b"3.0 -0.000001 0");
    }

    #[test]
    fn signature_contents_stay_unencrypted() {
        let mut objects = sample_objects();
        objects[0].1 = b"<< /Type /Catalog /Pages 2 0 R /Sig 12 0 R >>".to_vec();
        objects.push((12, b"<< /Type /Sig /ByteRange [0 10 20 30] /Contents <DEADBEEF00> /Reason (motivo riservato) >>".to_vec()));
        let original = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let enc = encrypt(&original, &options(EncryptionAlgo::Aes256));
        assert!(contains(&enc, b"/Contents <DEADBEEF00>"), "the signature value is written in clear");
        assert!(!contains(&enc, b"motivo riservato"), "the other strings of the dictionary are encrypted");
        let pdf = Pdf::from_bytes_with_password(enc, Some("utente-123")).unwrap();
        let catalog = pdf.doc.get_dict(&pdf.doc.trailer, "Root").unwrap();
        let sig = pdf.doc.get_dict(&catalog, "Sig").unwrap();
        assert_eq!(sig.get("Contents").and_then(|o| o.as_str()), Some(&b"\xDE\xAD\xBE\xEF\x00"[..]));
        assert_eq!(sig.get("Reason").and_then(|o| o.as_str()), Some(&b"motivo riservato"[..]));
    }

    #[test]
    fn unreachable_and_missing_objects_are_dropped() {
        let mut objects = sample_objects();
        objects[0].1 = b"<< /Type /Catalog /Pages 2 0 R /Missing 40 0 R >>".to_vec();
        objects.push((20, b"<< /Orphan (mai referenziato) >>".to_vec()));
        let original = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let enc = encrypt(&original, &options(EncryptionAlgo::Aes256));
        assert!(contains(&enc, b"/Missing null"), "a dangling reference becomes null");
        let pdf = Pdf::from_bytes_with_password(enc, Some("utente-123")).unwrap();
        assert_eq!(pdf.doc.object_count(), 11, "9 reachable objects + /Encrypt + object 0");
        assert_same_document(&original, &pdf, "pruned");
    }

    /// Builds an encrypted file by hand whose objects carry non-zero generation numbers: the
    /// reader must derive every object key from the generation listed in the xref table.
    #[test]
    fn generation_numbers_take_part_in_the_object_key() {
        let gen = |num: u32| -> u16 {
            match num {
                4 => 3,
                7 => 2,
                9 => 65535,
                _ => 0,
            }
        };
        for (scheme, cipher) in [(Scheme::Rc4_40, Cipher::Rc4), (Scheme::Rc4_128, Cipher::Rc4), (Scheme::Aes128, Cipher::AesV2)] {
            let id = *b"generation-test!";
            let mut rng = test_rng(7);
            let (crypt, encrypt_dict) = SecurityHandler::create(scheme, "pw", "owner", -4, &id, &mut rng).unwrap();
            let content2 = format!("BT /F1 20 Tf 30 140 Td ({PAGE2_TEXT}) Tj ET\n");
            let content1 = format!("BT /F1 16 Tf 20 150 Td ({PAGE1_TEXT}) Tj ET\n");
            let iv = [0x5Au8; 16];
            let mut title = Vec::new();
            write_hex_string(&mut title, &crypt.encrypt(cipher, 7, gen(7), TITLE.as_bytes(), &iv));
            let mut objects = sample_objects();
            objects[2].1 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 3 R >>".to_vec();
            objects[3].1 = stream_object("", &crypt.encrypt(cipher, 4, gen(4), content1.as_bytes(), &iv));
            objects[5].1 = b"null".to_vec();
            objects[6].1 = [b"<< /Title ".to_vec(), title, b" >>".to_vec()].concat();
            objects[7].1 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 5 0 R >> >> /Contents 9 65535 R >>".to_vec();
            objects[8].1 = stream_object("", &crypt.encrypt(cipher, 9, gen(9), content2.as_bytes(), &iv));
            objects[0].1 = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
            let plain = Pdf::from_bytes(sample_pdf()).unwrap();
            let mut w = Writer { doc: &plain.doc, buf: Vec::new(), map: HashMap::new(), crypt: Some((crypt, Entropy { rng: &mut rng, pool: Vec::new(), pos: 0 })) };
            w.value(&Obj::Dict(Arc::new(encrypt_dict)), None);
            objects.push((10, std::mem::take(&mut w.buf)));
            drop(w);
            let mut id_hex = Vec::new();
            write_hex_string(&mut id_hex, &id);
            let id_hex = String::from_utf8(id_hex).unwrap();
            let file = classic_pdf(&objects, &gen, &format!("/Encrypt 10 0 R /ID [{id_hex}{id_hex}]"));

            let pdf = Pdf::from_bytes_with_password(file.clone(), Some("pw")).unwrap_or_else(|e| panic!("{scheme:?}: {e}"));
            assert!(!pdf.doc.rebuilt);
            assert_eq!(pdf.doc.info_string("Title").as_deref(), Some(TITLE), "{scheme:?}: string of object 7 generation 2");
            assert!(pdf.display_list(0, true).text.contains(PAGE1_TEXT), "{scheme:?}: stream of object 4 generation 3");
            assert!(pdf.display_list(1, true).text.contains(PAGE2_TEXT), "{scheme:?}: stream of object 9 generation 65535");

            // The same holds when the xref table is damaged and has to be rebuilt from the
            // `N G obj` headers.
            let mut damaged = file;
            let p = find_first(&damaged, b"startxref", 0).unwrap();
            damaged.truncate(p);
            damaged.extend_from_slice(b"startxref\n7\n%%EOF\n");
            let pdf = Pdf::from_bytes_with_password(damaged.clone(), Some("pw")).unwrap_or_else(|e| panic!("{scheme:?} rebuilt: {e}"));
            assert!(pdf.doc.rebuilt);
            assert_eq!(pdf.doc.info_string("Title").as_deref(), Some(TITLE));
            assert!(pdf.display_list(0, true).text.contains(PAGE1_TEXT));
            assert_eq!(open_err(damaged.clone(), None), OpenError::PasswordRequired);
            assert_eq!(open_err(damaged, Some("no")), OpenError::WrongPassword);
        }
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn export_to_disk_verifies_and_replaces_the_destination() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();
        let dir = std::env::temp_dir().join(format!("fast-pdf-writer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("protetto.pdf").to_string_lossy().to_string();
        std::fs::write(&path, b"vecchio contenuto").unwrap();
        let size = export_encrypted(&original.doc, &path, &options(EncryptionAlgo::Aes256)).expect("export");
        assert_eq!(size, std::fs::metadata(&path).unwrap().len());
        assert!(matches!(Pdf::open_with_password(&path, None), Err(OpenError::PasswordRequired)));
        let pdf = Pdf::open_with_password(&path, Some("utente-123")).unwrap();
        assert_same_document(&original, &pdf, "exported file");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left behind");
        // A destination that cannot be written reports an error.
        let bad = dir.join("manca").join("x.pdf").to_string_lossy().to_string();
        assert!(export_encrypted(&original.doc, &bad, &options(EncryptionAlgo::Aes128)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_pages_subsets_reorders_duplicates_and_decrypts() {
        let original = Pdf::from_bytes(sample_pdf()).unwrap();

        // 1. Extract only page 2 (index 1): page 1's image and text must NOT be copied.
        let p2_only = extract_pages(&original.doc, &[1]).expect("extract page 2");
        let p2_pdf = Pdf::from_bytes(p2_only.clone()).unwrap();
        assert!(!p2_pdf.doc.rebuilt);
        assert_eq!(p2_pdf.page_count(), 1);
        assert!(p2_pdf.page_text(0).plain_text().contains(PAGE2_TEXT));
        assert!(!contains(&p2_only, PAGE1_TEXT.as_bytes()));
        assert_eq!(p2_pdf.doc.info_string("Title").as_deref(), Some(TITLE));
        let orig_fp = fingerprint(&original);
        let p2_fp = fingerprint(&p2_pdf);
        assert_eq!(p2_fp[0].3, orig_fp[1].3, "extracted page 2 pixels must match original page 2");

        // 2. Reorder + duplicate: [1, 0, 1]
        let reordered = extract_pages(&original.doc, &[1, 0, 1]).expect("extract [1, 0, 1]");
        let r_pdf = Pdf::from_bytes(reordered).unwrap();
        assert!(!r_pdf.doc.rebuilt);
        assert_eq!(r_pdf.page_count(), 3);
        assert!(r_pdf.page_text(0).plain_text().contains(PAGE2_TEXT));
        assert!(r_pdf.page_text(1).plain_text().contains(PAGE1_TEXT));
        assert!(r_pdf.page_text(2).plain_text().contains(PAGE2_TEXT));

        // 3. Extract from an ObjStm PDF and from an AES-256 encrypted PDF -> clean unencrypted PDF.
        let objstm = Pdf::from_bytes(sample_pdf_objstm()).unwrap();
        let from_objstm = Pdf::from_bytes(extract_pages(&objstm.doc, &[0]).unwrap()).unwrap();
        assert_eq!(from_objstm.page_count(), 1);
        assert!(from_objstm.page_text(0).plain_text().contains(PAGE1_TEXT));

        let enc_bytes = encrypt(&original, &options(EncryptionAlgo::Aes256));
        let enc_pdf = Pdf::from_bytes_with_password(enc_bytes, Some("utente-123")).unwrap();
        let extracted_plain = Pdf::from_bytes(extract_pages(&enc_pdf.doc, &[0]).unwrap()).unwrap();
        assert!(extracted_plain.doc.encryption().is_none());
        assert_eq!(extracted_plain.page_count(), 1);
        assert!(extracted_plain.page_text(0).plain_text().contains(PAGE1_TEXT));

        // 4. Error cases.
        assert!(extract_pages(&original.doc, &[]).is_err());
        assert!(extract_pages(&original.doc, &[2]).is_err());
    }

    #[test]
    fn extract_pages_preserves_hidden_optional_content_layers() {
        let objects = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R] /D << /OFF [6 0 R] >> >> >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Properties << /MC0 6 0 R >> >> /Contents 4 0 R >>".to_vec()),
            (4, stream_object("", b"/OC /MC0 BDC 0 0 0 rg 10 10 50 50 re f EMC")),
            (6, b"<< /Type /OCG /Name (Hidden) >>".to_vec()),
        ];
        let orig = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let (_, _, orig_px) = render_page(&orig, &orig.display_list(0, false), 1.0);
        assert_eq!(orig_px.chunks_exact(4).filter(|p| p[0] < 128).count(), 0);

        let extracted = extract_pages(&orig.doc, &[0]).expect("extract page with OCG");
        let copy = Pdf::from_bytes(extracted).unwrap();
        let (_, _, copy_px) = render_page(&copy, &copy.display_list(0, false), 1.0);
        assert_eq!(copy_px.chunks_exact(4).filter(|p| p[0] < 128).count(), 0, "hidden OCG layer must remain hidden after extraction");
    }
}
