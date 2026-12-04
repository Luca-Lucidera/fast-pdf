# fast-pdf

Native Windows desktop PDF viewer written in Rust with a **zero-external-dependencies PDF engine** (`std` only) and GPU-accelerated UI built on [Rune](https://github.com/anomalyco/rune).

## Highlights

- **Pure Rust `std` PDF engine** (`src/pdf/`): zero-copy lexer, classic & stream XRef tables with PNG/TIFF predictors, `/ObjStm` object streams, RFC 1950/1951 Flate/DEFLATE, LZW, ASCII85, RunLength, baseline & progressive JPEG (Gray/YCbCr/RGB/CMYK/YCCK) with reduced-resolution IDCT, color spaces (DeviceGray/RGB/CMYK tetrahedral conversion, ICCBased, Indexed, Separation/DeviceN, Lab), TrueType & CFF/Type2 fonts with ToUnicode, 2D anti-aliased rasterizer with clipping, `/SMask` and transparency groups.
- **Zero-lag continuous tiled rendering** (`src/engine.rs`, `src/ui.rs`): lazy display lists, 512 px tiles with `ImageFilter::Nearest`, 480 px low-res previews, scaled zoom stand-ins, parallel image pre-decoding, stale job cancellation, bounded LRU caches (256 MB tiles, 256 MB decoded images, 96 MB display lists).
- **Password-protected PDFs, still `std` only** (`src/pdf/crypto.rs`, `src/pdf/writer.rs`): opens documents encrypted with the Standard security handler (RC4 40/128-bit, AES-128, AES-256 — V1/R2 through V5/R6, crypt filters, `/EncryptMetadata`) using either the user or the owner password, and exports a protected copy (AES-256 by default, or AES-128) with permissions, a fresh `/ID` and random salts/IVs from `BCryptGenRandom`. MD5, RC4, SHA-2 and AES are implemented in-tree and tested against the RFC/NIST vectors.
- **Native Windows desktop UI**: Studio Graphite theme, password prompt and "Proteggi" export dialog, unified navigation/zoom toolbar, virtualized auto-following thumbnail sidebar, pointer-anchored `Ctrl+Wheel` zoom, click-drag panning, double-click zoom, drag-and-drop PDF opening, raw Win32 FFI Open File dialog (`GetOpenFileNameW`), and Monitor 1 launch positioning.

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
```

### Password-Protected PDFs

`--info`, `--text` and `--render-png` accept `--password <pw>` (user or owner password; exit code 3 when it is missing or wrong). `--encrypt` writes a protected copy:

```powershell
.\target\release\fast-pdf.exe --info protected.pdf --password secret
.\target\release\fast-pdf.exe --encrypt in.pdf --out out.pdf --user-password secret `
    [--owner-password admin] [--algo aes256|aes128] [--no-print] [--no-copy] [--no-modify] [--no-annotate]
```

In the viewer, an encrypted document opens a password prompt automatically, and the **Proteggi** toolbar button exports the open document with a password (`<name>_protetto.pdf`).

### Keyboard Shortcuts

- `Ctrl+O` Open PDF · `Ctrl+G` Jump to page · `Ctrl+B` Toggle thumbnails
- `Ctrl+Wheel` Pointer-anchored zoom · `+`/`-` Zoom · `Ctrl+0` 100% · `W` Fit Width · `P` Fit Page
- Arrows / `PageUp` / `PageDown` / `Space` / `Home` / `End` Navigate
