//! Background rendering engine: a `std::thread` worker pool with a priority queue, stale-job
//! cancellation, in-flight de-duplication and a bounded LRU of page display lists.
//!
//! The UI thread never parses, decodes or rasterizes: it only describes what it wants
//! (`set_wanted_multi`) and drains finished results (`drain`).
//!
//! Several documents can be served at once: a job is identified by the generation of its
//! document plus its `JobKey`, so the tabs and the two panes of a split view never cancel
//! or shadow each other's work.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use crate::pdf::content::DisplayList;
use crate::pdf::document::OpenError;
use crate::pdf::geom::IRect;
use crate::pdf::render;
use crate::pdf::text::PageText;
use crate::pdf::Pdf;

/// Tile edge in device pixels.
pub const TILE: u32 = 512;
/// Budget of the display-list cache.
const DL_BUDGET: usize = 96 << 20;
const DL_MAX: usize = 48;
/// Budget of the positioned page-text cache (used for selection & copy).
const TEXT_BUDGET: usize = 16 << 20;
const TEXT_MAX: usize = 64;
/// Helper threads a single job may use to decode the images it needs in parallel.
const DECODE_THREADS: usize = 8;

pub type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JobKey {
    /// Low-resolution whole-page render (thumbnail and placeholder).
    Preview { page: u32 },
    /// One tile of a page at `scale` (device pixels per point, in 1/1000).
    Tile { page: u32, scale: u32, tx: u32, ty: u32 },
    /// Lightweight positioned text extraction for selection/copy on `page`.
    Text { page: u32 },
}

/// Identity of a job across documents: the document generation and the job inside it.
pub type JobId = (u64, JobKey);

struct DlEntry {
    slot: Arc<OnceLock<Arc<DisplayList>>>,
    used: u64,
    bytes: usize,
}

#[derive(Default)]
struct DlCache {
    map: HashMap<usize, DlEntry>,
    tick: u64,
    bytes: usize,
}

struct TextEntry {
    slot: Arc<OnceLock<Arc<PageText>>>,
    used: u64,
    bytes: usize,
}

#[derive(Default)]
struct TextCache {
    map: HashMap<usize, TextEntry>,
    tick: u64,
    bytes: usize,
}

/// An open document with its per-page display-list and text-layout caches.
pub struct DocState {
    pub pdf: Pdf,
    pub path: String,
    pub name: String,
    pub generation: u64,
    /// Page sizes in points.
    pub sizes: Vec<(f32, f32)>,
    pub open_ms: f64,
    dls: Mutex<DlCache>,
    texts: Mutex<TextCache>,
}

impl DocState {
    /// Opens an unencrypted document (or one whose user password is empty).
    #[allow(dead_code)] // password-less entry point kept for the tests and existing callers
    pub fn open(path: &str, generation: u64) -> Result<DocState, String> {
        DocState::open_with_password(path, None, generation).map_err(|e| e.to_string())
    }

    /// Opens a document, decrypting it with `password` when it is encrypted. A missing or
    /// wrong password is reported as `OpenError::PasswordRequired` / `OpenError::WrongPassword`.
    pub fn open_with_password(path: &str, password: Option<&str>, generation: u64) -> Result<DocState, OpenError> {
        let t = Instant::now();
        let pdf = Pdf::open_with_password(path, password)?;
        if pdf.page_count() == 0 {
            return Err(OpenError::Other(format!("{path}: nessuna pagina")));
        }
        let sizes = (0..pdf.page_count()).map(|i| pdf.page_size(i)).collect();
        let name = std::path::Path::new(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string());
        Ok(DocState {
            pdf,
            path: path.to_string(),
            name,
            generation,
            sizes,
            open_ms: t.elapsed().as_secs_f64() * 1000.0,
            dls: Mutex::new(DlCache::default()),
            texts: Mutex::new(TextCache::default()),
        })
    }

    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// Returns the display list of `page`, interpreting it at most once even under concurrent
    /// requests. The second value is the interpretation time when this call did the work.
    pub fn display_list(&self, page: usize) -> (Arc<DisplayList>, Option<f64>) {
        let slot = {
            let mut g = self.dls.lock().unwrap();
            g.tick += 1;
            let tick = g.tick;
            let e = g.map.entry(page).or_insert_with(|| DlEntry { slot: Arc::new(OnceLock::new()), used: tick, bytes: 0 });
            e.used = tick;
            e.slot.clone()
        };
        if let Some(d) = slot.get() {
            return (d.clone(), None);
        }
        let mut spent = None;
        let dl = slot
            .get_or_init(|| {
                let t = Instant::now();
                let d = Arc::new(self.pdf.display_list(page, false));
                spent = Some(t.elapsed().as_secs_f64() * 1000.0);
                d
            })
            .clone();
        if spent.is_some() {
            let mut g = self.dls.lock().unwrap();
            let bytes = dl.bytes().max(1);
            let mut added = false;
            if let Some(e) = g.map.get_mut(&page) {
                if e.bytes == 0 {
                    e.bytes = bytes;
                    added = true;
                }
            }
            if added {
                g.bytes += bytes;
            }
            while g.bytes > DL_BUDGET || g.map.len() > DL_MAX {
                let victim = g.map.iter().filter(|(k, e)| **k != page && e.bytes > 0).min_by_key(|(_, e)| e.used).map(|(k, _)| *k);
                match victim {
                    Some(k) => {
                        if let Some(e) = g.map.remove(&k) {
                            g.bytes -= e.bytes;
                        }
                    }
                    None => break,
                }
            }
        }
        (dl, spent)
    }

    /// Returns the positioned text layout of `page`, extracting it at most once even under
    /// concurrent requests. Any panic in the content interpreter is caught and cached as an
    /// empty `PageText` so malformed PDFs never crash the UI or retry endlessly.
    pub fn page_text(&self, page: usize) -> Arc<PageText> {
        let slot = {
            let mut g = self.texts.lock().unwrap();
            g.tick += 1;
            let tick = g.tick;
            let e = g.map.entry(page).or_insert_with(|| TextEntry {
                slot: Arc::new(OnceLock::new()),
                used: tick,
                bytes: 0,
            });
            e.used = tick;
            e.slot.clone()
        };
        if let Some(t) = slot.get() {
            return t.clone();
        }
        let mut computed = false;
        let pt = slot
            .get_or_init(|| {
                computed = true;
                let extracted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.pdf.page_text(page)
                }))
                .unwrap_or_default();
                Arc::new(extracted)
            })
            .clone();
        if computed {
            let mut g = self.texts.lock().unwrap();
            let bytes = pt.bytes().max(1);
            let mut added = false;
            if let Some(e) = g.map.get_mut(&page) {
                if e.bytes == 0 {
                    e.bytes = bytes;
                    added = true;
                }
            }
            if added {
                g.bytes += bytes;
            }
            while g.bytes > TEXT_BUDGET || g.map.len() > TEXT_MAX {
                let victim = g
                    .map
                    .iter()
                    .filter(|(k, e)| **k != page && e.bytes > 0)
                    .min_by_key(|(_, e)| e.used)
                    .map(|(k, _)| *k);
                match victim {
                    Some(k) => {
                        if let Some(e) = g.map.remove(&k) {
                            g.bytes -= e.bytes;
                        }
                    }
                    None => break,
                }
            }
        }
        pt
    }

    /// Non-blocking cache lookup for `page`'s text layout (returns `None` if not extracted yet).
    pub fn cached_page_text(&self, page: usize) -> Option<Arc<PageText>> {
        let mut g = self.texts.lock().unwrap();
        g.tick += 1;
        let tick = g.tick;
        let e = g.map.get_mut(&page)?;
        e.used = tick;
        e.slot.get().cloned()
    }

    /// Bytes held by the caches of this document (display lists, page text, and decoded images).
    pub fn cache_bytes(&self) -> usize {
        self.dls.lock().unwrap().bytes
            + self.texts.lock().unwrap().bytes
            + self.pdf.image_cache.bytes()
    }

    /// Drops the cached display lists, page text, and decoded images. They are rebuilt on demand,
    /// so this only costs time: used on documents that are open in a tab nobody is looking at.
    pub fn trim_caches(&self) {
        {
            let mut g = self.dls.lock().unwrap();
            g.map.retain(|_, e| e.bytes == 0);
            g.bytes = 0;
        }
        {
            let mut g = self.texts.lock().unwrap();
            g.map.retain(|_, e| e.bytes == 0);
            g.bytes = 0;
        }
        self.pdf.image_cache.clear();
    }

    /// Scale (px/pt) of the preview render of `page`: roughly constant pixel area.
    pub fn preview_scale(&self, page: usize) -> f32 {
        let (w, h) = self.sizes.get(page).copied().unwrap_or((595.0, 842.0));
        (130_000.0 / (w * h).max(1.0)).sqrt().min(1.0)
    }

    /// Size in device pixels of `page` at `scale` px/pt.
    pub fn page_px(&self, page: usize, scale: f32) -> (i32, i32) {
        let (w, h) = self.sizes.get(page).copied().unwrap_or((595.0, 842.0));
        (((w * scale).round() as i32).max(1), ((h * scale).round() as i32).max(1))
    }
}

pub enum Msg {
    /// Result of `Engine::open` / `Engine::open_with_password`. An encrypted document that
    /// needs a (different) password fails with `OpenError::PasswordRequired` / `WrongPassword`.
    Opened { generation: u64, result: Result<Arc<DocState>, OpenError> },
    Tile { generation: u64, key: JobKey, w: u32, h: u32, data: Vec<u8>, ms: f64, dl_ms: Option<f64> },
    Preview { generation: u64, page: u32, w: u32, h: u32, data: Vec<u8> },
    #[allow(dead_code)]
    Text { generation: u64, page: u32 },
}

struct Job {
    key: JobKey,
    prio: u32,
    doc: Arc<DocState>,
}

#[derive(Default)]
struct Sched {
    /// Sorted by descending priority value: the most urgent job is at the end.
    queue: Vec<Job>,
    running: HashMap<JobId, Arc<AtomicBool>>,
}

struct Shared {
    sched: Mutex<Sched>,
    cv: Condvar,
    out: Mutex<Vec<Msg>>,
    waker: Mutex<Option<Waker>>,
    shutdown: AtomicBool,
    pub done: AtomicU64,
    pub cancelled: AtomicU64,
    busy: AtomicUsize,
}

pub struct Engine {
    shared: Arc<Shared>,
    pub threads: usize,
}

/// Executes one job. Returns `None` when it was cancelled.
fn execute(doc: &DocState, key: JobKey, cancel: Option<&AtomicBool>) -> Option<Msg> {
    match key {
        JobKey::Preview { page } => {
            let (dl, _) = doc.display_list(page as usize);
            let s = doc.preview_scale(page as usize);
            let (w, h) = doc.page_px(page as usize, s);
            let area = IRect::new(0, 0, w, h);
            render::predecode(&doc.pdf, &dl, s, area, DECODE_THREADS, cancel);
            let data = render::render(&doc.pdf, &dl, s, area, cancel)?;
            Some(Msg::Preview { generation: doc.generation, page, w: w as u32, h: h as u32, data })
        }
        JobKey::Tile { page, scale, tx, ty } => {
            let (dl, dl_ms) = doc.display_list(page as usize);
            if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                return None;
            }
            let s = scale as f32 / 1000.0;
            let (pw, ph) = doc.page_px(page as usize, s);
            let t = TILE as i32;
            let area = IRect::new(tx as i32 * t, ty as i32 * t, ((tx as i32 + 1) * t).min(pw), ((ty as i32 + 1) * t).min(ph));
            if area.is_empty() {
                return None;
            }
            let t0 = Instant::now();
            render::predecode(&doc.pdf, &dl, s, area, DECODE_THREADS, cancel);
            let data = render::render(&doc.pdf, &dl, s, area, cancel)?;
            Some(Msg::Tile { generation: doc.generation, key, w: area.width() as u32, h: area.height() as u32, data, ms: t0.elapsed().as_secs_f64() * 1000.0, dl_ms })
        }
        JobKey::Text { page } => {
            if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                return None;
            }
            let _ = doc.page_text(page as usize);
            Some(Msg::Text { generation: doc.generation, page })
        }
    }
}

impl Engine {
    pub fn new(threads: usize) -> Engine {
        let shared = Arc::new(Shared {
            sched: Mutex::new(Sched::default()),
            cv: Condvar::new(),
            out: Mutex::new(Vec::new()),
            waker: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            done: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            busy: AtomicUsize::new(0),
        });
        for i in 0..threads {
            let sh = shared.clone();
            let _ = std::thread::Builder::new().name(format!("pdf-worker-{i}")).stack_size(4 << 20).spawn(move || worker(sh));
        }
        Engine { shared, threads }
    }

    /// Default worker count: leave one core to the UI thread.
    pub fn default_threads() -> usize {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).saturating_sub(1).clamp(1, 32)
    }

    pub fn set_waker(&self, w: Waker) {
        *self.shared.waker.lock().unwrap() = Some(w);
    }

    /// Opens a document off the UI thread; the result arrives as `Msg::Opened`.
    #[allow(dead_code)] // password-less entry point kept for the tests and existing callers
    pub fn open(&self, path: String, generation: u64) {
        self.open_with_password(path, None, generation);
    }

    /// Opens a possibly encrypted document off the UI thread with `password` (user or owner);
    /// the result arrives as `Msg::Opened`.
    pub fn open_with_password(&self, path: String, password: Option<String>, generation: u64) {
        let sh = self.shared.clone();
        let _ = std::thread::Builder::new().name("pdf-open".into()).spawn(move || {
            let result = DocState::open_with_password(&path, password.as_deref(), generation).map(Arc::new);
            sh.out.lock().unwrap().push(Msg::Opened { generation, result });
            sh.wake();
        });
    }

    /// Replaces the set of wanted jobs with those of a single document: `set_wanted_multi` for
    /// the common one-document case. The viewer always goes through `set_wanted_multi` (it may
    /// be showing two documents), so this is a convenience for tools and tests.
    #[allow(dead_code)]
    pub fn set_wanted(&self, doc: &Arc<DocState>, wanted: &[(JobKey, u32)]) {
        let wanted: Vec<(Arc<DocState>, JobKey, u32)> = wanted.iter().map(|(k, prio)| (doc.clone(), *k, *prio)).collect();
        self.set_wanted_multi(&wanted);
    }

    /// Replaces the set of wanted jobs, which may span any number of documents; the lower the
    /// priority value, the sooner a job runs. Queued jobs that are no longer wanted are dropped
    /// and running ones are cancelled; wanted jobs already running stay untouched. A job listed
    /// twice runs once, at its most urgent priority.
    pub fn set_wanted_multi(&self, wanted: &[(Arc<DocState>, JobKey, u32)]) {
        let mut best: HashMap<JobId, usize> = HashMap::with_capacity(wanted.len());
        for (i, (doc, key, prio)) in wanted.iter().enumerate() {
            let slot = best.entry((doc.generation, *key)).or_insert(i);
            if *prio < wanted[*slot].2 {
                *slot = i;
            }
        }
        let mut g = self.shared.sched.lock().unwrap();
        let mut dropped = 0u64;
        for (id, flag) in g.running.iter() {
            if !best.contains_key(id) && !flag.swap(true, Ordering::Relaxed) {
                dropped += 1;
            }
        }
        dropped += g.queue.iter().filter(|j| !best.contains_key(&(j.doc.generation, j.key))).count() as u64;
        let mut queue: Vec<Job> = Vec::with_capacity(best.len());
        for (i, (doc, key, prio)) in wanted.iter().enumerate() {
            let id = (doc.generation, *key);
            if best.get(&id) != Some(&i) {
                continue;
            }
            let active = matches!(g.running.get(&id), Some(flag) if !flag.load(Ordering::Relaxed));
            if !active {
                queue.push(Job { key: *key, prio: *prio, doc: doc.clone() });
            }
        }
        queue.sort_by(|a, b| b.prio.cmp(&a.prio));
        g.queue = queue;
        drop(g);
        if dropped > 0 {
            self.shared.cancelled.fetch_add(dropped, Ordering::Relaxed);
        }
        self.shared.cv.notify_all();
    }

    /// Drops every queued job and cancels the running ones.
    pub fn clear(&self) {
        let mut g = self.shared.sched.lock().unwrap();
        g.queue.clear();
        for flag in g.running.values() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn drain(&self) -> Vec<Msg> {
        std::mem::take(&mut *self.shared.out.lock().unwrap())
    }

    /// (queued, running)
    pub fn load(&self) -> (usize, usize) {
        let g = self.shared.sched.lock().unwrap();
        (g.queue.len(), self.shared.busy.load(Ordering::Relaxed))
    }

    pub fn cancelled(&self) -> u64 {
        self.shared.cancelled.load(Ordering::Relaxed)
    }

    /// Runs a job on the calling thread (headless / deterministic rendering).
    #[cfg(test)]
    pub fn run_inline(doc: &DocState, key: JobKey) -> Option<Msg> {
        execute(doc, key, None)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        self.clear();
        self.shared.cv.notify_all();
    }
}

impl Shared {
    fn wake(&self) {
        let w = self.waker.lock().unwrap().clone();
        if let Some(w) = w {
            w();
        }
    }
}

fn worker(sh: Arc<Shared>) {
    loop {
        let (job, flag) = {
            let mut g = sh.sched.lock().unwrap();
            loop {
                if sh.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(job) = g.queue.pop() {
                    let flag = Arc::new(AtomicBool::new(false));
                    g.running.insert((job.doc.generation, job.key), flag.clone());
                    break (job, flag);
                }
                g = sh.cv.wait(g).unwrap();
            }
        };
        sh.busy.fetch_add(1, Ordering::Relaxed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(&job.doc, job.key, Some(&flag)))).unwrap_or(None);
        sh.busy.fetch_sub(1, Ordering::Relaxed);
        {
            let mut g = sh.sched.lock().unwrap();
            let id = (job.doc.generation, job.key);
            if matches!(g.running.get(&id), Some(f) if Arc::ptr_eq(f, &flag)) {
                g.running.remove(&id);
            }
        }
        match result {
            Some(msg) if !flag.load(Ordering::Relaxed) => {
                sh.done.fetch_add(1, Ordering::Relaxed);
                sh.out.lock().unwrap().push(msg);
                sh.wake();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn job_keys_hash_and_compare() {
        let a = JobKey::Tile { page: 1, scale: 1500, tx: 0, ty: 2 };
        let b = JobKey::Tile { page: 1, scale: 1500, tx: 0, ty: 2 };
        let c = JobKey::Preview { page: 1 };
        let mut set = HashSet::new();
        set.insert(a);
        assert!(set.contains(&b));
        assert!(!set.contains(&c));
    }
}
