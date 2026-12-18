//! Headless WebAssembly bindings for the pure-Rust `fpdf` PDF engine.
//!
//! Designed for zero-dependency deployment in browsers, Web Workers, Node.js, Bun, and Deno:
//! - Opens PDFs from in-memory bytes (including RC4/AES-128/AES-256 encrypted documents)
//! - Returns all page dimensions in a single call for instant virtualized scroll layouts
//! - Renders full pages, arbitrary tiles, low-res previews/thumbnails, and PNGs
//! - Maintains a bounded LRU display-list cache per document so zooming/tiling never re-parses
//! - Extracts UTF-8 text, positioned line/char layout JSON, and full-document search with highlight rects
//! - Supports registering custom TrueType fallback fonts at runtime (and optionally bundles
//!   SIL OFL LiberationSans-Regular so non-embedded Helvetica/Arial PDFs render out of the box)
//! - Shares one bounded decoded-image cache across all documents (a reopened file reuses it)

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use fpdf_core::pdf::content::DisplayList;
use fpdf_core::pdf::document::OpenError;
use fpdf_core::pdf::font::{self, FallbackFont};
use fpdf_core::pdf::geom::IRect;
use fpdf_core::pdf::image::ImageCache;
use fpdf_core::pdf::render;
use fpdf_core::pdf::text::PageText;
use fpdf_core::pdf::writer;
use fpdf_core::pdf::{Pdf, IMAGE_CACHE_BYTES};
use fpdf_core::png;

#[cfg(feature = "bundled-fallback-font")]
static BUNDLED_SANS: &[u8] = include_bytes!("../fonts/LiberationSans-Regular.ttf");

/// Error codes returned by [`fpdf_last_error_code`].
pub const ERR_OK: u32 = 0;
pub const ERR_PASSWORD_REQUIRED: u32 = 1;
pub const ERR_WRONG_PASSWORD: u32 = 2;
pub const ERR_UNSUPPORTED_ENCRYPTION: u32 = 3;
pub const ERR_OTHER: u32 = 4;
pub const ERR_INVALID_FORMAT: u32 = 5;

const DEFAULT_DL_MAX_PAGES: usize = 16;
const DEFAULT_DL_BUDGET_BYTES: usize = 32 << 20;
const DEFAULT_TEXT_MAX_PAGES: usize = 16;

struct DlEntry {
    dl: Arc<DisplayList>,
    used: u64,
    bytes: usize,
}

struct TextEntry {
    text: Arc<PageText>,
    used: u64,
}

struct WasmDoc {
    pdf: Pdf,
    sizes: Vec<(f32, f32)>,
    dl_cache: HashMap<(usize, bool), DlEntry>,
    dl_bytes: usize,
    dl_max_pages: usize,
    dl_budget_bytes: usize,
    text_cache: HashMap<usize, TextEntry>,
    render_annotations: bool,
    tick: u64,
}

impl WasmDoc {
    fn new(mut pdf: Pdf, image_cache: Arc<ImageCache>) -> Self {
        pdf.share_image_cache(image_cache);
        let sizes = (0..pdf.page_count()).map(|i| pdf.page_size(i)).collect();
        Self {
            pdf,
            sizes,
            dl_cache: HashMap::new(),
            dl_bytes: 0,
            dl_max_pages: DEFAULT_DL_MAX_PAGES,
            dl_budget_bytes: DEFAULT_DL_BUDGET_BYTES,
            text_cache: HashMap::new(),
            render_annotations: true,
            tick: 0,
        }
    }

    fn display_list(&mut self, page: usize) -> Arc<DisplayList> {
        let annots = self.render_annotations;
        let key = (page, annots);
        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.dl_cache.get_mut(&key) {
            entry.used = tick;
            return entry.dl.clone();
        }
        let dl = Arc::new(self.pdf.display_list_with_annotations(page, false, annots));
        let bytes = dl.bytes().max(1);
        self.dl_cache.insert(key, DlEntry { dl: dl.clone(), used: tick, bytes });
        self.dl_bytes += bytes;
        self.evict_dl(Some(key));
        dl
    }

    fn evict_dl(&mut self, keep: Option<(usize, bool)>) {
        while self.dl_cache.len() > self.dl_max_pages || self.dl_bytes > self.dl_budget_bytes {
            let victim = self
                .dl_cache
                .iter()
                .filter(|(&k, _)| Some(k) != keep)
                .min_by_key(|(_, e)| e.used)
                .map(|(&k, _)| k);
            match victim {
                Some(k) => {
                    if let Some(e) = self.dl_cache.remove(&k) {
                        self.dl_bytes = self.dl_bytes.saturating_sub(e.bytes);
                    }
                }
                None => break,
            }
        }
    }

    fn page_text(&mut self, page: usize) -> Arc<PageText> {
        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.text_cache.get_mut(&page) {
            entry.used = tick;
            return entry.text.clone();
        }
        let text = Arc::new(self.pdf.page_text(page));
        self.text_cache.insert(page, TextEntry { text: text.clone(), used: tick });
        while self.text_cache.len() > DEFAULT_TEXT_MAX_PAGES {
            let victim = self
                .text_cache
                .iter()
                .filter(|(&k, _)| k != page)
                .min_by_key(|(_, e)| e.used)
                .map(|(&k, _)| k);
            match victim {
                Some(k) => {
                    self.text_cache.remove(&k);
                }
                None => break,
            }
        }
        text
    }

    fn trim_caches(&mut self) {
        self.dl_cache.clear();
        self.dl_bytes = 0;
        self.text_cache.clear();
        self.pdf.trim_image_cache();
    }

    fn page_px(&self, page: usize, scale: f32) -> (i32, i32) {
        let (w, h) = self.sizes.get(page).copied().unwrap_or((595.0, 842.0));
        (((w * scale).round() as i32).max(1), ((h * scale).round() as i32).max(1))
    }
}

struct State {
    next_handle: u32,
    docs: HashMap<u32, WasmDoc>,
    result: Vec<u8>,
    result_width: u32,
    result_height: u32,
    error_code: u32,
    error_msg: String,
    default_fonts_inited: bool,
    /// Decoded images of all documents (bounded, LRU; see [`fpdf_set_image_cache_limit`]).
    image_cache: Arc<ImageCache>,
}

impl State {
    fn new() -> Self {
        Self {
            next_handle: 1,
            docs: HashMap::new(),
            result: Vec::new(),
            result_width: 0,
            result_height: 0,
            error_code: ERR_OK,
            error_msg: String::new(),
            default_fonts_inited: false,
            image_cache: Arc::new(ImageCache::new(IMAGE_CACHE_BYTES)),
        }
    }

    fn ensure_default_fonts(&mut self) {
        if self.default_fonts_inited {
            return;
        }
        self.default_fonts_inited = true;
        #[cfg(feature = "bundled-fallback-font")]
        if !font::has_fallback_font(FallbackFont::Sans) {
            font::register_fallback_font(FallbackFont::Sans, BUNDLED_SANS.to_vec());
        }
    }

    fn clear_error(&mut self) {
        self.error_code = ERR_OK;
        self.error_msg.clear();
    }

    fn set_error(&mut self, code: u32, msg: impl Into<String>) {
        self.error_code = code;
        self.error_msg = msg.into();
    }

    fn set_open_error(&mut self, err: OpenError) {
        let (code, msg) = match &err {
            OpenError::PasswordRequired => (ERR_PASSWORD_REQUIRED, "password required".to_string()),
            OpenError::WrongPassword => (ERR_WRONG_PASSWORD, "wrong password".to_string()),
            OpenError::UnsupportedEncryption(what) => (ERR_UNSUPPORTED_ENCRYPTION, format!("unsupported encryption: {what}")),
            OpenError::InvalidFormat(msg) => (ERR_INVALID_FORMAT, msg.clone()),
            OpenError::Other(msg) => (ERR_OTHER, msg.clone()),
        };
        self.set_error(code, msg);
    }

    fn set_result(&mut self, data: Vec<u8>, width: u32, height: u32) {
        self.result = data;
        self.result_width = width;
        self.result_height = height;
    }
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::new()))
}

fn json_escape(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_f32(out: &mut String, v: f32) {
    use std::fmt::Write;
    if v.is_finite() {
        // Round to 2 decimal places (points) to keep JSON compact and fast to parse.
        let r = (v * 100.0).round() / 100.0;
        let _ = write!(out, "{r}");
    } else {
        out.push('0');
    }
}

/// Allocates `len` bytes in WASM linear memory. Must be freed with [`fpdf_free`]
/// unless passed to a function documented as taking ownership (`fpdf_open*`).
#[no_mangle]
pub extern "C" fn fpdf_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return std::ptr::NonNull::<u8>::dangling().as_ptr();
    }
    let boxed = vec![0u8; len].into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}

/// Frees a buffer previously allocated by [`fpdf_alloc`].
///
/// # Safety
/// `ptr` and `len` must match an active allocation from [`fpdf_alloc`].
#[no_mangle]
pub unsafe extern "C" fn fpdf_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
    drop(Box::from_raw(slice));
}

/// Returns the error code of the most recent operation (`0` = OK).
#[no_mangle]
pub extern "C" fn fpdf_last_error_code() -> u32 {
    state().lock().unwrap().error_code
}

/// Pointer to the UTF-8 error message from the most recent failed call.
#[no_mangle]
pub extern "C" fn fpdf_last_error_ptr() -> *const u8 {
    state().lock().unwrap().error_msg.as_ptr()
}

/// Byte length of the UTF-8 error message from the most recent failed call.
#[no_mangle]
pub extern "C" fn fpdf_last_error_len() -> usize {
    state().lock().unwrap().error_msg.len()
}

/// Pointer to the byte buffer produced by the last render / text / search / info call.
#[no_mangle]
pub extern "C" fn fpdf_result_ptr() -> *const u8 {
    state().lock().unwrap().result.as_ptr()
}

/// Byte length of the buffer produced by the last render / text / search / info call.
#[no_mangle]
pub extern "C" fn fpdf_result_len() -> usize {
    state().lock().unwrap().result.len()
}

/// Pixel width of the last rendered image/tile (0 for non-image calls).
#[no_mangle]
pub extern "C" fn fpdf_result_width() -> u32 {
    state().lock().unwrap().result_width
}

/// Pixel height of the last rendered image/tile (0 for non-image calls).
#[no_mangle]
pub extern "C" fn fpdf_result_height() -> u32 {
    state().lock().unwrap().result_height
}

/// Releases the last output buffer to shrink WASM memory usage when idle.
#[no_mangle]
pub extern "C" fn fpdf_release_result() {
    let mut st = state().lock().unwrap();
    st.result = Vec::new();
    st.result_width = 0;
    st.result_height = 0;
}

/// Registers an in-memory TrueType fallback font for `slot` (0..=13):
/// 0=Sans, 1=SansBold, 2=SansItalic, 3=SansBoldItalic,
/// 4=Serif, 5=SerifBold, 6=SerifItalic, 7=SerifBoldItalic,
/// 8=Mono, 9=MonoBold, 10=MonoItalic, 11=MonoBoldItalic,
/// 12=Symbol, 13=Dingbats.
///
/// Borrows `(ptr, len)` (caller still frees with [`fpdf_free`]). Returns `1` on success, `0` on failure.
///
/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn fpdf_register_fallback_font(slot: u32, ptr: *const u8, len: usize) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let Some(slot) = FallbackFont::from_u32(slot) else {
        st.set_error(ERR_OTHER, format!("invalid fallback font slot: {slot}"));
        return 0;
    };
    if ptr.is_null() || len == 0 {
        st.set_error(ERR_OTHER, "empty font buffer");
        return 0;
    }
    let bytes = std::slice::from_raw_parts(ptr, len).to_vec();
    if font::register_fallback_font(slot, bytes) {
        1
    } else {
        st.set_error(ERR_OTHER, "invalid TrueType font (missing glyf outlines)");
        0
    }
}

/// Opens a PDF document, **taking ownership** of `(ptr, len)` allocated with [`fpdf_alloc`].
/// Do NOT call [`fpdf_free`] on `(ptr, len)` after calling this function.
///
/// If `pw_len > 0`, borrows `(pw_ptr, pw_len)` as UTF-8 password (caller frees the password buffer).
/// Returns a positive document handle on success, or `0` on failure (inspect `fpdf_last_error_*`).
///
/// # Safety
/// `(ptr, len)` must come from [`fpdf_alloc`]. If `pw_len > 0`, `(pw_ptr, pw_len)` must be valid.
#[no_mangle]
pub unsafe extern "C" fn fpdf_open_with_password(
    ptr: *mut u8,
    len: usize,
    pw_ptr: *const u8,
    pw_len: usize,
) -> u32 {
    let data = if ptr.is_null() || len == 0 {
        Vec::new()
    } else {
        let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
        Box::from_raw(slice).into_vec()
    };
    let password = if pw_len > 0 && !pw_ptr.is_null() {
        let raw = std::slice::from_raw_parts(pw_ptr, pw_len);
        Some(String::from_utf8_lossy(raw).into_owned())
    } else {
        None
    };

    let mut st = state().lock().unwrap();
    st.clear_error();
    st.ensure_default_fonts();
    if data.is_empty() {
        st.set_error(ERR_INVALID_FORMAT, "empty PDF buffer");
        return 0;
    }
    match Pdf::from_bytes_with_password(data, password.as_deref()) {
        Ok(pdf) => {
            if pdf.page_count() == 0 {
                st.set_error(ERR_INVALID_FORMAT, "PDF contains no pages");
                return 0;
            }
            let handle = st.next_handle;
            st.next_handle = st.next_handle.wrapping_add(1).max(1);
            let cache = st.image_cache.clone();
            st.docs.insert(handle, WasmDoc::new(pdf, cache));
            handle
        }
        Err(err) => {
            st.set_open_error(err);
            0
        }
    }
}

/// Opens an unencrypted PDF (or one with empty user password), taking ownership of `(ptr, len)`.
///
/// # Safety
/// `(ptr, len)` must come from [`fpdf_alloc`].
#[no_mangle]
pub unsafe extern "C" fn fpdf_open(ptr: *mut u8, len: usize) -> u32 {
    fpdf_open_with_password(ptr, len, std::ptr::null(), 0)
}

/// Closes a document and frees its caches and PDF bytes. Its decoded images stay in the shared
/// image cache (bounded by [`fpdf_set_image_cache_limit`]) so that opening the same file again
/// does not decode them again; [`fpdf_clear_image_cache`] drops them.
#[no_mangle]
pub extern "C" fn fpdf_close(handle: u32) {
    let mut st = state().lock().unwrap();
    if let Some(doc) = st.docs.remove(&handle) {
        doc.pdf.release_private_images();
    }
}

/// Returns the number of pages in `handle`, or `0` if `handle` is invalid.
#[no_mangle]
pub extern "C" fn fpdf_page_count(handle: u32) -> u32 {
    let st = state().lock().unwrap();
    st.docs.get(&handle).map(|d| d.sizes.len() as u32).unwrap_or(0)
}

/// Writes `[w0, h0, w1, h1, ...]` in PDF points for every page into `out_ptr`
/// (which must hold at least `page_count * 2` `f32` values).
/// Returns the number of pages written, or `0` on error.
///
/// # Safety
/// `out_ptr` must be valid for writing `page_count * 2` `f32` values.
#[no_mangle]
pub unsafe extern "C" fn fpdf_page_sizes(handle: u32, out_ptr: *mut f32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    if out_ptr.is_null() {
        st.set_error(ERR_OTHER, "null output buffer");
        return 0;
    }
    let Some(doc) = st.docs.get(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let n = doc.sizes.len();
    let out = std::slice::from_raw_parts_mut(out_ptr, n * 2);
    for (i, &(w, h)) in doc.sizes.iter().enumerate() {
        out[i * 2] = w;
        out[i * 2 + 1] = h;
    }
    n as u32
}

/// Writes a single page's `(width, height)` in PDF points. Returns `1` on success, `0` on failure.
///
/// # Safety
/// `out_w` and `out_h` must be valid writable pointers.
#[no_mangle]
pub unsafe extern "C" fn fpdf_page_size(handle: u32, page: u32, out_w: *mut f32, out_h: *mut f32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let Some(doc) = st.docs.get(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let Some(&(w, h)) = doc.sizes.get(page as usize) else {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    };
    if !out_w.is_null() {
        *out_w = w;
    }
    if !out_h.is_null() {
        *out_h = h;
    }
    1
}

/// Produces a JSON metadata object for `handle` in the result buffer:
/// `{ pageCount, version, encrypted, rebuilt, fileSize, title, author, subject, creator, producer }`.
#[no_mangle]
pub extern "C" fn fpdf_doc_info_json(handle: u32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let Some(doc) = st.docs.get(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let mut json = String::with_capacity(256);
    use std::fmt::Write;
    let _ = write!(
        json,
        "{{\"pageCount\":{},\"version\":",
        doc.sizes.len()
    );
    json_escape(&mut json, &doc.pdf.doc.version);
    let _ = write!(
        json,
        ",\"encrypted\":{},\"rebuilt\":{},\"fileSize\":{}",
        doc.pdf.doc.encryption().is_some(),
        doc.pdf.doc.rebuilt,
        doc.pdf.file_size
    );
    for (field, key) in [
        ("title", "Title"),
        ("author", "Author"),
        ("subject", "Subject"),
        ("creator", "Creator"),
        ("producer", "Producer"),
    ] {
        let _ = write!(json, ",\"{field}\":");
        match doc.pdf.doc.info_string(key) {
            Some(v) => json_escape(&mut json, &v),
            None => json.push_str("null"),
        }
    }
    json.push('}');
    st.set_result(json.into_bytes(), 0, 0);
    1
}

/// Renders a full page at `scale` (pixels per PDF point, e.g. `1.0` = 72 DPI, `1.5` = 108 DPI, `2.0` = 144 DPI)
/// into straight RGBA8 bytes stored in the result buffer.
/// Returns `1` on success, `0` on error.
#[no_mangle]
pub extern "C" fn fpdf_render_page(handle: u32, page: u32, scale: f32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    if !scale.is_finite() || scale <= 0.0 {
        st.set_error(ERR_OTHER, "invalid scale");
        return 0;
    }
    let Some(doc) = st.docs.get_mut(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let idx = page as usize;
    if idx >= doc.sizes.len() {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    }
    let (w, h) = doc.page_px(idx, scale);
    let dl = doc.display_list(idx);
    let data = render::render(&doc.pdf, &dl, scale, IRect::new(0, 0, w, h), None).unwrap_or_default();
    st.set_result(data, w as u32, h as u32);
    1
}

/// Renders a rectangular device-pixel tile `[x0, y0, x1, y1)` of `page` at `scale` into RGBA8 bytes.
/// Coordinates are clamped to the page bounds at `scale`.
/// Returns `1` on success, `0` on error.
#[no_mangle]
pub extern "C" fn fpdf_render_tile(
    handle: u32,
    page: u32,
    scale: f32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    if !scale.is_finite() || scale <= 0.0 {
        st.set_error(ERR_OTHER, "invalid scale");
        return 0;
    }
    let Some(doc) = st.docs.get_mut(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let idx = page as usize;
    if idx >= doc.sizes.len() {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    }
    let (pw, ph) = doc.page_px(idx, scale);
    let area = IRect::new(x0.clamp(0, pw), y0.clamp(0, ph), x1.clamp(0, pw), y1.clamp(0, ph));
    if area.is_empty() {
        st.set_result(Vec::new(), 0, 0);
        return 1;
    }
    let dl = doc.display_list(idx);
    let data = render::render(&doc.pdf, &dl, scale, area, None).unwrap_or_default();
    st.set_result(data, area.width() as u32, area.height() as u32);
    1
}

/// Renders a fast thumbnail / preview of `page` scaled so its longest edge is at most `max_dim` pixels.
/// Returns `1` on success, `0` on error.
#[no_mangle]
pub extern "C" fn fpdf_render_preview(handle: u32, page: u32, max_dim: u32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let max_dim = max_dim.max(1) as f32;
    let Some(doc) = st.docs.get_mut(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let idx = page as usize;
    let Some(&(pw, ph)) = doc.sizes.get(idx) else {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    };
    let scale = (max_dim / pw.max(ph).max(1.0)).min(2.0);
    let (w, h) = doc.page_px(idx, scale);
    let dl = doc.display_list(idx);
    let data = render::render(&doc.pdf, &dl, scale, IRect::new(0, 0, w, h), None).unwrap_or_default();
    st.set_result(data, w as u32, h as u32);
    1
}

/// Renders a full page at `scale` and encodes it directly as a PNG file in the result buffer.
/// Returns `1` on success, `0` on error.
#[no_mangle]
pub extern "C" fn fpdf_render_page_png(handle: u32, page: u32, scale: f32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    if !scale.is_finite() || scale <= 0.0 {
        st.set_error(ERR_OTHER, "invalid scale");
        return 0;
    }
    let Some(doc) = st.docs.get_mut(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let idx = page as usize;
    if idx >= doc.sizes.len() {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    }
    let (w, h) = doc.page_px(idx, scale);
    let dl = doc.display_list(idx);
    let rgba = render::render(&doc.pdf, &dl, scale, IRect::new(0, 0, w, h), None).unwrap_or_default();
    let png_bytes = png::encode(w as usize, h as usize, &rgba);
    st.set_result(png_bytes, w as u32, h as u32);
    1
}

/// Extracts clean UTF-8 plain text for `page` into the result buffer.
/// Returns `1` on success, `0` on error.
#[no_mangle]
pub extern "C" fn fpdf_page_text(handle: u32, page: u32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let Some(doc) = st.docs.get_mut(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let idx = page as usize;
    if idx >= doc.sizes.len() {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    }
    let pt = doc.page_text(idx);
    let txt = pt.extract_text(0, pt.chars.len());
    st.set_result(txt.into_bytes(), 0, 0);
    1
}

/// Extracts positioned text layout JSON for `page` (useful for HTML text-layer selection overlays):
/// `{ "lines": [{ "text": "...", "rect": [x0,y0,x1,y1], "fontSize": f, "origin": [ox,oy], "dir": [dx,dy] }] }`.
/// All coordinates are in PDF points (y down, origin top-left).
/// Returns `1` on success, `0` on error.
#[no_mangle]
pub extern "C" fn fpdf_page_text_layout(handle: u32, page: u32) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let Some(doc) = st.docs.get_mut(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    let idx = page as usize;
    if idx >= doc.sizes.len() {
        st.set_error(ERR_OTHER, format!("page index {page} out of range"));
        return 0;
    }
    let pt = doc.page_text(idx);
    let mut json = String::with_capacity(pt.lines.len() * 96 + 32);
    json.push_str("{\"lines\":[");
    for (li, line) in pt.lines.iter().enumerate() {
        if li > 0 {
            json.push(',');
        }
        let line_text: String = pt.chars[line.start..line.end].iter().map(|c| c.ch).collect();
        json.push_str("{\"text\":");
        json_escape(&mut json, &line_text);
        json.push_str(",\"rect\":[");
        push_f32(&mut json, line.rect.x0);
        json.push(',');
        push_f32(&mut json, line.rect.y0);
        json.push(',');
        push_f32(&mut json, line.rect.x1);
        json.push(',');
        push_f32(&mut json, line.rect.y1);
        json.push_str("],\"fontSize\":");
        push_f32(&mut json, line.font_size);
        json.push_str(",\"origin\":[");
        push_f32(&mut json, line.origin[0]);
        json.push(',');
        push_f32(&mut json, line.origin[1]);
        json.push_str("],\"dir\":[");
        push_f32(&mut json, line.dir[0]);
        json.push(',');
        push_f32(&mut json, line.dir[1]);
        json.push_str("]}");
    }
    json.push_str("]}");
    st.set_result(json.into_bytes(), 0, 0);
    1
}

/// Searches pages `[start_page, end_page)` (clamped to `page_count`; pass `end_page = 0` or `u32::MAX`
/// to search through the end of the document) for the UTF-8 query at `(query_ptr, query_len)`.
///
/// Writes a compact JSON array of matches into the result buffer:
/// `[{ "page": p, "start": s, "end": e, "rects": [[x0,y0,x1,y1], ...], "snippet": "..." }]`.
/// Stops after `max_matches` (pass `0` for default 500).
/// Returns `1` on success, `0` on error.
///
/// # Safety
/// `(query_ptr, query_len)` must be valid for reading.
#[no_mangle]
pub unsafe extern "C" fn fpdf_search(
    handle: u32,
    query_ptr: *const u8,
    query_len: usize,
    start_page: u32,
    end_page: u32,
    case_sensitive: u32,
    max_matches: u32,
) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    let Some(doc) = st.docs.get(&handle) else {
        st.set_error(ERR_OTHER, "invalid document handle");
        return 0;
    };
    if query_ptr.is_null() || query_len == 0 {
        st.set_result(b"[]".to_vec(), 0, 0);
        return 1;
    }
    let raw_query = std::slice::from_raw_parts(query_ptr, query_len);
    let query_str = String::from_utf8_lossy(raw_query);
    let sensitive = case_sensitive != 0;
    let needle: Vec<char> = if sensitive {
        query_str.chars().collect()
    } else {
        query_str.chars().flat_map(|c| c.to_lowercase()).collect()
    };
    if needle.is_empty() {
        st.set_result(b"[]".to_vec(), 0, 0);
        return 1;
    }

    let n_pages = doc.sizes.len();
    let p_start = (start_page as usize).min(n_pages);
    let p_end = if end_page == 0 { n_pages } else { (end_page as usize).min(n_pages) };
    let limit = if max_matches == 0 { 500 } else { max_matches as usize };

    let mut json = String::with_capacity(256);
    json.push('[');
    let mut found = 0usize;

    for page in p_start..p_end {
        if found >= limit {
            break;
        }
        // Extract on demand without bloating the cache when scanning 300+ pages.
        let pt = doc.pdf.page_text(page);
        if pt.chars.len() < needle.len() {
            continue;
        }
        // Build folded char stream + mapping back to original `pt.chars` indices.
        let mut folded: Vec<char> = Vec::with_capacity(pt.chars.len());
        let mut orig_idx: Vec<usize> = Vec::with_capacity(pt.chars.len());
        for (i, tc) in pt.chars.iter().enumerate() {
            if sensitive {
                folded.push(tc.ch);
                orig_idx.push(i);
            } else {
                for lc in tc.ch.to_lowercase() {
                    folded.push(lc);
                    orig_idx.push(i);
                }
            }
        }
        if folded.len() < needle.len() {
            continue;
        }
        let mut pos = 0usize;
        let last_start = folded.len() - needle.len();
        while pos <= last_start && found < limit {
            if folded[pos..pos + needle.len()] == needle[..] {
                let s_char = orig_idx[pos];
                let e_char = orig_idx[pos + needle.len() - 1] + 1;
                let rects = pt.selection_rects(s_char, e_char);
                let snip_s = s_char.saturating_sub(24);
                let snip_e = (e_char + 24).min(pt.chars.len());
                let snippet: String = pt.chars[snip_s..snip_e].iter().map(|c| c.ch).collect();

                if found > 0 {
                    json.push(',');
                }
                use std::fmt::Write;
                let _ = write!(json, "{{\"page\":{page},\"start\":{s_char},\"end\":{e_char},\"rects\":[");
                for (ri, r) in rects.iter().enumerate() {
                    if ri > 0 {
                        json.push(',');
                    }
                    json.push('[');
                    push_f32(&mut json, r.x0);
                    json.push(',');
                    push_f32(&mut json, r.y0);
                    json.push(',');
                    push_f32(&mut json, r.x1);
                    json.push(',');
                    push_f32(&mut json, r.y1);
                    json.push(']');
                }
                json.push_str("],\"snippet\":");
                json_escape(&mut json, &snippet);
                json.push('}');
                found += 1;
                pos += needle.len();
            } else {
                pos += 1;
            }
        }
    }
    json.push(']');
    st.set_result(json.into_bytes(), 0, 0);
    1
}

/// Sets the byte budget (in MiB) of the decoded-image cache shared by all documents, evicting
/// least recently used images right away if needed. Default: 256 MiB. `0` keeps only the image
/// being drawn.
#[no_mangle]
pub extern "C" fn fpdf_set_image_cache_limit(budget_mb: u32) {
    let st = state().lock().unwrap();
    st.image_cache.set_budget((budget_mb as usize).saturating_mul(1 << 20));
}

/// Bytes currently held by the shared decoded-image cache.
#[no_mangle]
pub extern "C" fn fpdf_image_cache_bytes() -> usize {
    state().lock().unwrap().image_cache.bytes()
}

/// Drops every decoded image of every document.
#[no_mangle]
pub extern "C" fn fpdf_clear_image_cache() {
    state().lock().unwrap().image_cache.clear();
}

/// Adjusts the per-document display-list cache limits (useful for memory-constrained tabs).
#[no_mangle]
pub extern "C" fn fpdf_set_cache_limits(handle: u32, dl_max_pages: u32, dl_budget_mb: u32) {
    let mut st = state().lock().unwrap();
    if let Some(doc) = st.docs.get_mut(&handle) {
        doc.dl_max_pages = (dl_max_pages as usize).max(1);
        doc.dl_budget_bytes = ((dl_budget_mb as usize).max(1)) << 20;
        doc.evict_dl(None);
    }
}

/// Enables or disables rendering of annotation appearance streams (form widgets, stamps, etc.)
/// for `handle`. Enabled by default (`1`).
#[no_mangle]
pub extern "C" fn fpdf_set_render_annotations(handle: u32, enabled: u32) {
    let mut st = state().lock().unwrap();
    if let Some(doc) = st.docs.get_mut(&handle) {
        doc.render_annotations = enabled != 0;
    }
}

/// Extracts the 0-based page indices at `(pages_ptr, pages_len)` (in order; duplicates allowed)
/// into a standalone unencrypted PDF stored in the result buffer.
/// Returns `1` on success, `0` on error.
///
/// # Safety
/// `(pages_ptr, pages_len)` must be valid for reading `pages_len` `u32` elements.
#[no_mangle]
pub unsafe extern "C" fn fpdf_extract_pages(handle: u32, pages_ptr: *const u32, pages_len: usize) -> u32 {
    let mut st = state().lock().unwrap();
    st.clear_error();
    if pages_ptr.is_null() || pages_len == 0 {
        st.set_error(ERR_OTHER, "at least one page index is required");
        return 0;
    }
    let raw_pages = std::slice::from_raw_parts(pages_ptr, pages_len);
    let indices: Vec<usize> = raw_pages.iter().map(|&p| p as usize).collect();
    let pdf_bytes = {
        let Some(doc) = st.docs.get(&handle) else {
            st.set_error(ERR_OTHER, "invalid document handle");
            return 0;
        };
        match writer::extract_pages(&doc.pdf.doc, &indices) {
            Ok(bytes) => bytes,
            Err(err) => {
                st.set_error(ERR_OTHER, err);
                return 0;
            }
        }
    };
    st.set_result(pdf_bytes, 0, 0);
    1
}

/// Drops cached display lists, page text, and decoded images for `handle`.
#[no_mangle]
pub extern "C" fn fpdf_trim_caches(handle: u32) {
    let mut st = state().lock().unwrap();
    if let Some(doc) = st.docs.get_mut(&handle) {
        doc.trim_caches();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fpdf_core::pdf::writer::{write_encrypted, EncryptOptions, EncryptionAlgo, PdfPermissions};
    use fpdf_core::pdf::Pdf;

    fn sample_pdf(pages: usize) -> Vec<u8> {
        let mut objects: Vec<String> = Vec::new();
        objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 3 + 2 * i)).collect();
        objects.push(format!("<< /Type /Pages /Kids [{}] /Count {pages} >>", kids.join(" ")));
        let font_obj = 3 + 2 * pages;
        for i in 0..pages {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 {font_obj} 0 R >> >> /Contents {} 0 R >>",
                4 + 2 * i
            ));
            let content = format!(
                "0.8 0.1 0.1 rg 0 760 595 82 re f 0 0 0 rg BT /F1 18 Tf 50 700 Td (Hello Page {}) Tj ET\n",
                i + 1
            );
            objects.push(format!("<< /Length {} >>\nstream\n{content}endstream", content.len()));
        }
        objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
        );
        out
    }

    unsafe fn alloc_copy(bytes: &[u8]) -> *mut u8 {
        let ptr = fpdf_alloc(bytes.len());
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        ptr
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn open_render_text_search_and_tiles() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = sample_pdf(3);
        unsafe {
            let ptr = alloc_copy(&bytes);
            let h = fpdf_open(ptr, bytes.len());
            assert_ne!(h, 0);
            assert_eq!(fpdf_page_count(h), 3);

            let mut sizes = [0.0f32; 6];
            assert_eq!(fpdf_page_sizes(h, sizes.as_mut_ptr()), 3);
            assert_eq!((sizes[0], sizes[1]), (595.0, 842.0));

            assert_eq!(fpdf_doc_info_json(h), 1);
            let info = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(info.contains("\"pageCount\":3"));

            assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
            assert_eq!((fpdf_result_width(), fpdf_result_height()), (595, 842));
            assert_eq!(fpdf_result_len(), 595 * 842 * 4);

            assert_eq!(fpdf_render_tile(h, 0, 1.0, 10, 20, 110, 120), 1);
            assert_eq!((fpdf_result_width(), fpdf_result_height()), (100, 100));

            assert_eq!(fpdf_render_preview(h, 1, 200), 1);
            assert!(fpdf_result_width().max(fpdf_result_height()) <= 200);

            assert_eq!(fpdf_render_page_png(h, 0, 0.5), 1);
            let png = std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len());
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

            assert_eq!(fpdf_page_text(h, 1), 1);
            let txt = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(txt.contains("Hello Page 2"), "got: {txt}");

            assert_eq!(fpdf_page_text_layout(h, 1), 1);
            let layout = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(layout.contains("\"lines\""));

            let q = b"page 3";
            assert_eq!(fpdf_search(h, q.as_ptr(), q.len(), 0, 0, 0, 50), 1);
            let hits = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(hits.contains("\"page\":2"), "got: {hits}");

            fpdf_trim_caches(h);
            fpdf_close(h);
            fpdf_release_result();
        }
    }

    #[test]
    fn encrypted_pdf_error_codes_and_unlock() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let plain = Pdf::from_bytes(sample_pdf(1)).unwrap();
        let mut seed = 0x1234_5678_u64;
        let opts = EncryptOptions {
            user_password: "secret".into(),
            owner_password: "admin".into(),
            algorithm: EncryptionAlgo::Aes256,
            permissions: PdfPermissions::default(),
        };
        let enc = write_encrypted(&plain.doc, &opts, &mut |buf| {
            for b in buf {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *b = (seed >> 56) as u8;
            }
        })
        .unwrap();

        unsafe {
            let p1 = alloc_copy(&enc);
            assert_eq!(fpdf_open(p1, enc.len()), 0);
            assert_eq!(fpdf_last_error_code(), ERR_PASSWORD_REQUIRED);
            let msg1 = std::str::from_utf8(std::slice::from_raw_parts(fpdf_last_error_ptr(), fpdf_last_error_len())).unwrap();
            assert_eq!(msg1, "password required");

            let p2 = alloc_copy(&enc);
            let bad = b"wrong";
            assert_eq!(fpdf_open_with_password(p2, enc.len(), bad.as_ptr(), bad.len()), 0);
            assert_eq!(fpdf_last_error_code(), ERR_WRONG_PASSWORD);
            let msg2 = std::str::from_utf8(std::slice::from_raw_parts(fpdf_last_error_ptr(), fpdf_last_error_len())).unwrap();
            assert_eq!(msg2, "wrong password");

            let p3 = alloc_copy(&enc);
            let good = b"secret";
            let h = fpdf_open_with_password(p3, enc.len(), good.as_ptr(), good.len());
            assert_ne!(h, 0);
            assert_eq!(fpdf_page_count(h), 1);
            fpdf_close(h);
        }
    }

    #[test]
    fn extract_pages_via_wasm_abi() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = sample_pdf(3);
        unsafe {
            let ptr = alloc_copy(&bytes);
            let h = fpdf_open(ptr, bytes.len());
            assert_ne!(h, 0);

            let sel: [u32; 2] = [2, 0];
            assert_eq!(fpdf_extract_pages(h, sel.as_ptr(), sel.len()), 1);
            let extracted = std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len()).to_vec();

            let ep = alloc_copy(&extracted);
            let h2 = fpdf_open(ep, extracted.len());
            assert_ne!(h2, 0);
            assert_eq!(fpdf_page_count(h2), 2);

            assert_eq!(fpdf_page_text(h2, 0), 1);
            let t0 = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(t0.contains("Hello Page 3"), "got: {t0}");

            assert_eq!(fpdf_page_text(h2, 1), 1);
            let t1 = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(t1.contains("Hello Page 1"), "got: {t1}");

            fpdf_close(h2);
            fpdf_close(h);
        }
    }

    #[test]
    fn truncated_pdf_returns_invalid_format_and_bad_xref_still_repairs() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let full_100 = sample_pdf(100);
        let truncated = &full_100[..3000];
        unsafe {
            let ptr = alloc_copy(truncated);
            assert_eq!(fpdf_open(ptr, truncated.len()), 0);
            assert_eq!(fpdf_last_error_code(), ERR_INVALID_FORMAT);
            let msg = std::str::from_utf8(std::slice::from_raw_parts(fpdf_last_error_ptr(), fpdf_last_error_len())).unwrap();
            assert!(!msg.is_empty());

            // A PDF with a broken startxref but intact objects + trailer still repairs cleanly.
            let full_3 = sample_pdf(3);
            let sx = full_3.windows(9).rposition(|w| w == b"startxref").unwrap();
            let mut bad_xref = full_3[..sx].to_vec();
            bad_xref.extend_from_slice(b"startxref\n7\n%%EOF\n");
            let ptr2 = alloc_copy(&bad_xref);
            let h = fpdf_open(ptr2, bad_xref.len());
            assert_ne!(h, 0);
            assert_eq!(fpdf_page_count(h), 3);
            assert_eq!(fpdf_doc_info_json(h), 1);
            let info = std::str::from_utf8(std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len())).unwrap();
            assert!(info.contains("\"rebuilt\":true"), "got: {info}");
            fpdf_close(h);
        }
    }

    /// One page per JPEG, each drawing its image at native size (64x48 pt).
    fn jpeg_pdf(jpegs: &[&[u8]]) -> Vec<u8> {
        let n = jpegs.len();
        let mut objects: Vec<Vec<u8>> = vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()];
        let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 3 + 3 * i)).collect();
        objects.push(format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).into_bytes());
        for (i, jpeg) in jpegs.iter().enumerate() {
            let p = 3 + 3 * i;
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 48] /Resources << /XObject << /Im0 {} 0 R >> >> /Contents {} 0 R >>", p + 2, p + 1).into_bytes());
            let content = "64 0 0 48 0 0 cm /Im0 Do";
            objects.push(format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).into_bytes());
            let mut img = format!("<< /Type /XObject /Subtype /Image /Width 64 /Height 48 /BitsPerComponent 8 /ColorSpace /DeviceRGB /Filter /DCTDecode /Length {} >>\nstream\n", jpeg.len()).into_bytes();
            img.extend_from_slice(jpeg);
            img.extend_from_slice(b"\nendstream");
            objects.push(img);
        }
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
        out
    }

    #[test]
    fn image_cache_is_shared_bounded_and_trimmable() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        const IMAGE: usize = 64 * 48 * 4;
        let bytes = jpeg_pdf(&[include_bytes!("../../src/pdf/testdata/jpeg/rgb420.jpg"), include_bytes!("../../src/pdf/testdata/jpeg/rgb422.jpg")]);
        let misses = || state().lock().unwrap().image_cache.misses.load(std::sync::atomic::Ordering::Relaxed);
        let open = || unsafe { fpdf_open(alloc_copy(&bytes), bytes.len()) };
        fpdf_set_image_cache_limit(256);
        fpdf_clear_image_cache();
        assert_eq!(fpdf_image_cache_bytes(), 0);

        let h = open();
        assert_ne!(h, 0);
        let m0 = misses();
        assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
        let first = unsafe { std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len()).to_vec() };
        assert_eq!((fpdf_image_cache_bytes(), misses()), (IMAGE, m0 + 1));
        // Redraw (after the display list is gone too): no decode.
        fpdf_set_cache_limits(h, 0, 0);
        assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
        assert_eq!(misses(), m0 + 1);

        // Closing keeps the images, so the same file opened again does not decode them again.
        fpdf_close(h);
        assert_eq!(fpdf_image_cache_bytes(), IMAGE);
        let h = open();
        assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
        let again = unsafe { std::slice::from_raw_parts(fpdf_result_ptr(), fpdf_result_len()).to_vec() };
        assert_eq!(misses(), m0 + 1);
        assert!(first == again);

        // A budget below one image keeps just the image being drawn.
        assert_eq!(fpdf_render_page(h, 1, 1.0), 1);
        assert_eq!(fpdf_image_cache_bytes(), 2 * IMAGE);
        fpdf_set_image_cache_limit(0);
        assert_eq!(fpdf_image_cache_bytes(), 0);
        assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
        assert_eq!(fpdf_render_page(h, 1, 1.0), 1);
        assert_eq!(fpdf_image_cache_bytes(), IMAGE);
        fpdf_set_image_cache_limit(256);

        // trimCaches drops the document's images; clear drops everything.
        assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
        assert_eq!(fpdf_image_cache_bytes(), 2 * IMAGE);
        fpdf_trim_caches(h);
        assert_eq!(fpdf_image_cache_bytes(), 0);
        assert_eq!(fpdf_render_page(h, 0, 1.0), 1);
        fpdf_clear_image_cache();
        assert_eq!(fpdf_image_cache_bytes(), 0);
        fpdf_close(h);
        fpdf_release_result();
    }
}
