# fast-pdf

Native Windows desktop PDF viewer written in Rust with a **zero-external-dependencies PDF engine** (`std` only) and GPU-accelerated UI built on [Rune](https://github.com/anomalyco/rune).

## Highlights

- **Pure Rust `std` PDF engine** (`src/pdf/`): zero-copy lexer, classic & stream XRef tables with PNG/TIFF predictors, `/ObjStm` object streams, RFC 1950/1951 Flate/DEFLATE, LZW, ASCII85, RunLength, baseline & progressive JPEG (Gray/YCbCr/RGB/CMYK/YCCK) with reduced-resolution IDCT, color spaces (DeviceGray/RGB/CMYK tetrahedral conversion, ICCBased, Indexed, Separation/DeviceN, Lab), TrueType & CFF/Type2 fonts with ToUnicode, 2D anti-aliased rasterizer with clipping, `/SMask` and transparency groups.
- **Zero-lag continuous tiled rendering** (`src/engine.rs`, `src/ui.rs`): lazy display lists, 512 px tiles with `ImageFilter::Nearest`, 480 px low-res previews, scaled zoom stand-ins, parallel image pre-decoding, stale job cancellation, bounded LRU caches (256 MB tiles, 256 MB decoded images, 96 MB display lists).
- **Native Windows desktop UI**: Studio Graphite theme, unified navigation/zoom toolbar, virtualized auto-following thumbnail sidebar, pointer-anchored `Ctrl+Wheel` zoom, click-drag panning, double-click zoom, drag-and-drop PDF opening, raw Win32 FFI Open File dialog (`GetOpenFileNameW`), and Monitor 1 launch positioning.
- **Sign a PDF ("Firma")** (`src/sign.rs`, `src/pdf/sign_write.rs`, `src/ui_sign.rs`): draw a signature freehand or type it in a cursive / block stroke font, keep a library of signatures in `%LOCALAPPDATA%\fast-pdf\signatures.dat`, click on a page to place one, drag to move, pull the corner handle to resize, then **Salva PDF firmato…** writes `<name>_firmato.pdf` as a standards-compliant incremental update (classic and stream XRef, `/CropBox`, `/Rotate`, `/UserUnit`) with the ink embedded as resolution-independent vector paths. These are visual (ink) signatures, not cryptographic digital signatures.

## Build & Run

```powershell
cargo build --release
.\target\release\fast-pdf.exe [file.pdf]
```

### CLI Modes

```powershell
.\target\release\fast-pdf.exe --bench [--scale 1.5] [--threads 24]
.\target\release\fast-pdf.exe --render-png file.pdf --pages 1-5 --scale 1.5 --out-dir out
.\target\release\fast-pdf.exe --info file.pdf
.\target\release\fast-pdf.exe --text file.pdf --page 1
.\target\release\fast-pdf.exe --snap out.png --scene catalogo --settle --size 1440x900
.\target\release\fast-pdf.exe --snap out.png --scene firma --settle   # also: firma-crea, firma-digita
```

Environment overrides for automation: `PDFRS_SIGNATURES=<file>` (signature library location) and `PDFRS_SIGN_SAVE_AS=<file.pdf>` (save the signed PDF there without showing the Save dialog).

### Keyboard Shortcuts

- `Ctrl+O` Open PDF · `Ctrl+G` Jump to page · `Ctrl+B` Toggle thumbnails
- `Ctrl+Wheel` Pointer-anchored zoom · `+`/`-` Zoom · `Ctrl+0` 100% · `W` Fit Width · `P` Fit Page
- Arrows / `PageUp` / `PageDown` / `Space` / `Home` / `End` Navigate
- Sign Mode: `Delete` / `Backspace` Remove the selected signature · `Esc` Cancel placement / deselect

## Acknowledgements

The typed-signature styles use the Hershey Script Simplex and Roman Simplex stroke fonts. The Hershey Fonts were originally created by Dr. A. V. Hershey while working at the U. S. National Bureau of Standards; the format of the font data was originally created by James Hurt, Cognition, Inc., 900 Technology Park Drive, Billerica, MA 01821.
