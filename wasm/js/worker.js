// Web Worker entry point for off-main-thread PDF parsing, rendering, and search.
// Uses Transferable ArrayBuffers so RGBA pixel data moves to the main thread with zero copy.

import { initFpdf } from "./index.js";

/** @type {import("./index.js").FpdfModule | null} */
let mod = null;
/** @type {Map<number, import("./index.js").FpdfDocument>} */
const docs = new Map();
/** @type {Map<number, OffscreenCanvas>} */
const canvases = new Map();
let nextDocId = 1;
let nextCanvasId = 1;

self.onmessage = async (event) => {
  const { id, type, payload } = event.data;
  try {
    let result;
    /** @type {Transferable[]} */
    const transfer = [];

    switch (type) {
      case "init": {
        mod = await initFpdf(payload?.wasmSource);
        result = true;
        break;
      }
      case "setImageCacheLimit": {
        ensureMod();
        mod.setImageCacheLimit(payload.budgetMb);
        result = true;
        break;
      }
      case "clearImageCache": {
        ensureMod();
        mod.clearImageCache();
        result = true;
        break;
      }
      case "imageCacheBytes": {
        ensureMod();
        result = mod.imageCacheBytes();
        break;
      }
      case "registerFallbackFont": {
        ensureMod();
        mod.registerFallbackFont(payload.slot, payload.bytes);
        result = true;
        break;
      }
      case "open": {
        ensureMod();
        const doc = mod.open(payload.bytes, { password: payload.password });
        const docId = nextDocId++;
        docs.set(docId, doc);
        result = {
          docId,
          pageCount: doc.pageCount,
          sizes: doc.pageSizes(),
          info: doc.info(),
        };
        break;
      }
      case "attachCanvas": {
        const canvasId = nextCanvasId++;
        canvases.set(canvasId, payload.canvas);
        result = canvasId;
        break;
      }
      case "detachCanvas": {
        canvases.delete(payload.canvasId);
        result = true;
        break;
      }
      case "renderPage": {
        const doc = getDoc(payload.docId);
        const frame = doc.renderPage(payload.page, payload.scale, {
          copy: true,
          annotations: payload.options?.annotations,
        });
        transfer.push(frame.rgba.buffer);
        result = frame;
        break;
      }
      case "renderTile": {
        const doc = getDoc(payload.docId);
        const frame = doc.renderTile(
          payload.page,
          payload.scale,
          payload.x0,
          payload.y0,
          payload.x1,
          payload.y1,
          { copy: true, annotations: payload.options?.annotations }
        );
        transfer.push(frame.rgba.buffer);
        result = frame;
        break;
      }
      case "renderPreview": {
        const doc = getDoc(payload.docId);
        const frame = doc.renderPreview(payload.page, payload.maxDim, {
          copy: true,
          annotations: payload.options?.annotations,
        });
        transfer.push(frame.rgba.buffer);
        result = frame;
        break;
      }
      case "renderToCanvas": {
        const doc = getDoc(payload.docId);
        const canvas = canvases.get(payload.canvasId);
        if (!canvas) {
          throw new Error(`Invalid or detached OffscreenCanvas id: ${payload.canvasId}`);
        }
        result = doc.renderToCanvas(canvas, payload.page, payload.scale, payload.options);
        break;
      }
      case "renderPagePng": {
        const doc = getDoc(payload.docId);
        const png = doc.renderPagePng(payload.page, payload.scale, payload.options);
        transfer.push(png.buffer);
        result = png;
        break;
      }
      case "setRenderAnnotations": {
        getDoc(payload.docId).setRenderAnnotations(payload.enabled);
        result = true;
        break;
      }
      case "extractPages": {
        const bytes = getDoc(payload.docId).extractPages(payload.pages);
        transfer.push(bytes.buffer);
        result = bytes;
        break;
      }
      case "pageText": {
        result = getDoc(payload.docId).pageText(payload.page);
        break;
      }
      case "pageTextLayout": {
        result = getDoc(payload.docId).pageTextLayout(payload.page);
        break;
      }
      case "search": {
        result = getDoc(payload.docId).search(payload.query, payload.options);
        break;
      }
      case "setCacheLimits": {
        getDoc(payload.docId).setCacheLimits(payload.limits);
        result = true;
        break;
      }
      case "trimCaches": {
        getDoc(payload.docId).trimCaches();
        result = true;
        break;
      }
      case "close": {
        const doc = docs.get(payload.docId);
        if (doc) {
          doc.close();
          docs.delete(payload.docId);
        }
        result = true;
        break;
      }
      default:
        throw new Error(`Unknown worker command: ${type}`);
    }

    self.postMessage({ id, ok: true, result }, transfer);
  } catch (err) {
    self.postMessage({
      id,
      ok: false,
      error: {
        message: err?.message ?? String(err),
        code: err?.code ?? 4,
        codeName: err?.codeName ?? "OTHER",
      },
    });
  }
};

function ensureMod() {
  if (!mod) throw new Error("fpdf worker not initialized");
}

function getDoc(docId) {
  const doc = docs.get(docId);
  if (!doc) throw new Error(`Invalid or closed document id: ${docId}`);
  return doc;
}
