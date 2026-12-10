//! Embeds placed signatures into a PDF as a standards-compliant **incremental update**.
//!
//! The original bytes are never touched: new objects are appended, followed by a
//! cross-reference section in the same style as the original (classic `xref` table or
//! `/Type /XRef` stream) whose `/Prev` points at the previous `startxref`. Each signed page
//! gets its dictionary rewritten with two extra content streams:
//!
//! - a leading `q`, so that whatever the page's own content does to the graphics state
//!   (unbalanced `q`, a transformed CTM, a clip, an unterminated text object) can be undone;
//! - a trailing stream that restores the state and strokes the signature as vector paths
//!   (`m` / `l` / `c` with round caps and joins), wrapped in its own `q ... Q`.
//!
//! Signature rectangles live in page display coordinates (top-left origin, points, after
//! `/Rotate`, `/CropBox` and `/UserUnit`); they are mapped to PDF user space with the exact
//! inverse of `PageInfo::base_matrix()`, so the ink lands where it was placed on screen.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::content::skip_inline_image;
use super::document::{find_first, Document, PageInfo, XrefEntry};
use super::geom::Matrix;
use super::inflate::zlib_compress;
use super::object::{Dict, Lexer, Obj, Token};
use crate::sign::{smooth_path, PlacedSignature, Seg, SignatureAsset};

/// Inverse of an affine matrix, or `None` when it is singular.
pub fn invert(m: &Matrix) -> Option<Matrix> {
    let det = m.det();
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    Some(Matrix::new(m.d / det, -m.b / det, -m.c / det, m.a / det, (m.c * m.f - m.d * m.e) / det, (m.b * m.e - m.a * m.f) / det))
}

/// Maps page display coordinates (points, y down, as shown on screen) to PDF user space.
pub fn display_to_user(page: &PageInfo) -> Matrix {
    invert(&page.base_matrix()).unwrap_or(Matrix::IDENTITY)
}

/// `<stem>_firmato.pdf` for the document at `path`.
pub fn signed_file_name(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = std::path::Path::new(base).file_stem().map(|s| s.to_string_lossy().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "documento".to_string());
    if stem.ends_with("_firmato") {
        format!("{stem}.pdf")
    } else {
        format!("{stem}_firmato.pdf")
    }
}

// ============================================================================
// Serialization helpers
// ============================================================================

/// Shortest plain decimal form (no exponent) with at most `decimals` fraction digits.
fn fmt_num(v: f64, decimals: usize) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let mut s = format!("{v:.decimals$}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" || s.is_empty() {
        s = "0".to_string();
    }
    s
}

fn push_nums(out: &mut Vec<u8>, vals: &[f64], decimals: usize) {
    for v in vals {
        out.extend_from_slice(fmt_num(*v, decimals).as_bytes());
        out.push(b' ');
    }
}

fn write_name(out: &mut Vec<u8>, name: &str) {
    out.push(b'/');
    for &b in name.as_bytes() {
        let plain = (b'!'..=b'~').contains(&b) && !matches!(b, b'#' | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%');
        if plain {
            out.push(b);
        } else {
            out.extend_from_slice(format!("#{b:02X}").as_bytes());
        }
    }
}

/// Writes a direct object in PDF syntax.
fn write_obj(out: &mut Vec<u8>, o: &Obj) {
    match o {
        Obj::Null | Obj::Stream(_) => out.extend_from_slice(b"null"),
        Obj::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Obj::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Obj::Real(r) => out.extend_from_slice(fmt_num(*r, 6).as_bytes()),
        Obj::Str(s) => {
            out.push(b'<');
            for b in s.iter() {
                out.extend_from_slice(format!("{b:02X}").as_bytes());
            }
            out.push(b'>');
        }
        Obj::Name(n) => write_name(out, n),
        Obj::Array(a) => {
            out.push(b'[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                write_obj(out, item);
            }
            out.push(b']');
        }
        Obj::Dict(d) => write_dict(out, d),
        Obj::Ref(n, g) => out.extend_from_slice(format!("{n} {g} R").as_bytes()),
    }
}

fn write_dict(out: &mut Vec<u8>, d: &Dict) {
    out.extend_from_slice(b"<<");
    for (k, v) in &d.0 {
        out.push(b' ');
        write_name(out, k);
        out.push(b' ');
        write_obj(out, v);
    }
    out.extend_from_slice(b" >>");
}

// ============================================================================
// Signature content stream
// ============================================================================

/// Content-stream operators that stroke the given signatures on `page`, self-contained in
/// one `q ... Q` and assuming the default graphics state on entry.
pub fn signature_ops(page: &PageInfo, items: &[(&SignatureAsset, &PlacedSignature)]) -> Vec<u8> {
    let m = display_to_user(page);
    let mut out = Vec::new();
    out.extend_from_slice(b"q\n");
    push_nums(&mut out, &[m.a, m.b, m.c, m.d, m.e, m.f], 6);
    // Coordinates below are page display points; round caps, round joins, solid line.
    out.extend_from_slice(b"cm\n1 J 1 j [] 0 d\n");
    let mut stroke_color: Option<[u8; 3]> = None;
    let mut fill_color: Option<[u8; 3]> = None;
    let mut line_width: Option<String> = None;
    let rgb = |c: [u8; 3]| [c[0] as f64 / 255.0, c[1] as f64 / 255.0, c[2] as f64 / 255.0];
    for (asset, placed) in items {
        for s in asset.strokes_in(placed.x_pt, placed.y_pt, placed.w_pt, placed.h_pt) {
            let Some(path) = smooth_path(&s.points) else { continue };
            if !(s.width.is_finite() && s.width > 0.0) {
                continue;
            }
            let (x, y) = (path.start.0 as f64, path.start.1 as f64);
            if path.segs.is_empty() {
                // A dot: a filled circle renders identically in every viewer.
                if fill_color != Some(s.color) {
                    push_nums(&mut out, &rgb(s.color), 4);
                    out.extend_from_slice(b"rg\n");
                    fill_color = Some(s.color);
                }
                let r = s.width as f64 * 0.5;
                let k = r * 0.552_284_75;
                push_nums(&mut out, &[x + r, y], 3);
                out.extend_from_slice(b"m\n");
                for c in [
                    [x + r, y + k, x + k, y + r, x, y + r],
                    [x - k, y + r, x - r, y + k, x - r, y],
                    [x - r, y - k, x - k, y - r, x, y - r],
                    [x + k, y - r, x + r, y - k, x + r, y],
                ] {
                    push_nums(&mut out, &c, 3);
                    out.extend_from_slice(b"c\n");
                }
                out.extend_from_slice(b"f\n");
                continue;
            }
            if stroke_color != Some(s.color) {
                push_nums(&mut out, &rgb(s.color), 4);
                out.extend_from_slice(b"RG\n");
                stroke_color = Some(s.color);
            }
            let w = fmt_num(s.width as f64, 3);
            if line_width.as_deref() != Some(w.as_str()) {
                out.extend_from_slice(w.as_bytes());
                out.extend_from_slice(b" w\n");
                line_width = Some(w);
            }
            push_nums(&mut out, &[x, y], 3);
            out.extend_from_slice(b"m\n");
            for seg in &path.segs {
                match *seg {
                    Seg::Line(p) => {
                        push_nums(&mut out, &[p.0 as f64, p.1 as f64], 3);
                        out.extend_from_slice(b"l\n");
                    }
                    Seg::Cubic(c1, c2, p) => {
                        push_nums(&mut out, &[c1.0 as f64, c1.1 as f64, c2.0 as f64, c2.1 as f64, p.0 as f64, p.1 as f64], 3);
                        out.extend_from_slice(b"c\n");
                    }
                }
            }
            out.extend_from_slice(b"S\n");
        }
    }
    out.extend_from_slice(b"Q\n");
    out
}

/// What it takes to get back to the default graphics state after a page's own content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Balance {
    /// `q` operators to put in front of the content.
    prefix: usize,
    /// `Q` operators to put after it.
    suffix: usize,
    /// The content ends inside a text object (`BT` without `ET`).
    open_text: bool,
}

/// Scans decoded page content for its `q`/`Q` nesting. Well-formed content needs one `q`
/// before and one `Q` after; content that leaves saved states behind, or pops more than it
/// pushed, gets exactly as many as it takes to land on the initial state again.
fn content_balance(content: &[u8]) -> Balance {
    const LIMIT: i64 = 64;
    let mut lx = Lexer::new(content, 0);
    let (mut depth, mut min_depth, mut open_text) = (0i64, 0i64, false);
    loop {
        match lx.next() {
            Token::Eof => break,
            Token::Keyword(k) => match &k[..] {
                b"q" => depth += 1,
                b"Q" => {
                    depth -= 1;
                    min_depth = min_depth.min(depth);
                }
                b"BT" => open_text = true,
                b"ET" => open_text = false,
                b"BI" => skip_inline_image(&mut lx),
                _ => {}
            },
            _ => {}
        }
    }
    let underflow = -min_depth;
    if underflow > LIMIT || depth > LIMIT {
        // Not something a sane page does (or the content could not be decoded): do not
        // flood the stream, fall back to a plain save/restore pair.
        return Balance { prefix: 1, suffix: 1, open_text: false };
    }
    let prefix = 1 + underflow;
    Balance { prefix: prefix as usize, suffix: (prefix + depth) as usize, open_text }
}

// ============================================================================
// Incremental update
// ============================================================================

/// A new or rewritten object: number, generation, byte offset in the output.
type NewEntry = (u32, u16, usize);

fn write_stream_obj(out: &mut Vec<u8>, entries: &mut Vec<NewEntry>, num: u32, data: &[u8], compress: bool) {
    entries.push((num, 0, out.len()));
    let packed = if compress { Some(zlib_compress(data)) } else { None };
    // Keep tiny streams readable; compress only when it actually helps.
    let (body, filter): (&[u8], &str) = match &packed {
        Some(z) if z.len() < data.len() => (z, " /Filter /FlateDecode"),
        _ => (data, ""),
    };
    out.extend_from_slice(format!("{num} 0 obj\n<< /Length {}{filter} >>\nstream\n", body.len()).as_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(b"\nendstream\nendobj\n");
}

/// Offset stored after the last `startxref` keyword.
fn last_startxref(data: &[u8]) -> Option<usize> {
    let tail = data.len().saturating_sub(2048);
    let mut at = None;
    let mut from = tail;
    while let Some(p) = find_first(data, b"startxref", from) {
        at = Some(p);
        from = p + 9;
    }
    let mut lx = Lexer::new(data, at? + 9);
    match lx.next() {
        Token::Int(i) if i >= 0 && (i as usize) < data.len() => Some(i as usize),
        _ => None,
    }
}

enum XrefStyle {
    /// Classic `xref` table + `trailer`, chained to the previous section.
    Classic { prev: usize },
    /// `/Type /XRef` stream, chained to the previous section.
    Stream { prev: usize },
    /// The file had no usable cross-reference data: write a complete `/XRef` stream.
    Full,
}

/// Entries the trailer of an update must carry over.
fn trailer_base(doc: &Document, size: u32, prev: Option<usize>) -> Dict {
    let mut d = Dict::default();
    d.insert("Size", Obj::Int(size as i64));
    if let Some(p) = prev {
        d.insert("Prev", Obj::Int(p as i64));
    }
    for key in ["Root", "Info", "ID"] {
        if let Some(v) = doc.trailer.get(key) {
            d.insert(key, v.clone());
        }
    }
    d
}

fn write_classic_xref(out: &mut Vec<u8>, doc: &Document, entries: &mut [NewEntry], size: u32, prev: usize) {
    entries.sort_by_key(|e| e.0);
    let xref_at = out.len();
    out.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
    let mut i = 0;
    while i < entries.len() {
        let mut j = i + 1;
        while j < entries.len() && entries[j].0 == entries[j - 1].0 + 1 {
            j += 1;
        }
        out.extend_from_slice(format!("{} {}\n", entries[i].0, j - i).as_bytes());
        for e in &entries[i..j] {
            // Every entry is exactly 20 bytes long.
            out.extend_from_slice(format!("{:010} {:05} n \n", e.2, e.1).as_bytes());
        }
        i = j;
    }
    out.extend_from_slice(b"trailer\n");
    write_dict(out, &trailer_base(doc, size, Some(prev)));
    out.extend_from_slice(format!("\nstartxref\n{xref_at}\n%%EOF\n").as_bytes());
}

/// Writes a cross-reference stream as object `num`. `rows` are `(object, type, field 2,
/// field 3)`; the stream's own entry is added here.
fn write_xref_stream(out: &mut Vec<u8>, doc: &Document, mut rows: Vec<(u32, u8, u64, u64)>, num: u32, prev: Option<usize>) {
    let xref_at = out.len();
    rows.push((num, 1, xref_at as u64, 0));
    rows.sort_by_key(|r| r.0);
    rows.dedup_by_key(|r| r.0);
    let widest = rows.iter().map(|r| r.2).max().unwrap_or(0);
    let w2 = (((64 - widest.leading_zeros()) as usize).div_ceil(8)).max(3);
    let mut data = Vec::with_capacity(rows.len() * (3 + w2));
    let mut index: Vec<Obj> = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let mut j = i + 1;
        while j < rows.len() && rows[j].0 == rows[j - 1].0 + 1 {
            j += 1;
        }
        index.push(Obj::Int(rows[i].0 as i64));
        index.push(Obj::Int((j - i) as i64));
        for r in &rows[i..j] {
            data.push(r.1);
            data.extend_from_slice(&r.2.to_be_bytes()[8 - w2..]);
            data.extend_from_slice(&(r.3.min(0xFFFF) as u16).to_be_bytes());
        }
        i = j;
    }
    let mut dict = Dict::default();
    dict.insert("Type", Obj::Name(Arc::from("XRef")));
    for (k, v) in trailer_base(doc, num + 1, prev).0 {
        dict.insert(&k, v);
    }
    dict.insert("W", Obj::Array(Arc::new(vec![Obj::Int(1), Obj::Int(w2 as i64), Obj::Int(2)])));
    dict.insert("Index", Obj::Array(Arc::new(index)));
    dict.insert("Length", Obj::Int(data.len() as i64));
    out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
    write_dict(out, &dict);
    out.extend_from_slice(b"\nstream\n");
    out.extend_from_slice(&data);
    out.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{xref_at}\n%%EOF\n").as_bytes());
}

/// Returns the bytes of `doc` with the placed signatures embedded as an incremental update.
///
/// The result starts with the untouched original file. Fails (in Italian, the message is
/// shown to the user) when there is nothing to embed, a placement refers to a missing page
/// or signature, or the document is encrypted.
pub fn sign_pdf(doc: &Document, assets: &[SignatureAsset], placed: &[PlacedSignature]) -> Result<Vec<u8>, String> {
    if placed.is_empty() {
        return Err("nessuna firma da inserire nel documento".into());
    }
    if doc.trailer.get("Encrypt").map(|e| !doc.resolve(e).is_null()).unwrap_or(false) {
        return Err("i PDF protetti non possono essere firmati".into());
    }
    let mut by_page: BTreeMap<usize, Vec<(&SignatureAsset, &PlacedSignature)>> = BTreeMap::new();
    for p in placed {
        if p.page >= doc.pages.len() {
            return Err(format!("la pagina {} non esiste nel documento", p.page + 1));
        }
        if ![p.x_pt, p.y_pt, p.w_pt, p.h_pt].iter().all(|v| v.is_finite()) || p.w_pt <= 0.0 || p.h_pt <= 0.0 {
            return Err("posizione della firma non valida".into());
        }
        let asset = assets.iter().find(|a| a.id == p.asset_id).ok_or("una firma posizionata non \u{E8} pi\u{F9} disponibile")?;
        by_page.entry(p.page).or_default().push((asset, p));
    }

    let data: &[u8] = &doc.data;
    let mut out = Vec::with_capacity(data.len() + 4096 + placed.len() * 16_384);
    out.extend_from_slice(data);
    if !matches!(out.last(), Some(b'\n') | Some(b'\r')) {
        out.push(b'\n');
    }
    let declared = doc.trailer.int("Size").unwrap_or(0).clamp(0, u32::MAX as i64 / 2) as u32;
    let mut next = declared.max(doc.object_count() as u32).max(1);
    let mut alloc = || {
        let n = next;
        next += 1;
        n
    };
    let mut entries: Vec<NewEntry> = Vec::new();
    // One shared `q` stream serves every well-formed page.
    let mut single_q: Option<u32> = None;

    for (&index, items) in &by_page {
        let page = &doc.pages[index];
        let (page_num, page_gen) = page.obj_ref.ok_or_else(|| format!("la pagina {} non \u{E8} un oggetto indiretto: impossibile firmarla", index + 1))?;
        let balance = content_balance(&doc.page_content(page));

        let prefix_num = match (balance.prefix, single_q) {
            (1, Some(n)) => n,
            (count, _) => {
                let n = alloc();
                write_stream_obj(&mut out, &mut entries, n, "q\n".repeat(count).as_bytes(), false);
                if count == 1 {
                    single_q = Some(n);
                }
                n
            }
        };

        let mut body = Vec::new();
        if balance.open_text {
            body.extend_from_slice(b"ET\n");
        }
        body.extend_from_slice("Q\n".repeat(balance.suffix).as_bytes());
        body.extend_from_slice(&signature_ops(page, items));
        let sig_num = alloc();
        write_stream_obj(&mut out, &mut entries, sig_num, &body, true);

        let mut contents = vec![Obj::Ref(prefix_num, 0)];
        let is_ref = |o: &&Obj| matches!(o, Obj::Ref(..));
        match page.dict.get("Contents") {
            Some(r @ Obj::Ref(..)) => match doc.resolve(r) {
                Obj::Array(a) => contents.extend(a.iter().filter(is_ref).cloned()),
                Obj::Stream(_) => contents.push(r.clone()),
                _ => {}
            },
            Some(Obj::Array(a)) => contents.extend(a.iter().filter(is_ref).cloned()),
            _ => {}
        }
        contents.push(Obj::Ref(sig_num, 0));
        let mut dict = (*page.dict).clone();
        dict.insert("Contents", Obj::Array(Arc::new(contents)));
        entries.push((page_num, page_gen, out.len()));
        out.extend_from_slice(format!("{page_num} {page_gen} obj\n").as_bytes());
        write_dict(&mut out, &dict);
        out.extend_from_slice(b"\nendobj\n");
    }

    let style = if doc.rebuilt {
        XrefStyle::Full
    } else {
        match last_startxref(data) {
            Some(prev) => {
                let mut lx = Lexer::new(data, prev);
                lx.skip_ws();
                if data[lx.pos..].starts_with(b"xref") {
                    XrefStyle::Classic { prev }
                } else {
                    XrefStyle::Stream { prev }
                }
            }
            None => XrefStyle::Full,
        }
    };
    match style {
        XrefStyle::Classic { prev } => write_classic_xref(&mut out, doc, &mut entries, next, prev),
        XrefStyle::Stream { prev } => {
            let rows = entries.iter().map(|e| (e.0, 1u8, e.2 as u64, e.1 as u64)).collect();
            let num = alloc();
            write_xref_stream(&mut out, doc, rows, num, Some(prev));
        }
        XrefStyle::Full => {
            // Repair: describe every object the reader managed to locate, then ours on top.
            let mut rows: BTreeMap<u32, (u8, u64, u64)> = BTreeMap::new();
            rows.insert(0, (0, 0, 0xFFFF));
            for n in 1..doc.object_count() as u32 {
                match doc.xref_entry(n) {
                    XrefEntry::Free => {}
                    XrefEntry::Offset { offset: off, .. } => {
                        rows.insert(n, (1, off as u64, 0));
                    }
                    XrefEntry::Compressed { stm, idx } => {
                        rows.insert(n, (2, stm as u64, idx as u64));
                    }
                }
            }
            for e in &entries {
                rows.insert(e.0, (1, e.2 as u64, e.1 as u64));
            }
            let num = alloc();
            write_xref_stream(&mut out, doc, rows.into_iter().map(|(n, r)| (n, r.0, r.1, r.2)).collect(), num, None);
        }
    }
    Ok(out)
}

/// [`sign_pdf`] followed by a self-check: the result is parsed again and must open through
/// its cross-reference data (no repair scan) with every page still in place. Returns the
/// verified bytes, ready to be written to disk.
pub fn sign_and_verify(doc: &Document, assets: &[SignatureAsset], placed: &[PlacedSignature]) -> Result<Arc<Vec<u8>>, String> {
    let bytes = sign_pdf(doc, assets, placed)?;
    let check = Document::open(bytes).map_err(|e| format!("verifica del PDF firmato non riuscita: {e}"))?;
    if check.rebuilt || check.pages.len() != doc.pages.len() {
        return Err("verifica del PDF firmato non riuscita: struttura non valida".into());
    }
    for p in placed {
        let grew = check.pages.get(p.page).zip(doc.pages.get(p.page)).map(|(new, old)| check.page_content(new).len() > doc.page_content(old).len());
        if grew != Some(true) {
            return Err(format!("verifica del PDF firmato non riuscita: firma assente a pagina {}", p.page + 1));
        }
    }
    Ok(check.data.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::render::render_page;
    use crate::pdf::Pdf;
    use crate::sign::{Stroke, INK_BLU, INK_ROSSO};
    use crate::sign_font::TypedStyle;

    // ------------------------------------------------------------- fixtures

    #[derive(Clone)]
    struct PageSpec {
        media: [f64; 4],
        crop: Option<[f64; 4]>,
        rotate: i32,
        user_unit: Option<f64>,
        /// Content stream source; `None` leaves `/Contents` out altogether.
        content: Option<String>,
        /// Reference a `[stream]` array object instead of the stream itself.
        contents_via_array_object: bool,
    }

    impl PageSpec {
        fn new(w: f64, h: f64) -> PageSpec {
            // A light grey panel so the page is not blank.
            let content = format!("0.9 g 10 10 {} {} re f", w - 20.0, h - 20.0);
            PageSpec { media: [0.0, 0.0, w, h], crop: None, rotate: 0, user_unit: None, content: Some(content), contents_via_array_object: false }
        }
        fn attrs(&self) -> String {
            let b = |r: [f64; 4]| format!("[{} {} {} {}]", r[0], r[1], r[2], r[3]);
            let mut s = format!("/MediaBox {}", b(self.media));
            if let Some(c) = self.crop {
                s += &format!(" /CropBox {}", b(c));
            }
            if self.rotate != 0 {
                s += &format!(" /Rotate {}", self.rotate);
            }
            if let Some(u) = self.user_unit {
                s += &format!(" /UserUnit {u}");
            }
            s
        }
    }

    struct Builder {
        out: Vec<u8>,
        offsets: Vec<(u32, usize)>,
    }

    impl Builder {
        fn new() -> Builder {
            Builder { out: b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec(), offsets: Vec::new() }
        }
        fn obj(&mut self, num: u32, body: &str) {
            self.offsets.push((num, self.out.len()));
            self.out.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
        }
        fn stream(&mut self, num: u32, extra: &str, data: &[u8]) {
            self.offsets.push((num, self.out.len()));
            self.out.extend_from_slice(format!("{num} 0 obj\n<< /Length {}{extra} >>\nstream\n", data.len()).as_bytes());
            self.out.extend_from_slice(data);
            self.out.extend_from_slice(b"\nendstream\nendobj\n");
        }
        /// Classic table; objects must be numbered 1..=n without gaps.
        fn finish_classic(mut self, root: u32) -> Vec<u8> {
            self.offsets.sort();
            let at = self.out.len();
            let n = self.offsets.len() as u32;
            self.out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", n + 1).as_bytes());
            for (i, (num, off)) in self.offsets.iter().enumerate() {
                assert_eq!(*num, i as u32 + 1);
                self.out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
            }
            self.out.extend_from_slice(format!("trailer\n<< /Size {} /Root {root} 0 R /ID [<0011AABB> <0011AABB>] >>\nstartxref\n{at}\n%%EOF", n + 1).as_bytes());
            self.out
        }
    }

    /// Classic-xref document: 1 catalog, 2 page tree, then per page its dictionary and
    /// content objects.
    fn classic_pdf(pages: &[PageSpec]) -> Vec<u8> {
        let mut b = Builder::new();
        b.obj(1, "<< /Type /Catalog /Pages 2 0 R >>");
        let mut next = 3u32;
        let mut kids = Vec::new();
        let mut bodies: Vec<(u32, PageSpec, Vec<u32>)> = Vec::new();
        for p in pages {
            let page_num = next;
            next += 1;
            let mut extra = Vec::new();
            if p.content.is_some() {
                extra.push(next);
                next += 1;
                if p.contents_via_array_object {
                    extra.push(next);
                    next += 1;
                }
            }
            kids.push(format!("{page_num} 0 R"));
            bodies.push((page_num, p.clone(), extra));
        }
        b.obj(2, &format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()));
        for (num, p, extra) in bodies {
            let contents = match extra.as_slice() {
                [] => String::new(),
                [c] => format!(" /Contents {c} 0 R"),
                [_, arr, ..] => format!(" /Contents {arr} 0 R"),
            };
            b.obj(num, &format!("<< /Type /Page /Parent 2 0 R {} /Resources << >>{contents} >>", p.attrs()));
            if let Some(c) = extra.first() {
                b.stream(*c, "", p.content.as_deref().unwrap().as_bytes());
            }
            if let Some(arr) = extra.get(1) {
                b.obj(*arr, &format!("[{} 0 R]", extra[0]));
            }
        }
        b.finish_classic(1)
    }

    /// Cross-reference-stream document whose catalog, page tree and page dictionary all
    /// live inside an object stream (objects 1-3 in stream 5); 4 is the page content.
    fn xref_stream_pdf(p: &PageSpec) -> Vec<u8> {
        let mut b = Builder::new();
        b.stream(4, "", p.content.as_deref().unwrap_or("").as_bytes());
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!("<< /Type /Page /Parent 2 0 R {} /Resources << >> /Contents 4 0 R >>", p.attrs()),
        ];
        let mut header = String::new();
        let mut body = String::new();
        for (i, o) in objs.iter().enumerate() {
            header += &format!("{} {} ", i + 1, body.len());
            body += o;
            body.push('\n');
        }
        b.stream(5, &format!(" /Type /ObjStm /N 3 /First {}", header.len()), format!("{header}{body}").as_bytes());
        let off = |n: u32| b.offsets.iter().find(|(k, _)| *k == n).unwrap().1 as u16;
        let at = b.out.len();
        let mut rows: Vec<[u16; 3]> = vec![[0, 0, 0xFFFF], [2, 5, 0], [2, 5, 1], [2, 5, 2], [1, off(4), 0], [1, off(5), 0]];
        rows.push([1, at as u16, 0]);
        let mut data = Vec::new();
        for r in &rows {
            data.push(r[0] as u8);
            data.extend_from_slice(&r[1].to_be_bytes());
            data.extend_from_slice(&r[2].to_be_bytes());
        }
        b.stream(6, " /Type /XRef /Size 7 /W [1 2 2] /Root 1 0 R /ID [<CAFE> <CAFE>]", &data);
        b.out.extend_from_slice(format!("startxref\n{at}\n%%EOF\n").as_bytes());
        b.out
    }

    /// An asymmetric signature (a bar along the top and one down the left side) that
    /// reveals any flip or rotation.
    fn corner_asset(id: u64) -> SignatureAsset {
        SignatureAsset {
            id,
            name: "angolo".into(),
            aspect: 2.0,
            strokes: vec![
                Stroke { points: vec![(0.1, 0.2), (0.9, 0.2)], color: INK_ROSSO, width: 0.14 },
                Stroke { points: vec![(0.1, 0.2), (0.1, 0.85)], color: INK_ROSSO, width: 0.14 },
            ],
        }
    }

    fn place(id: u64, page: usize, asset: &SignatureAsset, x: f32, y: f32, w: f32) -> PlacedSignature {
        PlacedSignature { id, page, asset_id: asset.id, x_pt: x, y_pt: y, w_pt: w, h_pt: w / asset.aspect }
    }

    fn open(bytes: &[u8]) -> Pdf {
        Pdf::from_bytes(bytes.to_vec()).expect("PDF opens")
    }

    fn render(bytes: &[u8], page: usize, scale: f32) -> (usize, usize, Vec<u8>) {
        let pdf = open(bytes);
        let dl = pdf.display_list(page, false);
        render_page(&pdf, &dl, scale)
    }

    fn is_red(p: &[u8]) -> bool {
        p[0] > 150 && p[1] < 80 && p[2] < 80
    }

    /// Red ink pixels inside and outside the placed rectangle (grown by one pixel).
    fn red_in_out(img: &(usize, usize, Vec<u8>), p: &PlacedSignature, scale: f32) -> (usize, usize) {
        let (w, _, px) = img;
        let (x0, y0) = (p.x_pt * scale - 1.0, p.y_pt * scale - 1.0);
        let (x1, y1) = ((p.x_pt + p.w_pt) * scale + 1.0, (p.y_pt + p.h_pt) * scale + 1.0);
        let (mut inside, mut outside) = (0, 0);
        for (i, c) in px.chunks_exact(4).enumerate() {
            if is_red(c) {
                let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                if x >= x0 && x <= x1 && y >= y0 && y <= y1 {
                    inside += 1;
                } else {
                    outside += 1;
                }
            }
        }
        (inside, outside)
    }

    /// Asserts the corner signature shows up upright exactly where it was placed.
    fn assert_corner_signature(bytes: &[u8], page: usize, p: &PlacedSignature, what: &str) {
        let scale = 2.0f32;
        let img = render(bytes, page, scale);
        let (inside, outside) = red_in_out(&img, p, scale);
        // Two bars of 0.14 * h thickness: 0.8 w and 0.65 h long.
        let expected = (0.14 * p.h_pt * (0.8 * p.w_pt + 0.65 * p.h_pt)) * scale * scale;
        assert!(inside as f32 > expected * 0.8 && (inside as f32) < expected * 1.35, "{what}: {inside} ink pixels in the box, expected about {expected}");
        assert_eq!(outside, 0, "{what}: ink outside the placed rectangle");
        let at = |u: f32, v: f32| {
            let x = ((p.x_pt + u * p.w_pt) * scale) as usize;
            let y = ((p.y_pt + v * p.h_pt) * scale) as usize;
            is_red(&img.2[(y * img.0 + x) * 4..][..4])
        };
        assert!(at(0.5, 0.2) && at(0.85, 0.2), "{what}: top bar is at the top");
        assert!(at(0.1, 0.5) && at(0.1, 0.8), "{what}: side bar is on the left");
        assert!(!at(0.5, 0.6) && !at(0.85, 0.8) && !at(0.6, 0.85), "{what}: the rest of the box is empty");
    }

    // ------------------------------------------------------------- geometry

    fn page_info(media: [f64; 4], rotate: i32, user_unit: f64) -> PageInfo {
        PageInfo { dict: Arc::new(Dict::default()), resources: None, crop_box: media, rotate, user_unit, obj_ref: None }
    }

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9
    }

    #[test]
    fn display_space_inverts_exactly_for_every_rotation_and_crop_origin() {
        for crop in [[0.0, 0.0, 595.0, 842.0], [36.0, 72.0, 436.0, 372.0], [-50.5, -20.25, 149.5, 79.75]] {
            for unit in [1.0, 2.5] {
                for rotate in [0, 90, 180, 270] {
                    let page = page_info(crop, rotate, unit);
                    let base = page.base_matrix();
                    let inv = display_to_user(&page);
                    // inverse(base) really is the inverse, both ways.
                    for m in [base.then(&inv), inv.then(&base)] {
                        for (got, want) in m.to_f32().iter().zip([1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0]) {
                            assert!((got - want).abs() < 1e-5, "rot {rotate} crop {crop:?} unit {unit}: {m:?}");
                        }
                    }
                    // Display corners map to the user-space corners the rotation dictates.
                    let [x0, y0, x1, y1] = crop;
                    let (dw, dh) = page.size();
                    let top_left = inv.apply(0.0, 0.0);
                    let top_right = inv.apply(dw, 0.0);
                    let bottom_left = inv.apply(0.0, dh);
                    let want = match rotate {
                        0 => [(x0, y1), (x1, y1), (x0, y0)],
                        90 => [(x0, y0), (x0, y1), (x1, y0)],
                        180 => [(x1, y0), (x0, y0), (x1, y1)],
                        _ => [(x1, y1), (x1, y0), (x0, y1)],
                    };
                    assert!(close(top_left, want[0]) && close(top_right, want[1]) && close(bottom_left, want[2]), "rot {rotate} crop {crop:?} unit {unit}: {top_left:?} {top_right:?} {bottom_left:?}");
                    // And a point somewhere inside round-trips through user space.
                    let inner = (dw * 0.31, dh * 0.67);
                    let (ux, uy) = inv.apply(inner.0, inner.1);
                    let back = base.apply(ux, uy);
                    assert!((back.0 - inner.0).abs() < 1e-9 && (back.1 - inner.1).abs() < 1e-9, "rot {rotate}: {back:?}");
                    assert!(ux >= x0 - 1e-9 && ux <= x1 + 1e-9 && uy >= y0 - 1e-9 && uy <= y1 + 1e-9, "inside the crop box");
                }
            }
        }
        assert!(invert(&Matrix::new(1.0, 2.0, 2.0, 4.0, 0.0, 0.0)).is_none(), "singular matrices have no inverse");
    }

    #[test]
    fn numbers_and_objects_serialize_as_valid_pdf_syntax() {
        assert_eq!(fmt_num(1.0, 3), "1");
        assert_eq!(fmt_num(-0.0004, 3), "0");
        assert_eq!(fmt_num(12.3456, 3), "12.346");
        assert_eq!(fmt_num(-7.5, 3), "-7.5");
        assert_eq!(fmt_num(1e-9, 6), "0");
        assert_eq!(fmt_num(123456789.0, 3), "123456789");
        assert_eq!(fmt_num(f64::NAN, 3), "0");

        let src = b"<< /Type /Page /A#20B [1 -2.5 (te)(x\\)y) <0A> true null 7 0 R] /Sub << /K /V >> >>";
        let parsed = Lexer::new(src, 0).parse_object(true).unwrap();
        let mut out = Vec::new();
        write_obj(&mut out, &parsed);
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "<< /Type /Page /A#20B [1 -2.5 <7465> <782979> <0A> true null 7 0 R] /Sub << /K /V >> >>");
        // What we write parses back to the same structure.
        let again = Lexer::new(&out, 0).parse_object(true).unwrap();
        let mut out2 = Vec::new();
        write_obj(&mut out2, &again);
        assert_eq!(out, out2);
    }

    #[test]
    fn content_balance_undoes_whatever_the_page_left_behind() {
        let b = |s: &str| content_balance(s.as_bytes());
        assert_eq!(b(""), Balance { prefix: 1, suffix: 1, open_text: false });
        assert_eq!(b("q 1 0 0 1 5 5 cm 0 0 10 10 re f Q"), Balance { prefix: 1, suffix: 1, open_text: false });
        assert_eq!(b("q q 2 0 0 2 0 0 cm 0 0 1 1 re f"), Balance { prefix: 1, suffix: 3, open_text: false }, "two saved states left on the stack");
        assert_eq!(b("0 0 1 1 re f Q Q q"), Balance { prefix: 3, suffix: 2, open_text: false }, "content pops more than it pushed");
        assert_eq!(b("BT /F1 12 Tf (q Q q) Tj"), Balance { prefix: 1, suffix: 1, open_text: true }, "operators inside strings do not count");
        assert_eq!(b("q BI /W 1 /H 1 /BPC 8 /CS /G ID Q EI Q BT ET"), Balance { prefix: 1, suffix: 1, open_text: false }, "inline image data is skipped");
        let flood = "Q ".repeat(500);
        assert_eq!(b(&flood), Balance { prefix: 1, suffix: 1, open_text: false });
    }

    #[test]
    fn signature_stream_uses_round_vector_strokes() {
        let page = page_info([0.0, 0.0, 300.0, 200.0], 0, 1.0);
        let typed = SignatureAsset::typed(1, "Luca", TypedStyle::Corsivo, INK_BLU, None).unwrap();
        let dot = SignatureAsset { id: 2, name: "p".into(), aspect: 1.0, strokes: vec![Stroke { points: vec![(0.5, 0.5)], color: INK_ROSSO, width: 0.4 }] };
        let items = [place(1, 0, &typed, 20.0, 30.0, 120.0), place(2, 0, &dot, 200.0, 100.0, 10.0)];
        let ops = String::from_utf8(signature_ops(&page, &[(&typed, &items[0]), (&dot, &items[1])])).unwrap();
        let lines: Vec<&str> = ops.lines().collect();
        assert_eq!(lines[0], "q");
        assert_eq!(lines[1], "1 0 0 -1 0 200 cm", "display space -> user space for an unrotated page");
        assert_eq!(lines[2], "1 J 1 j [] 0 d", "round caps and joins");
        assert_eq!(*lines.last().unwrap(), "Q");
        assert_eq!(lines.iter().filter(|l| **l == "q").count(), 1);
        assert_eq!(lines.iter().filter(|l| **l == "Q").count(), 1);
        let count = |op: &str| lines.iter().filter(|l| l.ends_with(&format!(" {op}")) || **l == op).count();
        assert!(count("c") > 20, "smooth cubic Bezier segments: {}", count("c"));
        assert!(count("S") >= 4 && count("m") == count("S") + 1, "every stroke is one subpath (plus the dot)");
        assert_eq!(count("RG"), 1, "the stroke colour is set once per run");
        assert!(ops.contains("0.1137 0.3059 0.8471 RG"), "ink colour as RGB: {ops}");
        assert_eq!(count("w"), 1);
        assert_eq!(count("f"), 1, "the dot is a filled circle");
        assert!(ops.contains("0.7255 0.1098 0.1098 rg"));
        // Every operand is a plain decimal number.
        for l in &lines[3..lines.len() - 1] {
            let mut parts: Vec<&str> = l.split(' ').collect();
            let op = parts.pop().unwrap();
            assert!(["m", "l", "c", "S", "f", "RG", "rg", "w"].contains(&op), "unexpected operator in {l:?}");
            assert!(parts.iter().all(|n| n.parse::<f64>().is_ok() && !n.contains('e')), "{l:?}");
        }
        // All coordinates stay inside the placed rectangles.
        for l in lines.iter().filter(|l| l.ends_with(" c") || l.ends_with(" m") || l.ends_with(" l")) {
            let v: Vec<f64> = l.split(' ').filter_map(|n| n.parse().ok()).collect();
            for xy in v.chunks(2) {
                let in_typed = xy[0] >= 20.0 && xy[0] <= 140.0 && xy[1] >= 30.0 && xy[1] <= 30.0 + 120.0 / typed.aspect as f64;
                let in_dot = xy[0] >= 200.0 && xy[0] <= 210.0 && xy[1] >= 100.0 && xy[1] <= 110.0;
                assert!(in_typed || in_dot, "{l:?}");
            }
        }
    }

    #[test]
    fn default_file_name_appends_firmato() {
        assert_eq!(signed_file_name(r"C:\Docs\Contratto 2026.pdf"), "Contratto 2026_firmato.pdf");
        assert_eq!(signed_file_name("relazione.PDF"), "relazione_firmato.pdf");
        assert_eq!(signed_file_name("gi\u{E0}_firmato.pdf"), "gi\u{E0}_firmato.pdf");
        assert_eq!(signed_file_name(""), "documento_firmato.pdf");
    }

    // ----------------------------------------------------------- end to end

    #[test]
    fn classic_xref_pdf_is_signed_with_a_classic_incremental_update() {
        let original = classic_pdf(&[PageSpec::new(300.0, 200.0)]);
        let pdf = open(&original);
        let asset = corner_asset(1);
        let p = place(1, 0, &asset, 60.0, 40.0, 120.0);
        let signed = sign_pdf(&pdf.doc, &[asset], &[p]).unwrap();

        // Strictly incremental: the original file is an untouched prefix.
        assert!(signed.len() > original.len());
        assert_eq!(&signed[..original.len()], &original[..]);
        let tail = String::from_utf8_lossy(&signed[original.len()..]).to_string();
        let prev = last_startxref(&original).unwrap();
        assert!(tail.contains("\nxref\n0 1\n0000000000 65535 f \n"), "classic table: {tail}");
        assert!(tail.contains(&format!("/Prev {prev}")), "chained to the previous startxref");
        assert!(tail.contains("/Root 1 0 R") && tail.contains("/ID [<0011AABB> <0011AABB>]"));
        assert!(!tail.contains("/XRef"), "matches the original xref style");
        assert!(tail.trim_end().ends_with("%%EOF"));
        // The table points at real objects: every entry is 20 bytes and lands on "N G obj".
        let new_xref = last_startxref(&signed).unwrap();
        assert!(signed[new_xref..].starts_with(b"xref"));
        let table = String::from_utf8_lossy(&signed[new_xref..]).to_string();
        let mut lines = table.lines().skip(3);
        let mut seen = 0;
        while let Some(head) = lines.next() {
            if head == "trailer" {
                break;
            }
            let (start, count): (u32, u32) = head.split_once(' ').map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap())).unwrap();
            for i in 0..count {
                let entry = lines.next().unwrap();
                assert_eq!(entry.len(), 19, "20 bytes with the newline: {entry:?}");
                let off: usize = entry[..10].parse().unwrap();
                assert!(signed[off..].starts_with(format!("{} 0 obj", start + i).as_bytes()), "entry for object {}", start + i);
                seen += 1;
            }
        }
        assert_eq!(seen, 3, "prefix stream, signature stream, page");

        let reopened = open(&signed);
        assert!(!reopened.doc.rebuilt, "opens through the new xref, no repair scan");
        assert_eq!(reopened.page_count(), 1);
        assert_eq!(reopened.doc.trailer.int("Size"), Some(pdf.doc.trailer.int("Size").unwrap() + 2), "/Size covers the new objects");
        assert_eq!(reopened.doc.trailer.int("Prev"), Some(prev as i64));
        assert_eq!(reopened.page_size(0), (300.0, 200.0));
        assert_corner_signature(&signed, 0, &p, "classic xref");
        // The original artwork is still there.
        let img = render(&signed, 0, 2.0);
        let grey = img.2.chunks_exact(4).filter(|c| c[0] > 215 && c[0] < 240 && c[0] == c[1] && c[1] == c[2]).count();
        assert!(grey > 180_000, "page content survives: {grey}");
    }

    #[test]
    fn xref_stream_pdf_is_signed_with_an_xref_stream_update() {
        let original = xref_stream_pdf(&PageSpec::new(300.0, 200.0));
        let pdf = open(&original);
        assert!(!pdf.doc.rebuilt, "fixture is a valid xref-stream PDF");
        assert_eq!(pdf.doc.xref_entry(3), XrefEntry::Compressed { stm: 5, idx: 2 }, "the page lives in an object stream");
        let asset = corner_asset(1);
        let p = place(1, 0, &asset, 150.0, 110.0, 100.0);
        let signed = sign_pdf(&pdf.doc, &[asset], &[p]).unwrap();

        assert_eq!(&signed[..original.len()], &original[..]);
        let tail = String::from_utf8_lossy(&signed[original.len()..]).to_string();
        let prev = last_startxref(&original).unwrap();
        assert!(tail.contains("/Type /XRef"), "cross-reference stream: {tail}");
        assert!(!tail.contains("trailer") && !tail.contains("\nxref\n"), "no classic table in an xref-stream file");
        assert!(tail.contains(&format!("/Prev {prev}")));
        assert!(tail.contains("/Root 1 0 R") && tail.contains("/ID [<CAFE> <CAFE>]"));
        let new_xref = last_startxref(&signed).unwrap();
        assert!(new_xref > original.len());
        assert!(String::from_utf8_lossy(&signed[new_xref..new_xref + 12]).contains(" 0 obj"), "startxref points at the stream object");

        let reopened = open(&signed);
        assert!(!reopened.doc.rebuilt);
        assert_eq!(reopened.page_count(), 1);
        // Objects 7 (q), 8 (signature), 9 (xref stream) were added; the page moved out of
        // the object stream into a plain object.
        assert_eq!(reopened.doc.trailer.int("Size"), Some(10));
        assert!(matches!(reopened.doc.xref_entry(3), XrefEntry::Offset { offset: o, .. } if o > original.len()));
        assert!(matches!(reopened.doc.xref_entry(9), XrefEntry::Offset { offset: o, .. } if o == new_xref));
        assert_eq!(reopened.doc.xref_entry(1), XrefEntry::Compressed { stm: 5, idx: 0 }, "untouched objects still come from the old section");
        assert_corner_signature(&signed, 0, &p, "xref stream");
    }

    #[test]
    fn signature_lands_where_placed_for_every_rotation_crop_and_user_unit() {
        let asset = corner_asset(1);
        for rotate in [0, 90, 180, 270] {
            for (crop, unit) in [(None, None), (Some([40.0, 30.0, 280.0, 190.0]), None), (Some([25.0, 15.0, 265.0, 175.0]), Some(1.5))] {
                let mut spec = PageSpec::new(300.0, 200.0);
                spec.rotate = rotate;
                spec.crop = crop;
                spec.user_unit = unit;
                let what = format!("rotate {rotate}, crop {crop:?}, unit {unit:?}");
                for (kind, original) in [("classic", classic_pdf(&[spec.clone()])), ("stream", xref_stream_pdf(&spec))] {
                    let pdf = open(&original);
                    let (pw, ph) = pdf.page_size(0);
                    // Off-centre, so a wrong origin or axis cannot hide.
                    let p = place(1, 0, &asset, pw * 0.12, ph * 0.55, pw * 0.3);
                    let signed = sign_and_verify(&pdf.doc, std::slice::from_ref(&asset), &[p]).unwrap();
                    assert_eq!(open(&signed).page_size(0), (pw, ph));
                    assert_corner_signature(&signed, 0, &p, &format!("{kind}, {what}"));
                }
            }
        }
    }

    #[test]
    fn embedded_signature_matches_the_on_screen_overlay() {
        // What the viewer shows while placing (page render + rasterized overlay) and what
        // the saved PDF renders must be the same picture.
        let mut spec = PageSpec::new(400.0, 300.0);
        spec.crop = Some([20.0, 10.0, 380.0, 290.0]);
        let asset = SignatureAsset::typed(1, "Luca Lucidera", TypedStyle::Corsivo, INK_ROSSO, Some("Firmato il 04/12/2026")).unwrap();
        for rotate in [0, 90, 180, 270] {
            spec.rotate = rotate;
            let original = classic_pdf(&[spec.clone()]);
            let pdf = open(&original);
            let p = PlacedSignature { id: 1, page: 0, asset_id: 1, x_pt: 37.25, y_pt: 51.5, w_pt: 190.0, h_pt: 190.0 / asset.aspect };
            let signed = sign_pdf(&pdf.doc, std::slice::from_ref(&asset), &[p]).unwrap();
            let scale = 3.0f32;
            let (w, h, got) = render(&signed, 0, scale);
            let (_, _, plain) = render(&original, 0, scale);
            let mut want = plain.clone();
            crate::sign::draw_strokes(&mut want, w, h, &asset.strokes_in(p.x_pt * scale, p.y_pt * scale, p.w_pt * scale, p.h_pt * scale));
            assert_eq!(got.len(), w * h * 4);
            let visibly = |a: &[u8], b: &[u8]| (0..3).any(|c| a[c].abs_diff(b[c]) > 96);
            let ink = want.chunks_exact(4).zip(plain.chunks_exact(4)).filter(|(a, b)| visibly(a, b)).count();
            let off = got.chunks_exact(4).zip(want.chunks_exact(4)).filter(|(a, b)| visibly(a, b)).count();
            assert!(ink > 3000, "the overlay has ink: {ink}");
            assert!(off * 25 < ink, "rotate {rotate}: {off} pixels differ visibly between overlay and embedded signature ({ink} ink pixels)");
            let red = |px: &[u8]| px.chunks_exact(4).filter(|c| is_red(c)).count() as f32;
            let ratio = red(&got) / red(&want);
            assert!(ratio > 0.85 && ratio < 1.15, "rotate {rotate}: same amount of ink ({ratio})");
        }
    }

    #[test]
    fn hostile_page_content_cannot_displace_the_signature() {
        let asset = corner_asset(1);
        let quirks = [
            ("ctm left scaled and saved states left open", "q q 0.5 0 0 0.5 80 60 cm 0.9 g 0 0 100 100 re f"),
            ("ctm changed without any save", "0.4 0 0 0.4 30 30 cm 0.9 g 0 0 100 100 re f"),
            ("extra restores", "0.9 g 0 0 100 100 re f Q Q 2 0 0 2 0 0 cm"),
            ("clip left active", "10 10 20 20 re W n 0.9 g 0 0 300 200 re f"),
            ("unterminated text object", "0.9 g 0 0 100 100 re f BT 1 0 0 1 20 20 Tm"),
            ("leftover stroke state", "8 w [3 3] 0 d 0 0 1 RG 0 J 0 j 0.9 g 0 0 50 50 re f"),
        ];
        for (what, content) in quirks {
            let mut spec = PageSpec::new(300.0, 200.0);
            spec.content = Some(content.to_string());
            for original in [classic_pdf(&[spec.clone()]), xref_stream_pdf(&spec)] {
                let pdf = open(&original);
                let p = place(1, 0, &asset, 150.0, 20.0, 120.0);
                let signed = sign_and_verify(&pdf.doc, std::slice::from_ref(&asset), &[p]).unwrap();
                assert_corner_signature(&signed, 0, &p, what);
            }
        }
    }

    #[test]
    fn every_contents_shape_is_extended() {
        let asset = corner_asset(1);
        let mut empty = PageSpec::new(300.0, 200.0);
        empty.content = None;
        let mut via_array = PageSpec::new(300.0, 200.0);
        via_array.contents_via_array_object = true;
        let original = classic_pdf(&[PageSpec::new(300.0, 200.0), empty, via_array]);
        let pdf = open(&original);
        assert_eq!(pdf.page_count(), 3);
        let placed: Vec<PlacedSignature> = (0..3).map(|i| place(i as u64 + 1, i, &asset, 30.0 + 40.0 * i as f32, 20.0 + 30.0 * i as f32, 110.0)).collect();
        let signed = sign_and_verify(&pdf.doc, std::slice::from_ref(&asset), &placed).unwrap();
        let reopened = open(&signed);
        for (i, p) in placed.iter().enumerate() {
            assert_corner_signature(&signed, i, p, &format!("page {}", i + 1));
            let contents = reopened.doc.pages[i].dict.get("Contents").unwrap().as_array().unwrap().len();
            assert_eq!(contents, if i == 1 { 2 } else { 3 }, "page {}: q, original stream(s), signature", i + 1);
        }
        // Well-formed pages share a single `q` stream object.
        let first = |i: usize| match reopened.doc.pages[i].dict.get("Contents").unwrap().as_array().unwrap()[0] {
            Obj::Ref(n, _) => n,
            _ => unreachable!(),
        };
        assert!(first(0) == first(1) && first(1) == first(2));
    }

    #[test]
    fn several_signatures_and_repeated_signing_accumulate() {
        let original = classic_pdf(&[PageSpec::new(300.0, 200.0), PageSpec::new(200.0, 300.0)]);
        let red = corner_asset(1);
        let typed = SignatureAsset::typed(2, "M. Rossi", TypedStyle::Stampatello, INK_ROSSO, None).unwrap();
        let pdf = open(&original);
        let first = [place(1, 0, &red, 20.0, 20.0, 100.0), place(2, 1, &typed, 30.0, 200.0, 140.0), place(3, 0, &red, 170.0, 120.0, 100.0)];
        let once = sign_and_verify(&pdf.doc, &[red.clone(), typed.clone()], &first).unwrap();
        let img0 = render(&once, 0, 2.0);
        assert!(red_in_out(&img0, &first[0], 2.0).0 > 1000 && red_in_out(&img0, &first[2], 2.0).0 > 1000, "both signatures of page 1");
        let img1 = render(&once, 1, 2.0);
        let (inside, outside) = red_in_out(&img1, &first[1], 2.0);
        assert!(inside > 600 && outside == 0, "typed signature on page 2: {inside} / {outside}");

        // Signing the signed file again stacks a second update on top of the first.
        let pdf2 = open(&once);
        let second = [place(9, 0, &red, 100.0, 70.0, 80.0)];
        let twice = sign_and_verify(&pdf2.doc, std::slice::from_ref(&red), &second).unwrap();
        assert_eq!(&twice[..once.len()], &once[..]);
        let reopened = open(&twice);
        assert!(!reopened.doc.rebuilt);
        assert_eq!(reopened.doc.trailer.int("Prev"), Some(last_startxref(&once).unwrap() as i64));
        let img = render(&twice, 0, 2.0);
        for p in [&first[0], &first[2], &second[0]] {
            assert!(red_in_out(&img, p, 2.0).0 > 600, "signature at {:?} is still there", (p.x_pt, p.y_pt));
        }
        assert_eq!(reopened.doc.pages[0].dict.get("Contents").unwrap().as_array().unwrap().len(), 5, "q, [q, page, sig], sig");
    }

    #[test]
    fn damaged_cross_reference_is_repaired_on_save() {
        let asset = corner_asset(1);
        for good in [classic_pdf(&[PageSpec::new(300.0, 200.0)]), xref_stream_pdf(&PageSpec::new(300.0, 200.0))] {
            // Point startxref into the weeds: readers have to scan the file for objects.
            let at = last_startxref(&good).unwrap();
            let text = format!("startxref\n{at}\n");
            let pos = good.windows(text.len()).rposition(|w| w == text.as_bytes()).unwrap();
            let mut broken = good[..pos].to_vec();
            broken.extend_from_slice(b"startxref\n7\n%%EOF\n");
            let pdf = open(&broken);
            assert!(pdf.doc.rebuilt, "fixture needs a repair scan");
            let p = place(1, 0, &asset, 90.0, 60.0, 120.0);
            let signed = sign_and_verify(&pdf.doc, std::slice::from_ref(&asset), &[p]).unwrap();
            assert_eq!(&signed[..broken.len()], &broken[..]);
            let reopened = open(&signed);
            assert!(!reopened.doc.rebuilt, "the update carries a complete cross-reference stream");
            assert!(reopened.doc.trailer.get("Prev").is_none());
            assert_corner_signature(&signed, 0, &p, "repaired file");
        }
    }

    #[test]
    fn invalid_requests_are_refused_with_a_message() {
        let original = classic_pdf(&[PageSpec::new(300.0, 200.0)]);
        let pdf = open(&original);
        let asset = corner_asset(1);
        let ok = place(1, 0, &asset, 10.0, 10.0, 100.0);
        assert!(sign_pdf(&pdf.doc, std::slice::from_ref(&asset), &[]).unwrap_err().contains("nessuna firma"));
        assert!(sign_pdf(&pdf.doc, std::slice::from_ref(&asset), &[PlacedSignature { page: 4, ..ok }]).unwrap_err().contains("pagina 5"));
        assert!(sign_pdf(&pdf.doc, std::slice::from_ref(&asset), &[PlacedSignature { asset_id: 77, ..ok }]).is_err());
        assert!(sign_pdf(&pdf.doc, std::slice::from_ref(&asset), &[PlacedSignature { w_pt: 0.0, ..ok }]).is_err());
        assert!(sign_pdf(&pdf.doc, std::slice::from_ref(&asset), &[PlacedSignature { x_pt: f32::NAN, ..ok }]).is_err());
        assert!(sign_pdf(&pdf.doc, &[], &[ok]).is_err());
    }

    #[test]
    fn benchmark_documents_are_signed_in_place() {
        let paths = crate::cli::bench_paths();
        if paths.is_empty() {
            eprintln!("benchmark PDFs not found: skipping");
            return;
        }
        let asset = SignatureAsset::typed(1, "Luca Lucidera", TypedStyle::Corsivo, [255, 0, 255], Some("Firmato il 04/12/2026")).unwrap();
        let out_dir = std::env::var_os("PDFRS_SIGN_OUT").map(std::path::PathBuf::from);
        for path in &paths {
            let pdf = Pdf::open(path).unwrap();
            let last = pdf.page_count() - 1;
            let mut placed = Vec::new();
            for (i, page) in [0, last].into_iter().enumerate() {
                let (pw, ph) = pdf.page_size(page);
                let w = pw * 0.34;
                placed.push(PlacedSignature { id: i as u64, page, asset_id: 1, x_pt: pw * 0.08, y_pt: ph * 0.8, w_pt: w, h_pt: w / asset.aspect });
            }
            let signed = sign_and_verify(&pdf.doc, std::slice::from_ref(&asset), &placed).unwrap();
            assert_eq!(&signed[..pdf.doc.data.len()], &pdf.doc.data[..], "{path}: incremental");
            assert!(signed.len() - pdf.doc.data.len() < 200 * 1024, "{path}: the update is small ({} bytes)", signed.len() - pdf.doc.data.len());
            if let Some(dir) = &out_dir {
                std::fs::create_dir_all(dir).unwrap();
                let name = signed_file_name(path);
                std::fs::write(dir.join(name), &signed[..]).unwrap();
            }
            let reopened = Pdf::from_bytes(signed.to_vec()).unwrap();
            assert!(!reopened.doc.rebuilt, "{path}: opens through the new xref");
            assert_eq!(reopened.page_count(), pdf.page_count());
            for p in &placed {
                let scale = 0.6f32;
                let before = render_page(&pdf, &pdf.display_list(p.page, false), scale);
                let after = render_page(&reopened, &reopened.display_list(p.page, false), scale);
                assert_eq!((before.0, before.1), (after.0, after.1), "{path}: page size is unchanged");
                // The pure magenta ink shows up inside the placed rectangle, and nothing
                // changes anywhere else on the page.
                let (x0, y0) = ((p.x_pt * scale).floor() as usize, (p.y_pt * scale).floor() as usize);
                let (x1, y1) = (((p.x_pt + p.w_pt) * scale).ceil() as usize, ((p.y_pt + p.h_pt) * scale).ceil() as usize);
                let (mut ink, mut magenta, mut changed_outside) = (0usize, 0usize, 0usize);
                for (i, (a, b)) in after.2.chunks_exact(4).zip(before.2.chunks_exact(4)).enumerate() {
                    let (x, y) = (i % after.0, i / after.0);
                    let inside = x + 1 >= x0 && x <= x1 && y + 1 >= y0 && y <= y1;
                    if a == b {
                        continue;
                    }
                    if inside {
                        ink += 1;
                        if a[0] > a[1].saturating_add(40) && a[2] > a[1].saturating_add(40) {
                            magenta += 1;
                        }
                    } else {
                        changed_outside += 1;
                    }
                }
                assert!(ink > 150 && magenta * 3 > ink, "{path} page {}: signature ink is visible ({ink} pixels, {magenta} magenta)", p.page + 1);
                assert_eq!(changed_outside, 0, "{path} page {}: the rest of the page is untouched", p.page + 1);
            }
        }
    }
}
