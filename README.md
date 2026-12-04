# fast-pdf

Native Windows desktop PDF viewer written in Rust with a **zero-external-dependencies PDF engine** (`std` only) and GPU-accelerated UI built on [Rune](https://github.com/anomalyco/rune).

## Highlights

- **Pure Rust `std` PDF engine** (`src/pdf/`): zero-copy lexer, classic & stream XRef tables with PNG/TIFF predictors, `/ObjStm` object streams, RFC 1950/1951 Flate/DEFLATE, LZW, ASCII85, RunLength, baseline & progressive JPEG (Gray/YCbCr/RGB/CMYK/YCCK) with reduced-resolution IDCT, color spaces (DeviceGray/RGB/CMYK tetrahedral conversion, ICCBased, Indexed, Separation/DeviceN, Lab), TrueType & CFF/Type2 fonts with ToUnicode, 2D anti-aliased rasterizer with clipping, `/SMask` and transparency groups.
- **Zero-lag continuous tiled rendering** (`src/engine.rs`, `src/ui.rs`): lazy display lists, 512 px tiles with `ImageFilter::Nearest`, 480 px low-res previews, scaled zoom stand-ins, parallel image pre-decoding, stale job cancellation, bounded LRU caches (256 MB tiles, 256 MB decoded images, 96 MB display lists).
- **Native Windows desktop UI**: Studio Graphite theme, unified navigation/zoom toolbar, virtualized auto-following thumbnail sidebar, pointer-anchored `Ctrl+Wheel` zoom, click-drag panning, double-click zoom, drag-and-drop PDF opening, raw Win32 FFI Open File dialog (`GetOpenFileNameW`), and Monitor 1 launch positioning.

- **Home & onboarding** (`src/app_state.rs`, `src/ui_home.rs`): launched without a file, the app lands on a Home screen with the recently opened documents (page-1 cover previews, pin, remove, search, resume at the last page) and, on a first run, a three-step welcome tour. State lives in `%LOCALAPPDATA%\fast-pdf\state.json` (hand-written JSON, atomic writes) with covers cached as raw RGBA in `thumbs\`; covers are read or rendered on background threads.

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
.\target\release\fast-pdf.exe --snap home.png --scene home --settle   # also: home-empty, onboarding, onboarding-2, onboarding-3
```

Headless runs never read or write the user's state. `PDFRS_STATE_DIR` points the app at another state folder (handy to replay the first run).

### Keyboard Shortcuts

- `Ctrl+O` Open PDF · `Ctrl+G` Jump to page · `Ctrl+B` Toggle thumbnails
- `Alt+Home` Back to the Home screen · on Home: `Ctrl+F` search recents, `Esc` back to the open document
- `Ctrl+Wheel` Pointer-anchored zoom · `+`/`-` Zoom · `Ctrl+0` 100% · `W` Fit Width · `P` Fit Page
- Arrows / `PageUp` / `PageDown` / `Space` / `Home` / `End` Navigate
