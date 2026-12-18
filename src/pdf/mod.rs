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
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
pub(crate) mod simd;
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
use self::image::{CacheKey, ImageCache, ImageSource, Pixmap};
use self::object::{Dict, Obj, Stream};

/// An open document plus the caches shared by all of its pages.
pub struct Pdf {
    pub doc: Document,
    pub cs_cache: CsCache,
    fonts: Mutex<HashMap<u64, Arc<OnceLock<Option<Arc<Font>>>>>>,
    images: Mutex<HashMap<u64, Arc<ImageSource>>>,
    pub image_cache: Arc<ImageCache>,
    /// Whether `image_cache` may be shared with other documents (see [`Pdf::share_image_cache`]).
    shared_cache: bool,
    /// Cache namespace of object-numbered images in a shared cache: a fingerprint of the file.
    content_ns: OnceLock<u128>,
    /// Cache namespace of everything else (unique per `Pdf`).
    instance_ns: u128,
    /// Optional content groups that are switched off in the default configuration.
    pub oc_off: HashSet<u32>,
    next_id: AtomicU64,
    pub file_size: usize,
}

/// Default budget of the decoded-image cache.
pub const IMAGE_CACHE_BYTES: usize = 256 << 20;

/// First id given to images without an object number (inline images); lower ids are object numbers.
const ANON_IMAGE_ID: u64 = 1 << 40;

/// Source of per-`Pdf` cache namespaces: even numbers, so they never equal a fingerprint (odd).
static NEXT_INSTANCE_NS: AtomicU64 = AtomicU64::new(1);

/// 128-bit fingerprint of a file's bytes (non-cryptographic; distinguishes documents that share
/// one decoded-image cache). Always odd.
fn fingerprint(data: &[u8]) -> u128 {
    const K: [u64; 4] = [0x9E37_79B9_7F4A_7C15, 0xC2B2_AE3D_27D4_EB4F, 0x1656_67B1_9E37_79F9, 0xD6E8_FEB8_6659_FD93];
    let mut h = [K[0] ^ data.len() as u64, K[1], K[2].rotate_left(17), K[3].rotate_left(41)];
    let mut chunks = data.chunks_exact(32);
    for c in &mut chunks {
        for i in 0..4 {
            let mut w = [0u8; 8];
            w.copy_from_slice(&c[i * 8..i * 8 + 8]);
            h[i] = (h[i] ^ u64::from_le_bytes(w)).wrapping_mul(K[i]).rotate_left(31);
        }
    }
    for (i, &b) in chunks.remainder().iter().enumerate() {
        h[i & 3] = (h[i & 3] ^ b as u64).wrapping_mul(K[i & 3]).rotate_left(31);
    }
    let mix = |mut x: u64| {
        x ^= x >> 33;
        x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        x ^= x >> 33;
        x = x.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
        x ^ (x >> 33)
    };
    let a = mix(h[0] ^ h[2].rotate_left(23) ^ mix(h[1]));
    let b = mix(h[3] ^ h[1].rotate_left(37) ^ mix(h[2] ^ data.len() as u64));
    ((a as u128) << 64 | b as u128) | 1
}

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
            image_cache: Arc::new(ImageCache::new(IMAGE_CACHE_BYTES)),
            shared_cache: false,
            content_ns: OnceLock::new(),
            instance_ns: (NEXT_INSTANCE_NS.fetch_add(1, Ordering::Relaxed) as u128) << 1,
            oc_off,
            next_id: AtomicU64::new(ANON_IMAGE_ID),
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

    /// Makes this document use `cache` for decoded images, possibly together with other documents.
    /// Images with an object number are then keyed by a fingerprint of the file, so a document
    /// opened again (or a copy of it) finds the images decoded for the first one.
    pub fn share_image_cache(&mut self, cache: Arc<ImageCache>) {
        self.image_cache = cache;
        self.shared_cache = true;
    }

    /// Cache key of `img` at mip `level`.
    pub fn image_key(&self, img: &ImageSource, level: u8) -> CacheKey {
        let ns = if self.shared_cache && img.id < ANON_IMAGE_ID { *self.content_ns.get_or_init(|| fingerprint(&self.doc.data)) } else { self.instance_ns };
        (ns, img.id, level)
    }

    /// The decoded image at mip `level`, from the cache or decoded now.
    pub fn image_pixmap(&self, img: &ImageSource, level: u8) -> Arc<Pixmap> {
        self.image_cache.get(self.image_key(img, level), || img.decode(&self.doc, level))
    }

    /// True when the image is in the cache (or being decoded) at `level`.
    pub fn image_cached(&self, img: &ImageSource, level: u8) -> bool {
        self.image_cache.contains(self.image_key(img, level))
    }

    /// Drops this document's decoded images from the cache.
    pub fn trim_image_cache(&self) {
        let mut ns = vec![self.instance_ns];
        ns.extend(self.content_ns.get().copied());
        self.image_cache.clear_namespaces(&ns);
    }

    /// Drops images that no other document can reuse (those without an object number).
    pub fn release_private_images(&self) {
        self.image_cache.clear_namespaces(&[self.instance_ns]);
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
        debug_assert!(id.is_some() || key >= ANON_IMAGE_ID);
        let img = Arc::new(ImageSource::new(&self.doc, stream, key, cs_res, &self.cs_cache, 0));
        if id.is_some() {
            self.images.lock().unwrap().insert(key, img.clone());
        }
        img
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// One page drawing the DCT image object 4.
    fn image_pdf(jpeg: &[u8]) -> Vec<u8> {
        let content: &[u8] = b"q 64 0 0 48 0 0 cm /Im0 Do Q";
        let stream = |dict: &str, data: &[u8]| {
            let mut o = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
            o.extend_from_slice(data);
            o.extend_from_slice(b"\nendstream");
            o
        };
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 48] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            stream("/Type /XObject /Subtype /Image /Width 64 /Height 48 /BitsPerComponent 8 /ColorSpace /DeviceRGB /Filter /DCTDecode", jpeg),
            stream("", content),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offs = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offs.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
        for o in &offs {
            pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offs.len() + 1).as_bytes());
        pdf
    }

    const RGB420: &[u8] = include_bytes!("testdata/jpeg/rgb420.jpg");
    const RGB422: &[u8] = include_bytes!("testdata/jpeg/rgb422.jpg");

    fn open_shared(bytes: &[u8], cache: &Arc<ImageCache>) -> Pdf {
        let mut pdf = Pdf::from_bytes(bytes.to_vec()).unwrap();
        pdf.share_image_cache(cache.clone());
        pdf
    }

    /// Renders page 0 and returns its image, plus the same image without an object number
    /// (as a direct stream object would be), decoded.
    fn render(pdf: &Pdf) -> (Vec<u8>, Arc<ImageSource>, Arc<ImageSource>) {
        let dl = pdf.display_list(0, false);
        let (_, _, rgba) = render::render_page(pdf, &dl, 1.0);
        let dct = dl.items.iter().find_map(|e| match &e.item {
            content::Item::Image { img, .. } => Some(img.clone()),
            _ => None,
        });
        let dct = dct.unwrap();
        let Obj::Stream(s) = pdf.doc.resolve(&Obj::Ref(4, 0)) else { panic!("object 4 is a stream") };
        let anon = pdf.image(None, &s, None);
        pdf.image_pixmap(&anon, 0);
        assert!(dct.id < ANON_IMAGE_ID && anon.id >= ANON_IMAGE_ID);
        (rgba, dct, anon)
    }

    #[test]
    fn shared_cache_reuses_images_of_the_same_file() {
        let cache = Arc::new(ImageCache::new(IMAGE_CACHE_BYTES));
        let bytes = image_pdf(RGB420);
        let a = open_shared(&bytes, &cache);
        let (pixels_a, dct, inline) = render(&a);
        assert_eq!(cache.misses.load(Ordering::Relaxed), 2);
        assert!(a.image_cached(&dct, 0) && a.image_cached(&inline, 0));

        // The same file opened again finds its object images decoded, not its inline ones.
        let b = open_shared(&bytes, &cache);
        let (pixels_b, dct_b, inline_b) = render(&b);
        assert_eq!(pixels_a, pixels_b);
        assert_eq!(b.image_key(&dct_b, 0), a.image_key(&dct, 0));
        assert_ne!(b.image_key(&inline_b, 0), a.image_key(&inline, 0));
        assert_eq!(cache.misses.load(Ordering::Relaxed), 3);

        // Another file with the same object numbers does not.
        let c = open_shared(&image_pdf(RGB422), &cache);
        let (pixels_c, dct_c, _) = render(&c);
        assert_ne!(pixels_a, pixels_c);
        assert_ne!(c.image_key(&dct_c, 0), a.image_key(&dct, 0));
        assert_eq!(cache.misses.load(Ordering::Relaxed), 5);

        // Closing `a` drops only what nobody else can reuse.
        a.release_private_images();
        assert!(!a.image_cached(&inline, 0) && a.image_cached(&dct, 0) && b.image_cached(&inline_b, 0));
        // Trimming `b` drops its file's images and its own inline ones, but not `c`'s.
        b.trim_image_cache();
        assert!(!b.image_cached(&dct_b, 0) && !b.image_cached(&inline_b, 0) && c.image_cached(&dct_c, 0));
    }

    #[test]
    fn private_cache_keys_by_document() {
        let bytes = image_pdf(RGB420);
        let (a, b) = (Pdf::from_bytes(bytes.clone()).unwrap(), Pdf::from_bytes(bytes).unwrap());
        let (_, dct_a, _) = render(&a);
        let (_, dct_b, _) = render(&b);
        assert!(!Arc::ptr_eq(&a.image_cache, &b.image_cache));
        assert_ne!(a.image_key(&dct_a, 0), b.image_key(&dct_b, 0));
        assert!(a.content_ns.get().is_none(), "unshared documents never hash their file");
        a.trim_image_cache();
        assert!(a.image_cache.is_empty() && !b.image_cache.is_empty());
    }

    #[test]
    fn fingerprints_are_odd_and_distinct() {
        let mut seen = std::collections::HashSet::new();
        let base: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        for len in [0, 1, 31, 32, 33, 999, 1000] {
            let f = fingerprint(&base[..len]);
            assert_eq!(f & 1, 1);
            assert!(seen.insert(f), "length {len}");
        }
        for i in [0, 31, 500, 999] {
            let mut d = base.clone();
            d[i] ^= 1;
            assert!(seen.insert(fingerprint(&d)), "flip at {i}");
        }
        // Instance namespaces are even, so they never collide with a fingerprint.
        let pdf = Pdf::from_bytes(image_pdf(RGB420)).unwrap();
        assert_eq!(pdf.instance_ns & 1, 0);
    }
}
