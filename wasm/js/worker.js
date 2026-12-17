// Web Worker entry point for off-main-thread PDF parsing, rendering, and search.
// Uses Transferable ArrayBuffers so RGBA pixel data moves to the main thread with zero copy.

import { initFpdf } from "./index.js";

/** @type {import("./index.js").FpdfModule | null} */
let mod = null;
/** @type {Map<number, import("./index.js").FpdfDocument>} */
const docs = new Map();
let nextDocId = 1;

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
      case "renderPage": {
        const doc = getDoc(payload.docId);
        const frame = doc.renderPage(payload.page, payload.scale, { copy: true });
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
          { copy: true }
        );
        transfer.push(frame.rgba.buffer);
        result = frame;
        break;
      }
      case "renderPreview": {
        const doc = getDoc(payload.docId);
        const frame = doc.renderPreview(payload.page, payload.maxDim, { copy: true });
        transfer.push(frame.rgba.buffer);
        result = frame;
        break;
      }
      case "renderPagePng": {
        const doc = getDoc(payload.docId);
        const png = doc.renderPagePng(payload.page, payload.scale);
        transfer.push(png.buffer);
        result = png;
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
