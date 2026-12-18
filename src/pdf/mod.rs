//! From-scratch PDF engine (std only): parsing, decompression, fonts, colour, images,
//! content interpretation and rasterization.

pub mod ccitt;
pub mod color;
pub mod content;
pub mod crypto;
pub mod document;
pub mod filters;
pub mod font;
pub mod function;
pub mod geom;
pub mod image;
pub mod inflate;
pub mod jpeg;
pub mod jpx;
pub mod object;
pub mod raster;
pub mod render;
#[cfg(feature = "desktop")]
pub mod sign_write;
pub mod text;
pub mod writer;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use self::color::CsCache;
use self::content::DisplayList;
use self::document::{Document, OpenError};
use self::font::Font;
use self::image::{ImageCache, ImageSource};
use self::object::{Dict, Obj, Stream};

/// An open document plus the caches shared by all of its pages.
pub struct Pdf {
    pub doc: Document,
    pub cs_cache: CsCache,
    fonts: Mutex<HashMap<u64, Arc<OnceLock<Option<Arc<Font>>>>>>,
    images: Mutex<HashMap<u64, Arc<ImageSource>>>,
    pub image_cache: ImageCache,
    /// Optional content groups that are switched off in the default configuration.
    pub oc_off: HashSet<u32>,
    next_id: AtomicU64,
    pub file_size: usize,
}

/// Default budget of the decoded-image cache.
pub const IMAGE_CACHE_BYTES: usize = 256 << 20;

impl Pdf {
    /// Opens an unencrypted file (or one protected by an owner password only).
    pub fn open(path: &str) -> Result<Pdf, String> {
        let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        Pdf::from_bytes(data)
    }

    /// Opens a file, decrypting it with `password` (user or owner) when it is encrypted.
    /// `None` tries the empty password and reports `OpenError::PasswordRequired` otherwise.
    pub fn open_with_password(path: &str, password: Option<&str>) -> Result<Pdf, OpenError> {
        let data = std::fs::read(path).map_err(|e| OpenError::Other(format!("{path}: {e}")))?;
        Pdf::from_bytes_with_password(data, password)
    }

    pub fn from_bytes(data: Vec<u8>) -> Result<Pdf, String> {
        let file_size = data.len();
        Ok(Pdf::from_document(Document::open(data)?, file_size))
    }

    pub fn from_bytes_with_password(data: Vec<u8>, password: Option<&str>) -> Result<Pdf, OpenError> {
        let file_size = data.len();
        Ok(Pdf::from_document(Document::open_with_password(data, password)?, file_size))
    }

    fn from_document(doc: Document, file_size: usize) -> Pdf {
        let mut oc_off = HashSet::new();
        if let Some(root) = doc.get_dict(&doc.trailer, "Root") {
            if let Some(ocp) = doc.get_dict(&root, "OCProperties") {
                if let Some(d) = doc.get_dict(&ocp, "D") {
                    if let Obj::Array(off) = doc.get(&d, "OFF") {
                        for o in off.iter() {
                            if let Obj::Ref(n, _) = o {
                                oc_off.insert(*n);
                            }
                        }
                    }
                }
            }
        }
        Pdf {
            doc,
            cs_cache: Mutex::new(HashMap::new()),
            fonts: Mutex::new(HashMap::new()),
            images: Mutex::new(HashMap::new()),
            image_cache: ImageCache::new(IMAGE_CACHE_BYTES),
            oc_off,
            next_id: AtomicU64::new(1 << 40),
            file_size,
        }
    }

    pub fn page_count(&self) -> usize {
        self.doc.pages.len()
    }

    /// Page size in points.
    pub fn page_size(&self, index: usize) -> (f32, f32) {
        self.doc.pages.get(index).map(|p| p.size()).map(|(w, h)| (w as f32, h as f32)).unwrap_or((595.0, 842.0))
    }

    /// Interprets a page into a display list (not cached here; see the engine).
    pub fn display_list(&self, index: usize, collect_text: bool) -> DisplayList {
        content::interpret(self, index, collect_text)
    }

    /// Interprets a page into a display list with control over annotation `/AP` rendering.
    pub fn display_list_with_annotations(&self, index: usize, collect_text: bool, render_annotations: bool) -> DisplayList {
        content::interpret_with_options(self, index, collect_text, render_annotations)
    }

    /// Extracts positioned, selectable text for `index` without rasterizing paths or decoding images.
    pub fn page_text(&self, index: usize) -> text::PageText {
        content::extract_text(self, index)
    }

    /// Loads (once) the font described by `obj` (a reference or a direct dictionary).
    pub fn font(&self, obj: &Obj) -> Option<Arc<Font>> {
        let key = match obj {
            Obj::Ref(n, _) => *n as u64,
            Obj::Dict(d) => (Arc::as_ptr(d) as usize as u64) | (1 << 63),
            _ => return None,
        };
        let slot = self.fonts.lock().unwrap().entry(key).or_default().clone();
        slot.get_or_init(|| {
            let d = self.doc.resolve(obj);
            let d: &Dict = d.as_dict()?;
            Some(Arc::new(Font::load(&self.doc, d)))
        })
        .clone()
    }

    /// Returns the (shared) image source for an image XObject.
    pub fn image(&self, id: Option<u32>, stream: &Arc<Stream>, cs_res: Option<&Dict>) -> Arc<ImageSource> {
        if let Some(n) = id {
            if let Some(i) = self.images.lock().unwrap().get(&(n as u64)) {
                return i.clone();
            }
        }
        let key = match id {
            Some(n) => n as u64,
            None => self.next_id.fetch_add(1, Ordering::Relaxed),
        };
        let img = Arc::new(ImageSource::new(&self.doc, stream, key, cs_res, &self.cs_cache, 0));
        if id.is_some() {
            self.images.lock().unwrap().insert(key, img.clone());
        }
        img
    }
}
