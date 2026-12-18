//! PDF object model, lexer and object parser (shared by file-level parsing and content streams).

use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum Obj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(Arc<[u8]>),
    Name(Arc<str>),
    Array(Arc<Vec<Obj>>),
    Dict(Arc<Dict>),
    Stream(Arc<Stream>),
    /// Object number and generation (the generation is parsed but never needed for lookups).
    Ref(u32, #[allow(dead_code)] u16),
}

#[derive(Debug, Default, Clone)]
pub struct Dict(pub Vec<(Arc<str>, Obj)>);

/// A stream object: its dictionary plus the raw (still encoded) byte range inside the file buffer.
#[derive(Debug)]
pub struct Stream {
    pub dict: Dict,
    pub start: usize,
    pub len: usize,
    /// Object number and generation of the stream when it belongs to an encrypted document:
    /// the per-object key that decrypts its data is derived from them.
    pub crypt_id: Option<(u32, u16)>,
}

impl Dict {
    pub fn get(&self, key: &str) -> Option<&Obj> {
        self.0.iter().find(|(k, _)| &**k == key).map(|(_, v)| v)
    }
    pub fn insert(&mut self, key: &str, val: Obj) {
        if let Some(e) = self.0.iter_mut().find(|(k, _)| &**k == key) {
            e.1 = val;
        } else {
            self.0.push((Arc::from(key), val));
        }
    }
    pub fn name(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|o| o.as_name())
    }
    pub fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(|o| o.as_int())
    }
}

impl Obj {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Obj::Int(i) => Some(*i),
            Obj::Real(r) => Some(*r as i64),
            _ => None,
        }
    }
    pub fn as_num(&self) -> Option<f64> {
        match self {
            Obj::Int(i) => Some(*i as f64),
            Obj::Real(r) => Some(*r),
            _ => None,
        }
    }
    pub fn as_name(&self) -> Option<&str> {
        match self {
            Obj::Name(n) => Some(n),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&[u8]> {
        match self {
            Obj::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&[Obj]> {
        match self {
            Obj::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Obj::Dict(d) => Some(d),
            Obj::Stream(s) => Some(&s.dict),
            _ => None,
        }
    }
    pub fn as_stream(&self) -> Option<&Arc<Stream>> {
        match self {
            Obj::Stream(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Obj::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Obj::Null)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Int(i64),
    Real(f64),
    Str(Vec<u8>),
    Name(String),
    ArrayStart,
    ArrayEnd,
    DictStart,
    DictEnd,
    /// Any bare word: `obj`, `R`, `true`, `stream`, content operators...
    Keyword(Vec<u8>),
    Eof,
}

#[inline]
pub fn is_white(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}
#[inline]
pub fn is_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}
#[inline]
pub fn is_regular(b: u8) -> bool {
    !is_white(b) && !is_delim(b)
}
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub struct Lexer<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(data: &'a [u8], pos: usize) -> Self {
        Lexer { data, pos }
    }

    pub fn skip_ws(&mut self) {
        let d = self.data;
        while self.pos < d.len() {
            let b = d[self.pos];
            if is_white(b) {
                self.pos += 1;
            } else if b == b'%' {
                while self.pos < d.len() && d[self.pos] != b'\n' && d[self.pos] != b'\r' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    pub fn next(&mut self) -> Token {
        self.skip_ws();
        let d = self.data;
        if self.pos >= d.len() {
            return Token::Eof;
        }
        let b = d[self.pos];
        match b {
            b'[' => {
                self.pos += 1;
                Token::ArrayStart
            }
            b']' => {
                self.pos += 1;
                Token::ArrayEnd
            }
            b'{' | b'}' => {
                self.pos += 1;
                Token::Keyword(vec![b])
            }
            b'<' => {
                if d.get(self.pos + 1) == Some(&b'<') {
                    self.pos += 2;
                    Token::DictStart
                } else {
                    self.pos += 1;
                    self.hex_string()
                }
            }
            b'>' => {
                if d.get(self.pos + 1) == Some(&b'>') {
                    self.pos += 2;
                    Token::DictEnd
                } else {
                    self.pos += 1;
                    self.next()
                }
            }
            b'(' => {
                self.pos += 1;
                self.literal_string()
            }
            b')' => {
                self.pos += 1;
                self.next()
            }
            b'/' => {
                self.pos += 1;
                self.name()
            }
            b'+' | b'-' | b'.' | b'0'..=b'9' => self.number(),
            _ => {
                let s = self.pos;
                while self.pos < d.len() && is_regular(d[self.pos]) {
                    self.pos += 1;
                }
                Token::Keyword(d[s..self.pos].to_vec())
            }
        }
    }

    fn number(&mut self) -> Token {
        let d = self.data;
        let s = self.pos;
        let mut neg = false;
        let mut i = s;
        while i < d.len() && (d[i] == b'+' || d[i] == b'-') {
            if d[i] == b'-' {
                neg = !neg;
            }
            i += 1;
        }
        let mut int: i64 = 0;
        let mut digits = 0;
        let mut overflow = false;
        while i < d.len() && d[i].is_ascii_digit() {
            match int.checked_mul(10).and_then(|v| v.checked_add((d[i] - b'0') as i64)) {
                Some(v) => int = v,
                None => overflow = true,
            }
            digits += 1;
            i += 1;
        }
        let mut real = false;
        let mut frac = 0.0f64;
        if i < d.len() && d[i] == b'.' {
            real = true;
            i += 1;
            let mut scale = 0.1f64;
            while i < d.len() && d[i].is_ascii_digit() {
                frac += (d[i] - b'0') as f64 * scale;
                scale *= 0.1;
                digits += 1;
                i += 1;
            }
            // tolerate garbage like "1.2-3"
            while i < d.len() && (d[i] == b'-' || d[i].is_ascii_digit() || d[i] == b'.') {
                i += 1;
            }
        }
        if digits == 0 {
            // Not a number after all ("-", ".", "+foo"): treat as keyword.
            self.pos = s;
            while self.pos < d.len() && is_regular(d[self.pos]) {
                self.pos += 1;
            }
            if self.pos == s {
                self.pos += 1;
            }
            return Token::Keyword(d[s..self.pos].to_vec());
        }
        // A number directly followed by regular chars (e.g. "1e5", "0R"): consume as part of number.
        if i < d.len() && is_regular(d[i]) && !real && !overflow {
            // keyword glued to a number is unusual; leave it for the next token
        }
        self.pos = i;
        if real || overflow {
            let v = if overflow {
                std::str::from_utf8(&d[s..i]).ok().and_then(|t| t.trim_start_matches('+').parse::<f64>().ok()).unwrap_or(0.0).abs()
            } else {
                int as f64 + frac
            };
            Token::Real(if neg { -v } else { v })
        } else {
            Token::Int(if neg { -int } else { int })
        }
    }

    fn name(&mut self) -> Token {
        let d = self.data;
        let s = self.pos;
        let mut has_hash = false;
        while self.pos < d.len() && is_regular(d[self.pos]) {
            if d[self.pos] == b'#' {
                has_hash = true;
            }
            self.pos += 1;
        }
        let raw = &d[s..self.pos];
        if !has_hash {
            return Token::Name(name_from_bytes(raw));
        }
        let mut out = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'#' {
                if let (Some(h), Some(l)) = (raw.get(i + 1).and_then(|c| hex_val(*c)), raw.get(i + 2).and_then(|c| hex_val(*c))) {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
            }
            out.push(raw[i]);
            i += 1;
        }
        Token::Name(name_from_bytes(&out))
    }

    fn hex_string(&mut self) -> Token {
        let d = self.data;
        let mut out = Vec::new();
        let mut hi: Option<u8> = None;
        while self.pos < d.len() {
            let b = d[self.pos];
            self.pos += 1;
            if b == b'>' {
                break;
            }
            if let Some(v) = hex_val(b) {
                match hi.take() {
                    Some(h) => out.push(h << 4 | v),
                    None => hi = Some(v),
                }
            }
        }
        if let Some(h) = hi {
            out.push(h << 4);
        }
        Token::Str(out)
    }

    fn literal_string(&mut self) -> Token {
        let d = self.data;
        let mut out = Vec::new();
        let mut depth = 1;
        while self.pos < d.len() {
            let b = d[self.pos];
            self.pos += 1;
            match b {
                b'(' => {
                    depth += 1;
                    out.push(b);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push(b);
                }
                b'\\' => {
                    if self.pos >= d.len() {
                        break;
                    }
                    let c = d[self.pos];
                    self.pos += 1;
                    match c {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'\r' => {
                            if d.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut v = (c - b'0') as u32;
                            for _ in 0..2 {
                                match d.get(self.pos) {
                                    Some(&o) if (b'0'..=b'7').contains(&o) => {
                                        v = v * 8 + (o - b'0') as u32;
                                        self.pos += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push(v as u8);
                        }
                        other => out.push(other),
                    }
                }
                b'\r' => {
                    // End-of-line normalisation inside literal strings.
                    if d.get(self.pos) == Some(&b'\n') {
                        self.pos += 1;
                    }
                    out.push(b'\n');
                }
                _ => out.push(b),
            }
        }
        Token::Str(out)
    }

    /// Parses one object. `allow_refs` enables the `N G R` lookahead (file-level syntax only).
    pub fn parse_object(&mut self, allow_refs: bool) -> Option<Obj> {
        let tok = self.next();
        self.parse_from(tok, allow_refs, 0)
    }

    /// Parses a dictionary that must begin with `<<` and terminate with a matching `>>`.
    /// Returns `None` if EOF or an unexpected delimiter is reached before the closing `>>`.
    pub fn parse_closed_dict(&mut self, allow_refs: bool) -> Option<Dict> {
        if self.next() != Token::DictStart {
            return None;
        }
        let mut d = Dict::default();
        loop {
            match self.next() {
                Token::DictEnd => return Some(d),
                Token::Eof => return None,
                Token::Name(k) => {
                    let vt = self.next();
                    match vt {
                        Token::DictEnd => return Some(d),
                        Token::Eof => return None,
                        _ => {
                            if let Some(v) = self.parse_from(vt, allow_refs, 1) {
                                d.0.push((Arc::from(k), v));
                            }
                        }
                    }
                }
                Token::Keyword(ref k) if k == b"endobj" || k == b"stream" || k == b"startxref" => return None,
                _ => {}
            }
        }
    }

    pub fn parse_from(&mut self, tok: Token, allow_refs: bool, depth: u32) -> Option<Obj> {
        if depth > 200 {
            return None;
        }
        Some(match tok {
            Token::Int(i) => {
                if allow_refs && i >= 0 {
                    // Lookahead for "G R".
                    let save = self.pos;
                    if let Token::Int(g) = self.next() {
                        if g >= 0 && g <= 65535 {
                            if let Token::Keyword(k) = self.next() {
                                if k == b"R" {
                                    return Some(Obj::Ref(i as u32, g as u16));
                                }
                            }
                        }
                    }
                    self.pos = save;
                }
                Obj::Int(i)
            }
            Token::Real(r) => Obj::Real(r),
            Token::Str(s) => Obj::Str(Arc::from(s)),
            Token::Name(n) => Obj::Name(Arc::from(n)),
            Token::ArrayStart => {
                let mut v = Vec::new();
                loop {
                    let t = self.next();
                    match t {
                        Token::ArrayEnd | Token::Eof => break,
                        Token::DictEnd => break,
                        Token::Keyword(ref k) if k == b"endobj" || k == b"stream" => break,
                        _ => {
                            if let Some(o) = self.parse_from(t, allow_refs, depth + 1) {
                                v.push(o);
                            }
                        }
                    }
                }
                Obj::Array(Arc::new(v))
            }
            Token::DictStart => {
                let mut d = Dict::default();
                loop {
                    let t = self.next();
                    match t {
                        Token::DictEnd | Token::Eof => break,
                        Token::Name(k) => {
                            let vt = self.next();
                            if vt == Token::DictEnd {
                                break;
                            }
                            if let Some(v) = self.parse_from(vt, allow_refs, depth + 1) {
                                d.0.push((Arc::from(k), v));
                            }
                        }
                        Token::Keyword(ref k) if k == b"endobj" || k == b"stream" => break,
                        _ => {}
                    }
                }
                Obj::Dict(Arc::new(d))
            }
            Token::Keyword(k) => match &k[..] {
                b"true" => Obj::Bool(true),
                b"false" => Obj::Bool(false),
                b"null" => Obj::Null,
                _ => return None,
            },
            Token::ArrayEnd | Token::DictEnd | Token::Eof => return None,
        })
    }
}

/// First code point of the private-use range that carries name bytes which are not UTF-8.
const NAME_ESCAPE: u32 = 0xF700;

/// Decodes the bytes of a name. Names are arbitrary byte strings: valid UTF-8 maps to itself
/// and any other byte is carried through a private-use code point (`U+F700 + byte`), so that
/// [`name_to_bytes`] can reproduce the original bytes exactly when a file is rewritten.
pub fn name_from_bytes(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(good).unwrap_or_default());
                out.push(char::from_u32(NAME_ESCAPE + bad[0] as u32).unwrap_or('\u{FFFD}'));
                rest = &bad[1..];
            }
        }
    }
}

/// The original bytes of a name decoded by [`name_from_bytes`].
pub fn name_to_bytes(name: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    for c in name.chars() {
        let u = c as u32;
        if (NAME_ESCAPE + 0x80..=NAME_ESCAPE + 0xFF).contains(&u) {
            out.push((u - NAME_ESCAPE) as u8);
        } else {
            out.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes());
        }
    }
    out
}

/// Decodes a PDF text string (PDFDocEncoding approximated as Latin-1, or UTF-16BE with BOM).
pub fn text_string(s: &[u8]) -> String {
    if s.len() >= 2 && s[0] == 0xFE && s[1] == 0xFF {
        let units: Vec<u16> = s[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else if s.len() >= 3 && s[0] == 0xEF && s[1] == 0xBB && s[2] == 0xBF {
        String::from_utf8_lossy(&s[3..]).into_owned()
    } else {
        s.iter().map(|&b| b as char).collect()
    }
}
