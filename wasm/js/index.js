// Zero-dependency ESM wrapper for fpdf_wasm.wasm.
// Works in browsers, Web Workers, Vite/Next.js, Node.js, Bun, and Deno.

const textDecoder = new TextDecoder("utf-8");
const textEncoder = new TextEncoder();

export const ErrorCode = Object.freeze({
  OK: 0,
  PASSWORD_REQUIRED: 1,
  WRONG_PASSWORD: 2,
  UNSUPPORTED_ENCRYPTION: 3,
  OTHER: 4,
});

const ERROR_NAMES = [
  "OK",
  "PASSWORD_REQUIRED",
  "WRONG_PASSWORD",
  "UNSUPPORTED_ENCRYPTION",
  "OTHER",
];

export const FallbackFontSlot = Object.freeze({
  sans: 0,
  "sans-bold": 1,
  "sans-italic": 2,
  "sans-bold-italic": 3,
  serif: 4,
  "serif-bold": 5,
  "serif-italic": 6,
  "serif-bold-italic": 7,
  mono: 8,
  "mono-bold": 9,
  "mono-italic": 10,
  "mono-bold-italic": 11,
  symbol: 12,
  dingbats: 13,
});

export class FpdfError extends Error {
  /**
   * @param {number} code
   * @param {string} message
   */
  constructor(code, message) {
    super(message || ERROR_NAMES[code] || "fpdf error");
    this.name = "FpdfError";
    this.code = code;
    this.codeName = ERROR_NAMES[code] || "OTHER";
  }
}

/**
 * Instantiates `fpdf_wasm.wasm` from a URL, path, Response, BufferSource, or WebAssembly.Module.
 * When omitted, loads `./fpdf_wasm.wasm` relative to this module.
 *
 * @param {string | URL | Response | ArrayBuffer | ArrayBufferView | WebAssembly.Module} [source]
 * @returns {Promise<FpdfModule>}
 */
export async function initFpdf(source) {
  const imports = {};
  let instance;

  if (source instanceof WebAssembly.Module) {
    instance = await WebAssembly.instantiate(source, imports);
  } else if (source instanceof ArrayBuffer || ArrayBuffer.isView(source)) {
    const bytes = ArrayBuffer.isView(source)
      ? new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
      : source;
    ({ instance } = await WebAssembly.instantiate(bytes, imports));
  } else if (typeof Response !== "undefined" && source instanceof Response) {
    ({ instance } = await instantiateFromResponse(source, imports));
  } else {
    const url = source == null ? new URL("./fpdf_wasm.wasm", import.meta.url) : source;
    const isFileUrl =
      (url instanceof URL && url.protocol === "file:") ||
      (typeof url === "string" && (url.startsWith("file://") || (!url.includes("://") && typeof process !== "undefined" && !!process.versions?.node)));

    if (isFileUrl && typeof process !== "undefined" && process.versions?.node) {
      const { readFile } = await import("node:fs/promises");
      const bytes = await readFile(url);
      ({ instance } = await WebAssembly.instantiate(bytes, imports));
    } else {
      const resp = await fetch(url);
      if (!resp.ok) {
        throw new Error(`Failed to fetch fpdf_wasm.wasm (${resp.status} ${resp.statusText})`);
      }
      ({ instance } = await instantiateFromResponse(resp, imports));
    }
  }

  return new FpdfModule(instance);
}

async function instantiateFromResponse(resp, imports) {
  if (typeof WebAssembly.instantiateStreaming === "function") {
    try {
      return await WebAssembly.instantiateStreaming(resp.clone(), imports);
    } catch {
      // Fall back to arrayBuffer() when MIME type is not application/wasm.
    }
  }
  const bytes = await resp.arrayBuffer();
  return WebAssembly.instantiate(bytes, imports);
}

function toBytes(input) {
  if (input instanceof Uint8Array) return input;
  if (input instanceof ArrayBuffer) return new Uint8Array(input);
  if (ArrayBuffer.isView(input)) {
    return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  }
  throw new TypeError("Expected Uint8Array, ArrayBuffer, or TypedArray");
}

export class FpdfModule {
  /** @param {WebAssembly.Instance} instance */
  constructor(instance) {
    this._instance = instance;
    this._exports = /** @type {any} */ (instance.exports);
    this._memory = /** @type {WebAssembly.Memory} */ (this._exports.memory);
  }

  /** @internal */
  _throwLastError() {
    const code = this._exports.fpdf_last_error_code();
    const ptr = this._exports.fpdf_last_error_ptr();
    const len = this._exports.fpdf_last_error_len();
    const msg = len > 0 ? textDecoder.decode(new Uint8Array(this._memory.buffer, ptr, len)) : "";
    throw new FpdfError(code, msg);
  }

  /** @internal */
  _copyIn(bytes) {
    const ptr = this._exports.fpdf_alloc(bytes.byteLength);
    if (bytes.byteLength > 0) {
      new Uint8Array(this._memory.buffer, ptr, bytes.byteLength).set(bytes);
    }
    return ptr;
  }

  /**
   * Registers a TrueType (`.ttf` with `glyf` outlines) fallback font for non-embedded PDF fonts.
   *
   * @param {keyof typeof FallbackFontSlot | number} slot
   * @param {Uint8Array | ArrayBuffer} fontBytes
   */
  registerFallbackFont(slot, fontBytes) {
    const slotId = typeof slot === "number" ? slot : FallbackFontSlot[slot];
    if (slotId === undefined) {
      throw new FpdfError(ErrorCode.OTHER, `Unknown fallback font slot: ${slot}`);
    }
    const bytes = toBytes(fontBytes);
    const ptr = this._copyIn(bytes);
    try {
      const ok = this._exports.fpdf_register_fallback_font(slotId, ptr, bytes.byteLength);
      if (!ok) this._throwLastError();
    } finally {
      this._exports.fpdf_free(ptr, bytes.byteLength);
    }
  }

  /**
   * Opens a PDF from raw bytes.
   *
   * @param {Uint8Array | ArrayBuffer} pdfBytes
   * @param {{ password?: string }} [options]
   * @returns {FpdfDocument}
   */
  open(pdfBytes, options = {}) {
    const bytes = toBytes(pdfBytes);
    // fpdf_open_with_password takes ownership of `pdfPtr` (zero extra copy inside WASM).
    const pdfPtr = this._copyIn(bytes);
    let pwPtr = 0;
    let pwLen = 0;
    if (options.password) {
      const pwBytes = textEncoder.encode(options.password);
      pwPtr = this._copyIn(pwBytes);
      pwLen = pwBytes.byteLength;
    }
    let handle = 0;
    try {
      handle = this._exports.fpdf_open_with_password(pdfPtr, bytes.byteLength, pwPtr, pwLen);
    } finally {
      if (pwLen > 0) {
        this._exports.fpdf_free(pwPtr, pwLen);
      }
    }
    if (handle === 0) {
      this._throwLastError();
    }
    return new FpdfDocument(this, handle);
  }

  /** Releases the internal WASM output staging buffer when idle. */
  releaseResultBuffer() {
    this._exports.fpdf_release_result();
  }
}

export class FpdfDocument {
  /**
   * @param {FpdfModule} mod
   * @param {number} handle
   */
  constructor(mod, handle) {
    this._mod = mod;
    this._exports = mod._exports;
    this._handle = handle;
    this._closed = false;
    this._pageCount = this._exports.fpdf_page_count(handle);
  }

  _assertOpen() {
    if (this._closed) {
      throw new FpdfError(ErrorCode.OTHER, "PDF document has been closed");
    }
  }

  get pageCount() {
    return this._pageCount;
  }

  get closed() {
    return this._closed;
  }

  /**
   * Returns metadata for the open document (version, pageCount, encrypted, title, author, etc.).
   */
  info() {
    this._assertOpen();
    if (!this._exports.fpdf_doc_info_json(this._handle)) {
      this._mod._throwLastError();
    }
    return JSON.parse(this._readResultText());
  }

  /**
   * Returns `{ width, height }` in PDF points for every page in a single WASM call.
   * Ideal for initializing virtualized scroll layouts on 300+ page documents.
   *
   * @returns {Array<{ width: number, height: number }>}
   */
  pageSizes() {
    this._assertOpen();
    const n = this._pageCount;
    const byteLen = n * 2 * 4;
    const ptr = this._exports.fpdf_alloc(byteLen);
    try {
      const count = this._exports.fpdf_page_sizes(this._handle, ptr);
      if (count === 0 && n > 0) this._mod._throwLastError();
      const view = new Float32Array(this._mod._memory.buffer, ptr, n * 2);
      const out = new Array(n);
      for (let i = 0; i < n; i++) {
        out[i] = { width: view[i * 2], height: view[i * 2 + 1] };
      }
      return out;
    } finally {
      this._exports.fpdf_free(ptr, byteLen);
    }
  }

  /**
   * Returns `{ width, height }` in PDF points for a single page (0-based).
   *
   * @param {number} page
   * @returns {{ width: number, height: number }}
   */
  pageSize(page) {
    this._assertOpen();
    const ptr = this._exports.fpdf_alloc(8);
    try {
      if (!this._exports.fpdf_page_size(this._handle, page, ptr, ptr + 4)) {
        this._mod._throwLastError();
      }
      const view = new Float32Array(this._mod._memory.buffer, ptr, 2);
      return { width: view[0], height: view[1] };
    } finally {
      this._exports.fpdf_free(ptr, 8);
    }
  }

  _readResultRgba(copy) {
    const ptr = this._exports.fpdf_result_ptr();
    const len = this._exports.fpdf_result_len();
    const width = this._exports.fpdf_result_width();
    const height = this._exports.fpdf_result_height();
    const view = new Uint8ClampedArray(this._mod._memory.buffer, ptr, len);
    return {
      width,
      height,
      rgba: copy ? new Uint8ClampedArray(view) : view,
    };
  }

  _readResultBytes(copy) {
    const ptr = this._exports.fpdf_result_ptr();
    const len = this._exports.fpdf_result_len();
    const view = new Uint8Array(this._mod._memory.buffer, ptr, len);
    return copy ? view.slice() : view;
  }

  _readResultText() {
    const ptr = this._exports.fpdf_result_ptr();
    const len = this._exports.fpdf_result_len();
    return textDecoder.decode(new Uint8Array(this._mod._memory.buffer, ptr, len));
  }

  /**
   * Renders a full page to straight RGBA8 pixels.
   *
   * @param {number} page 0-based page index
   * @param {number} [scale=1.0] pixels per PDF point (1.0 = 72 DPI, 1.5 = 108 DPI, 2.0 = 144 DPI)
   * @param {{ copy?: boolean }} [options] set `copy: false` for a zero-copy view valid until the next WASM call
   * @returns {{ width: number, height: number, rgba: Uint8ClampedArray }}
   */
  renderPage(page, scale = 1.0, options = {}) {
    this._assertOpen();
    if (!this._exports.fpdf_render_page(this._handle, page, scale)) {
      this._mod._throwLastError();
    }
    return this._readResultRgba(options.copy !== false);
  }

  /**
   * Renders a rectangular pixel tile `[x0, y0, x1, y1)` of `page` at `scale`.
   *
   * @param {number} page
   * @param {number} scale
   * @param {number} x0
   * @param {number} y0
   * @param {number} x1
   * @param {number} y1
   * @param {{ copy?: boolean }} [options]
   * @returns {{ width: number, height: number, rgba: Uint8ClampedArray }}
   */
  renderTile(page, scale, x0, y0, x1, y1, options = {}) {
    this._assertOpen();
    if (!this._exports.fpdf_render_tile(this._handle, page, scale, x0 | 0, y0 | 0, x1 | 0, y1 | 0)) {
      this._mod._throwLastError();
    }
    return this._readResultRgba(options.copy !== false);
  }

  /**
   * Renders a fast thumbnail/preview fitting within `maxDim` pixels on its longest edge.
   *
   * @param {number} page
   * @param {number} [maxDim=320]
   * @param {{ copy?: boolean }} [options]
   * @returns {{ width: number, height: number, rgba: Uint8ClampedArray }}
   */
  renderPreview(page, maxDim = 320, options = {}) {
    this._assertOpen();
    if (!this._exports.fpdf_render_preview(this._handle, page, maxDim | 0)) {
      this._mod._throwLastError();
    }
    return this._readResultRgba(options.copy !== false);
  }

  /**
   * Renders a page directly onto an HTMLCanvasElement or OffscreenCanvas using a zero-copy ImageData view.
   *
   * @param {HTMLCanvasElement | OffscreenCanvas} canvas
   * @param {number} page
   * @param {number} [scale=1.0]
   * @returns {{ width: number, height: number }}
   */
  renderToCanvas(canvas, page, scale = 1.0) {
    const { width, height, rgba } = this.renderPage(page, scale, { copy: false });
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Failed to acquire 2D canvas context");
    // Copy into ImageData only if backed by a SharedArrayBuffer (ImageData rejects SAB views).
    const data = rgba.buffer instanceof ArrayBuffer ? rgba : new Uint8ClampedArray(rgba);
    ctx.putImageData(new ImageData(data, width, height), 0, 0);
    return { width, height };
  }

  /**
   * Renders a full page directly into PNG bytes (ideal for Node/Bun/server-side previews).
   *
   * @param {number} page
   * @param {number} [scale=1.0]
   * @returns {Uint8Array}
   */
  renderPagePng(page, scale = 1.0) {
    this._assertOpen();
    if (!this._exports.fpdf_render_page_png(this._handle, page, scale)) {
      this._mod._throwLastError();
    }
    return this._readResultBytes(true);
  }

  /**
   * Extracts clean UTF-8 plain text for `page`.
   *
   * @param {number} page
   * @returns {string}
   */
  pageText(page) {
    this._assertOpen();
    if (!this._exports.fpdf_page_text(this._handle, page)) {
      this._mod._throwLastError();
    }
    return this._readResultText();
  }

  /**
   * Extracts positioned text lines and bounding boxes (in PDF points, y down) for `page`.
   *
   * @param {number} page
   * @returns {{ lines: Array<{ text: string, rect: [number, number, number, number], fontSize: number, origin: [number, number], dir: [number, number] }> }}
   */
  pageTextLayout(page) {
    this._assertOpen();
    if (!this._exports.fpdf_page_text_layout(this._handle, page)) {
      this._mod._throwLastError();
    }
    return JSON.parse(this._readResultText());
  }

  /**
   * Searches text across pages `[startPage, endPage)` (default: entire document).
   *
   * @param {string} query
   * @param {{ startPage?: number, endPage?: number, caseSensitive?: boolean, maxMatches?: number }} [options]
   * @returns {Array<{ page: number, start: number, end: number, rects: Array<[number, number, number, number]>, snippet: string }>}
   */
  search(query, options = {}) {
    this._assertOpen();
    if (!query) return [];
    const qBytes = textEncoder.encode(query);
    const qPtr = this._mod._copyIn(qBytes);
    try {
      const ok = this._exports.fpdf_search(
        this._handle,
        qPtr,
        qBytes.byteLength,
        options.startPage ?? 0,
        options.endPage ?? 0,
        options.caseSensitive ? 1 : 0,
        options.maxMatches ?? 500
      );
      if (!ok) this._mod._throwLastError();
      return JSON.parse(this._readResultText());
    } finally {
      this._exports.fpdf_free(qPtr, qBytes.byteLength);
    }
  }

  /**
   * Configures the per-document display-list LRU cache limits.
   *
   * @param {{ maxPages?: number, budgetMb?: number }} limits
   */
  setCacheLimits({ maxPages = 16, budgetMb = 32 } = {}) {
    this._assertOpen();
    this._exports.fpdf_set_cache_limits(this._handle, maxPages | 0, budgetMb | 0);
  }

  /** Frees cached display lists, text layouts, and decoded images while keeping the document open. */
  trimCaches() {
    this._assertOpen();
    this._exports.fpdf_trim_caches(this._handle);
  }

  /** Closes the document and releases all associated WASM memory. */
  close() {
    if (!this._closed) {
      this._closed = true;
      this._exports.fpdf_close(this._handle);
    }
  }

  [Symbol.dispose]() {
    this.close();
  }
}
