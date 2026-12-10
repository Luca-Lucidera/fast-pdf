//! Embedded crisp SVG icon set implementing GPUI's `AssetSource`.
//!
//! Every icon uses a uniform 24x24 viewBox with clean 1.8px rounded strokes so they render
//! razor-sharp at any DPI and inherit GPUI's `text_color(...)`.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use gpui::{App, AssetSource, Image, ImageFormat, RenderImage, Result, SharedString};

pub const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/fpdf-128.png");

/// Lazily decoded FPDF application icon for immediate, synchronous GPUI rendering.
pub fn app_icon_render_image(cx: &App) -> Option<Arc<RenderImage>> {
    static CACHED: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            Image::from_bytes(ImageFormat::Png, APP_ICON_PNG.to_vec())
                .to_image_data(cx.svg_renderer())
                .ok()
        })
        .clone()
}

pub const HOME: &str = "icons/home.svg";
pub const SIDEBAR: &str = "icons/sidebar.svg";
pub const FOLDER_OPEN: &str = "icons/folder-open.svg";
pub const FILE_TEXT: &str = "icons/file-text.svg";
pub const PEN: &str = "icons/pen.svg";
pub const LOCK: &str = "icons/lock.svg";
pub const CHEVRON_LEFT: &str = "icons/chevron-left.svg";
pub const CHEVRON_RIGHT: &str = "icons/chevron-right.svg";
pub const PLUS: &str = "icons/plus.svg";
pub const MINUS: &str = "icons/minus.svg";
pub const X: &str = "icons/x.svg";
pub const SEARCH: &str = "icons/search.svg";
pub const PIN: &str = "icons/pin.svg";
pub const SPLIT_SINGLE: &str = "icons/split-single.svg";
pub const SPLIT_VERTICAL: &str = "icons/split-vertical.svg";
pub const SPLIT_HORIZONTAL: &str = "icons/split-horizontal.svg";
pub const SWAP: &str = "icons/swap.svg";
pub const LINK: &str = "icons/link.svg";
pub const SUN: &str = "icons/sun.svg";
pub const MOON: &str = "icons/moon.svg";
pub const HELP: &str = "icons/help.svg";
pub const UPLOAD: &str = "icons/upload.svg";
pub const DOWNLOAD: &str = "icons/download.svg";
pub const CHECK: &str = "icons/check.svg";
pub const EYE: &str = "icons/eye.svg";
pub const EYE_OFF: &str = "icons/eye-off.svg";
pub const ACTIVITY: &str = "icons/activity.svg";
pub const UNDO: &str = "icons/undo.svg";
pub const TRASH: &str = "icons/trash.svg";
pub const FIT_WIDTH: &str = "icons/fit-width.svg";
pub const FIT_PAGE: &str = "icons/fit-page.svg";
pub const WIN_MIN: &str = "icons/win-min.svg";
pub const WIN_MAX: &str = "icons/win-max.svg";
pub const WIN_RESTORE: &str = "icons/win-restore.svg";
pub const WIN_CLOSE: &str = "icons/win-close.svg";
pub const BOOK_OPEN: &str = "icons/book-open.svg";
pub const SPARKLES: &str = "icons/sparkles.svg";
pub const CHEVRON_DOWN: &str = "icons/chevron-down.svg";
pub const CHEVRON_UP: &str = "icons/chevron-up.svg";
pub const REDO: &str = "icons/redo.svg";
pub const PRINTER: &str = "icons/printer.svg";
pub const KEYBOARD: &str = "icons/keyboard.svg";
pub const COPY: &str = "icons/copy.svg";
pub const TEXT_CURSOR: &str = "icons/text-cursor.svg";
pub const HAND: &str = "icons/hand.svg";
pub const ALERT: &str = "icons/alert.svg";
pub const EXTERNAL: &str = "icons/external.svg";

const SVG_HEADER: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"##;
const SVG_FOOTER: &str = "</svg>";

fn icon_body(path: &str) -> Option<&'static str> {
    Some(match path {
        HOME => r#"<path d="M3 10.5L12 3l9 7.5"/><path d="M5.5 9.5V20h13V9.5"/>"#,
        SIDEBAR => r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M9 4v16"/>"#,
        FOLDER_OPEN => r#"<path d="M3 7a2 2 0 0 1 2-2h4.2l2 2H19a2 2 0 0 1 2 2v1"/><path d="M3 7v10a2 2 0 0 0 2 2h13.4a2 2 0 0 0 1.94-1.52l1.3-5.2A1.5 1.5 0 0 0 20.18 10H6.6a1.5 1.5 0 0 0-1.45 1.13L3.6 17"/>"#,
        FILE_TEXT => r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5"/><path d="M9 13h6"/><path d="M9 17h4"/>"#,
        PEN => r#"<path d="M17.5 3.5a2.12 2.12 0 0 1 3 3L7 20l-4 1 1-4z"/><path d="M15 6l3 3"/>"#,
        LOCK => r#"<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>"#,
        CHEVRON_LEFT => r#"<path d="M15 6l-6 6 6 6"/>"#,
        CHEVRON_RIGHT => r#"<path d="M9 6l6 6-6 6"/>"#,
        PLUS => r#"<path d="M12 5v14"/><path d="M5 12h14"/>"#,
        MINUS => r#"<path d="M5 12h14"/>"#,
        X => r#"<path d="M6 6l12 12"/><path d="M18 6L6 18"/>"#,
        SEARCH => r#"<circle cx="11" cy="11" r="7"/><path d="M20 20l-3.8-3.8"/>"#,
        PIN => r#"<path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16h14v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V6a1 1 0 0 1 1-1V4H8v1a1 1 0 0 1 1 1z"/>"#,
        SPLIT_SINGLE => r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/>"#,
        SPLIT_VERTICAL => r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M12 4v16"/>"#,
        SPLIT_HORIZONTAL => r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M3 12h18"/>"#,
        SWAP => r#"<path d="M7 16l-4-4 4-4"/><path d="M3 12h18"/><path d="M17 8l4 4-4 4"/>"#,
        LINK => r#"<path d="M10 13a5 5 0 0 0 7.07 0l2.12-2.12a5 5 0 0 0-7.07-7.07L10.7 5.2"/><path d="M14 11a5 5 0 0 0-7.07 0L4.8 13.12a5 5 0 0 0 7.07 7.07l1.42-1.42"/>"#,
        SUN => r#"<circle cx="12" cy="12" r="4"/><path d="M12 2v2"/><path d="M12 20v2"/><path d="M4.93 4.93l1.41 1.41"/><path d="M17.66 17.66l1.41 1.41"/><path d="M2 12h2"/><path d="M20 12h2"/><path d="M4.93 19.07l1.41-1.41"/><path d="M17.66 6.34l1.41-1.41"/>"#,
        MOON => r#"<path d="M20.5 14.5A8.5 8.5 0 0 1 9.5 3.5a8.5 8.5 0 1 0 11 11z"/>"#,
        HELP => r#"<circle cx="12" cy="12" r="9"/><path d="M9.5 9.5a2.5 2.5 0 0 1 4.8.9c0 1.6-2.3 2.1-2.3 3.4"/><circle cx="12" cy="17.2" r="0.6" fill="currentColor"/>"#,
        UPLOAD => r#"<path d="M12 15V4"/><path d="M7 9l5-5 5 5"/><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/>"#,
        DOWNLOAD => r#"<path d="M12 4v11"/><path d="M7 10l5 5 5-5"/><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/>"#,
        CHECK => r#"<path d="M5 13l4.5 4.5L19 7"/>"#,
        EYE => r#"<path d="M2.5 12s3.5-6.5 9.5-6.5S21.5 12 21.5 12s-3.5 6.5-9.5 6.5S2.5 12 2.5 12z"/><circle cx="12" cy="12" r="2.8"/>"#,
        EYE_OFF => r#"<path d="M3 3l18 18"/><path d="M10.6 10.6a2.8 2.8 0 0 0 3.8 3.8"/><path d="M9.9 5.3A9.6 9.6 0 0 1 12 5.5c6 0 9.5 6.5 9.5 6.5a15.8 15.8 0 0 1-3.1 4.1"/><path d="M6.3 6.8C3.8 8.6 2.5 12 2.5 12s3.5 6.5 9.5 6.5c1.4 0 2.7-.3 3.8-.9"/>"#,
        ACTIVITY => r#"<path d="M3 12h4l2.5-7 5 14 2.5-7H21"/>"#,
        UNDO => r#"<path d="M9 14L4 9l5-5"/><path d="M4 9h10.5a5.5 5.5 0 0 1 0 11H11"/>"#,
        TRASH => r#"<path d="M4 7h16"/><path d="M10 11v6"/><path d="M14 11v6"/><path d="M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12"/><path d="M9 7V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v3"/>"#,
        FIT_WIDTH => r#"<path d="M4 6v12"/><path d="M20 6v12"/><path d="M8 12h8"/><path d="M10 9l-3 3 3 3"/><path d="M14 9l3 3-3 3"/>"#,
        FIT_PAGE => r#"<path d="M4 9V5a1 1 0 0 1 1-1h4"/><path d="M20 9V5a1 1 0 0 0-1-1h-4"/><path d="M4 15v4a1 1 0 0 0 1 1h4"/><path d="M20 15v4a1 1 0 0 1-1 1h-4"/>"#,
        WIN_MIN => r#"<path d="M6 12h12" stroke-width="1.5"/>"#,
        WIN_MAX => r#"<rect x="6" y="6" width="12" height="12" rx="1.5" stroke-width="1.5"/>"#,
        WIN_RESTORE => r#"<rect x="5.5" y="8" width="10.5" height="10.5" rx="1.3" stroke-width="1.5"/><path d="M8.5 8V6.3A1.3 1.3 0 0 1 9.8 5h8a1.3 1.3 0 0 1 1.3 1.3v8a1.3 1.3 0 0 1-1.3 1.3H16" stroke-width="1.5"/>"#,
        WIN_CLOSE => r#"<path d="M6.5 6.5l11 11" stroke-width="1.5"/><path d="M17.5 6.5l-11 11" stroke-width="1.5"/>"#,
        BOOK_OPEN => r#"<path d="M2 5.5A2.5 2.5 0 0 1 4.5 3H11v17H4.5A2.5 2.5 0 0 0 2 22z"/><path d="M22 5.5A2.5 2.5 0 0 0 19.5 3H13v17h6.5a2.5 2.5 0 0 1 2.5 2z"/>"#,
        SPARKLES => r#"<path d="M12 3l1.8 5.2L19 10l-5.2 1.8L12 17l-1.8-5.2L5 10l5.2-1.8z"/><path d="M19 16l.8 2.2L22 19l-2.2.8L19 22l-.8-2.2L16 19l2.2-.8z"/>"#,
        CHEVRON_DOWN => r#"<path d="M6 9l6 6 6-6"/>"#,
        CHEVRON_UP => r#"<path d="M18 15l-6-6-6 6"/>"#,
        REDO => r#"<path d="M15 14l5-5-5-5"/><path d="M20 9H9.5a5.5 5.5 0 0 0 0 11H13"/>"#,
        PRINTER => r#"<path d="M6 9V3h12v6"/><path d="M6 18H4a2 2 0 0 1-2-2v-5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2h-2"/><rect x="6" y="14" width="12" height="7" rx="1"/>"#,
        KEYBOARD => r#"<rect x="2" y="5" width="20" height="14" rx="2.5"/><path d="M6 9h.01M10 9h.01M14 9h.01M18 9h.01M6 13h.01M10 13h.01M14 13h.01M18 13h.01M8 16h8"/>"#,
        COPY => r#"<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>"#,
        TEXT_CURSOR => r#"<path d="M9 4h6"/><path d="M9 20h6"/><path d="M12 4v16"/>"#,
        HAND => r#"<path d="M18 11V6a1.5 1.5 0 0 0-3 0v4"/><path d="M15 9V4.5a1.5 1.5 0 0 0-3 0V10"/><path d="M12 9.5V5.5a1.5 1.5 0 0 0-3 0V12"/><path d="M9 12.5v-1a1.5 1.5 0 0 0-3 0v3.5a6 6 0 0 0 6 6h1.5a5.5 5.5 0 0 0 5.5-5.5v-4.5a1.5 1.5 0 0 0-3 0v1"/>"#,
        ALERT => r#"<path d="M10.3 3.9L1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z"/><path d="M12 9v4"/><circle cx="12" cy="17" r="0.6" fill="currentColor"/>"#,
        EXTERNAL => r#"<path d="M14 3h7v7"/><path d="M10 14L21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>"#,
        _ => return None,
    })
}

pub struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let Some(body) = icon_body(path) else {
            return Ok(None);
        };
        let mut s = String::with_capacity(SVG_HEADER.len() + body.len() + SVG_FOOTER.len());
        s.push_str(SVG_HEADER);
        s.push_str(body);
        s.push_str(SVG_FOOTER);
        Ok(Some(Cow::Owned(s.into_bytes())))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}
