//! Character encodings and glyph-name <-> Unicode tables.

use std::collections::HashMap;
use std::sync::OnceLock;

/// CFF standard strings 0..=228 (also the Adobe StandardEncoding / ISOAdobe glyph names).
pub const STD_STRINGS: [&str; 229] = [
    ".notdef", "space", "exclam", "quotedbl", "numbersign", "dollar", "percent", "ampersand", "quoteright", "parenleft", "parenright", "asterisk", "plus", "comma", "hyphen", "period", "slash",
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "colon", "semicolon", "less", "equal", "greater", "question", "at", "A", "B", "C", "D", "E", "F", "G", "H", "I",
    "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "bracketleft", "backslash", "bracketright", "asciicircum", "underscore", "quoteleft", "a", "b", "c", "d",
    "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z", "braceleft", "bar", "braceright", "asciitilde", "exclamdown", "cent", "sterling",
    "fraction", "yen", "florin", "section", "currency", "quotesingle", "quotedblleft", "guillemotleft", "guilsinglleft", "guilsinglright", "fi", "fl", "endash", "dagger", "daggerdbl",
    "periodcentered", "paragraph", "bullet", "quotesinglbase", "quotedblbase", "quotedblright", "guillemotright", "ellipsis", "perthousand", "questiondown", "grave", "acute", "circumflex", "tilde",
    "macron", "breve", "dotaccent", "dieresis", "ring", "cedilla", "hungarumlaut", "ogonek", "caron", "emdash", "AE", "ordfeminine", "Lslash", "Oslash", "OE", "ordmasculine", "ae", "dotlessi",
    "lslash", "oslash", "oe", "germandbls", "onesuperior", "logicalnot", "mu", "trademark", "Eth", "onehalf", "plusminus", "Thorn", "onequarter", "divide", "brokenbar", "degree", "thorn",
    "threequarters", "twosuperior", "registered", "minus", "eth", "multiply", "threesuperior", "copyright", "Aacute", "Acircumflex", "Adieresis", "Agrave", "Aring", "Atilde", "Ccedilla", "Eacute",
    "Ecircumflex", "Edieresis", "Egrave", "Iacute", "Icircumflex", "Idieresis", "Igrave", "Ntilde", "Oacute", "Ocircumflex", "Odieresis", "Ograve", "Otilde", "Scaron", "Uacute", "Ucircumflex",
    "Udieresis", "Ugrave", "Yacute", "Ydieresis", "Zcaron", "aacute", "acircumflex", "adieresis", "agrave", "aring", "atilde", "ccedilla", "eacute", "ecircumflex", "edieresis", "egrave", "iacute",
    "icircumflex", "idieresis", "igrave", "ntilde", "oacute", "ocircumflex", "odieresis", "ograve", "otilde", "scaron", "uacute", "ucircumflex", "udieresis", "ugrave", "yacute", "ydieresis", "zcaron",
];

/// Unicode values for STD_STRINGS[1..=228].
const STD_UNICODE: [u16; 229] = [
    0, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x2019, 0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F,
    0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B, 0x5C, 0x5D, 0x5E, 0x5F,
    0x2018, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B, 0x7C, 0x7D, 0x7E, 0xA1,
    0xA2, 0xA3, 0x2044, 0xA5, 0x192, 0xA7, 0xA4, 0x27, 0x201C, 0xAB, 0x2039, 0x203A, 0xFB01, 0xFB02, 0x2013, 0x2020, 0x2021, 0xB7, 0xB6, 0x2022, 0x201A, 0x201E, 0x201D, 0xBB, 0x2026, 0x2030, 0xBF,
    0x60, 0xB4, 0x2C6, 0x2DC, 0xAF, 0x2D8, 0x2D9, 0xA8, 0x2DA, 0xB8, 0x2DD, 0x2DB, 0x2C7, 0x2014, 0xC6, 0xAA, 0x141, 0xD8, 0x152, 0xBA, 0xE6, 0x131, 0x142, 0xF8, 0x153, 0xDF, 0xB9, 0xAC, 0xB5,
    0x2122, 0xD0, 0xBD, 0xB1, 0xDE, 0xBC, 0xF7, 0xA6, 0xB0, 0xFE, 0xBE, 0xB2, 0xAE, 0x2212, 0xF0, 0xD7, 0xB3, 0xA9, 0xC1, 0xC2, 0xC4, 0xC0, 0xC5, 0xC3, 0xC7, 0xC9, 0xCA, 0xCB, 0xC8, 0xCD, 0xCE, 0xCF,
    0xCC, 0xD1, 0xD3, 0xD4, 0xD6, 0xD2, 0xD5, 0x160, 0xDA, 0xDB, 0xDC, 0xD9, 0xDD, 0x178, 0x17D, 0xE1, 0xE2, 0xE4, 0xE0, 0xE5, 0xE3, 0xE7, 0xE9, 0xEA, 0xEB, 0xE8, 0xED, 0xEE, 0xEF, 0xEC, 0xF1, 0xF3,
    0xF4, 0xF6, 0xF2, 0xF5, 0x161, 0xFA, 0xFB, 0xFC, 0xF9, 0xFD, 0xFF, 0x17E,
];

/// Additional glyph names outside the standard strings.
const EXTRA_GLYPHS: &[(&str, u16)] = &[
    ("Euro", 0x20AC),
    ("nbspace", 0xA0),
    ("nonbreakingspace", 0xA0),
    ("sfthyphen", 0xAD),
    ("softhyphen", 0xAD),
    ("micro", 0xB5),
    ("middot", 0xB7),
    ("quotereversed", 0x201B),
    ("minute", 0x2032),
    ("second", 0x2033),
    ("Delta", 0x2206),
    ("Omega", 0x2126),
    ("pi", 0x3C0),
    ("summation", 0x2211),
    ("product", 0x220F),
    ("radical", 0x221A),
    ("infinity", 0x221E),
    ("integral", 0x222B),
    ("approxequal", 0x2248),
    ("notequal", 0x2260),
    ("lessequal", 0x2264),
    ("greaterequal", 0x2265),
    ("lozenge", 0x25CA),
    ("partialdiff", 0x2202),
    ("apple", 0xF8FF),
    ("ff", 0xFB00),
    ("ffi", 0xFB03),
    ("ffl", 0xFB04),
    ("Abreve", 0x102),
    ("abreve", 0x103),
    ("Aogonek", 0x104),
    ("aogonek", 0x105),
    ("Cacute", 0x106),
    ("cacute", 0x107),
    ("Ccaron", 0x10C),
    ("ccaron", 0x10D),
    ("Dcaron", 0x10E),
    ("dcaron", 0x10F),
    ("Dcroat", 0x110),
    ("dcroat", 0x111),
    ("Eogonek", 0x118),
    ("eogonek", 0x119),
    ("Ecaron", 0x11A),
    ("ecaron", 0x11B),
    ("Gbreve", 0x11E),
    ("gbreve", 0x11F),
    ("Idotaccent", 0x130),
    ("Lacute", 0x139),
    ("lacute", 0x13A),
    ("Lcaron", 0x13D),
    ("lcaron", 0x13E),
    ("Nacute", 0x143),
    ("nacute", 0x144),
    ("Ncaron", 0x147),
    ("ncaron", 0x148),
    ("Ohungarumlaut", 0x150),
    ("ohungarumlaut", 0x151),
    ("Racute", 0x154),
    ("racute", 0x155),
    ("Rcaron", 0x158),
    ("rcaron", 0x159),
    ("Sacute", 0x15A),
    ("sacute", 0x15B),
    ("Scedilla", 0x15E),
    ("scedilla", 0x15F),
    ("Tcaron", 0x164),
    ("tcaron", 0x165),
    ("Uring", 0x16E),
    ("uring", 0x16F),
    ("Uhungarumlaut", 0x170),
    ("uhungarumlaut", 0x171),
    ("Zacute", 0x179),
    ("zacute", 0x17A),
    ("Zdotaccent", 0x17B),
    ("zdotaccent", 0x17C),
    ("Amacron", 0x100),
    ("amacron", 0x101),
    ("Emacron", 0x112),
    ("emacron", 0x113),
    ("Imacron", 0x12A),
    ("imacron", 0x12B),
    ("Omacron", 0x14C),
    ("omacron", 0x14D),
    ("Umacron", 0x16A),
    ("umacron", 0x16B),
    ("arrowleft", 0x2190),
    ("arrowup", 0x2191),
    ("arrowright", 0x2192),
    ("arrowdown", 0x2193),
    ("alpha", 0x3B1),
    ("beta", 0x3B2),
    ("gamma", 0x3B3),
    ("delta", 0x3B4),
    ("epsilon", 0x3B5),
    ("theta", 0x3B8),
    ("lambda", 0x3BB),
    ("sigma", 0x3C3),
    ("tau", 0x3C4),
    ("phi", 0x3C6),
    ("omega", 0x3C9),
    ("Sigma", 0x3A3),
    ("Phi", 0x3A6),
    ("Gamma", 0x393),
    ("Theta", 0x398),
    ("Lambda", 0x39B),
    ("Pi", 0x3A0),
    ("estimated", 0x212E),
    ("numero", 0x2116),
    ("checkmark", 0x2713),
    ("uni00A0", 0xA0),
];

const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x2022, 0x201A, 0x192, 0x201E, 0x2026, 0x2020, 0x2021, 0x2C6, 0x2030, 0x160, 0x2039, 0x152, 0x2022, 0x17D, 0x2022, 0x2022, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x2DC,
    0x2122, 0x161, 0x203A, 0x153, 0x2022, 0x17E, 0x178,
];

const MAC_ROMAN_HIGH: &str = "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø¿¡¬√ƒ≈∆«»…\u{A0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\u{F8FF}ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

fn name_map() -> &'static HashMap<&'static str, u16> {
    static MAP: OnceLock<HashMap<&'static str, u16>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        for i in 1..229 {
            m.insert(STD_STRINGS[i], STD_UNICODE[i]);
        }
        for (n, u) in EXTRA_GLYPHS {
            m.insert(*n, *u);
        }
        m
    })
}

fn reverse_map() -> &'static HashMap<u16, &'static str> {
    static MAP: OnceLock<HashMap<u16, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        for (n, u) in EXTRA_GLYPHS.iter().rev() {
            m.insert(*u, *n);
        }
        for i in (1..229).rev() {
            m.insert(STD_UNICODE[i], STD_STRINGS[i]);
        }
        m
    })
}

/// Glyph name -> Unicode scalar (Adobe Glyph List subset plus `uniXXXX` / `uXXXX` forms).
pub fn glyph_to_unicode(name: &str) -> Option<u32> {
    if let Some(u) = name_map().get(name) {
        return Some(*u as u32);
    }
    // Strip suffixes like "a.sc" or "f_i"
    let base = name.split('.').next().unwrap_or(name);
    if base != name {
        if let Some(u) = name_map().get(base) {
            return Some(*u as u32);
        }
    }
    if let Some(hex) = base.strip_prefix("uni") {
        if hex.len() >= 4 {
            return u32::from_str_radix(&hex[..4], 16).ok();
        }
    }
    if let Some(hex) = base.strip_prefix('u') {
        if (4..=6).contains(&hex.len()) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return u32::from_str_radix(hex, 16).ok();
        }
    }
    None
}

pub fn unicode_to_glyph_name(u: u32) -> Option<&'static str> {
    if u > 0xFFFF {
        return None;
    }
    reverse_map().get(&(u as u16)).copied()
}

pub fn mac_roman_table() -> &'static [u16; 256] {
    static T: OnceLock<[u16; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u16; 256];
        for (i, v) in t.iter_mut().enumerate().take(127).skip(32) {
            *v = i as u16;
        }
        for (i, c) in MAC_ROMAN_HIGH.chars().enumerate() {
            if 128 + i < 256 {
                t[128 + i] = c as u32 as u16;
            }
        }
        t
    })
}

pub fn unicode_to_mac_roman(u: u32) -> Option<u8> {
    if (32..127).contains(&u) {
        return Some(u as u8);
    }
    mac_roman_table().iter().position(|&v| v as u32 == u && v != 0).map(|p| p as u8)
}

/// Code -> Unicode table for a named base encoding (0 = undefined).
pub fn base_encoding(name: &str) -> [u16; 256] {
    let mut t = [0u16; 256];
    match name {
        "WinAnsiEncoding" => {
            for (i, v) in t.iter_mut().enumerate().take(256).skip(32) {
                *v = i as u16;
            }
            t[127] = 0x2022;
            for (i, v) in CP1252_HIGH.iter().enumerate() {
                t[128 + i] = *v;
            }
            t[0xA0] = 0x20;
            t[0xAD] = 0x2D;
        }
        "MacRomanEncoding" | "MacExpertEncoding" => {
            t = *mac_roman_table();
        }
        _ => {
            // StandardEncoding
            let mut put = |codes: std::ops::RangeInclusive<usize>, sid: usize| {
                for (k, c) in codes.enumerate() {
                    t[c] = STD_UNICODE[sid + k];
                }
            };
            put(32..=126, 1);
            put(161..=175, 96);
            put(177..=180, 111);
            put(182..=189, 115);
            put(191..=191, 123);
            put(193..=200, 124);
            put(202..=203, 132);
            put(205..=208, 134);
            put(225..=225, 138);
            put(227..=227, 139);
            put(232..=235, 140);
            put(241..=241, 144);
            put(245..=245, 145);
            put(248..=251, 146);
        }
    }
    t
}

/// Code -> standard-string id for Adobe StandardEncoding (used by CFF built-in encodings).
pub fn standard_encoding_sid(code: usize) -> u16 {
    let r = |lo: usize, hi: usize, sid: usize| if (lo..=hi).contains(&code) { Some((sid + code - lo) as u16) } else { None };
    r(32, 126, 1)
        .or_else(|| r(161, 175, 96))
        .or_else(|| r(177, 180, 111))
        .or_else(|| r(182, 189, 115))
        .or_else(|| r(191, 191, 123))
        .or_else(|| r(193, 200, 124))
        .or_else(|| r(202, 203, 132))
        .or_else(|| r(205, 208, 134))
        .or_else(|| r(225, 225, 138))
        .or_else(|| r(227, 227, 139))
        .or_else(|| r(232, 235, 140))
        .or_else(|| r(241, 241, 144))
        .or_else(|| r(245, 245, 145))
        .or_else(|| r(248, 251, 146))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_consistent() {
        assert_eq!(STD_STRINGS[228], "zcaron");
        assert_eq!(STD_UNICODE[228], 0x17E);
        assert_eq!(glyph_to_unicode("Aacute"), Some(0xC1));
        assert_eq!(glyph_to_unicode("germandbls"), Some(0xDF));
        assert_eq!(glyph_to_unicode("uni20AC"), Some(0x20AC));
        assert_eq!(glyph_to_unicode("emdash"), Some(0x2014));
        assert_eq!(unicode_to_glyph_name(0xE8), Some("egrave"));
        assert_eq!(base_encoding("WinAnsiEncoding")[0xE8], 0xE8);
        assert_eq!(base_encoding("WinAnsiEncoding")[0x80], 0x20AC);
        assert_eq!(base_encoding("StandardEncoding")[0xFB], 0xDF);
        assert_eq!(base_encoding("StandardEncoding")[0x27], 0x2019);
        assert_eq!(base_encoding("MacRomanEncoding")[0x8E], 0xE9);
        assert_eq!(mac_roman_table()[0xFF], 0x2C7);
        assert_eq!(standard_encoding_sid(0xFB), 149);
        assert_eq!(STD_STRINGS[149], "germandbls");
        assert_eq!(STD_UNICODE[149], 0xDF);
        assert_eq!(STD_STRINGS[104], "quotesingle");
        assert_eq!(STD_UNICODE[104], 0x27);
        assert_eq!(STD_STRINGS[137], "emdash");
        assert_eq!(STD_UNICODE[137], 0x2014);
        assert_eq!(STD_STRINGS[199], "Zcaron");
        assert_eq!(STD_UNICODE[199], 0x17D);
    }
}
