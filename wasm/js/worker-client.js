// Main-thread async client for the fpdf Web Worker.
// Uses static `new Worker(new URL("./worker.js", import.meta.url), { type: "module" })` so
// Vite, Webpack 5, and Next.js Turbopack automatically bundle the worker from node_modules.

import { FpdfError } from "./core.js";

/**
 * Starts a dedicated Web Worker running `fpdf_wasm.wasm`.
 *
 * @param {{ workerUrl?: string | URL, wasmSource?: string | URL | ArrayBuffer | WebAssembly.Module }} [options]
 * @returns {Promise<FpdfWorkerClient>}
 */
export async function createFpdfWorker(options = {}) {
  const worker = options.workerUrl
    ? new Worker(options.workerUrl, { type: "module" })
    : new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
  const client = new FpdfWorkerClient(worker);
  const wasmSource =
    options.wasmSource instanceof URL ? options.wasmSource.href : options.wasmSource;
  try {
    await client._call("init", { wasmSource });
  } catch (err) {
    client.terminate();
    throw err;
  }
  return client;
}

export class FpdfWorkerClient {
  /** @param {Worker} worker */
  constructor(worker) {
    this._worker = worker;
    this._nextId = 1;
    /** @type {Map<number, { resolve: Function, reject: Function }>} */
    this._pending = new Map();

    worker.onmessage = (event) => {
      const { id, ok, result, error } = event.data;
      const entry = this._pending.get(id);
      if (!entry) return;
      this._pending.delete(id);
      if (ok) {
        entry.resolve(result);
      } else {
        entry.reject(new FpdfError(error.code, error.message));
      }
    };

    worker.onerror = (err) => {
      for (const entry of this._pending.values()) {
        entry.reject(err);
      }
      this._pending.clear();
    };
  }

  /** @internal */
  _call(type, payload, transfer = []) {
    const id = this._nextId++;
    return new Promise((resolve, reject) => {
      this._pending.set(id, { resolve, reject });
      this._worker.postMessage({ id, type, payload }, transfer);
    });
  }

  /**
   * Registers a TrueType fallback font inside the worker.
   *
   * @param {string | number} slot
   * @param {Uint8Array | ArrayBuffer} bytes
   */
  registerFallbackFont(slot, bytes) {
    const copy = bytes instanceof Uint8Array ? bytes.slice() : new Uint8Array(bytes.slice(0));
    return this._call("registerFallbackFont", { slot, bytes: copy }, [copy.buffer]);
  }

  /**
   * Opens a PDF inside the worker. Set `transfer: true` to transfer `bytes.buffer` zero-copy.
   *
   * @param {Uint8Array | ArrayBuffer} bytes
   * @param {{ password?: string, transfer?: boolean }} [options]
   * @returns {Promise<FpdfWorkerDocument>}
   */
  async open(bytes, options = {}) {
    const view = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
    const buf = options.transfer ? view : view.slice();
    const transfer =
      buf.byteOffset === 0 && buf.byteLength === buf.buffer.byteLength ? [buf.buffer] : [];
    const meta = await this._call("open", { bytes: buf, password: options.password }, transfer);
    return new FpdfWorkerDocument(this, meta.docId, meta.pageCount, meta.sizes, meta.info);
  }

  /**
   * Transfers an OffscreenCanvas into the worker for zero-copy repeated rendering via
   * `doc.renderToCanvas(canvasId, page, scale)`.
   *
   * @param {OffscreenCanvas} canvas
   * @returns {Promise<number>}
   */
  attachCanvas(canvas) {
    return this._call("attachCanvas", { canvas }, [canvas]);
  }

  /**
   * Releases a previously attached OffscreenCanvas inside the worker.
   *
   * @param {number} canvasId
   * @returns {Promise<boolean>}
   */
  detachCanvas(canvasId) {
    return this._call("detachCanvas", { canvasId });
  }

  /**
   * Sets the budget of the decoded-image cache shared by every document in the worker.
   *
   * @param {number} budgetMb
   */
  setImageCacheLimit(budgetMb) {
    return this._call("setImageCacheLimit", { budgetMb });
  }

  /** Drops every decoded image held by the worker. */
  clearImageCache() {
    return this._call("clearImageCache", {});
  }

  /** Bytes held by the worker's decoded-image cache. */
  imageCacheBytes() {
    return this._call("imageCacheBytes", {});
  }

  terminate() {
    this._worker.terminate();
    for (const entry of this._pending.values()) {
      entry.reject(new Error("fpdf worker terminated"));
    }
    this._pending.clear();
  }
}

export class FpdfWorkerDocument {
  constructor(client, docId, pageCount, sizes, info) {
    this._client = client;
    this._docId = docId;
    this.pageCount = pageCount;
    this.sizes = sizes;
    this.info = info;
    this._closed = false;
  }

  pageSize(page) {
    return this.sizes[page];
  }

  renderPage(page, scale = 1.0, options) {
    return this._client._call("renderPage", { docId: this._docId, page, scale, options });
  }

  renderTile(page, scale, x0, y0, x1, y1, options) {
    return this._client._call("renderTile", {
      docId: this._docId,
      page,
      scale,
      x0,
      y0,
      x1,
      y1,
      options,
    });
  }

  renderPreview(page, maxDim = 320, options) {
    return this._client._call("renderPreview", { docId: this._docId, page, maxDim, options });
  }

  async renderToCanvas(canvas, page, scale = 1.0, options) {
    if (typeof canvas === "number") {
      return this._client._call("renderToCanvas", {
        docId: this._docId,
        canvasId: canvas,
        page,
        scale,
        options,
      });
    }
    const { width, height, rgba } = await this.renderPage(page, scale, options);
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Failed to acquire 2D canvas context");
    const data =
      rgba.buffer instanceof ArrayBuffer
        ? new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.byteLength)
        : new Uint8ClampedArray(rgba);
    ctx.putImageData(new ImageData(data, width, height), 0, 0);
    return { width, height };
  }

  renderPagePng(page, scale = 1.0, options) {
    return this._client._call("renderPagePng", { docId: this._docId, page, scale, options });
  }

  setRenderAnnotations(enabled) {
    return this._client._call("setRenderAnnotations", {
      docId: this._docId,
      enabled: Boolean(enabled),
    });
  }

  extractPages(pages) {
    return this._client._call("extractPages", {
      docId: this._docId,
      pages: Array.from(pages),
    });
  }

  pageText(page) {
    return this._client._call("pageText", { docId: this._docId, page });
  }

  pageTextLayout(page) {
    return this._client._call("pageTextLayout", { docId: this._docId, page });
  }

  search(query, options) {
    return this._client._call("search", { docId: this._docId, query, options });
  }

  setCacheLimits(limits) {
    return this._client._call("setCacheLimits", { docId: this._docId, limits });
  }

  trimCaches() {
    return this._client._call("trimCaches", { docId: this._docId });
  }

  close() {
    if (this._closed) return Promise.resolve();
    this._closed = true;
    return this._client._call("close", { docId: this._docId });
  }
}
