//! Persistent application state: the onboarding flag, the recently opened documents and the
//! on-disk cover-thumbnail cache, plus the background loader that fills it.
//!
//! `std` only: a small hand-written JSON serializer/parser, atomic writes (temp file + rename)
//! and raw RGBA thumbnail files. After start-up nothing here touches the disk on the UI thread:
//! state writes go through [`Store`]'s writer thread and covers through [`ThumbLoader`].
//!
//! Layout on disk (`%LOCALAPPDATA%\fast-pdf`, see [`default_data_dir`]):
//!
//! ```text
//! state.json                 onboarding + recent documents
//! thumbs/<path hash>.rgba    page-1 cover of a document, raw RGBA
//! ```

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::engine::Waker;
use crate::pdf::geom::IRect;
use crate::pdf::render::{predecode, render_page};
use crate::pdf::Pdf;

/// Most documents remembered in "Ultimi aperti".
pub const MAX_RECENT: usize = 24;
/// Bump to show the tour again to users who completed an older one.
pub const ONBOARDING_VERSION: u32 = 1;
/// Width in pixels of a rendered cover thumbnail.
pub const THUMB_WIDTH: u32 = 280;
/// Covers of very tall pages are scaled down to this height instead.
pub const THUMB_MAX_HEIGHT: u32 = 560;

const STATE_FILE: &str = "state.json";
const THUMBS_DIR: &str = "thumbs";
const STATE_FORMAT: u32 = 1;
const THUMB_MAGIC: &[u8; 8] = b"FPDFTHM1";
const THUMB_HEADER: usize = 32;
/// Largest edge accepted from a thumbnail file: anything bigger is not one of ours.
const THUMB_MAX_EDGE: u32 = 4096;

// ============================================================================
// State model
// ============================================================================

/// One entry of the recently opened documents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecentDoc {
    pub path: String,
    pub name: String,
    pub pages: usize,
    pub file_size: u64,
    /// Unix seconds.
    pub last_opened: u64,
    /// Zero-based page the document was last left on.
    pub last_page: usize,
    pub pinned: bool,
}

/// Everything persisted in `state.json`. Pure data: mutators never touch the disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppState {
    pub onboarding_done: bool,
    pub onboarding_version: u32,
    /// Optional explicit user theme (`"light"` or `"dark"`); `None` follows the OS preference.
    pub theme: Option<String>,
    /// Optional persisted thumbnail sidebar visibility; `None` defaults to shown.
    pub sidebar: Option<bool>,
    /// Pinned documents first, then most recently opened; at most [`MAX_RECENT`].
    pub recent: Vec<RecentDoc>,
}

/// Identity of a document path: on Windows separators are unified and case is folded.
pub fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/").to_lowercase()
    } else {
        path.to_string()
    }
}

/// Resolves a relative document path to a stable absolute path for persistence in the recent
/// list, stripping the Windows `\\?\` verbatim prefix when `canonicalize` adds one.
pub fn resolve_stored_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let clean_verbatim = |s: String| -> String {
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s
        }
    };
    let p = Path::new(path);
    if p.is_absolute() {
        return clean_verbatim(path.to_string());
    }
    if let Ok(canon) = fs::canonicalize(p) {
        return clean_verbatim(canon.to_string_lossy().to_string());
    }
    if let Ok(cwd) = std::env::current_dir() {
        return clean_verbatim(cwd.join(p).to_string_lossy().to_string());
    }
    path.to_string()
}

/// Last component of `path`, accepting both separators whatever the platform.
pub fn file_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rsplit(['/', '\\']).next() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => path.to_string(),
    }
}

/// Folder containing `path` (empty when there is none), accepting both separators.
pub fn parent_folder(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(i) => trimmed[..i].to_string(),
        None => String::new(),
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl AppState {
    /// Whether the first-run tour still has to be shown.
    pub fn needs_onboarding(&self) -> bool {
        !self.onboarding_done || self.onboarding_version < ONBOARDING_VERSION
    }

    pub fn complete_onboarding(&mut self) {
        self.onboarding_done = true;
        self.onboarding_version = ONBOARDING_VERSION;
    }

    pub fn find(&self, path: &str) -> Option<&RecentDoc> {
        let key = path_key(path);
        self.recent.iter().find(|r| path_key(&r.path) == key)
    }

    fn position(&self, path: &str) -> Option<usize> {
        let key = path_key(path);
        self.recent.iter().position(|r| path_key(&r.path) == key)
    }

    /// Records that `path` was just opened: moves it to the front of its group, keeping its pin
    /// and reading position when it was already known.
    pub fn record_open(&mut self, path: &str, pages: usize, file_size: u64) {
        self.record_open_at(path, pages, file_size, unix_now());
    }

    /// [`AppState::record_open`] with an explicit clock.
    pub fn record_open_at(&mut self, path: &str, pages: usize, file_size: u64, now: u64) {
        if path.is_empty() {
            return;
        }
        let previous = self.position(path).map(|i| self.recent.remove(i));
        let (last_page, pinned) = match previous {
            Some(r) => (r.last_page.min(pages.saturating_sub(1)), r.pinned),
            None => (0, false),
        };
        // Inserted first so that, among entries opened in the same second, the newest wins.
        self.recent.insert(
            0,
            RecentDoc { path: path.to_string(), name: file_name(path), pages, file_size, last_opened: now, last_page, pinned },
        );
        self.normalize();
    }

    /// Remembers the page `path` was left on. Returns whether anything changed.
    pub fn update_last_page(&mut self, path: &str, page: usize) -> bool {
        let Some(i) = self.position(path) else { return false };
        let r = &mut self.recent[i];
        let page = page.min(r.pages.saturating_sub(1));
        if r.last_page == page {
            return false;
        }
        r.last_page = page;
        true
    }

    /// Flips the pin of `path`; returns the new value, or `None` for an unknown document.
    pub fn toggle_pin(&mut self, path: &str) -> Option<bool> {
        let i = self.position(path)?;
        let pinned = !self.recent[i].pinned;
        self.recent[i].pinned = pinned;
        self.normalize();
        Some(pinned)
    }

    pub fn remove_recent(&mut self, path: &str) -> bool {
        match self.position(path) {
            Some(i) => {
                self.recent.remove(i);
                true
            }
            None => false,
        }
    }

    pub fn restore_recent(&mut self, doc: RecentDoc) {
        if doc.path.is_empty() {
            return;
        }
        if let Some(i) = self.position(&doc.path) {
            self.recent.remove(i);
        }
        self.recent.insert(0, doc);
        self.normalize();
    }

    pub fn set_theme(&mut self, theme: &str) {
        self.theme = Some(theme.to_string());
    }

    pub fn set_sidebar(&mut self, open: bool) {
        self.sidebar = Some(open);
    }

    pub fn clear_recent(&mut self) {
        self.recent.clear();
    }

    /// Restores the invariants of `recent`: no duplicates, pinned first, newest first, capped.
    fn normalize(&mut self) {
        let mut seen: Vec<String> = Vec::with_capacity(self.recent.len());
        self.recent.retain(|r| {
            let key = path_key(&r.path);
            if r.path.is_empty() || seen.contains(&key) {
                return false;
            }
            seen.push(key);
            true
        });
        // Stable, so equal timestamps keep their current order.
        self.recent.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.last_opened.cmp(&a.last_opened)));
        self.recent.truncate(MAX_RECENT);
    }

    // ---- serialization ------------------------------------------------------------------

    pub fn to_json(&self) -> String {
        let mut o = String::with_capacity(160 + self.recent.len() * 220);
        o.push_str("{\n");
        o.push_str(&format!("  \"version\": {STATE_FORMAT},\n"));
        o.push_str(&format!("  \"onboarding_done\": {},\n", self.onboarding_done));
        o.push_str(&format!("  \"onboarding_version\": {},\n", self.onboarding_version));
        if let Some(theme) = &self.theme {
            o.push_str("  \"theme\": ");
            write_json_string(&mut o, theme);
            o.push_str(",\n");
        }
        if let Some(sidebar) = self.sidebar {
            o.push_str(&format!("  \"sidebar\": {sidebar},\n"));
        }
        o.push_str("  \"recent\": [");
        for (i, r) in self.recent.iter().enumerate() {
            o.push_str(if i == 0 { "\n" } else { ",\n" });
            o.push_str("    {\"path\": ");
            write_json_string(&mut o, &r.path);
            o.push_str(", \"name\": ");
            write_json_string(&mut o, &r.name);
            o.push_str(&format!(
                ", \"pages\": {}, \"file_size\": {}, \"last_opened\": {}, \"last_page\": {}, \"pinned\": {}}}",
                r.pages, r.file_size, r.last_opened, r.last_page, r.pinned
            ));
        }
        o.push_str(if self.recent.is_empty() { "]\n" } else { "\n  ]\n" });
        o.push_str("}\n");
        o
    }

    /// Parses a state file. Unknown fields are ignored and entries without a path are dropped,
    /// so older and newer files both load.
    pub fn from_json(text: &str) -> Result<AppState, String> {
        let root = parse_json(text)?;
        if !matches!(root, Json::Obj(_)) {
            return Err("state: the top level is not an object".into());
        }
        let mut state = AppState {
            onboarding_done: root.get("onboarding_done").and_then(Json::as_bool).unwrap_or(false),
            onboarding_version: root.get("onboarding_version").and_then(Json::as_u64).unwrap_or(0).min(u32::MAX as u64) as u32,
            theme: root.get("theme").and_then(Json::as_str).map(str::to_string),
            sidebar: root.get("sidebar").and_then(Json::as_bool),
            recent: Vec::new(),
        };
        if let Some(Json::Arr(items)) = root.get("recent") {
            for item in items {
                let Some(path) = item.get("path").and_then(Json::as_str).filter(|p| !p.is_empty()) else { continue };
                let num = |k: &str| item.get(k).and_then(Json::as_u64).unwrap_or(0);
                state.recent.push(RecentDoc {
                    path: path.to_string(),
                    name: item.get("name").and_then(Json::as_str).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| file_name(path)),
                    pages: num("pages") as usize,
                    file_size: num("file_size"),
                    last_opened: num("last_opened"),
                    last_page: num("last_page") as usize,
                    pinned: item.get("pinned").and_then(Json::as_bool).unwrap_or(false),
                });
            }
        }
        state.normalize();
        Ok(state)
    }

    /// Loads `file`; a missing, unreadable or corrupt file yields the default state.
    pub fn load(file: &Path) -> AppState {
        fs::read_to_string(file).ok().and_then(|t| AppState::from_json(&t).ok()).unwrap_or_default()
    }

    /// Writes `file` atomically.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        write_atomic(file, self.to_json().as_bytes())
    }
}

/// Writes `data` to a sibling temp file and renames it over `file`, so readers see either the
/// old content or the new one, never a torn write.
pub fn write_atomic(file: &Path, data: &[u8]) -> io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut name = file.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let tmp = file.with_file_name(name);
    let written = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Folder holding the state file and the thumbnail cache.
///
/// `PDFRS_STATE_DIR` overrides it; otherwise `%LOCALAPPDATA%\fast-pdf` on Windows,
/// `$XDG_DATA_HOME/fast-pdf` or `$HOME/.local/share/fast-pdf` elsewhere, and the temp folder
/// as a last resort.
pub fn default_data_dir() -> PathBuf {
    let env_dir = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = env_dir("PDFRS_STATE_DIR") {
        return d;
    }
    if cfg!(windows) {
        if let Some(d) = env_dir("LOCALAPPDATA") {
            return d.join("fast-pdf");
        }
    }
    if let Some(d) = env_dir("XDG_DATA_HOME") {
        return d.join("fast-pdf");
    }
    if let Some(d) = env_dir("HOME") {
        return d.join(".local").join("share").join("fast-pdf");
    }
    std::env::temp_dir().join("fast-pdf")
}

// ============================================================================
// Minimal JSON (objects, arrays, strings, numbers, booleans, null)
// ============================================================================

#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    /// Kept as written, so 64-bit integers survive untouched.
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        let Json::Num(n) = self else { return None };
        n.parse::<u64>().ok().or_else(|| n.parse::<f64>().ok().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7F}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

const JSON_MAX_DEPTH: usize = 32;

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

fn parse_json(src: &str) -> Result<Json, String> {
    let mut p = Parser { src: src.strip_prefix('\u{FEFF}').unwrap_or(src), pos: 0 };
    let v = p.value(0)?;
    p.skip_ws();
    if p.pos != p.src.len() {
        return Err(p.err("unexpected data after the document"));
    }
    Ok(v)
}

impl Parser<'_> {
    fn err(&self, what: &str) -> String {
        format!("json: {what} at byte {}", self.pos)
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, word: &str) -> bool {
        if self.src[self.pos..].starts_with(word) {
            self.pos += word.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > JSON_MAX_DEPTH {
            return Err(self.err("nesting too deep"));
        }
        self.skip_ws();
        match self.peek() {
            None => Err(self.err("unexpected end")),
            Some(b'{') => {
                self.pos += 1;
                let mut fields = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(Json::Obj(fields));
                }
                loop {
                    self.skip_ws();
                    if self.peek() != Some(b'"') {
                        return Err(self.err("expected a field name"));
                    }
                    let key = self.string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err(self.err("expected ':'"));
                    }
                    self.pos += 1;
                    let v = self.value(depth + 1)?;
                    fields.push((key, v));
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(Json::Obj(fields));
                        }
                        _ => return Err(self.err("expected ',' or '}'")),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(Json::Arr(items));
                        }
                        _ => return Err(self.err("expected ',' or ']'")),
                    }
                }
            }
            Some(b'"') => self.string().map(Json::Str),
            Some(b't') if self.eat("true") => Ok(Json::Bool(true)),
            Some(b'f') if self.eat("false") => Ok(Json::Bool(false)),
            Some(b'n') if self.eat("null") => Ok(Json::Null),
            Some(b'-' | b'0'..=b'9') => {
                let start = self.pos;
                while matches!(self.peek(), Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')) {
                    self.pos += 1;
                }
                let raw = &self.src[start..self.pos];
                if raw.parse::<f64>().is_err() {
                    return Err(self.err("malformed number"));
                }
                Ok(Json::Num(raw.to_string()))
            }
            Some(_) => Err(self.err("unexpected character")),
        }
    }

    /// Parses a string starting at its opening quote.
    fn string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let start = self.pos;
            // `"` and `\` are ASCII, so the run boundaries always fall on character boundaries.
            while !matches!(self.peek(), None | Some(b'"' | b'\\')) {
                self.pos += 1;
            }
            out.push_str(&self.src[start..self.pos]);
            match self.peek() {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                _ => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&hi) && self.src[self.pos..].starts_with("\\u") {
                                let rewind = self.pos;
                                self.pos += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                } else {
                                    self.pos = rewind;
                                    hi
                                }
                            } else {
                                hi
                            };
                            // A lone surrogate has no character: keep the string, mark the spot.
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                        _ => return Err(self.err("unknown escape")),
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.src.as_bytes().get(self.pos..self.pos + 4).ok_or_else(|| self.err("short \\u escape"))?;
        let mut v = 0u32;
        for d in digits {
            v = (v << 4) | (*d as char).to_digit(16).ok_or_else(|| self.err("bad \\u escape"))?;
        }
        self.pos += 4;
        Ok(v)
    }
}

// ============================================================================
// Store: the loaded state plus its background writer
// ============================================================================

/// The live [`AppState`] bound to its folder. Every change made through [`Store::update`] (or
/// the helpers built on it) is queued to a writer thread, which coalesces bursts and writes
/// the file atomically; the UI thread never waits on the disk.
pub struct Store {
    state: AppState,
    /// `None` keeps everything in memory (headless runs and tests).
    dir: Option<PathBuf>,
    /// The serialized state last handed to the writer, to skip writes that change nothing.
    saved: String,
    writer: Option<Sender<String>>,
    thread: Option<JoinHandle<()>>,
}

impl Store {
    /// Loads the state stored in `dir` (the default state when there is none yet).
    pub fn open(dir: PathBuf) -> Store {
        let state = AppState::load(&dir.join(STATE_FILE));
        let saved = state.to_json();
        Store { state, dir: Some(dir), saved, writer: None, thread: None }
    }

    pub fn open_default() -> Store {
        Store::open(default_data_dir())
    }

    /// A store that never reads or writes the disk.
    pub fn ephemeral() -> Store {
        Store { state: AppState::default(), dir: None, saved: String::new(), writer: None, thread: None }
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Folder of the cover cache, when this store is backed by the disk.
    pub fn thumbs_dir(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(THUMBS_DIR))
    }

    /// Applies `f` to the state and persists it when it changed.
    pub fn update<R>(&mut self, f: impl FnOnce(&mut AppState) -> R) -> R {
        let r = f(&mut self.state);
        self.persist();
        r
    }

    pub fn record_open(&mut self, path: &str, pages: usize, file_size: u64) {
        self.update(|s| s.record_open(path, pages, file_size));
    }

    pub fn update_last_page(&mut self, path: &str, page: usize) -> bool {
        self.update(|s| s.update_last_page(path, page))
    }

    pub fn toggle_pin(&mut self, path: &str) -> Option<bool> {
        self.update(|s| s.toggle_pin(path))
    }

    pub fn remove_recent(&mut self, path: &str) -> bool {
        self.update(|s| s.remove_recent(path))
    }

    pub fn restore_recent(&mut self, doc: RecentDoc) {
        self.update(|s| s.restore_recent(doc));
    }

    pub fn set_theme(&mut self, theme: &str) {
        self.update(|s| s.set_theme(theme));
    }

    pub fn set_sidebar(&mut self, open: bool) {
        self.update(|s| s.set_sidebar(open));
    }

    pub fn clear_recent(&mut self) {
        self.update(|s| s.clear_recent());
    }

    pub fn complete_onboarding(&mut self) {
        self.update(|s| s.complete_onboarding());
    }

    fn persist(&mut self) {
        let Some(dir) = self.dir.clone() else { return };
        let json = self.state.to_json();
        if json == self.saved {
            return;
        }
        self.saved = json.clone();
        if self.writer.is_none() {
            let (tx, rx) = mpsc::channel::<String>();
            let file = dir.join(STATE_FILE);
            let spawned = std::thread::Builder::new().name("state-writer".into()).spawn(move || {
                while let Ok(mut latest) = rx.recv() {
                    // Only the newest of a burst is worth writing.
                    while let Ok(newer) = rx.try_recv() {
                        latest = newer;
                    }
                    let _ = write_atomic(&file, latest.as_bytes());
                }
            });
            match spawned {
                Ok(handle) => {
                    self.writer = Some(tx);
                    self.thread = Some(handle);
                }
                Err(_) => {
                    // No thread to be had: better a blocking write than a lost one.
                    let _ = self.state.save(&dir.join(STATE_FILE));
                    return;
                }
            }
        }
        if let Some(tx) = &self.writer {
            let _ = tx.send(json);
        }
    }

    /// Blocks until every queued write has reached the disk.
    pub fn flush(&mut self) {
        self.writer = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.flush();
    }
}

// ============================================================================
// Cover thumbnails: disk format, rendering, background loader
// ============================================================================

/// A rendered cover: `width * height * 4` RGBA bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cover {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Size and modification time of the PDF a cover was rendered from; a cached cover whose
/// stamp no longer matches the file is rendered again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileStamp {
    pub size: u64,
    /// Unix seconds.
    pub mtime: u64,
}

impl FileStamp {
    pub fn of(path: &str) -> Option<FileStamp> {
        let meta = fs::metadata(path).ok().filter(|m| m.is_file())?;
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        Some(FileStamp { size: meta.len(), mtime })
    }
}

/// Stable 64-bit FNV-1a hash of [`path_key`]: the file name of a document's cached cover.
pub fn path_hash(path: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in path_key(path).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// `<dir>/<path hash>.rgba`
pub fn thumb_file(dir: &Path, path: &str) -> PathBuf {
    dir.join(format!("{:016x}.rgba", path_hash(path)))
}

/// Writes a cover file: magic, `u32` width, `u32` height, source stamp (`u64` size, `u64`
/// mtime), all little endian, then the raw RGBA bytes.
pub fn write_thumb(file: &Path, cover: &Cover, stamp: FileStamp) -> io::Result<()> {
    if cover.rgba.len() != cover.width as usize * cover.height as usize * 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "cover size does not match its pixels"));
    }
    let mut data = Vec::with_capacity(THUMB_HEADER + cover.rgba.len());
    data.extend_from_slice(THUMB_MAGIC);
    data.extend_from_slice(&cover.width.to_le_bytes());
    data.extend_from_slice(&cover.height.to_le_bytes());
    data.extend_from_slice(&stamp.size.to_le_bytes());
    data.extend_from_slice(&stamp.mtime.to_le_bytes());
    data.extend_from_slice(&cover.rgba);
    write_atomic(file, &data)
}

/// Reads a cover file; `None` for a missing, truncated or otherwise corrupt one.
pub fn read_thumb(file: &Path) -> Option<(Cover, FileStamp)> {
    let data = fs::read(file).ok()?;
    if data.len() < THUMB_HEADER || &data[..8] != THUMB_MAGIC {
        return None;
    }
    let u32_at = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
    let (width, height) = (u32_at(8), u32_at(12));
    if width == 0 || height == 0 || width > THUMB_MAX_EDGE || height > THUMB_MAX_EDGE {
        return None;
    }
    if data.len() != THUMB_HEADER + width as usize * height as usize * 4 {
        return None;
    }
    let stamp = FileStamp { size: u64_at(16), mtime: u64_at(24) };
    Some((Cover { width, height, rgba: data[THUMB_HEADER..].to_vec() }, stamp))
}

/// Renders page 1 of `path` at about [`THUMB_WIDTH`] pixels.
pub fn render_cover(path: &str) -> Result<Cover, String> {
    let path = path.to_string();
    // A malformed document must cost one cover, not the loader thread.
    std::panic::catch_unwind(move || {
        let pdf = Pdf::open(&path)?;
        if pdf.page_count() == 0 {
            return Err(format!("{path}: nessuna pagina"));
        }
        let dl = pdf.display_list(0, false);
        let scale = (THUMB_WIDTH as f32 / dl.width.max(1.0)).min(THUMB_MAX_HEIGHT as f32 / dl.height.max(1.0));
        let area = IRect::new(0, 0, ((dl.width * scale).round() as i32).max(1), ((dl.height * scale).round() as i32).max(1));
        predecode(&pdf, &dl, scale, area, 4, None);
        let (w, h, rgba) = render_page(&pdf, &dl, scale);
        if w == 0 || h == 0 || rgba.len() != w * h * 4 {
            return Err(format!("{path}: anteprima non disponibile"));
        }
        Ok(Cover { width: w as u32, height: h as u32, rgba })
    })
    .unwrap_or_else(|_| Err("errore interno durante il rendering dell'anteprima".to_string()))
}

/// Whether an open error means the document needs a password.
pub fn is_protected_error(err: &str) -> bool {
    let e = err.to_lowercase();
    ["encrypt", "password", "cifrat", "protett"].iter().any(|k| e.contains(k))
}

/// What the loader found for one document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverResult {
    Ready(Cover),
    /// The PDF is no longer on disk; carries its cached cover when there is one.
    Missing(Option<Cover>),
    /// Encrypted: it cannot be previewed without its password.
    Protected,
    Unreadable(String),
}

/// Returns the cover of `path`: from the cache in `cache_dir` when it is current, otherwise
/// rendered now and stored there. Blocking; meant for a worker thread.
pub fn load_cover(cache_dir: Option<&Path>, path: &str) -> CoverResult {
    let cache = cache_dir.map(|d| thumb_file(d, path));
    let Some(stamp) = FileStamp::of(path) else {
        return CoverResult::Missing(cache.as_deref().and_then(read_thumb).map(|(c, _)| c));
    };
    if let Some((cover, cached)) = cache.as_deref().and_then(read_thumb) {
        if cached == stamp {
            return CoverResult::Ready(cover);
        }
    }
    match render_cover(path) {
        Ok(cover) => {
            if let Some(file) = &cache {
                let _ = write_thumb(file, &cover, stamp);
            }
            CoverResult::Ready(cover)
        }
        Err(e) if is_protected_error(&e) => CoverResult::Protected,
        Err(e) => CoverResult::Unreadable(e),
    }
}

/// Deletes the cached covers in `dir` that belong to none of `keep`.
pub fn prune_thumbs(dir: &Path, keep: &[String]) -> usize {
    let wanted: Vec<PathBuf> = keep.iter().map(|p| thumb_file(dir, p)).collect();
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let file = entry.path();
        let ours = file.extension().is_some_and(|e| e == "rgba" || e == "tmp");
        if ours && !wanted.contains(&file) && fs::remove_file(&file).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// A finished cover request.
pub struct ThumbMsg {
    pub path: String,
    pub result: CoverResult,
}

enum ThumbReq {
    Load(String),
    Forget(String),
    Prune(Vec<String>),
}

/// Loads covers off the UI thread: [`ThumbLoader::request`] queues a document, a worker reads
/// its cached cover or renders page 1 and caches it, and the UI thread is woken to
/// [`ThumbLoader::drain`] the result.
pub struct ThumbLoader {
    tx: Sender<ThumbReq>,
    rx: Receiver<ThumbMsg>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl ThumbLoader {
    const WORKERS: usize = 2;

    pub fn spawn(cache_dir: Option<PathBuf>) -> ThumbLoader {
        let (tx, jobs) = mpsc::channel::<ThumbReq>();
        let (done, rx) = mpsc::channel::<ThumbMsg>();
        let jobs = Arc::new(Mutex::new(jobs));
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        for i in 0..Self::WORKERS {
            let (jobs, done, waker, dir) = (jobs.clone(), done.clone(), waker.clone(), cache_dir.clone());
            // Same stack as the render workers: content interpretation can recurse deeply.
            let _ = std::thread::Builder::new().name(format!("pdf-cover-{i}")).stack_size(4 << 20).spawn(move || loop {
                let req = {
                    let Ok(queue) = jobs.lock() else { return };
                    queue.recv()
                };
                match req {
                    Ok(ThumbReq::Load(path)) => {
                        let result = load_cover(dir.as_deref(), &path);
                        if done.send(ThumbMsg { path, result }).is_err() {
                            return;
                        }
                        let wake = waker.lock().ok().and_then(|w| w.clone());
                        if let Some(wake) = wake {
                            wake();
                        }
                    }
                    Ok(ThumbReq::Forget(path)) => {
                        if let Some(dir) = &dir {
                            let _ = fs::remove_file(thumb_file(dir, &path));
                        }
                    }
                    Ok(ThumbReq::Prune(keep)) => {
                        if let Some(dir) = &dir {
                            prune_thumbs(dir, &keep);
                        }
                    }
                    Err(_) => return,
                }
            });
        }
        ThumbLoader { tx, rx, waker }
    }

    /// Sets the callback that wakes the UI thread when a cover is ready.
    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut w) = self.waker.lock() {
            *w = Some(waker);
        }
    }

    /// Queues the cover of `path`; the answer arrives through [`ThumbLoader::drain`].
    pub fn request(&self, path: &str) {
        let _ = self.tx.send(ThumbReq::Load(path.to_string()));
    }

    /// Drops the cached cover of a document that left the recent list.
    pub fn forget(&self, path: &str) {
        let _ = self.tx.send(ThumbReq::Forget(path.to_string()));
    }

    /// Deletes every cached cover that belongs to none of `keep`.
    pub fn prune(&self, keep: Vec<String>) {
        let _ = self.tx.send(ThumbReq::Prune(keep));
    }

    pub fn drain(&self) -> Vec<ThumbMsg> {
        self.rx.try_iter().collect()
    }
}

// ============================================================================
// Labels shown next to a recent document
// ============================================================================

/// Seconds to add to UTC to get local time, as the system is configured right now.
pub fn local_utc_offset() -> i64 {
    tz::offset_seconds()
}

#[cfg(windows)]
mod tz {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct TimeZoneInformation {
        Bias: i32,
        StandardName: [u16; 32],
        StandardDate: [u16; 8],
        StandardBias: i32,
        DaylightName: [u16; 32],
        DaylightDate: [u16; 8],
        DaylightBias: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }

    pub fn offset_seconds() -> i64 {
        // SAFETY: plain out-parameter call; the struct is fully written or left zeroed.
        unsafe {
            let mut info: TimeZoneInformation = std::mem::zeroed();
            let minutes = match GetTimeZoneInformation(&mut info) {
                1 => info.Bias + info.StandardBias,
                2 => info.Bias + info.DaylightBias,
                0 => info.Bias,
                _ => 0,
            };
            -(minutes as i64) * 60
        }
    }
}

#[cfg(not(windows))]
mod tz {
    pub fn offset_seconds() -> i64 {
        0
    }
}

/// `(year, month, day)` of a count of days since 1970-01-01 (proleptic Gregorian).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// When a document was opened, as shown on its card: `Adesso`, `5 min fa`, `Oggi`, `Ieri` or
/// `GG/MM/AAAA`. `utc_offset` is the local offset in seconds ([`local_utc_offset`]).
pub fn relative_time(then: u64, now: u64, utc_offset: i64) -> String {
    let elapsed = now.saturating_sub(then);
    if elapsed < 60 {
        return "Adesso".into();
    }
    if elapsed < 3600 {
        return format!("{} min fa", elapsed / 60);
    }
    let day = |t: u64| (t as i64 + utc_offset).div_euclid(86_400);
    match day(now) - day(then) {
        0 => "Oggi".into(),
        1 => "Ieri".into(),
        _ => {
            let (y, m, d) = civil_from_days(day(then));
            format!("{d:02}/{m:02}/{y:04}")
        }
    }
}

/// `X.X MB`, falling back to KB and bytes for small files and GB for huge ones.
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KB * KB * KB {
        format!("{:.1} GB", b / (KB * KB * KB))
    } else if b >= KB * KB / 10.0 {
        format!("{:.1} MB", b / (KB * KB))
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// `1 pagina` / `N pagine`.
pub fn pages_label(pages: usize) -> String {
    if pages == 1 {
        "1 pagina".into()
    } else {
        format!("{pages} pagine")
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh folder under the temp dir, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!("fast-pdf-test-{}-{}-{tag}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn doc(path: &str, opened: u64) -> RecentDoc {
        RecentDoc { path: path.into(), name: file_name(path), pages: 10, file_size: 1000, last_opened: opened, last_page: 0, pinned: false }
    }

    fn paths(s: &AppState) -> Vec<&str> {
        s.recent.iter().map(|r| r.path.as_str()).collect()
    }

    fn gradient(w: u32, h: u32) -> Cover {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 7) as u8, (y * 5) as u8, (x ^ y) as u8, 255]);
            }
        }
        Cover { width: w, height: h, rgba }
    }

    // ---- serialization ------------------------------------------------------------------

    #[test]
    fn state_round_trips_through_json() {
        let state = AppState {
            onboarding_done: true,
            onboarding_version: 3,
            theme: None,
            sidebar: None,
            recent: vec![
                RecentDoc { path: r"C:\Users\luca\Documenti\Contratto.pdf".into(), name: "Contratto.pdf".into(), pages: 12, file_size: 3_456_789, last_opened: 1_780_000_000, last_page: 7, pinned: true },
                RecentDoc { path: "/home/luca/manuale.pdf".into(), name: "manuale.pdf".into(), pages: 1, file_size: 0, last_opened: 1_770_000_000, last_page: 0, pinned: false },
            ],
        };
        let json = state.to_json();
        assert_eq!(AppState::from_json(&json).unwrap(), state);
        // A second pass is byte-identical: the writer relies on it to skip no-op saves.
        assert_eq!(AppState::from_json(&json).unwrap().to_json(), json);
    }

    #[test]
    fn empty_state_round_trips() {
        let state = AppState::default();
        assert_eq!(AppState::from_json(&state.to_json()).unwrap(), state);
    }

    #[test]
    fn special_characters_in_paths_survive() {
        let tricky = [
            r"C:\Users\luca\Desktop\preventivo.pdf",
            r"\\nas\condivisa\Offerte 2026\offerta finale.pdf",
            r#"C:\temp\"citato" & 'apici'.pdf"#,
            "D:\\Qualità\\Perché è così — città.pdf",
            "/tmp/日本語/ドキュメント.pdf",
            "/tmp/emoji 📄🚀/file.pdf",
            "C:\\a\tb\nc\rd\u{1}e\u{7f}f.pdf",
            "C:\\finisce con barra\\\\.pdf",
            "{\"path\": [1, 2]}.pdf",
        ];
        let mut state = AppState::default();
        for (i, p) in tricky.iter().enumerate() {
            state.record_open_at(p, i + 1, 100 + i as u64, 1000 + i as u64);
        }
        let json = state.to_json();
        let back = AppState::from_json(&json).unwrap();
        assert_eq!(back, state);
        for p in tricky {
            assert!(back.find(p).is_some(), "{p:?} is still there");
        }
        // Control characters never appear raw inside the file.
        assert!(!json.contains('\t') && !json.contains('\u{1}'));
        assert!(json.contains(r"C:\\Users\\luca\\Desktop\\preventivo.pdf"));
    }

    #[test]
    fn parser_reads_escapes_and_foreign_json() {
        let json = "\u{FEFF} {\n \"future_field\" : {\"a\": [1, -2.5e3, null, true]},\r\n\
            \"onboarding_done\":true, \"onboarding_version\": 2,\n\
            \"recent\": [\n\
              {\"path\": \"C:\\\\docs\\\\caf\\u00e9 \\ud83d\\ude00\\/x.pdf\", \"pages\": 4, \"file_size\": 18446744073709551615, \"last_opened\": 1.5e3, \"pinned\": true},\n\
              {\"name\": \"no path\"},\n\
              {\"path\": \"\"},\n\
              \"not an object\",\n\
              {\"path\": \"/b.pdf\", \"pages\": \"many\", \"last_page\": 99}\n\
            ]}";
        let s = AppState::from_json(json).unwrap();
        assert!(s.onboarding_done);
        assert_eq!(s.onboarding_version, 2);
        assert_eq!(s.recent.len(), 2);
        let a = &s.recent[0];
        assert_eq!(a.path, "C:\\docs\\café 😀/x.pdf");
        assert_eq!(a.name, "x.pdf");
        assert_eq!((a.pages, a.file_size, a.last_opened, a.pinned), (4, u64::MAX, 1500, true));
        assert_eq!((s.recent[1].path.as_str(), s.recent[1].pages), ("/b.pdf", 0));
    }

    #[test]
    fn lone_surrogates_do_not_break_the_file() {
        let s = AppState::from_json(r#"{"recent": [{"path": "a\ud83dz.pdf"}, {"path": "b\ude00.pdf"}, {"path": "c\ud83d\u0041.pdf"}]}"#).unwrap();
        let mut got: Vec<&str> = s.recent.iter().map(|r| r.path.as_str()).collect();
        got.sort();
        assert_eq!(got, vec!["a\u{FFFD}z.pdf", "b\u{FFFD}.pdf", "c\u{FFFD}A.pdf"]);
    }

    #[test]
    fn malformed_json_is_rejected() {
        for bad in [
            "",
            "   ",
            "[]",
            "42",
            "{",
            "{\"recent\": [}",
            "{\"a\": 1,}",
            "{\"a\" 1}",
            "{\"a\": \"unterminated}",
            "{\"a\": \"bad \\x escape\"}",
            "{\"a\": \"\\u12\"}",
            "{\"a\": tru}",
            "{\"a\": 1} trailing",
            "{\"a\": --1}",
        ] {
            assert!(AppState::from_json(bad).is_err(), "{bad:?} must not parse");
        }
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(AppState::from_json(&format!("{{\"a\": {deep}}}")).is_err(), "runaway nesting is refused, not recursed into");
    }

    #[test]
    fn loaded_lists_are_normalized() {
        let mut json = String::from("{\"recent\": [");
        for i in 0..40 {
            json.push_str(&format!("{{\"path\": \"/d/{i}.pdf\", \"last_opened\": {i}, \"pinned\": {}}},", i == 3));
        }
        json.push_str("{\"path\": \"/d/39.pdf\", \"last_opened\": 5}]}");
        let s = AppState::from_json(&json).unwrap();
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0].path, "/d/3.pdf", "the pinned one leads");
        assert_eq!(s.recent[1].path, "/d/39.pdf", "then the newest");
        assert_eq!(s.recent.iter().filter(|r| r.path == "/d/39.pdf").count(), 1, "duplicates collapse");
    }

    // ---- recent documents ---------------------------------------------------------------

    #[test]
    fn recents_are_ordered_by_recency() {
        let mut s = AppState::default();
        s.record_open_at("/a.pdf", 3, 10, 100);
        s.record_open_at("/b.pdf", 3, 10, 200);
        s.record_open_at("/c.pdf", 3, 10, 150);
        assert_eq!(paths(&s), vec!["/b.pdf", "/c.pdf", "/a.pdf"]);
        // Opened within the same second: the last one opened still leads.
        s.record_open_at("/d.pdf", 3, 10, 200);
        assert_eq!(paths(&s), vec!["/d.pdf", "/b.pdf", "/c.pdf", "/a.pdf"]);
    }

    #[test]
    fn reopening_deduplicates_and_keeps_pin_and_page() {
        let mut s = AppState::default();
        s.record_open_at("/a.pdf", 20, 10, 100);
        s.record_open_at("/b.pdf", 20, 10, 200);
        assert!(s.update_last_page("/a.pdf", 12));
        assert_eq!(s.toggle_pin("/a.pdf"), Some(true));
        s.record_open_at("/c.pdf", 20, 10, 300);
        s.record_open_at("/a.pdf", 8, 999, 400);
        assert_eq!(paths(&s), vec!["/a.pdf", "/c.pdf", "/b.pdf"]);
        let a = s.find("/a.pdf").unwrap();
        assert!(a.pinned);
        assert_eq!((a.pages, a.file_size, a.last_opened), (8, 999, 400), "metadata follows the file");
        assert_eq!(a.last_page, 7, "the reading position is clamped to the new page count");
        s.record_open_at("", 1, 1, 500);
        assert_eq!(s.recent.len(), 3, "an empty path is never recorded");
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_deduplicate_ignoring_case_and_separators() {
        let mut s = AppState::default();
        s.record_open_at(r"C:\Docs\Report.pdf", 2, 10, 100);
        s.record_open_at("c:/docs/REPORT.PDF", 2, 10, 200);
        assert_eq!(s.recent.len(), 1);
        assert_eq!(s.recent[0].path, "c:/docs/REPORT.PDF", "the spelling last used wins");
        assert_eq!(path_hash(r"C:\Docs\Report.pdf"), path_hash("c:/docs/report.pdf"));
    }

    #[test]
    fn pinned_documents_come_first() {
        let mut s = AppState::default();
        for (i, p) in ["/a.pdf", "/b.pdf", "/c.pdf", "/d.pdf"].iter().enumerate() {
            s.record_open_at(p, 1, 1, 100 + i as u64);
        }
        assert_eq!(s.toggle_pin("/a.pdf"), Some(true));
        assert_eq!(s.toggle_pin("/c.pdf"), Some(true));
        assert_eq!(paths(&s), vec!["/c.pdf", "/a.pdf", "/d.pdf", "/b.pdf"], "pinned by recency, then the rest by recency");
        s.record_open_at("/e.pdf", 1, 1, 500);
        assert_eq!(paths(&s)[..3], ["/c.pdf", "/a.pdf", "/e.pdf"], "a new document never jumps over the pinned ones");
        assert_eq!(s.toggle_pin("/c.pdf"), Some(false));
        assert_eq!(paths(&s), vec!["/a.pdf", "/e.pdf", "/d.pdf", "/c.pdf", "/b.pdf"]);
        assert_eq!(s.toggle_pin("/missing.pdf"), None);
    }

    #[test]
    fn the_list_is_capped_and_pins_survive_the_cap() {
        let mut s = AppState::default();
        s.record_open_at("/keep.pdf", 1, 1, 1);
        s.toggle_pin("/keep.pdf");
        for i in 0..(MAX_RECENT as u64 + 10) {
            s.record_open_at(&format!("/doc-{i}.pdf"), 1, 1, 100 + i);
        }
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0].path, "/keep.pdf", "the oldest document stays because it is pinned");
        assert_eq!(s.recent[1].path, format!("/doc-{}.pdf", MAX_RECENT + 9));
        assert!(s.find("/doc-0.pdf").is_none(), "the oldest unpinned ones fall off");
        assert!(s.recent.windows(2).skip(1).all(|w| w[0].last_opened >= w[1].last_opened));
    }

    #[test]
    fn last_page_remove_and_clear() {
        let mut s = AppState { recent: vec![doc("/a.pdf", 2), doc("/b.pdf", 1)], ..AppState::default() };
        assert!(s.update_last_page("/a.pdf", 4));
        assert!(!s.update_last_page("/a.pdf", 4), "same page: nothing to save");
        assert!(s.update_last_page("/a.pdf", 400));
        assert_eq!(s.find("/a.pdf").unwrap().last_page, 9, "clamped to the last page");
        assert!(!s.update_last_page("/zzz.pdf", 1));
        assert!(s.remove_recent("/a.pdf"));
        assert!(!s.remove_recent("/a.pdf"));
        assert_eq!(paths(&s), vec!["/b.pdf"]);
        s.clear_recent();
        assert!(s.recent.is_empty());
    }

    #[test]
    fn names_and_folders_come_from_either_separator() {
        assert_eq!(file_name(r"C:\Users\luca\Doc finale.pdf"), "Doc finale.pdf");
        assert_eq!(file_name("/home/luca/a.pdf"), "a.pdf");
        assert_eq!(file_name("solo.pdf"), "solo.pdf");
        assert_eq!(file_name(r"C:\cartella\"), "cartella");
        assert_eq!(parent_folder(r"C:\Users\luca\Doc finale.pdf"), r"C:\Users\luca");
        assert_eq!(parent_folder("/home/luca/a.pdf"), "/home/luca");
        assert_eq!(parent_folder("solo.pdf"), "");
    }

    // ---- persistence --------------------------------------------------------------------

    #[test]
    fn onboarding_flag_persists_across_sessions() {
        let tmp = TempDir::new("onboarding");
        {
            let mut store = Store::open(tmp.path().to_path_buf());
            assert!(store.state().needs_onboarding(), "a first run starts with the tour");
            assert!(!tmp.path().join(STATE_FILE).exists(), "opening alone writes nothing");
            store.complete_onboarding();
            assert!(!store.state().needs_onboarding());
        } // dropping the store flushes the writer
        let store = Store::open(tmp.path().to_path_buf());
        assert!(store.state().onboarding_done);
        assert_eq!(store.state().onboarding_version, ONBOARDING_VERSION);
        assert!(!store.state().needs_onboarding());
    }

    #[test]
    fn an_outdated_tour_is_shown_again() {
        let mut s = AppState { onboarding_done: true, onboarding_version: ONBOARDING_VERSION - 1, ..AppState::default() };
        assert!(s.needs_onboarding());
        s.complete_onboarding();
        assert!(!s.needs_onboarding());
        assert!(!AppState::from_json(&s.to_json()).unwrap().needs_onboarding());
    }

    #[test]
    fn store_persists_recents_and_coalesces_writes() {
        let tmp = TempDir::new("store");
        let dir = tmp.path().join("nested").join("fast-pdf");
        let mut store = Store::open(dir.clone());
        for i in 0..50u64 {
            store.update(|s| s.record_open_at(&format!(r"C:\docs\file {i}.pdf"), 3, 2048, 1000 + i));
        }
        store.toggle_pin(r"C:\docs\file 30.pdf");
        store.update_last_page(r"C:\docs\file 30.pdf", 2);
        store.remove_recent(r"C:\docs\file 49.pdf");
        store.flush();
        let on_disk = AppState::load(&dir.join(STATE_FILE));
        assert_eq!(&on_disk, store.state());
        assert_eq!(on_disk.recent.len(), MAX_RECENT - 1, "capped at 24, then one removed");
        assert_eq!(on_disk.recent[0].path, r"C:\docs\file 30.pdf");
        assert_eq!(on_disk.recent[0].last_page, 2);
        assert_eq!(on_disk.recent[1].path, r"C:\docs\file 48.pdf");
        // The store keeps working after a flush, and leaves no temp files behind.
        store.clear_recent();
        store.flush();
        assert!(AppState::load(&dir.join(STATE_FILE)).recent.is_empty());
        let leftovers: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(leftovers, vec![STATE_FILE.to_string()]);
    }

    #[test]
    fn a_corrupt_state_file_falls_back_to_defaults_and_is_replaced() {
        let tmp = TempDir::new("corrupt");
        let file = tmp.path().join(STATE_FILE);
        for garbage in [&b"{\"onboarding_done\": tru"[..], &[0xFF, 0xFE, 0x00, 0x80][..], &b""[..]] {
            fs::write(&file, garbage).unwrap();
            assert_eq!(AppState::load(&file), AppState::default());
        }
        let mut store = Store::open(tmp.path().to_path_buf());
        assert!(store.state().needs_onboarding());
        store.complete_onboarding();
        store.flush();
        assert!(AppState::load(&file).onboarding_done, "the next save repairs the file");
        assert_eq!(AppState::load(&tmp.path().join("does-not-exist.json")), AppState::default());
    }

    #[test]
    fn an_ephemeral_store_never_touches_the_disk() {
        let mut store = Store::ephemeral();
        store.record_open("/a.pdf", 3, 10);
        store.complete_onboarding();
        store.flush();
        assert_eq!(store.state().recent.len(), 1);
        assert!(store.thumbs_dir().is_none());
        assert!(store.writer.is_none() && store.thread.is_none());
    }

    #[test]
    fn atomic_write_replaces_existing_content() {
        let tmp = TempDir::new("atomic");
        let file = tmp.path().join("sub").join("data.bin");
        write_atomic(&file, b"first version, the longer one").unwrap();
        write_atomic(&file, b"second").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"second");
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "no temp file is left behind");
    }

    // ---- cover cache --------------------------------------------------------------------

    #[test]
    fn thumbnails_round_trip_through_the_disk_cache() {
        let tmp = TempDir::new("thumbs");
        let file = thumb_file(tmp.path(), r"C:\docs\Catalogo 2026.pdf");
        let cover = gradient(37, 52);
        let stamp = FileStamp { size: 9_876_543_210, mtime: 1_780_000_123 };
        write_thumb(&file, &cover, stamp).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), (THUMB_HEADER + 37 * 52 * 4) as u64);
        let (back, back_stamp) = read_thumb(&file).expect("a freshly written cover reads back");
        assert_eq!(back, cover);
        assert_eq!(back_stamp, stamp);
        let odd = Cover { width: 2, height: 2, rgba: vec![0; 15] };
        assert!(write_thumb(&tmp.path().join("odd.rgba"), &odd, stamp).is_err(), "pixels must match the size");
    }

    #[test]
    fn thumbnail_names_are_stable_hashes_of_the_path() {
        // FNV-1a test vectors: the cache must stay valid across builds and Rust versions.
        assert_eq!(path_hash("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(path_hash(""), 0xcbf2_9ce4_8422_2325);
        let dir = Path::new("cache");
        let a = thumb_file(dir, "/docs/a.pdf");
        assert_ne!(a, thumb_file(dir, "/docs/b.pdf"));
        assert_eq!(a, thumb_file(dir, "/docs/a.pdf"));
        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.len() == 21 && name.ends_with(".rgba") && name[..16].chars().all(|c| c.is_ascii_hexdigit()), "{name}");
    }

    #[test]
    fn corrupt_thumbnails_are_ignored() {
        let tmp = TempDir::new("thumbs-corrupt");
        let file = tmp.path().join("x.rgba");
        assert!(read_thumb(&file).is_none(), "missing file");
        let cover = gradient(8, 6);
        write_thumb(&file, &cover, FileStamp::default()).unwrap();
        let good = fs::read(&file).unwrap();
        let check = |bytes: &[u8], why: &str| {
            fs::write(&file, bytes).unwrap();
            assert!(read_thumb(&file).is_none(), "{why}");
        };
        check(&[], "empty file");
        check(&good[..10], "truncated header");
        check(&good[..good.len() - 1], "truncated pixels");
        check(&[&good[..], &[0u8][..]].concat(), "trailing bytes");
        let mut bad = good.clone();
        bad[0] ^= 0xFF;
        check(&bad, "wrong magic");
        let mut bad = good.clone();
        bad[8..12].copy_from_slice(&0u32.to_le_bytes());
        check(&bad, "zero width");
        let mut bad = good.clone();
        bad[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        check(&bad, "absurd height (must not allocate or overflow)");
        let mut bad = good.clone();
        bad[8..12].copy_from_slice(&9u32.to_le_bytes());
        check(&bad, "size that disagrees with the payload");
        check(b"definitely not a thumbnail, just some text long enough", "foreign content");
        fs::write(&file, &good).unwrap();
        assert_eq!(read_thumb(&file).unwrap().0, cover, "and the intact file still loads");
    }

    #[test]
    fn missing_and_unreadable_documents_get_placeholders() {
        let tmp = TempDir::new("covers");
        let cache = tmp.path().join("thumbs");
        let gone = tmp.path().join("gone.pdf").to_string_lossy().to_string();
        assert_eq!(load_cover(Some(&cache), &gone), CoverResult::Missing(None));
        assert_eq!(load_cover(None, &gone), CoverResult::Missing(None));
        // A document that disappeared keeps the cover rendered while it was still there.
        let cover = gradient(5, 7);
        write_thumb(&thumb_file(&cache, &gone), &cover, FileStamp::default()).unwrap();
        assert_eq!(load_cover(Some(&cache), &gone), CoverResult::Missing(Some(cover)));
        // Not a PDF at all: an error, not a panic, and nothing is cached for it.
        let junk = tmp.path().join("junk.pdf");
        fs::write(&junk, b"this is not a pdf").unwrap();
        let junk = junk.to_string_lossy().to_string();
        assert!(matches!(load_cover(Some(&cache), &junk), CoverResult::Unreadable(_)));
        assert!(!thumb_file(&cache, &junk).exists());
        // A folder is not a document either.
        assert_eq!(load_cover(None, &tmp.path().to_string_lossy()), CoverResult::Missing(None));
        assert!(is_protected_error("encrypted PDF files are not supported"));
        assert!(is_protected_error("Password errata"));
        assert!(!is_protected_error("xref table not found"));
    }

    #[test]
    fn pruning_keeps_only_the_covers_still_in_use() {
        let tmp = TempDir::new("prune");
        let cover = gradient(2, 2);
        for p in ["/a.pdf", "/b.pdf", "/c.pdf"] {
            write_thumb(&thumb_file(tmp.path(), p), &cover, FileStamp::default()).unwrap();
        }
        fs::write(tmp.path().join("notes.txt"), b"not ours").unwrap();
        assert_eq!(prune_thumbs(tmp.path(), &["/b.pdf".to_string()]), 2);
        assert!(thumb_file(tmp.path(), "/b.pdf").exists());
        assert!(!thumb_file(tmp.path(), "/a.pdf").exists() && !thumb_file(tmp.path(), "/c.pdf").exists());
        assert!(tmp.path().join("notes.txt").exists(), "foreign files are left alone");
        assert_eq!(prune_thumbs(&tmp.path().join("nope"), &[]), 0);
    }

    /// Polls `done` until it holds or a generous deadline passes.
    fn eventually(mut done: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        done()
    }

    #[test]
    fn the_loader_answers_off_thread_and_wakes_the_ui() {
        let tmp = TempDir::new("loader");
        let cache = tmp.path().join("thumbs");
        let loader = ThumbLoader::spawn(Some(cache.clone()));
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        loader.set_waker(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        let gone = tmp.path().join("gone.pdf").to_string_lossy().to_string();
        let junk = tmp.path().join("junk.pdf");
        fs::write(&junk, b"%PDF-1.7 but then nothing useful").unwrap();
        let junk = junk.to_string_lossy().to_string();
        assert!(loader.drain().is_empty(), "nothing arrives unasked");
        loader.request(&gone);
        loader.request(&junk);
        let mut got = Vec::new();
        assert!(eventually(|| {
            got.extend(loader.drain());
            got.len() == 2
        }));
        assert!(got.iter().any(|m| m.path == gone && m.result == CoverResult::Missing(None)));
        assert!(got.iter().any(|m| m.path == junk && matches!(m.result, CoverResult::Unreadable(_))));
        assert!(eventually(|| wakes.load(Ordering::SeqCst) == 2), "one wake per finished cover");
        // Forgetting a document deletes its cached cover; pruning sweeps the rest.
        let stale = thumb_file(&cache, &gone);
        let orphan = thumb_file(&cache, "/orphan.pdf");
        write_thumb(&stale, &gradient(2, 2), FileStamp::default()).unwrap();
        write_thumb(&orphan, &gradient(2, 2), FileStamp::default()).unwrap();
        loader.forget(&gone);
        assert!(eventually(|| !stale.exists()));
        assert!(orphan.exists());
        loader.prune(vec![junk.clone()]);
        assert!(eventually(|| !orphan.exists()));
    }

    #[test]
    fn benchmark_covers_render_and_reload_from_the_cache() {
        let Some(pdf) = crate::cli::bench_paths().into_iter().next() else {
            eprintln!("benchmark PDFs not found: skipping");
            return;
        };
        let tmp = TempDir::new("bench-cover");
        let CoverResult::Ready(cover) = load_cover(Some(tmp.path()), &pdf) else { panic!("the cover of {pdf} renders") };
        assert!(cover.width <= THUMB_WIDTH && cover.height <= THUMB_MAX_HEIGHT);
        assert!(cover.width == THUMB_WIDTH || cover.height == THUMB_MAX_HEIGHT, "{}x{}", cover.width, cover.height);
        assert_eq!(cover.rgba.len(), (cover.width * cover.height * 4) as usize);
        assert!(cover.rgba.chunks_exact(4).any(|p| p[0] < 200 || p[1] < 200 || p[2] < 200), "the cover is not blank");
        let cached = thumb_file(tmp.path(), &pdf);
        let (on_disk, stamp) = read_thumb(&cached).expect("the cover was cached");
        assert_eq!(on_disk, cover);
        assert_eq!(Some(stamp), FileStamp::of(&pdf));
        // The second load must come from the file: prove it by planting different pixels.
        let planted = gradient(cover.width, cover.height);
        write_thumb(&cached, &planted, stamp).unwrap();
        assert_eq!(load_cover(Some(tmp.path()), &pdf), CoverResult::Ready(planted.clone()));
        // ... while a stale stamp (the PDF changed since) renders it again.
        write_thumb(&cached, &planted, FileStamp { size: stamp.size + 1, mtime: stamp.mtime }).unwrap();
        assert_eq!(load_cover(Some(tmp.path()), &pdf), CoverResult::Ready(cover));
    }

    // ---- labels -------------------------------------------------------------------------

    #[test]
    fn relative_time_labels() {
        // 2026-12-04 15:30:00 UTC.
        let now = 1_796_398_200u64;
        assert_eq!(civil_from_days((now / 86_400) as i64), (2026, 12, 4));
        assert_eq!(relative_time(now, now, 0), "Adesso");
        assert_eq!(relative_time(now - 59, now, 0), "Adesso");
        assert_eq!(relative_time(now + 500, now, 0), "Adesso", "a clock that went backwards is not a crash");
        assert_eq!(relative_time(now - 60, now, 0), "1 min fa");
        assert_eq!(relative_time(now - 5 * 60 - 20, now, 0), "5 min fa");
        assert_eq!(relative_time(now - 3599, now, 0), "59 min fa");
        assert_eq!(relative_time(now - 3600, now, 0), "Oggi");
        assert_eq!(relative_time(now - 15 * 3600, now, 0), "Oggi");
        assert_eq!(relative_time(now - 16 * 3600, now, 0), "Ieri", "23:30 of the day before");
        assert_eq!(relative_time(now - 39 * 3600, now, 0), "Ieri");
        assert_eq!(relative_time(now - 40 * 3600, now, 0), "02/12/2026");
        assert_eq!(relative_time(0, now, 0), "01/01/1970");
        // The day boundary follows local time: 23:30 UTC is already tomorrow at UTC+1.
        let late = now - 16 * 3600;
        assert_eq!(relative_time(late, now, 3600), "Oggi");
        assert_eq!(relative_time(now - 15 * 3600 - 1800, now, -3600 * 2), "Ieri");
        // Leap day and year ends.
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(19_722), (2023, 12, 31));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn size_and_page_labels() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(900), "900 B");
        assert_eq!(format_size(2048), "2 KB");
        assert_eq!(format_size(100 * 1024), "100 KB");
        assert_eq!(format_size(150 * 1024), "0.1 MB");
        assert_eq!(format_size(1_572_864), "1.5 MB");
        assert_eq!(format_size(87 * 1024 * 1024 + 300_000), "87.3 MB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GB");
        assert_eq!(pages_label(1), "1 pagina");
        assert_eq!(pages_label(0), "0 pagine");
        assert_eq!(pages_label(65), "65 pagine");
    }

    #[test]
    fn the_utc_offset_is_plausible() {
        let off = local_utc_offset();
        assert!((-14 * 3600..=14 * 3600).contains(&off), "{off}");
        assert_eq!(off % 60, 0);
    }

    #[test]
    fn relative_paths_resolve_to_absolute_for_recents() {
        let resolved = resolve_stored_path("Cargo.toml");
        assert!(Path::new(&resolved).is_absolute(), "expected absolute path, got {resolved}");
        assert!(!resolved.starts_with(r"\\?\"), "verbatim prefix stripped: {resolved}");
        assert!(resolved.ends_with("Cargo.toml"), "{resolved}");
        // Synthetic absolute paths pass through without touching disk.
        let abs = if cfg!(windows) { r"C:\nonexistent\doc.pdf" } else { "/nonexistent/doc.pdf" };
        assert_eq!(resolve_stored_path(abs), abs);
    }
}
