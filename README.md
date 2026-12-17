# fpdf

Native cross-platform desktop PDF viewer (Windows, macOS, Linux) written in Rust with a **pure-Rust PDF engine** and GPU-accelerated UI built on [GPUI](https://gpui.rs).

## Highlights

- **Pure Rust `std` PDF engine** (`src/pdf/`): zero-copy lexer, classic & stream XRef tables with PNG/TIFF predictors, `/ObjStm` object streams, RFC 1950/1951 Flate/DEFLATE, LZW, ASCII85, RunLength, baseline & progressive JPEG (Gray/YCbCr/RGB/CMYK/YCCK) with reduced-resolution IDCT, color spaces (DeviceGray/RGB/CMYK tetrahedral conversion, ICCBased, Indexed, Separation/DeviceN, Lab), TrueType & CFF/Type2 fonts with ToUnicode, 2D anti-aliased rasterizer with clipping, `/SMask` and transparency groups.
- **Zero-lag continuous tiled rendering** (`src/engine.rs`, `src/ui/viewport.rs`): lazy display lists, 512 px GPU tiles, 480 px low-res previews, scaled zoom stand-ins, parallel image pre-decoding, stale job cancellation, bounded LRU caches (256 MB tiles, 256 MB decoded images, 96 MB display lists).
- **Tabs for several PDFs at once** (`src/tab.rs`): every document lives in its own `DocTab` with its scroll position, zoom, fit mode, current page and rendered tiles, all preserved when switching; opening a PDF that is already open focuses its tab; several files can be dropped on the window or passed on the command line; tile, preview and decoded-image memory is budgeted across all tabs, background tabs paying first.
- **Windows-style split view** (`src/split.rs`): two documents side by side (or stacked) in independent panes, each with its own scroll, zoom and fit; a toolbar layout picker (Singolo / Affiancato / Impilato) with **Scambia**, **Sincronizza** (synchronised scrolling) and close; Windows 11-style snap zones when a tab is dragged onto the workspace; a draggable divider (20–80%, double click for 50/50); pane headers with a focus indicator, so the shared toolbar and thumbnails always drive the focused pane; both panes render concurrently through `Engine::set_wanted_multi`.
- **Sign a PDF ("Firma")** (`src/sign.rs`, `src/pdf/sign_write.rs`, `src/ui/sign.rs`): draw a signature freehand or type it in a cursive / block stroke font, keep a library of signatures in `%LOCALAPPDATA%\fpdf\signatures.dat`, click on a page to place one, drag to move, pull the corner handle to resize, then **Salva PDF firmato…** writes `<name>_firmato.pdf` as a standards-compliant incremental update (classic and stream XRef, `/CropBox`, `/Rotate`, `/UserUnit`) with the ink embedded as resolution-independent vector paths. These are visual (ink) signatures, not cryptographic digital signatures.
- **Password-protected PDFs, still `std` only** (`src/pdf/crypto.rs`, `src/pdf/writer.rs`, `src/ui/password.rs`): opens documents encrypted with the Standard security handler (RC4 40/128-bit, AES-128, AES-256 — V1/R2 through V5/R6, crypt filters, `/EncryptMetadata`) using either the user or the owner password, and exports a protected copy (AES-256 by default, or AES-128) with permissions, a fresh `/ID` and random salts/IVs from `BCryptGenRandom`. MD5, RC4, SHA-2 and AES are implemented in-tree and tested against the RFC/NIST vectors.
- **Consumer-first GPUI desktop UI** (`src/ui/`): Atelier Paper light theme with optional Studio Ink dark mode (auto-follows system appearance), integrated platform titlebar & tab strip, clean Italian navigation/zoom toolbar, virtualized auto-following thumbnail sidebar, pointer-anchored `Ctrl+Wheel` zoom, click-drag panning, double-click zoom, drag-and-drop PDF opening, and native Open/Save/Reveal dialogs across Windows, macOS, and Linux.
- **Separated Developer Diagnostics Overlay** (`src/ui/diagnostics.rs`): completely hidden from everyday users by default; press `F12` or `Ctrl+Shift+D` (or set `PDFRS_DIAG=1`) to open a floating developer HUD with live FPS, UI render ms, tile avg/max ms, display-list ms, cache & RAM usage, worker queue/thread counts, PDF structure inspector, and quick benchmark document switcher.

- **Home & onboarding** (`src/app_state.rs`, `src/ui/home.rs`): launched without a file, the app lands on a Home screen with the recently opened documents (page-1 cover previews, pin, remove, search, resume at the last page) and, on a first run, a three-step welcome tour. State lives in `%LOCALAPPDATA%\fpdf\state.json` (hand-written JSON, atomic writes) with covers cached as raw RGBA in `thumbs\`; covers are read or rendered on background threads.
- **In-app updater** (`src/updater.rs`): non-blocking startup check against GitHub Releases (`Luca-Lucidera/fast-pdf`) with SemVer 2.0.0 comparison (ignoring drafts and prereleases), a titlebar update pill when a newer release is available, live download progress, SHA-256 verification against `SHA256SUMS.txt`, and platform-aware installation (Windows Inno Setup installer or portable zip self-replace, macOS `.app` bundle swap or Finder reveal, Linux binary replace or archive reveal).

## Download & Releases

Prebuilt binaries for **Windows (x64)**, **macOS (Apple Silicon)**, and **Linux (x64)** are published automatically via GitHub Actions on the [Releases](https://github.com/Luca-Lucidera/fast-pdf/releases) page whenever a `v*` tag is pushed:

- **Windows**: run `fpdf-<tag>-windows-x64-setup.exe` (per-user installer with optional `.pdf` association and `PATH`) or extract `fpdf-<tag>-windows-x64.zip` (portable).
- **macOS**: unzip `fpdf-<tag>-macos-arm64.zip` and move `FPDF.app` to `/Applications` (for unsigned builds, run `xattr -cr /Applications/FPDF.app` once if Gatekeeper blocks launch).
- **Linux**: extract `fpdf-<tag>-linux-x64.tar.gz` and run `./install.sh` to install into `~/.local/bin` with a `.desktop` entry.

To cut a new release:

```powershell
# 1. Update version in Cargo.toml
# 2. Commit, tag, and push:
git tag v0.1.0
git push origin v0.1.0
```

## Build & Run

```powershell
cargo build --release
.\target\release\fpdf.exe [file.pdf ...]
```

On Linux, install the system libraries required by GPUI before building:

```sh
sudo apt-get install -y pkg-config cmake libasound2-dev libfontconfig1-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev \
  libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libvulkan-dev \
  libssl-dev libzstd-dev
cargo build --release
./target/release/fpdf [file.pdf ...]
```

### Install & Set as Default PDF Viewer (Windows)

```powershell
# Builds release, installs to %LOCALAPPDATA%\Programs\fpdf, adds `fpdf` to the user PATH,
# creates a Start Menu shortcut, registers the .pdf file association, and opens Windows Default Apps directly to FPDF:
.\scripts\install-default-pdf.ps1

# Or register/unregister directly from the executable:
fpdf --register-default
fpdf --unregister-default
```

### CLI Modes

```powershell
fpdf --bench [--scale 1.5] [--threads 24]
fpdf --render-png file.pdf --pages 1-5 --scale 1.5 --out-dir out
fpdf --info file.pdf
fpdf --text file.pdf --page 1
fpdf --snap out.png --scene catalogo --settle --size 1440x900
fpdf --snap split.png --scene split --settle --size 1440x900
fpdf --snap firma.png --scene firma --settle   # also: firma-crea, firma-digita
fpdf --snap home.png --scene home --settle     # also: home-empty, onboarding, onboarding-2, onboarding-3
```

Headless scenes: `iron`, `domino`, `catalogo`, `tecniche`, `onda`, `zoom`, `tabs`, `split`, `password`, `proteggi`, `firma`, `firma-crea`, `firma-digita`, `home`, `home-empty`, `onboarding`, `onboarding-2`, `onboarding-3`.

Headless runs never read or write the user's state. Environment overrides for automation: `PDFRS_STATE_DIR` (state & thumbnail cache folder), `PDFRS_SIGNATURES=<file>` (signature library location), and `PDFRS_SIGN_SAVE_AS=<file.pdf>` (save the signed PDF there without showing the Save dialog).

### Password-Protected PDFs

`--info`, `--text` and `--render-png` accept `--password <pw>` (user or owner password; exit code 3 when it is missing or wrong). `--encrypt` writes a protected copy:

```powershell
fpdf --info protected.pdf --password secret
fpdf --encrypt in.pdf --out out.pdf --user-password secret `
    [--owner-password admin] [--algo aes256|aes128] [--no-print] [--no-copy] [--no-modify] [--no-annotate]
```

In the viewer, an encrypted document opens a password prompt automatically, and the **Proteggi** toolbar button exports the open document with a password (`<name>_protetto.pdf`).

### Keyboard Shortcuts

- `Ctrl+O` Open PDF · `Ctrl+F` Search · `Ctrl+C` Copy selected text · `Ctrl+A` Select all text on current page · `V` / `H` Select / Hand tool · `Ctrl+G` Jump to page · `Ctrl+B` Toggle thumbnails · `F12` / `Ctrl+Shift+D` Toggle Developer Diagnostics overlay
- `Alt+Home` Back to the Home screen · on Home: `Ctrl+F` search recents, `Esc` back to the open document
- `Ctrl+Wheel` Pointer-anchored zoom · `+`/`-` Zoom · `Ctrl+0` 100% · `W` Fit Width · `P` Fit Page
- Arrows / `PageUp` / `PageDown` / `Space` / `Home` / `End` Navigate
- `Ctrl+T` New tab · `Ctrl+W` Close tab · `Ctrl+Tab` / `Ctrl+PageDown` Next tab · `Ctrl+Shift+Tab` / `Ctrl+PageUp` Previous tab · `Ctrl+1`..`Ctrl+9` Go to tab 1..9 · middle click closes a tab
- `Ctrl+\` Toggle side-by-side split · `Ctrl+Shift+\` Toggle stacked split · `Ctrl+Alt+Left` / `Ctrl+Alt+Right` (or `Alt+Shift+Left` / `Alt+Shift+Right`) Focus the left/right pane, or snap the active tab to that side when the view is not split
- Drag a tab onto the workspace to snap it left/right (top/bottom near the edges) · drag the divider to resize, double click it for 50/50 · click or scroll inside a pane to focus it
- Sign Mode: `Delete` / `Backspace` Remove the selected signature · `Esc` Cancel placement / deselect

## Headless WebAssembly Build (`@fpdf/wasm`)

The pure-Rust PDF engine (`src/pdf/`, `src/png.rs`) also compiles headlessly to `wasm32-unknown-unknown` with zero GPUI or OS dependencies (`wasm/`):

```powershell
rustup target add wasm32-unknown-unknown
.\wasm\build.ps1       # or ./wasm/build.sh on Linux / macOS
```

This produces a self-contained ESM package in `wasm/dist/` (`fpdf_wasm.wasm`, `index.js`, `index.d.ts`, `worker.js`, `worker-client.js`) ready for browser Web Workers, Vite/Next.js, Node.js, or Bun. See [`wasm/README.md`](wasm/README.md) for the JS/TS API and fallback font registration.

## Acknowledgements

The typed-signature styles use the Hershey Script Simplex and Roman Simplex stroke fonts. The Hershey Fonts were originally created by Dr. A. V. Hershey while working at the U. S. National Bureau of Standards; the format of the font data was originally created by James Hurt, Cognition, Inc., 900 Technology Park Drive, Billerica, MA 01821.
