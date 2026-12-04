//! CMap parsing: ToUnicode maps and embedded CID encoding CMaps.

use std::collections::HashMap;

use crate::pdf::object::{Lexer, Token};

#[derive(Default, Debug)]
pub struct CMap {
    /// (byte length, low, high)
    pub codespaces: Vec<(usize, u32, u32)>,
    pub uni_chars: HashMap<u32, String>,
    /// (low, high, first destination as UTF-16 units)
    pub uni_ranges: Vec<(u32, u32, Vec<u16>)>,
    pub cid_chars: HashMap<u32, u32>,
    pub cid_ranges: Vec<(u32, u32, u32)>,
}

fn code_of(s: &[u8]) -> u32 {
    s.iter().fold(0u32, |a, b| (a << 8) | *b as u32)
}

fn utf16(s: &[u8]) -> Vec<u16> {
    s.chunks(2).map(|c| if c.len() == 2 { u16::from_be_bytes([c[0], c[1]]) } else { c[0] as u16 }).collect()
}

impl CMap {
    pub fn parse(data: &[u8]) -> CMap {
        let mut cm = CMap::default();
        let mut lx = Lexer::new(data, 0);
        let mut guard = 0u32;
        loop {
            guard += 1;
            if guard > 4_000_000 {
                break;
            }
            match lx.next() {
                Token::Eof => break,
                Token::Keyword(k) => match &k[..] {
                    b"begincodespacerange" => loop {
                        match (lx.next(), lx.next()) {
                            (Token::Str(a), Token::Str(b)) => cm.codespaces.push((a.len().max(1), code_of(&a), code_of(&b))),
                            _ => break,
                        }
                    },
                    b"beginbfchar" => loop {
                        let Token::Str(src) = lx.next() else { break };
                        match lx.next() {
                            Token::Str(dst) => {
                                cm.uni_chars.insert(code_of(&src), String::from_utf16_lossy(&utf16(&dst)));
                            }
                            Token::Name(n) => {
                                if let Some(u) = super::encoding::glyph_to_unicode(&n).and_then(char::from_u32) {
                                    cm.uni_chars.insert(code_of(&src), u.to_string());
                                }
                            }
                            _ => break,
                        }
                    },
                    b"beginbfrange" => loop {
                        let Token::Str(lo) = lx.next() else { break };
                        let Token::Str(hi) = lx.next() else { break };
                        let (lo, hi) = (code_of(&lo), code_of(&hi));
                        match lx.next() {
                            Token::Str(dst) => {
                                if hi >= lo {
                                    cm.uni_ranges.push((lo, hi, utf16(&dst)));
                                }
                            }
                            Token::ArrayStart => {
                                let mut c = lo;
                                loop {
                                    match lx.next() {
                                        Token::Str(dst) => {
                                            cm.uni_chars.insert(c, String::from_utf16_lossy(&utf16(&dst)));
                                            c = c.wrapping_add(1);
                                        }
                                        Token::ArrayEnd | Token::Eof => break,
                                        _ => {}
                                    }
                                }
                            }
                            _ => break,
                        }
                    },
                    b"begincidchar" => loop {
                        let Token::Str(src) = lx.next() else { break };
                        let Token::Int(cid) = lx.next() else { break };
                        cm.cid_chars.insert(code_of(&src), cid as u32);
                    },
                    b"begincidrange" => loop {
                        let Token::Str(lo) = lx.next() else { break };
                        let Token::Str(hi) = lx.next() else { break };
                        let Token::Int(cid) = lx.next() else { break };
                        cm.cid_ranges.push((code_of(&lo), code_of(&hi), cid as u32));
                    },
                    _ => {}
                },
                _ => {}
            }
        }
        cm
    }

    pub fn unicode(&self, code: u32) -> Option<String> {
        if let Some(s) = self.uni_chars.get(&code) {
            return Some(s.clone());
        }
        for (lo, hi, dst) in &self.uni_ranges {
            if code >= *lo && code <= *hi {
                let mut d = dst.clone();
                if let Some(last) = d.last_mut() {
                    *last = last.wrapping_add((code - lo) as u16);
                }
                return Some(String::from_utf16_lossy(&d));
            }
        }
        None
    }

    pub fn cid(&self, code: u32) -> Option<u32> {
        if let Some(c) = self.cid_chars.get(&code) {
            return Some(*c);
        }
        self.cid_ranges.iter().find(|(lo, hi, _)| code >= *lo && code <= *hi).map(|(lo, _, cid)| cid + (code - lo))
    }

    /// Reads the next character code from a string using the codespace ranges.
    pub fn next_code(&self, s: &[u8], i: usize) -> (u32, usize) {
        let mut code = 0u32;
        for n in 1..=4usize {
            if i + n > s.len() {
                break;
            }
            code = (code << 8) | s[i + n - 1] as u32;
            if self.codespaces.iter().any(|(len, lo, hi)| *len == n && code >= *lo && code <= *hi) {
                return (code, n);
            }
        }
        // No match: consume the shortest defined length (or 1).
        let n = self.codespaces.iter().map(|c| c.0).min().unwrap_or(1).min(s.len() - i).max(1);
        (code_of(&s[i..i + n]), n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_unicode() {
        let src = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n1 begincodespacerange <0000> <FFFF> endcodespacerange\n2 beginbfchar <0003> <0020> <0024> <00660069> endbfchar\n1 beginbfrange <0041> <0043> <0061> endbfrange\n1 beginbfrange <0050> <0051> [<0058> <0059>] endbfrange endcmap";
        let cm = CMap::parse(src);
        assert_eq!(cm.unicode(3).as_deref(), Some(" "));
        assert_eq!(cm.unicode(0x24).as_deref(), Some("fi"));
        assert_eq!(cm.unicode(0x42).as_deref(), Some("b"));
        assert_eq!(cm.unicode(0x51).as_deref(), Some("Y"));
        assert_eq!(cm.next_code(&[0, 0x41, 0, 0x42], 2), (0x42, 2));
    }
}
