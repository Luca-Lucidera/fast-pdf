# fast-pdf

Native Windows desktop PDF viewer written in Rust with a **zero-external-dependencies PDF engine** (`std` only) and GPU-accelerated UI built on [Rune](https://github.com/anomalyco/rune).

## Highlights

- **Pure Rust `std` PDF engine** (`src/pdf/`): zero-copy lexer, classic & stream XRef tables with PNG/TIFF predictors, `/ObjStm` object streams, RFC 1950/1951 Flate/DEFLATE, LZW, ASCII85, RunLength, baseline & progressive JPEG (Gray/YCbCr/RGB/CMYK/YCCK) with reduced-resolution IDCT, color spaces (DeviceGray/RGB/CMYK tetrahedral conversion, ICCBased, Indexed, Separation/DeviceN, Lab), TrueType & CFF/Type2 fonts with ToUnicode, 2D anti-aliased rasterizer with clipping, `/SMask` and transparency groups.
- **Zero-lag continuous tiled rendering** (`src/engine.rs`, `src/ui.rs`): lazy display lists, 512 px tiles with `ImageFilter::Nearest`, 480 px low-res previews, scaled zoom stand-ins, parallel image pre-decoding, stale job cancellation, bounded LRU caches (256 MB tiles, 256 MB decoded images, 96 MB display lists).
- **Tabs for several PDFs at once** (`src/tab.rs`): every document lives in its own `DocTab` with its scroll position, zoom, fit mode, current page and rendered tiles, all preserved when switching; opening a PDF that is already open focuses its tab; several files can be dropped on the window or passed on the command line; tile, preview and decoded-image memory is budgeted across all tabs, background tabs paying first.
- **Windows-style split view** (`src/split.rs`): two documents side by side (or stacked) in independent panes, each with its own scroll, zoom and fit; a toolbar layout picker (Singolo / Affiancato / Impilato) with **Scambia**, **Sincronizza** (synchronised scrolling) and close; Windows 11-style snap zones when a tab is dragged onto the workspace; a draggable divider (20–80%, double click for 50/50); pane headers with a focus indicator, so the shared toolbar and thumbnails always drive the focused pane; both panes render concurrently through `Engine::set_wanted_multi`.
- **Native Windows desktop UI**: Studio Graphite theme, unified navigation/zoom toolbar, virtualized auto-following thumbnail sidebar, pointer-anchored `Ctrl+Wheel` zoom, click-drag panning, double-click zoom, drag-and-drop PDF opening, raw Win32 FFI Open File dialog (`GetOpenFileNameW`), and Monitor 1 launch positioning.

## Build & Run

```powershell
cargo build --release
.\target\release\fast-pdf.exe [file.pdf ...]
```

### CLI Modes

```powershell
.\target\release\fast-pdf.exe --bench [--scale 1.5] [--threads 24]
.\target\release\fast-pdf.exe --render-png file.pdf --pages 1-5 --scale 1.5 --out-dir out
.\target\release\fast-pdf.exe --info file.pdf
.\target\release\fast-pdf.exe --text file.pdf --page 1
.\target\release\fast-pdf.exe --snap out.png --scene catalogo --settle --size 1440x900
.\target\release\fast-pdf.exe --snap split.png --scene split --settle --size 1440x900
```

Headless scenes: `iron`, `domino`, `catalogo`, `tecniche`, `onda`, `zoom`, `tabs`, `split` (two PDFs side by side).

### Keyboard Shortcuts

- `Ctrl+O` Open PDF · `Ctrl+G` Jump to page · `Ctrl+B` Toggle thumbnails
- `Ctrl+Wheel` Pointer-anchored zoom · `+`/`-` Zoom · `Ctrl+0` 100% · `W` Fit Width · `P` Fit Page
- Arrows / `PageUp` / `PageDown` / `Space` / `Home` / `End` Navigate
- `Ctrl+T` New tab · `Ctrl+W` Close tab · `Ctrl+Tab` / `Ctrl+PageDown` Next tab · `Ctrl+Shift+Tab` / `Ctrl+PageUp` Previous tab · `Ctrl+1`..`Ctrl+9` Go to tab 1..9 · middle click closes a tab
- `Ctrl+\` Toggle side-by-side split · `Ctrl+Shift+\` Toggle stacked split · `Ctrl+Alt+Left` / `Ctrl+Alt+Right` (or `Alt+Shift+Left` / `Alt+Shift+Right`) Focus the left/right pane, or snap the active tab to that side when the view is not split
- Drag a tab onto the workspace to snap it left/right (top/bottom near the edges) · drag the divider to resize, double click it for 50/50 · click or scroll inside a pane to focus it
