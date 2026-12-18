# `fpdf-wasm` (Headless WebAssembly PDF Engine)

Pure-Rust, zero-dependency headless WebAssembly build of the `fpdf` PDF engine.
Works in browsers, Web Workers, Next.js, Vite, Webpack, Node.js, Bun, and Deno.

> **Using an AI coding assistant / LLM?** Point it to [`llms.txt`](./llms.txt) (also bundled in the npm package at `node_modules/fpdf-wasm/llms.txt` and importable via `fpdf-wasm/llms.txt`) for a compact, complete API reference, recipes, and pitfalls.

## Install

```bash
npm install fpdf-wasm
```

Or install directly from a GitHub Release tarball before publishing to npm:

```bash
npm install https://github.com/Luca-Lucidera/fast-pdf/releases/download/v0.1.0/fpdf-wasm-v0.1.0.tgz
```

## Quick Start (Next.js App Router & React - SSR-safe)

`fpdf-wasm/react` ships with `"use client"` and zero SSR-unsafe globals, so you can render `<PdfViewer />` directly from a Next.js Server Component or Client Component:

```tsx
// app/documents/[id]/page.tsx (Next.js Server Component)
import { PdfViewer } from "fpdf-wasm/react";

export default function DocumentPage() {
  return (
    <PdfViewer
      src="/annual-report-300.pdf"
      fitWidth
      className="h-screen bg-slate-200"
      pageClassName="bg-white shadow-md"
      highlightClassName="bg-yellow-300/45 border border-yellow-600/75 rounded-xs"
    />
  );
}
```

For **zero-CLS SSR** (pre-computing all 300 page sizes on the server in ~6 ms so the initial HTML already has the exact layout height, with zero `next.config` changes required), pass `initialPageSizes`:

```tsx
import { readFile } from "node:fs/promises";
import { initFpdf } from "fpdf-wasm";
import { PdfViewer } from "fpdf-wasm/react";

export default async function DocumentPage() {
  const fpdf = await initFpdf();
  const doc = fpdf.open(await readFile("public/annual-report-300.pdf"));
  const initialPageSizes = doc.pageSizes();
  doc.close();

  return (
    <PdfViewer
      src="/annual-report-300.pdf"
      initialPageSizes={initialPageSizes}
      fitWidth
      className="h-screen bg-slate-200"
      pageClassName="bg-white shadow-md"
    />
  );
}
```

Custom UI with hooks (`useFpdfDocument`, `PdfPage`, `PdfThumbnail`):

```tsx
"use client";
import { useFpdfDocument, PdfPage } from "fpdf-wasm/react";

export function CustomPreview({ url }: { url: string }) {
  const { doc, pageCount, loading, error } = useFpdfDocument(url);
  if (loading) return <p>Loading...</p>;
  if (error) return <p>{error.message}</p>;
  return <PdfPage doc={doc} page={0} scale={1.5} />;
}
```

## Quick Start (Browser Web Worker - framework-agnostic)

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
- `react.js`, `react.d.ts` (SSR-safe `"use client"` React 18/19 & Next.js components)
- `package.json`, `README.md`, `llms.txt`, `LICENSE_LIBERATION`

To pack a tarball or publish to npm:

```bash
cd wasm/dist
npm pack              # creates fpdf-wasm-0.1.0.tgz
npm publish --access public
```

Pass `-NoBundledFont` (`--no-bundled-font` on Unix) to omit the 139 KB bundled fallback font if your host app registers its own fonts via `registerFallbackFont()`.

The engine is built with WebAssembly SIMD (`-C target-feature=+simd128`), which roughly halves JPEG decoding and image drawing time. Every current browser, Node.js, Bun and Deno support it. To target older runtimes (e.g. Safari before 16.4), pass `-NoSimd` (`--no-simd` on Unix). Both builds render identical pixels.

## Memory: Decoded-Image Cache

Decoded images live in one LRU cache that every document of a module (or worker) shares. Its default budget is 256 MB. If the same file is opened again, its images are not decoded a second time. To manage the cache:
- `fpdf.setImageCacheLimit(mb)` (or `doc.setCacheLimits({ imageBudgetMb })`) changes the budget and evicts at once.
- `doc.trimCaches()` drops one document's images.
- `fpdf.clearImageCache()` drops them all, including images kept from closed documents.
- `fpdf.imageCacheBytes()` reports how many bytes the cache holds.

Worker clients have the same methods as promises.

## Fallback Fonts for Non-Embedded PDFs

By default, `fpdf-wasm` bundles `LiberationSans-Regular.ttf` (SIL OFL 1.1) so PDFs referencing Standard 14 Helvetica/Arial without embedding fonts render out of the box. You can register additional TrueType fonts (`glyf` outlines) at runtime for higher typographic fidelity:

```ts
fpdf.registerFallbackFont("sans-bold", sansBoldTtfBytes);
fpdf.registerFallbackFont("serif", serifTtfBytes);
fpdf.registerFallbackFont("mono", monoTtfBytes);
```

Supported slots: `sans`, `sans-bold`, `sans-italic`, `sans-bold-italic`, `serif`, `serif-bold`, `serif-italic`, `serif-bold-italic`, `mono`, `mono-bold`, `mono-italic`, `mono-bold-italic`, `symbol`, `dingbats`.
