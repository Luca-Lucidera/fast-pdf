//! PDF font loading: simple (TrueType / Type1 / Type1C) and composite (Type0 / CID) fonts,
//! encodings, widths, glyph outlines and ToUnicode.

pub mod cff;
pub mod cmap;
pub mod encoding;
pub mod truetype;
pub mod type1;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use self::cff::Cff;
use self::cmap::CMap;
use self::truetype::TrueType;
use self::type1::Type1;
use super::document::Document;
use super::geom::{Matrix, Path, Rect};
use super::object::{Dict, Obj, Stream};

/// A glyph outline normalised to the em square (y up) with its bounds.
pub struct GlyphOutline {
    pub path: Path,
    pub bounds: Rect,
}

/// Type 3 font data: per-code CharProc streams, FontMatrix, and optional font Resources.
pub struct Type3Font {
    pub font_matrix: Matrix,
    char_procs: Box<[Option<Arc<Stream>>; 256]>,
    decoded: Mutex<HashMap<u8, Arc<Vec<u8>>>>,
    pub resources: Option<Arc<Dict>>,
}

impl Type3Font {
    /// Returns the decoded content-stream bytes for `code`, caching the result.
    pub fn char_proc_bytes(&self, doc: &Document, code: u8) -> Option<Arc<Vec<u8>>> {
        let stream = self.char_procs[code as usize].as_ref()?;
        if let Some(cached) = self.decoded.lock().unwrap().get(&code) {
            return Some(cached.clone());
        }
        let bytes = Arc::new(doc.stream_bytes(stream));
        self.decoded.lock().unwrap().insert(code, bytes.clone());
        Some(bytes)
    }
}

enum Outlines {
    TrueType(Arc<TrueType>),
    Cff(Arc<Cff>),
    Type1(Arc<Type1>),
    Type3(Arc<Type3Font>),
    None,
}

enum CidMap {
    Identity,
    Table(Vec<u16>),
    /// CID-keyed CFF: resolve through the charset.
    CffCharset,
    /// Non-embedded composite font substituted with a TrueType font: resolve via ToUnicode.
    SubstituteUnicode,
}

pub struct Font {
    pub embedded: bool,
    pub composite: bool,
    outlines: Outlines,
    /// Glyph units -> em square (2x2 matrix).
    scale: [f32; 4],
    simple_gid: Box<[u16; 256]>,
    simple_w: Box<[f32; 256]>,
    simple_uni: Box<[u16; 256]>,
    has_pdf_widths: bool,
    cid_map: CidMap,
    cid_w: HashMap<u32, f32>,
    dw: f32,
    has_explicit_dw: bool,
    enc_cmap: Option<CMap>,
    to_unicode: Option<CMap>,
    glyphs: Mutex<HashMap<u64, Option<Arc<GlyphOutline>>>>,
    ascent: f32,
    descent: f32,
    pub kind: &'static str,
}

/// Slots for in-memory fallback TrueType fonts used when a PDF references a non-embedded font
/// (e.g. Standard 14 Helvetica, Times, Courier). Essential on WASM where no OS font directory exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum FallbackFont {
    Sans = 0,
    SansBold = 1,
    SansItalic = 2,
    SansBoldItalic = 3,
    Serif = 4,
    SerifBold = 5,
    SerifItalic = 6,
    SerifBoldItalic = 7,
    Mono = 8,
    MonoBold = 9,
    MonoItalic = 10,
    MonoBoldItalic = 11,
    Symbol = 12,
    Dingbats = 13,
}

impl FallbackFont {
    pub fn from_u32(v: u32) -> Option<FallbackFont> {
        match v {
            0 => Some(FallbackFont::Sans),
            1 => Some(FallbackFont::SansBold),
            2 => Some(FallbackFont::SansItalic),
            3 => Some(FallbackFont::SansBoldItalic),
            4 => Some(FallbackFont::Serif),
            5 => Some(FallbackFont::SerifBold),
            6 => Some(FallbackFont::SerifItalic),
            7 => Some(FallbackFont::SerifBoldItalic),
            8 => Some(FallbackFont::Mono),
            9 => Some(FallbackFont::MonoBold),
            10 => Some(FallbackFont::MonoItalic),
            11 => Some(FallbackFont::MonoBoldItalic),
            12 => Some(FallbackFont::Symbol),
            13 => Some(FallbackFont::Dingbats),
            _ => None,
        }
    }
}

fn registered_fonts() -> &'static Mutex<HashMap<FallbackFont, Arc<TrueType>>> {
    static REG: OnceLock<Mutex<HashMap<FallbackFont, Arc<TrueType>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers an in-memory TrueType font (`glyf` outlines) for a fallback slot.
/// Returns `true` if the bytes parsed as a valid TrueType font with glyph outlines.
pub fn register_fallback_font(slot: FallbackFont, bytes: Vec<u8>) -> bool {
    let Some(tt) = TrueType::parse(bytes).filter(|t| t.has_glyf()) else {
        return false;
    };
    registered_fonts().lock().unwrap().insert(slot, Arc::new(tt));
    true
}

/// Returns `true` if a fallback font is registered for `slot`.
pub fn has_fallback_font(slot: FallbackFont) -> bool {
    registered_fonts().lock().unwrap().contains_key(&slot)
}

fn registered_substitute(slot: FallbackFont) -> Option<Arc<TrueType>> {
    let g = registered_fonts().lock().unwrap();
    if g.is_empty() {
        return None;
    }
    let chain: &[FallbackFont] = match slot {
        FallbackFont::Symbol => &[FallbackFont::Symbol],
        FallbackFont::Dingbats => &[FallbackFont::Dingbats],
        FallbackFont::Sans => &[FallbackFont::Sans],
        FallbackFont::SansBold => &[FallbackFont::SansBold, FallbackFont::Sans],
        FallbackFont::SansItalic => &[FallbackFont::SansItalic, FallbackFont::Sans],
        FallbackFont::SansBoldItalic => &[FallbackFont::SansBoldItalic, FallbackFont::SansBold, FallbackFont::SansItalic, FallbackFont::Sans],
        FallbackFont::Serif => &[FallbackFont::Serif, FallbackFont::Sans],
        FallbackFont::SerifBold => &[FallbackFont::SerifBold, FallbackFont::Serif, FallbackFont::SansBold, FallbackFont::Sans],
        FallbackFont::SerifItalic => &[FallbackFont::SerifItalic, FallbackFont::Serif, FallbackFont::SansItalic, FallbackFont::Sans],
        FallbackFont::SerifBoldItalic => &[FallbackFont::SerifBoldItalic, FallbackFont::SerifBold, FallbackFont::Serif, FallbackFont::SansBold, FallbackFont::Sans],
        FallbackFont::Mono => &[FallbackFont::Mono, FallbackFont::Sans],
        FallbackFont::MonoBold => &[FallbackFont::MonoBold, FallbackFont::Mono, FallbackFont::SansBold, FallbackFont::Sans],
        FallbackFont::MonoItalic => &[FallbackFont::MonoItalic, FallbackFont::Mono, FallbackFont::SansItalic, FallbackFont::Sans],
        FallbackFont::MonoBoldItalic => &[FallbackFont::MonoBoldItalic, FallbackFont::MonoBold, FallbackFont::Mono, FallbackFont::SansBold, FallbackFont::Sans],
    };
    chain.iter().find_map(|s| g.get(s).cloned())
}

#[cfg(not(target_arch = "wasm32"))]
fn system_font_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let windir = std::env::var("WINDIR").or_else(|_| std::env::var("SystemRoot")).unwrap_or_else(|_| "C:\\Windows".to_string());
        dirs.push(std::path::PathBuf::from(format!("{windir}\\Fonts")));
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(std::path::PathBuf::from(format!("{local}\\Microsoft\\Windows\\Fonts")));
        }
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push(std::path::PathBuf::from("/Library/Fonts"));
        dirs.push(std::path::PathBuf::from("/System/Library/Fonts/Supplemental"));
        dirs.push(std::path::PathBuf::from("/System/Library/Fonts"));
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(std::path::PathBuf::from(format!("{home}/Library/Fonts")));
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for dir in [
            "/usr/share/fonts/truetype/liberation",
            "/usr/share/fonts/truetype/liberation2",
            "/usr/share/fonts/truetype/dejavu",
            "/usr/share/fonts/liberation",
            "/usr/share/fonts/TTF",
            "/usr/local/share/fonts",
        ] {
            dirs.push(std::path::PathBuf::from(dir));
        }
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(std::path::PathBuf::from(format!("{home}/.local/share/fonts")));
        }
    }
    dirs
}

#[cfg(not(target_arch = "wasm32"))]
fn load_ttf_file(path: &std::path::Path) -> Option<Arc<TrueType>> {
    static PATH_CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, Option<Arc<TrueType>>>>> = OnceLock::new();
    let cache = PATH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(f) = cache.lock().unwrap().get(path) {
        return f.clone();
    }
    let font = std::fs::read(path).ok().and_then(TrueType::parse).filter(|t| t.has_glyf()).map(Arc::new);
    cache.lock().unwrap().insert(path.to_path_buf(), font.clone());
    font
}

#[cfg(not(target_arch = "wasm32"))]
fn system_font(file: &str) -> Option<Arc<TrueType>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<TrueType>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(f) = cache.lock().unwrap().get(file) {
        return f.clone();
    }
    let font = system_font_dirs().into_iter().find_map(|d| {
        let p = d.join(file);
        p.is_file().then(|| load_ttf_file(&p)).flatten()
    });
    cache.lock().unwrap().insert(file.to_string(), font.clone());
    font
}

#[cfg(not(target_arch = "wasm32"))]
fn normalize_font_key(s: &str) -> String {
    s.bytes().filter(|b| b.is_ascii_alphanumeric()).map(|b| b.to_ascii_lowercase() as char).collect()
}

#[cfg(not(target_arch = "wasm32"))]
fn system_font_by_name(name: &str, bold: bool, italic: bool) -> Option<Arc<TrueType>> {
    let key = normalize_font_key(name);
    if key.is_empty() {
        return None;
    }
    let base_key = key
        .strip_suffix("regular")
        .or_else(|| key.strip_suffix("roman"))
        .or_else(|| key.strip_suffix("psmt"))
        .or_else(|| key.strip_suffix("mt"))
        .unwrap_or(&key);
    // Let the multi-platform styled core fallback table handle Standard-14 / core aliases.
    if matches!(
        base_key,
        "arial" | "helvetica" | "times" | "timesnewroman" | "courier" | "couriernew"
    ) {
        return None;
    }
    // Common Windows/macOS system font families whose filenames differ from their PostScript names.
    let pick = |r: &'static str, b: &'static str, i: &'static str, bi: &'static str| -> &'static str {
        match (bold, italic) {
            (false, false) => r,
            (true, false) => b,
            (false, true) => i,
            (true, true) => bi,
        }
    };
    let mapped = if key.starts_with("calibri") {
        Some(pick("calibri.ttf", "calibrib.ttf", "calibrii.ttf", "calibriz.ttf"))
    } else if key.starts_with("segoeui") {
        Some(pick("segoeui.ttf", "segoeuib.ttf", "segoeuii.ttf", "segoeuiz.ttf"))
    } else if key.starts_with("verdana") {
        Some(pick("verdana.ttf", "verdanab.ttf", "verdanai.ttf", "verdanaz.ttf"))
    } else if key.starts_with("tahoma") {
        Some(pick("tahoma.ttf", "tahomabd.ttf", "tahoma.ttf", "tahomabd.ttf"))
    } else if key.starts_with("georgia") {
        Some(pick("georgia.ttf", "georgiab.ttf", "georgiai.ttf", "georgiaz.ttf"))
    } else if key.starts_with("trebuchet") {
        Some(pick("trebuc.ttf", "trebucbd.ttf", "trebucit.ttf", "trebucbi.ttf"))
    } else if key.starts_with("consolas") {
        Some(pick("consola.ttf", "consolab.ttf", "consolai.ttf", "consolaz.ttf"))
    } else if key.starts_with("comicsans") {
        Some(pick("comic.ttf", "comicbd.ttf", "comici.ttf", "comicz.ttf"))
    } else if key.starts_with("arialnarrow") {
        Some(pick("ARIALN.TTF", "ARIALNB.TTF", "ARIALNI.TTF", "ARIALNBI.TTF"))
    } else {
        None
    };
    if let Some(file) = mapped {
        if let Some(f) = system_font(file) {
            return Some(f);
        }
    }
    // Lazy filename-stem index of installed TrueType fonts (catches user-installed fonts too).
    static INDEX: OnceLock<HashMap<String, std::path::PathBuf>> = OnceLock::new();
    let idx = INDEX.get_or_init(|| {
        let mut map = HashMap::new();
        for dir in system_font_dirs() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let path = entry.path();
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if !ext.eq_ignore_ascii_case("ttf") {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let k = normalize_font_key(stem);
                    if !k.is_empty() {
                        map.entry(k).or_insert(path);
                    }
                }
            }
        }
        map
    });
    if bold || italic {
        let key_has_bold = key.contains("bold") || key.contains("black") || key.contains("heavy") || key.contains("semibold") || key.contains("demi");
        let key_has_italic = key.contains("italic") || key.contains("oblique");
        if (!bold || key_has_bold) && (!italic || key_has_italic) {
            if let Some(p) = idx.get(&key) {
                return load_ttf_file(p);
            }
        }
        let suffixes: &[&str] = match (bold, italic) {
            (true, true) => &["bolditalic", "boldoblique", "bi", "z"],
            (true, false) => &["bold", "bd", "b"],
            (false, true) => &["italic", "oblique", "it", "i"],
            (false, false) => &[],
        };
        for suf in suffixes {
            let cand = format!("{base_key}{suf}");
            if let Some(p) = idx.get(&cand) {
                return load_ttf_file(p);
            }
        }
        return None;
    }
    if let Some(p) = idx.get(&key) {
        return load_ttf_file(p);
    }
    if base_key != key {
        if let Some(p) = idx.get(base_key) {
            return load_ttf_file(p);
        }
    }
    None
}

/// Picks a substitute font (in-memory registered fallback first, then OS fonts on native targets)
/// for a non-embedded PDF font.
fn substitute(name: &str, flags: i64, weight: f64, italic_angle: f64) -> Option<(Arc<TrueType>, bool)> {
    let n = name.to_ascii_lowercase();
    let bold = n.contains("bold")
        || n.contains("black")
        || n.contains("heavy")
        || n.contains("semibold")
        || n.contains("demi")
        || flags & (1 << 18) != 0
        || weight >= 600.0;
    let italic = n.contains("italic") || n.contains("oblique") || flags & (1 << 6) != 0 || italic_angle.abs() > 1.0;
    if n.contains("symbol") {
        if let Some(f) = registered_substitute(FallbackFont::Symbol) {
            return Some((f, true));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(f) = system_font("symbol.ttf") {
            return Some((f, true));
        }
    }
    if n.contains("dingbat") || n.contains("wingding") {
        if let Some(f) = registered_substitute(FallbackFont::Dingbats) {
            return Some((f, true));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(f) = system_font("wingding.ttf") {
            return Some((f, true));
        }
    }
    let is_mono = n.contains("courier") || n.contains("mono") || n.contains("consol") || flags & 1 != 0;
    let is_serif = !is_mono
        && (n.contains("times")
            || n.contains("georgia")
            || n.contains("garamond")
            || n.contains("minion")
            || (n.contains("serif") && !n.contains("sans"))
            || (flags & 2 != 0 && !n.contains("arial") && !n.contains("helvetica")));
    let slot = match (is_mono, is_serif, bold, italic) {
        (true, _, false, false) => FallbackFont::Mono,
        (true, _, true, false) => FallbackFont::MonoBold,
        (true, _, false, true) => FallbackFont::MonoItalic,
        (true, _, true, true) => FallbackFont::MonoBoldItalic,
        (false, true, false, false) => FallbackFont::Serif,
        (false, true, true, false) => FallbackFont::SerifBold,
        (false, true, false, true) => FallbackFont::SerifItalic,
        (false, true, true, true) => FallbackFont::SerifBoldItalic,
        (false, false, false, false) => FallbackFont::Sans,
        (false, false, true, false) => FallbackFont::SansBold,
        (false, false, false, true) => FallbackFont::SansItalic,
        (false, false, true, true) => FallbackFont::SansBoldItalic,
    };
    if let Some(f) = registered_substitute(slot) {
        return Some((f, false));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Some(f) = system_font_by_name(name, bold, italic) {
            return Some((f, false));
        }
        let pick = |r: &'static str, b: &'static str, i: &'static str, bi: &'static str| -> &'static str {
            match (bold, italic) {
                (false, false) => r,
                (true, false) => b,
                (false, true) => i,
                (true, true) => bi,
            }
        };
        let candidates: [&str; 4] = if is_mono {
            [
                pick("cour.ttf", "courbd.ttf", "couri.ttf", "courbi.ttf"),
                pick("Courier New.ttf", "Courier New Bold.ttf", "Courier New Italic.ttf", "Courier New Bold Italic.ttf"),
                pick("LiberationMono-Regular.ttf", "LiberationMono-Bold.ttf", "LiberationMono-Italic.ttf", "LiberationMono-BoldItalic.ttf"),
                pick("DejaVuSansMono.ttf", "DejaVuSansMono-Bold.ttf", "DejaVuSansMono-Oblique.ttf", "DejaVuSansMono-BoldOblique.ttf"),
            ]
        } else if is_serif {
            [
                pick("times.ttf", "timesbd.ttf", "timesi.ttf", "timesbi.ttf"),
                pick("Times New Roman.ttf", "Times New Roman Bold.ttf", "Times New Roman Italic.ttf", "Times New Roman Bold Italic.ttf"),
                pick("LiberationSerif-Regular.ttf", "LiberationSerif-Bold.ttf", "LiberationSerif-Italic.ttf", "LiberationSerif-BoldItalic.ttf"),
                pick("DejaVuSerif.ttf", "DejaVuSerif-Bold.ttf", "DejaVuSerif-Italic.ttf", "DejaVuSerif-BoldItalic.ttf"),
            ]
        } else {
            [
                pick("arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf"),
                pick("Arial.ttf", "Arial Bold.ttf", "Arial Italic.ttf", "Arial Bold Italic.ttf"),
                pick("LiberationSans-Regular.ttf", "LiberationSans-Bold.ttf", "LiberationSans-Italic.ttf", "LiberationSans-BoldItalic.ttf"),
                pick("DejaVuSans.ttf", "DejaVuSans-Bold.ttf", "DejaVuSans-Oblique.ttf", "DejaVuSans-BoldOblique.ttf"),
            ]
        };
        for file in candidates {
            if let Some(f) = system_font(file) {
                return Some((f, false));
            }
        }
        return system_font("arial.ttf")
            .or_else(|| system_font("LiberationSans-Regular.ttf"))
            .or_else(|| system_font("DejaVuSans.ttf"))
            .or_else(|| system_font("Arial.ttf"))
            .map(|f| (f, false));
    }
    #[cfg(target_arch = "wasm32")]
    None
}

impl Font {
    pub fn load(doc: &Document, dict: &Dict) -> Font {
        let subtype = dict.name("Subtype").unwrap_or("").to_string();
        let base_name = doc.get_name(dict, "BaseFont").unwrap_or_default();
        let clean_name = base_name.split('+').next_back().unwrap_or("").to_string();
        let mut font = Font {
            embedded: false,
            composite: subtype == "Type0",
            outlines: Outlines::None,
            scale: [0.001, 0.0, 0.0, 0.001],
            simple_gid: Box::new([0; 256]),
            simple_w: Box::new([0.0; 256]),
            simple_uni: Box::new([0; 256]),
            has_pdf_widths: false,
            cid_map: CidMap::Identity,
            cid_w: HashMap::new(),
            dw: 1.0,
            has_explicit_dw: false,
            enc_cmap: None,
            to_unicode: None,
            glyphs: Mutex::new(HashMap::new()),
            ascent: 0.88,
            descent: -0.22,
            kind: "none",
        };
        if let Obj::Stream(s) = doc.get(dict, "ToUnicode") {
            font.to_unicode = Some(CMap::parse(&doc.stream_bytes(&s)));
        }
        if font.composite {
            font.load_composite(doc, dict, &clean_name);
        } else {
            font.load_simple(doc, dict, &subtype, &clean_name);
        }
        font
    }

    fn load_program(&mut self, doc: &Document, desc: Option<&Dict>) -> bool {
        let Some(desc) = desc else { return false };
        if let Obj::Stream(s) = doc.get(desc, "FontFile") {
            let bytes = doc.stream_bytes(&s);
            let l1 = doc.get_int(&s.dict, "Length1").filter(|&v| v > 0).map(|v| v as usize);
            let l2 = doc.get_int(&s.dict, "Length2").filter(|&v| v > 0).map(|v| v as usize);
            if let Some(t1) = Type1::parse(&bytes, l1, l2) {
                let m = t1.font_matrix;
                self.scale = [m[0], m[1], m[2], m[3]];
                self.outlines = Outlines::Type1(Arc::new(t1));
                self.kind = "Type1";
                return true;
            }
        }
        if let Obj::Stream(s) = doc.get(desc, "FontFile2") {
            if let Some(tt) = TrueType::parse(doc.stream_bytes(&s)) {
                if tt.has_glyf() {
                    let u = 1.0 / tt.units_per_em as f32;
                    self.scale = [u, 0.0, 0.0, u];
                    self.outlines = Outlines::TrueType(Arc::new(tt));
                    self.kind = "TrueType";
                    return true;
                }
            }
        }
        if let Obj::Stream(s) = doc.get(desc, "FontFile3") {
            let bytes = doc.stream_bytes(&s);
            let cff_bytes = if bytes.starts_with(b"OTTO") || bytes.starts_with(&[0, 1, 0, 0]) || bytes.starts_with(b"true") {
                match TrueType::parse(bytes) {
                    Some(tt) => {
                        if let Some(t) = tt.table(b"CFF ") {
                            Some(t.to_vec())
                        } else if tt.has_glyf() {
                            let u = 1.0 / tt.units_per_em as f32;
                            self.scale = [u, 0.0, 0.0, u];
                            self.outlines = Outlines::TrueType(Arc::new(tt));
                            self.kind = "OpenType/glyf";
                            return true;
                        } else {
                            None
                        }
                    }
                    None => None,
                }
            } else {
                Some(bytes)
            };
            if let Some(cff) = cff_bytes.and_then(Cff::parse) {
                let m = cff.font_matrix;
                self.scale = [m[0], m[1], m[2], m[3]];
                self.outlines = Outlines::Cff(Arc::new(cff));
                self.kind = "CFF";
                return true;
            }
        }
        false
    }

    fn load_metrics(&mut self, doc: &Document, desc: Option<&Dict>) {
        let Some(desc) = desc else { return };
        if let Some(a) = doc.get_num(desc, "Ascent") {
            let a = (a as f32) / 1000.0;
            if a.is_finite() && a > 0.3 && a < 1.5 {
                self.ascent = a.clamp(0.65, 1.15);
            }
        }
        if let Some(d) = doc.get_num(desc, "Descent") {
            let mut d = (d as f32) / 1000.0;
            if d > 0.0 && d < 0.6 {
                d = -d;
            }
            if d.is_finite() && d < -0.02 && d > -0.8 {
                self.descent = d.clamp(-0.45, -0.10);
            }
        }
    }

    fn load_simple(&mut self, doc: &Document, dict: &Dict, subtype: &str, name: &str) {
        let desc = doc.get_dict(dict, "FontDescriptor");
        self.load_metrics(doc, desc.as_deref());
        let flags = desc.as_ref().and_then(|d| doc.get_int(d, "Flags")).unwrap_or(0);
        let weight = desc.as_ref().and_then(|d| doc.get_num(d, "FontWeight")).unwrap_or(0.0);
        let italic_angle = desc.as_ref().and_then(|d| doc.get_num(d, "ItalicAngle")).unwrap_or(0.0);
        self.embedded = self.load_program(doc, desc.as_deref());
        let mut substituted_symbolic = false;
        if !self.embedded && subtype != "Type3" {
            if let Some((tt, sym)) = substitute(name, flags, weight, italic_angle) {
                let u = 1.0 / tt.units_per_em as f32;
                self.scale = [u, 0.0, 0.0, u];
                self.outlines = Outlines::TrueType(tt);
                self.kind = "substitute";
                substituted_symbolic = sym;
            }
        }
        // ---- Encoding
        let enc = doc.get(dict, "Encoding");
        let mut base: Option<[u16; 256]> = None;
        let mut names: Vec<Option<String>> = vec![None; 256];
        let mut has_encoding = false;
        match &enc {
            Obj::Name(n) => {
                base = Some(encoding::base_encoding(n));
                has_encoding = true;
            }
            Obj::Dict(d) => {
                has_encoding = true;
                if let Some(b) = doc.get_name(d, "BaseEncoding") {
                    base = Some(encoding::base_encoding(&b));
                }
                if let Obj::Array(diff) = doc.get(d, "Differences") {
                    let mut code = 0usize;
                    for item in diff.iter() {
                        match doc.resolve(item) {
                            Obj::Int(i) => code = i.max(0) as usize,
                            Obj::Name(n) => {
                                if code < 256 {
                                    names[code] = Some(n.to_string());
                                }
                                code += 1;
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        let symbolic = flags & 4 != 0 && flags & 32 == 0;
        // Unicode per code (for extraction and for cmap lookups)
        let std_base = if has_encoding || !self.embedded { base.or_else(|| if symbolic && self.embedded { None } else { Some(encoding::base_encoding("StandardEncoding")) }) } else { None };
        for code in 0..256 {
            let u = match &names[code] {
                Some(n) => encoding::glyph_to_unicode(n).unwrap_or(0),
                None => std_base.map(|b| b[code] as u32).unwrap_or(0),
            };
            self.simple_uni[code] = u.min(0xFFFF) as u16;
        }
        // ---- code -> glyph
        match &self.outlines {
            Outlines::TrueType(tt) => {
                let tt = tt.clone();
                let use_encoding = (has_encoding || !self.embedded) && !(symbolic && !has_encoding) && !substituted_symbolic;
                for code in 0..256u32 {
                    let mut gid = 0u16;
                    if use_encoding {
                        let u = self.simple_uni[code as usize] as u32;
                        if u != 0 {
                            gid = tt.lookup_unicode(u);
                            if gid == 0 {
                                if let Some(m) = encoding::unicode_to_mac_roman(u) {
                                    gid = tt.lookup(1, 0, m as u32);
                                }
                            }
                        }
                        if gid == 0 {
                            if let Some(n) = &names[code as usize] {
                                gid = tt.gid_by_name(n).unwrap_or(0);
                            }
                        }
                        if gid == 0 && u == 0 && names[code as usize].is_none() && self.embedded {
                            gid = Self::symbolic_lookup(&tt, code);
                        }
                    } else {
                        gid = Self::symbolic_lookup(&tt, code);
                        if gid == 0 {
                            let u = self.simple_uni[code as usize] as u32;
                            if u != 0 {
                                gid = tt.lookup_unicode(u);
                            }
                        }
                    }
                    self.simple_gid[code as usize] = gid;
                }
            }
            Outlines::Cff(cff) => {
                let cff = cff.clone();
                let builtin = cff.builtin_encoding();
                for code in 0..256usize {
                    let mut gid = 0u16;
                    let name: Option<String> = match &names[code] {
                        Some(n) => Some(n.clone()),
                        None => base.and_then(|b| encoding::unicode_to_glyph_name(b[code] as u32).map(|s| s.to_string())),
                    };
                    if let Some(n) = &name {
                        gid = cff.gid_for_name(n).unwrap_or(0);
                        if gid == 0 && n != ".notdef" {
                            // Alternative spellings from the Unicode value.
                            if let Some(alt) = encoding::glyph_to_unicode(n).and_then(encoding::unicode_to_glyph_name) {
                                gid = cff.gid_for_name(alt).unwrap_or(0);
                            }
                        }
                    }
                    if gid == 0 && (base.is_none() || name.is_none()) && names[code].is_none() {
                        gid = builtin[code];
                    }
                    self.simple_gid[code] = gid;
                    if self.simple_uni[code] == 0 && gid != 0 {
                        if let Some(u) = cff.glyph_name(gid).and_then(|n| encoding::glyph_to_unicode(&n)) {
                            self.simple_uni[code] = u.min(0xFFFF) as u16;
                        }
                    }
                }
            }
            Outlines::Type1(t1) => {
                let t1 = t1.clone();
                let builtin = t1.builtin_encoding();
                for code in 0..256usize {
                    let mut gid = 0u16;
                    let name: Option<String> = match &names[code] {
                        Some(n) => Some(n.clone()),
                        None => base.and_then(|b| encoding::unicode_to_glyph_name(b[code] as u32).map(|s| s.to_string())),
                    };
                    if let Some(n) = &name {
                        gid = t1.gid_for_name(n).unwrap_or(0);
                        if gid == 0 && n != ".notdef" {
                            if let Some(alt) = encoding::glyph_to_unicode(n).and_then(encoding::unicode_to_glyph_name) {
                                gid = t1.gid_for_name(alt).unwrap_or(0);
                            }
                        }
                    }
                    if gid == 0 && (base.is_none() || name.is_none()) && names[code].is_none() {
                        gid = builtin[code];
                    }
                    self.simple_gid[code] = gid;
                    if self.simple_uni[code] == 0 && gid != 0 {
                        if let Some(u) = t1.glyph_name(gid).and_then(encoding::glyph_to_unicode) {
                            self.simple_uni[code] = u.min(0xFFFF) as u16;
                        }
                    }
                }
            }
            Outlines::Type3(_) | Outlines::None => {}
        }
        if subtype == "Type3" {
            let fm = doc.get_nums(dict, "FontMatrix").filter(|m| m.len() >= 6);
            let font_matrix = match &fm {
                Some(m) => Matrix::new(m[0], m[1], m[2], m[3], m[4], m[5]),
                None => Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0),
            };
            let mut char_procs: Box<[Option<Arc<Stream>>; 256]> = Box::new(std::array::from_fn(|_| None));
            if let Some(cp_dict) = doc.get_dict(dict, "CharProcs") {
                let fallback_std = encoding::base_encoding("StandardEncoding");
                for code in 0..256usize {
                    let gname: Option<String> = match &names[code] {
                        Some(n) => Some(n.clone()),
                        None => {
                            let u = base.map(|b| b[code]).unwrap_or(fallback_std[code]) as u32;
                            encoding::unicode_to_glyph_name(u).map(|s| s.to_string())
                        }
                    };
                    if let Some(n) = gname {
                        if let Obj::Stream(s) = doc.get(&cp_dict, &n) {
                            char_procs[code] = Some(s);
                        }
                    }
                }
            }
            if let Some(bbox) = doc.get_nums(dict, "FontBBox").filter(|b| b.len() >= 4) {
                let (_, y0) = font_matrix.apply(bbox[0], bbox[1]);
                let (_, y1) = font_matrix.apply(bbox[2], bbox[3]);
                let top = y0.max(y1) as f32;
                let bot = y0.min(y1) as f32;
                if top.is_finite() && top > 0.1 && top < 2.0 {
                    self.ascent = top.clamp(0.5, 1.5);
                }
                if bot.is_finite() && bot <= 0.0 && bot > -1.0 {
                    self.descent = bot.clamp(-0.6, 0.0);
                }
            }
            let resources = doc.get_dict(dict, "Resources");
            self.outlines = Outlines::Type3(Arc::new(Type3Font {
                font_matrix,
                char_procs,
                decoded: Mutex::new(HashMap::new()),
                resources,
            }));
            self.embedded = true;
            self.kind = "Type3";
        }
        // ---- Widths
        let first = doc.get_int(dict, "FirstChar").unwrap_or(0).max(0) as usize;
        let widths = doc.get_nums(dict, "Widths");
        self.has_pdf_widths = widths.is_some();
        let missing = desc.as_ref().and_then(|d| doc.get_num(d, "MissingWidth")).unwrap_or(0.0) as f32 / 1000.0;
        let font_matrix_scale = if subtype == "Type3" {
            doc.get_nums(dict, "FontMatrix")
                .filter(|m| m.len() >= 2)
                .map(|m| {
                    if m[1].abs() < 1e-12 {
                        m[0].abs() as f32
                    } else {
                        m[0].hypot(m[1]) as f32
                    }
                })
                .unwrap_or(0.001)
        } else {
            0.001
        };
        for code in 0..256usize {
            let from_pdf = widths.as_ref().and_then(|w| if code >= first { w.get(code - first) } else { None }).map(|w| *w as f32 * font_matrix_scale);
            self.simple_w[code] = match from_pdf {
                Some(w) => w,
                None => {
                    let gid = self.simple_gid[code];
                    match (&self.outlines, widths.is_some()) {
                        (_, true) => missing,
                        (Outlines::TrueType(tt), false) => tt.advance(gid) as f32 / tt.units_per_em as f32,
                        (Outlines::Cff(cff), false) => cff.glyph(gid).map(|(_, w)| w * cff.font_matrix[0]).unwrap_or(0.5),
                        (Outlines::Type1(t1), false) => t1.glyph(gid).map(|(_, w)| w * t1.font_matrix[0]).unwrap_or(0.5),
                        (Outlines::Type3(_), false) | (Outlines::None, false) => 0.5,
                    }
                }
            };
        }
    }

    fn symbolic_lookup(tt: &TrueType, code: u32) -> u16 {
        for &(p, e, add) in &[(3u16, 0u16, 0xF000u32), (3, 0, 0), (1, 0, 0), (3, 0, 0xF100), (3, 0, 0xF200), (3, 1, 0)] {
            let g = tt.lookup(p, e, code + add);
            if g != 0 {
                return g;
            }
        }
        // Fonts without any cmap: treat codes as glyph ids.
        if !tt.has_any_cmap() && (code as u16) < tt.num_glyphs {
            return code as u16;
        }
        0
    }

    fn load_composite(&mut self, doc: &Document, dict: &Dict, name: &str) {
        // Encoding CMap
        match doc.get(dict, "Encoding") {
            Obj::Stream(s) => {
                let cm = CMap::parse(&doc.stream_bytes(&s));
                if !cm.codespaces.is_empty() {
                    self.enc_cmap = Some(cm);
                }
            }
            _ => {}
        }
        let desc_fonts = doc.get(dict, "DescendantFonts");
        let Some(cid_font) = desc_fonts.as_array().and_then(|a| a.first()).map(|o| doc.resolve(o)) else { return };
        let Some(cf) = cid_font.as_dict() else { return };
        let desc = doc.get_dict(cf, "FontDescriptor");
        self.load_metrics(doc, desc.as_deref());
        let flags = desc.as_ref().and_then(|d| doc.get_int(d, "Flags")).unwrap_or(0);
        let weight = desc.as_ref().and_then(|d| doc.get_num(d, "FontWeight")).unwrap_or(0.0);
        let italic_angle = desc.as_ref().and_then(|d| doc.get_num(d, "ItalicAngle")).unwrap_or(0.0);
        self.embedded = self.load_program(doc, desc.as_deref());
        if !self.embedded {
            if let Some((tt, _)) = substitute(name, flags, weight, italic_angle) {
                let u = 1.0 / tt.units_per_em as f32;
                self.scale = [u, 0.0, 0.0, u];
                self.outlines = Outlines::TrueType(tt);
                self.kind = "substitute";
            }
        }
        self.cid_map = match (&self.outlines, doc.get(cf, "CIDToGIDMap")) {
            (Outlines::Cff(c), _) if c.is_cid => CidMap::CffCharset,
            (Outlines::TrueType(_), _) if !self.embedded && self.to_unicode.is_some() => CidMap::SubstituteUnicode,
            (_, Obj::Stream(s)) => {
                let b = doc.stream_bytes(&s);
                CidMap::Table(b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect())
            }
            _ => CidMap::Identity,
        };
        let dw_raw = doc.get_num(cf, "DW");
        self.has_explicit_dw = dw_raw.is_some();
        self.dw = dw_raw.unwrap_or(1000.0) as f32 / 1000.0;
        if let Obj::Array(w) = doc.get(cf, "W") {
            let mut i = 0;
            while i < w.len() {
                let Some(first) = doc.resolve(&w[i]).as_int() else { break };
                match w.get(i + 1).map(|o| doc.resolve(o)) {
                    Some(Obj::Array(list)) => {
                        for (k, v) in list.iter().enumerate() {
                            if let Some(v) = doc.resolve(v).as_num() {
                                self.cid_w.insert(first as u32 + k as u32, v as f32 / 1000.0);
                            }
                        }
                        i += 2;
                    }
                    Some(last) => {
                        let last = last.as_int().unwrap_or(first);
                        let v = w.get(i + 2).map(|o| doc.resolve(o)).and_then(|o| o.as_num()).unwrap_or(1000.0) as f32 / 1000.0;
                        if last >= first && last - first < 70000 {
                            for c in first..=last {
                                self.cid_w.insert(c as u32, v);
                            }
                        }
                        i += 3;
                    }
                    None => break,
                }
            }
        }
    }

    /// Splits a string into character codes.
    pub fn codes(&self, s: &[u8], mut f: impl FnMut(u32, usize)) {
        if !self.composite {
            for &b in s {
                f(b as u32, 1);
            }
            return;
        }
        match &self.enc_cmap {
            Some(cm) => {
                let mut i = 0;
                while i < s.len() {
                    let (code, n) = cm.next_code(s, i);
                    f(code, n);
                    i += n;
                }
            }
            None => {
                let mut i = 0;
                while i + 1 < s.len() {
                    f(((s[i] as u32) << 8) | s[i + 1] as u32, 2);
                    i += 2;
                }
            }
        }
    }

    fn cid(&self, code: u32) -> u32 {
        match &self.enc_cmap {
            Some(cm) => cm.cid(code).unwrap_or(code),
            None => code,
        }
    }

    /// Advance width in em units for a character code.
    pub fn width(&self, code: u32) -> f32 {
        if !self.composite {
            return self.simple_w[(code & 255) as usize];
        }
        let cid = self.cid(code);
        self.cid_w.get(&cid).copied().unwrap_or(self.dw)
    }

    /// Nominal word-space width in em units (for word-break detection during text extraction).
    pub fn space_width(&self) -> f32 {
        let is_actual_space = self.unicode(32).as_deref() == Some(" ");
        let w = if !is_actual_space {
            0.0
        } else if !self.composite {
            self.simple_w[32]
        } else {
            self.cid_w.get(&self.cid(32)).copied().unwrap_or(0.0)
        };
        if (0.15..=0.80).contains(&w) {
            w
        } else {
            0.25
        }
    }

    pub fn gid(&self, code: u32) -> u32 {
        if !self.composite {
            return self.simple_gid[(code & 255) as usize] as u32;
        }
        let cid = self.cid(code);
        match &self.cid_map {
            CidMap::Identity => cid,
            CidMap::Table(t) => t.get(cid as usize).copied().unwrap_or(0) as u32,
            CidMap::CffCharset => match &self.outlines {
                Outlines::Cff(c) => c.gid_for_cid(cid).unwrap_or(0) as u32,
                _ => cid,
            },
            CidMap::SubstituteUnicode => match (&self.outlines, self.to_unicode.as_ref().and_then(|t| t.unicode(code))) {
                (Outlines::TrueType(tt), Some(s)) => {
                    let mut chars = s.chars();
                    match (chars.next(), chars.next()) {
                        (Some(ch), None) => tt.lookup_unicode(ch as u32) as u32,
                        (Some(_), Some(_)) => standard_ligature_char(&s).map(|u| tt.lookup_unicode(u) as u32).unwrap_or(0),
                        (None, _) => 0,
                    }
                }
                _ => 0,
            },
        }
    }

    pub fn unicode(&self, code: u32) -> Option<String> {
        if let Some(s) = self.to_unicode.as_ref().and_then(|t| t.unicode(code)) {
            return Some(s);
        }
        if !self.composite {
            let u = self.simple_uni[(code & 255) as usize];
            if u != 0 {
                return char::from_u32(u as u32).map(|c| c.to_string());
            }
        }
        None
    }

    /// Target advance width (in em units) from the PDF's `/Widths` (or `/W`) when this font is
    /// substituted, or `0.0` when native glyph widths should be used unchanged.
    fn substitute_target_width(&self, code: u32) -> f32 {
        if self.embedded {
            return 0.0;
        }
        let pdf_w = if !self.composite {
            if !self.has_pdf_widths {
                return 0.0;
            }
            self.simple_w[(code & 255) as usize]
        } else {
            let cid = self.cid(code);
            match self.cid_w.get(&cid).copied() {
                Some(w) => w,
                None if self.has_explicit_dw => self.dw,
                None => return 0.0,
            }
        };
        if pdf_w > 0.0 { pdf_w } else { 0.0 }
    }

    /// Glyph outline for a character code, normalised to the em square (y up) and horizontally
    /// width-fitted when using a substitute font with explicit PDF widths.
    pub fn glyph_for_code(&self, code: u32) -> Option<Arc<GlyphOutline>> {
        let target_w = self.substitute_target_width(code);
        if matches!(self.cid_map, CidMap::SubstituteUnicode) {
            if let (Outlines::TrueType(tt), Some(s)) = (&self.outlines, self.to_unicode.as_ref().and_then(|t| t.unicode(code))) {
                if s.chars().nth(1).is_some() {
                    if let Some(gid) = standard_ligature_char(&s).map(|u| tt.lookup_unicode(u) as u32).filter(|&g| g != 0) {
                        return self.glyph_fitted(gid, target_w);
                    }
                    return self.glyph_sequence(tt, code, &s, target_w);
                }
            }
        }
        let gid = self.gid(code);
        self.glyph_fitted(gid, target_w)
    }

    fn glyph_sequence(&self, tt: &TrueType, code: u32, text: &str, target_w: f32) -> Option<Arc<GlyphOutline>> {
        let key = (1u64 << 62) | (((code as u64) & 0x3FFF_FFFF) << 32) | (target_w.to_bits() as u64);
        if let Some(g) = self.glyphs.lock().unwrap().get(&key) {
            return g.clone();
        }
        let s = self.scale;
        let mut combined = Path::new();
        let mut pen_x = 0.0f32;
        for ch in text.chars() {
            let gid = tt.lookup_unicode(ch as u32);
            if let Some(p) = tt.glyph_path(gid) {
                combined.verbs.extend_from_slice(&p.verbs);
                for &[x, y] in &p.pts {
                    let gx = x + pen_x;
                    combined.pts.push([s[0] * gx + s[2] * y, s[1] * gx + s[3] * y]);
                }
            }
            pen_x += tt.advance(gid) as f32;
        }
        let out = (!combined.is_empty()).then(|| {
            let sub_w = pen_x / tt.units_per_em as f32;
            fit_outline_to_width(&mut combined, sub_w, target_w);
            let bounds = combined.bounds();
            Arc::new(GlyphOutline { path: combined, bounds })
        });
        self.glyphs.lock().unwrap().insert(key, out.clone());
        out
    }

    /// Glyph outline normalised to the em square (y up), cached.
    pub fn glyph(&self, gid: u32) -> Option<Arc<GlyphOutline>> {
        self.glyph_fitted(gid, 0.0)
    }

    fn glyph_fitted(&self, gid: u32, target_w: f32) -> Option<Arc<GlyphOutline>> {
        let key = ((gid as u64) << 32) | (target_w.to_bits() as u64);
        if let Some(g) = self.glyphs.lock().unwrap().get(&key) {
            return g.clone();
        }
        let (raw, sub_w) = match &self.outlines {
            Outlines::TrueType(tt) => (tt.glyph_path(gid as u16), tt.advance(gid as u16) as f32 / tt.units_per_em as f32),
            Outlines::Cff(c) => (c.glyph(gid as u16).map(|(p, _)| p).filter(|p| !p.is_empty()), 0.0),
            Outlines::Type1(t1) => (t1.glyph(gid as u16).map(|(p, _)| p).filter(|p| !p.is_empty()), 0.0),
            Outlines::Type3(_) | Outlines::None => (None, 0.0),
        };
        let s = self.scale;
        let out = raw.map(|mut p| {
            for pt in &mut p.pts {
                let (x, y) = (pt[0], pt[1]);
                *pt = [s[0] * x + s[2] * y, s[1] * x + s[3] * y];
            }
            fit_outline_to_width(&mut p, sub_w, target_w);
            let bounds = p.bounds();
            Arc::new(GlyphOutline { path: p, bounds })
        });
        self.glyphs.lock().unwrap().insert(key, out.clone());
        out
    }

    pub fn has_outlines(&self) -> bool {
        !matches!(self.outlines, Outlines::None)
    }

    pub fn type3(&self) -> Option<&Arc<Type3Font>> {
        match &self.outlines {
            Outlines::Type3(t3) => Some(t3),
            _ => None,
        }
    }

    /// Typographic ascent in em units (positive).
    pub fn ascent(&self) -> f32 {
        self.ascent
    }

    /// Typographic descent in em units (negative).
    pub fn descent(&self) -> f32 {
        self.descent
    }
}

fn standard_ligature_char(s: &str) -> Option<u32> {
    match s {
        "ff" => Some(0xFB00),
        "fi" => Some(0xFB01),
        "fl" => Some(0xFB02),
        "ffi" => Some(0xFB03),
        "ffl" => Some(0xFB04),
        "st" => Some(0xFB06),
        _ => None,
    }
}

fn fit_outline_to_width(p: &mut Path, sub_w: f32, target_w: f32) {
    if !(target_w > 0.0 && sub_w > 0.0) {
        return;
    }
    let r = target_w / sub_w;
    if (r - 1.0).abs() < 0.01 {
        return;
    }
    let b = p.bounds();
    let ink_w = b.x1 - b.x0;
    if r < 1.0 {
        // Trim excess whitespace sidebearings (e.g. tabular '1' or narrow 'I')
        // before compressing the glyph stem, so narrow glyphs keep natural stroke
        // weight while staying cleanly inside [0, target_w].
        let mut x_scale = r.max(0.2);
        let mut trimmed = false;
        if b.x0 >= 0.0 && b.x1 <= sub_w && ink_w > 1e-4 {
            let fit = (0.85 * target_w / ink_w).min(1.0);
            if fit > x_scale {
                x_scale = fit;
                trimmed = true;
            }
        }
        if trimmed {
            let lsb = b.x0;
            let sb = sub_w - ink_w;
            let rem = (target_w - ink_w * x_scale).max(0.0);
            let new_x0 = if sb > 1e-4 { rem * (lsb / sb).clamp(0.0, 1.0) } else { rem * 0.5 };
            for pt in &mut p.pts {
                pt[0] = (pt[0] - b.x0) * x_scale + new_x0;
            }
        } else {
            for pt in &mut p.pts {
                pt[0] *= x_scale;
            }
        }
    } else {
        // Cap horizontal stretch so narrow substitute glyphs like '/' do not
        // become visually bloated, centering any remaining width evenly.
        let x_scale = r.min(1.25);
        let dx = (target_w - sub_w * x_scale) * 0.5;
        for pt in &mut p.pts {
            pt[0] = pt[0] * x_scale + dx;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::writer::fixtures::{classic_pdf, stream_object};
    use crate::pdf::Pdf;

    #[test]
    fn substituted_glyphs_fit_declared_pdf_widths() {
        // Non-embedded Type1 font with GlacialIndifference-like widths:
        // '/' (47) = 538 (wider than Arial/Liberation 278),
        // '1' (49) = 287 (much narrower than tabular 556),
        // '@' (64) = 551 (much narrower than 1015).
        let mut widths = vec!["500"; 18]; // codes 47..=64
        widths[0] = "538"; // '/' (47)
        widths[2] = "287"; // '1' (49)
        widths[17] = "551"; // '@' (64)
        let font_dict = format!(
            "<< /Type /Font /Subtype /Type1 /BaseFont /NonExistentCustomSans-Regular /Encoding /WinAnsiEncoding /FontDescriptor 6 0 R /FirstChar 47 /LastChar 64 /Widths [{}] >>",
            widths.join(" ")
        );
        let objects = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec()),
            (4, stream_object("", b"BT /F1 12 Tf 10 50 Td (1/@) Tj ET")),
            (5, font_dict.into_bytes()),
            (6, b"<< /Type /FontDescriptor /FontName /NonExistentCustomSans-Regular /Flags 32 /FontWeight 400 /ItalicAngle 0 /Ascent 949 /Descent -250 >>".to_vec()),
        ];
        let pdf = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let font_obj = pdf.doc.resolve(&Obj::Ref(5, 0));
        let font = Font::load(&pdf.doc, font_obj.as_dict().unwrap());
        assert!(!font.embedded);
        if !font.has_outlines() {
            return;
        }

        let g_at = font.glyph_for_code(b'@' as u32).expect("glyph '@'");
        assert!(g_at.bounds.x0 >= -0.01 && g_at.bounds.x1 <= 0.551 + 0.01, "'@' should fit inside 0.551 em, got {:?}", g_at.bounds);

        let g_one = font.glyph_for_code(b'1' as u32).expect("glyph '1'");
        assert!(g_one.bounds.x0 >= -0.01 && g_one.bounds.x1 <= 0.287 + 0.01, "'1' should fit inside 0.287 em, got {:?}", g_one.bounds);
        assert!(
            g_one.bounds.x1 - g_one.bounds.x0 > 0.18,
            "'1' should trim excess tabular sidebearings before squishing stem, got ink width {}",
            g_one.bounds.x1 - g_one.bounds.x0
        );

        let g_slash = font.glyph_for_code(b'/' as u32).expect("glyph '/'");
        assert!(g_slash.bounds.x0 > 0.03 && g_slash.bounds.x1 < 0.538 - 0.03, "'/' should be centered in 0.538 em without excessive stretch, got {:?}", g_slash.bounds);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn style_aware_substitution_preserves_bold_and_italic_for_base_names() {
        let Some((reg, _)) = substitute("Arial", 32, 400.0, 0.0) else { return };
        let Some((bold_by_weight, _)) = substitute("Arial", 32, 700.0, 0.0) else { return };
        let Some((bold_by_name, _)) = substitute("Arial-BoldMT", 32, 400.0, 0.0) else { return };
        let Some((italic_by_angle, _)) = substitute("Arial", 32, 400.0, -12.0) else { return };
        let Some((italic_by_name, _)) = substitute("Arial-ItalicMT", 32, 400.0, 0.0) else { return };
        assert!(Arc::ptr_eq(&bold_by_weight, &bold_by_name), "Arial + FontWeight 700 should pick bold face, not regular");
        assert!(Arc::ptr_eq(&italic_by_angle, &italic_by_name), "Arial + ItalicAngle -12 should pick italic face, not regular");
        // Verify bold/italic are distinct from regular when the OS ships separate styled faces.
        if !Arc::ptr_eq(&reg, &bold_by_name) {
            assert!(!Arc::ptr_eq(&reg, &bold_by_weight));
        }
        if !Arc::ptr_eq(&reg, &italic_by_name) {
            assert!(!Arc::ptr_eq(&reg, &italic_by_angle));
        }
    }

    #[test]
    fn composite_substitute_resolves_ligatures_and_multi_char_sequences() {
        let to_unicode = b"/CIDInit /ProcSet findresource begin\n\
            12 dict begin begincmap\n\
            1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
            4 beginbfchar\n\
            <0001> <00660069>\n\
            <0002> <00540068>\n\
            <0003> <0066>\n\
            <0004> <0054>\n\
            endbfchar\n\
            endcmap end end";
        let objects = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec()),
            (4, stream_object("", b"BT /F1 12 Tf 10 50 Td <00010002> Tj ET")),
            (5, b"<< /Type /Font /Subtype /Type0 /BaseFont /NonExistentCID /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 8 0 R >>".to_vec()),
            (6, b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /NonExistentCID /CIDToGIDMap /Identity /FontDescriptor 7 0 R /W [1 [500 1100 278 611]] >>".to_vec()),
            (7, b"<< /Type /FontDescriptor /FontName /NonExistentCID /Flags 32 >>".to_vec()),
            (8, stream_object("", to_unicode)),
        ];
        let pdf = Pdf::from_bytes(classic_pdf(&objects, &|_| 0, "")).unwrap();
        let font_obj = pdf.doc.resolve(&Obj::Ref(5, 0));
        let font = Font::load(&pdf.doc, font_obj.as_dict().unwrap());
        if !font.has_outlines() {
            return;
        }
        let g_fi = font.glyph_for_code(1).expect("ligature 'fi'");
        let g_f = font.glyph_for_code(3).expect("single 'f'");
        let g_th = font.glyph_for_code(2).expect("sequence 'Th'");
        let g_t = font.glyph_for_code(4).expect("single 'T'");
        assert!(g_fi.bounds.x1 - g_fi.bounds.x0 > g_f.bounds.x1 - g_f.bounds.x0, "'fi' must render wider than bare 'f'");
        assert!(g_fi.bounds.x1 <= 0.500 + 0.01, "'fi' should fit inside declared 500 width");
        assert!(g_th.bounds.x1 - g_th.bounds.x0 > g_t.bounds.x1 - g_t.bounds.x0, "'Th' sequence must render both glyphs, not just 'T'");
        assert!(g_th.bounds.x1 <= 1.100 + 0.01, "'Th' sequence should fit inside declared 1100 width");
    }
}
