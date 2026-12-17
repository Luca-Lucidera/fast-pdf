# `fpdf-wasm` (Headless WebAssembly PDF Engine)

Pure-Rust, zero-dependency headless WebAssembly build of the `fpdf` PDF engine.
Works in browsers, Web Workers, Next.js, Vite, Webpack, Node.js, Bun, and Deno.

## Install

```bash
npm install fpdf-wasm
```

Or install directly from a GitHub Release tarball before publishing to npm:

```bash
npm install https://github.com/Luca-Lucidera/fast-pdf/releases/download/v0.1.0/fpdf-wasm-v0.1.0.tgz
```

## Quick Start (Browser Web Worker - recommended for 300+ page previews)

```ts
import { createFpdfWorker } from "fpdf-wasm/worker";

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
import { initFpdf } from "fpdf-wasm";

const fpdf = await initFpdf();
const doc = fpdf.open(await readFile("annual-report-300.pdf"));

console.log("Pages:", doc.pageCount, doc.info());
console.log("Page 1 text:", doc.pageText(0));

const png = doc.renderPagePng(0, 1.5);
await writeFile("page-1.png", png);

doc.close();
```

## Build & Pack / Publish from Source

Prerequisites: Rust toolchain with the `wasm32-unknown-unknown` target (`rustup target add wasm32-unknown-unknown`). No `wasm-pack` or `wasm-bindgen` required.

```powershell
# Windows
.\wasm\build.ps1

# Linux / macOS
./wasm/build.sh
```

This produces a publish-ready npm package in `wasm/dist/`:
- `fpdf_wasm.wasm` (compiled engine, with optional bundled SIL OFL `LiberationSans-Regular.ttf`)
- `index.js`, `node.js`, `core.js`, `index.d.ts` (conditional browser/Node ESM exports)
- `worker.js`, `worker-client.js`, `worker.d.ts` (bundler-friendly Web Worker client)
- `package.json`, `README.md`, `LICENSE_LIBERATION`

To pack a tarball or publish to npm:

```bash
cd wasm/dist
npm pack              # creates fpdf-wasm-0.1.0.tgz
npm publish --access public
```

Pass `-NoBundledFont` (`--no-bundled-font` on Unix) to omit the 139 KB bundled fallback font if your host app registers its own fonts via `registerFallbackFont()`.

## Fallback Fonts for Non-Embedded PDFs

By default, `fpdf-wasm` bundles `LiberationSans-Regular.ttf` (SIL OFL 1.1) so PDFs referencing Standard 14 Helvetica/Arial without embedding fonts render out of the box. You can register additional TrueType fonts (`glyf` outlines) at runtime for higher typographic fidelity:

```ts
fpdf.registerFallbackFont("sans-bold", sansBoldTtfBytes);
fpdf.registerFallbackFont("serif", serifTtfBytes);
fpdf.registerFallbackFont("mono", monoTtfBytes);
```

Supported slots: `sans`, `sans-bold`, `sans-italic`, `sans-bold-italic`, `serif`, `serif-bold`, `serif-italic`, `serif-bold-italic`, `mono`, `mono-bold`, `mono-italic`, `mono-bold-italic`, `symbol`, `dingbats`.
