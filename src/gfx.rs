//! GPU image handle wrapping `gpui::RenderImage` with straight RGBA -> BGRA conversion
//! and automatic DirectX sprite-atlas eviction when dropped.

use std::sync::{Arc, Mutex, OnceLock};

use gpui::{RenderImage, Window};
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

static DROPPED_IMAGES: OnceLock<Mutex<Vec<Arc<RenderImage>>>> = OnceLock::new();

fn dropped_queue() -> &'static Mutex<Vec<Arc<RenderImage>>> {
    DROPPED_IMAGES.get_or_init(|| Mutex::new(Vec::new()))
}

struct GpuImageInner {
    w: u32,
    h: u32,
    image: Option<Arc<RenderImage>>,
}

impl Drop for GpuImageInner {
    fn drop(&mut self) {
        if let Some(img) = self.image.take() {
            if let Ok(mut q) = dropped_queue().lock() {
                q.push(img);
            }
        }
    }
}

/// Reference-counted GPU texture backed by GPUI's `RenderImage`.
///
/// Cloning is cheap (`Arc::clone`). When the final clone is dropped — even from a background
/// thread — the underlying `RenderImage` is queued so the UI thread releases its atlas slot
/// via [`flush_dropped_images`].
#[derive(Clone)]
pub struct GpuImage(Arc<GpuImageInner>);

impl GpuImage {
    /// Builds a GPU image from straight-alpha RGBA bytes (`w * h * 4`).
    pub fn from_rgba(w: u32, h: u32, mut rgba: Vec<u8>) -> GpuImage {
        let w = w.max(1);
        let h = h.max(1);
        let expected = (w as usize) * (h as usize) * 4;
        if rgba.len() != expected {
            rgba.resize(expected, 0);
        }
        // GPUI's polychrome sprite atlas is BGRA (`DXGI_FORMAT_B8G8R8A8_UNORM`).
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let buf = RgbaImage::from_raw(w, h, rgba).expect("buffer size verified");
        let frames = SmallVec::from_elem(Frame::new(buf), 1);
        let image = Arc::new(RenderImage::new(frames));
        GpuImage(Arc::new(GpuImageInner { w, h, image: Some(image) }))
    }

    pub fn size(&self) -> (u32, u32) {
        (self.0.w, self.0.h)
    }

    pub fn render_image(&self) -> Arc<RenderImage> {
        self.0.image.as_ref().expect("live GpuImage").clone()
    }
}

/// Releases all dropped `RenderImage` textures from GPUI's GPU sprite atlas.
pub fn flush_dropped_images(window: &mut Window) {
    let drained: Vec<Arc<RenderImage>> = match dropped_queue().lock() {
        Ok(mut q) if !q.is_empty() => std::mem::take(&mut *q),
        _ => return,
    };
    for img in drained {
        let _ = window.drop_image(img);
    }
}
