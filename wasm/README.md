# `@fpdf/wasm` (Headless WebAssembly PDF Engine)

Pure-Rust, zero-dependency headless WebAssembly build of the `fpdf` PDF engine.
Works in browsers, Web Workers, Vite/Next.js, Node.js, Bun, and Deno.

## Build

Prerequisites: Rust toolchain with the `wasm32-unknown-unknown` target (`rustup target add wasm32-unknown-unknown`). No `wasm-pack` or `wasm-bindgen` required.

```powershell
# Windows
.\wasm\build.ps1

# Linux / macOS
./wasm/build.sh
```

Outputs a self-contained ESM package in `wasm/dist/`:
- `fpdf_wasm.wasm` (compiled engine, optionally with bundled SIL OFL `LiberationSans-Regular.ttf` fallback font)
- `index.js`, `index.d.ts` (main-thread / Node / Bun API)
- `worker.js`, `worker-client.js` (off-main-thread Web Worker runner & client)
- `package.json`

Pass `-NoBundledFont` (`--no-bundled-font` on Unix) to omit the 139 KB bundled fallback font if your host app registers its own fonts via `registerFallbackFont()`.

## Quick Start (Browser Web Worker - recommended for 300+ page previews)

```ts
import { createFpdfWorker } from "@fpdf/wasm/worker";

const worker = await createFpdfWorker();
const pdfBytes = new Uint8Array(await fetch("/annual-report-300.pdf").then((r) => r.arrayBuffer()));

// Opens the PDF and returns all 300 page sizes in milliseconds:
const doc = await worker.open(pdfBytes, { transfer: true });
console.log(doc.pageCount, doc.sizes[0]);

// Render only the pages currently visible in your virtualized scroller:
await doc.renderToCanvas(canvasEl, 0, window.devicePixelRatio * 1.25);

// Fast low-res thumbnails for a sidebar:
const thumb = await doc.renderPreview(0, 240);

// Full-document search with bounding boxes (in PDF points):
const hits = await doc.search("revenue");

await doc.close();
worker.terminate();
```

## Quick Start (Direct / Node.js / Bun / Headless PNG)

```ts
import { readFile, writeFile } from "node:fs/promises";
import { initFpdf } from "@fpdf/wasm";

const fpdf = await initFpdf();
const doc = fpdf.open(await readFile("annual-report-300.pdf"));

console.log("Pages:", doc.pageCount, doc.info());
console.log("Page 1 text:", doc.pageText(0));

const png = doc.renderPagePng(0, 1.5);
await writeFile("page-1.png", png);

doc.close();
```

## Fallback Fonts for Non-Embedded PDFs

By default, `fpdf-wasm` bundles `LiberationSans-Regular.ttf` (SIL OFL 1.1) so PDFs referencing Standard 14 Helvetica/Arial without embedding fonts render out of the box. You can register additional TrueType fonts (`glyf` outlines) at runtime for higher typographic fidelity:

```ts
fpdf.registerFallbackFont("sans-bold", sansBoldTtfBytes);
fpdf.registerFallbackFont("serif", serifTtfBytes);
fpdf.registerFallbackFont("mono", monoTtfBytes);
```

Supported slots: `sans`, `sans-bold`, `sans-italic`, `sans-bold-italic`, `serif`, `serif-bold`, `serif-italic`, `serif-bold-italic`, `mono`, `mono-bold`, `mono-italic`, `mono-bold-italic`, `symbol`, `dingbats`.
