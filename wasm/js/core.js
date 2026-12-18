// Shared pure-JS runtime for fpdf_wasm.wasm (no Node-specific imports).

const textDecoder = new TextDecoder("utf-8");
const textEncoder = new TextEncoder();

export const ErrorCode = Object.freeze({
  OK: 0,
  PASSWORD_REQUIRED: 1,
  WRONG_PASSWORD: 2,
  UNSUPPORTED_ENCRYPTION: 3,
  OTHER: 4,
  INVALID_FORMAT: 5,
});

const ERROR_NAMES = [
  "OK",
  "PASSWORD_REQUIRED",
  "WRONG_PASSWORD",
  "UNSUPPORTED_ENCRYPTION",
  "OTHER",
  "INVALID_FORMAT",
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

/** @internal */
export async function instantiateFromResponse(resp, imports = {}) {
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

/** @internal */
export async function instantiateDirect(source, imports = {}) {
  if (source instanceof WebAssembly.Module) {
    return WebAssembly.instantiate(source, imports);
  }
  if (source instanceof ArrayBuffer || ArrayBuffer.isView(source)) {
    const bytes = ArrayBuffer.isView(source)
      ? new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
      : source;
    const { instance } = await WebAssembly.instantiate(bytes, imports);
    return instance;
  }
  if (typeof Response !== "undefined" && source instanceof Response) {
    const { instance } = await instantiateFromResponse(source, imports);
    return instance;
  }
  return null;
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

  /**
   * Sets the budget of the decoded-image cache shared by every document of this module
   * (default 256 MB). Least recently used images are evicted right away when over budget.
   *
   * @param {number} budgetMb
   */
  setImageCacheLimit(budgetMb) {
    this._exports.fpdf_set_image_cache_limit(Math.max(0, budgetMb | 0));
  }

  /** Bytes held by the shared decoded-image cache. */
  imageCacheBytes() {
    return this._exports.fpdf_image_cache_bytes() >>> 0;
  }

  /** Drops every decoded image of every document (also those kept from closed documents). */
  clearImageCache() {
    this._exports.fpdf_clear_image_cache();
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
    this._renderAnnotations = true;
  }

  _withAnnotations(options, fn) {
    const override = options?.annotations;
    if (override === undefined || override === this._renderAnnotations) {
      return fn();
    }
    this._exports.fpdf_set_render_annotations(this._handle, override ? 1 : 0);
    try {
      return fn();
    } finally {
      this._exports.fpdf_set_render_annotations(this._handle, this._renderAnnotations ? 1 : 0);
    }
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

  /** Returns metadata for the open document. */
  info() {
    this._assertOpen();
    if (!this._exports.fpdf_doc_info_json(this._handle)) {
      this._mod._throwLastError();
    }
    return JSON.parse(this._readResultText());
  }

  /**
   * Returns `{ width, height }` in PDF points for every page in a single WASM call.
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
   * @param {number} page
   * @param {number} [scale=1.0]
   * @param {{ copy?: boolean, annotations?: boolean }} [options]
   */
  renderPage(page, scale = 1.0, options = {}) {
    this._assertOpen();
    return this._withAnnotations(options, () => {
      if (!this._exports.fpdf_render_page(this._handle, page, scale)) {
        this._mod._throwLastError();
      }
      return this._readResultRgba(options.copy !== false);
    });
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
   * @param {{ copy?: boolean, annotations?: boolean }} [options]
   */
  renderTile(page, scale, x0, y0, x1, y1, options = {}) {
    this._assertOpen();
    return this._withAnnotations(options, () => {
      if (!this._exports.fpdf_render_tile(this._handle, page, scale, x0 | 0, y0 | 0, x1 | 0, y1 | 0)) {
        this._mod._throwLastError();
      }
      return this._readResultRgba(options.copy !== false);
    });
  }

  /**
   * Renders a fast thumbnail/preview fitting within `maxDim` pixels on its longest edge.
   *
   * @param {number} page
   * @param {number} [maxDim=320]
   * @param {{ copy?: boolean, annotations?: boolean }} [options]
   */
  renderPreview(page, maxDim = 320, options = {}) {
    this._assertOpen();
    return this._withAnnotations(options, () => {
      if (!this._exports.fpdf_render_preview(this._handle, page, maxDim | 0)) {
        this._mod._throwLastError();
      }
      return this._readResultRgba(options.copy !== false);
    });
  }

  /**
   * Renders a page directly onto an HTMLCanvasElement or OffscreenCanvas using a zero-copy ImageData view.
   *
   * @param {HTMLCanvasElement | OffscreenCanvas} canvas
   * @param {number} page
   * @param {number} [scale=1.0]
   * @param {{ annotations?: boolean }} [options]
   */
  renderToCanvas(canvas, page, scale = 1.0, options = {}) {
    const { width, height, rgba } = this.renderPage(page, scale, {
      copy: false,
      annotations: options.annotations,
    });
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Failed to acquire 2D canvas context");
    const data = rgba.buffer instanceof ArrayBuffer ? rgba : new Uint8ClampedArray(rgba);
    ctx.putImageData(new ImageData(data, width, height), 0, 0);
    return { width, height };
  }

  /**
   * Renders a full page directly into PNG bytes.
   *
   * @param {number} page
   * @param {number} [scale=1.0]
   * @param {{ annotations?: boolean }} [options]
   */
  renderPagePng(page, scale = 1.0, options = {}) {
    this._assertOpen();
    return this._withAnnotations(options, () => {
      if (!this._exports.fpdf_render_page_png(this._handle, page, scale)) {
        this._mod._throwLastError();
      }
      return this._readResultBytes(true);
    });
  }

  /**
   * Enables or disables rendering of annotation appearance streams (form widgets, stamps, etc.).
   * Enabled by default.
   *
   * @param {boolean} enabled
   */
  setRenderAnnotations(enabled) {
    this._assertOpen();
    this._renderAnnotations = Boolean(enabled);
    this._exports.fpdf_set_render_annotations(this._handle, this._renderAnnotations ? 1 : 0);
  }

  /**
   * Copies the specified 0-based page indices (in order; duplicates allowed) into a new standalone PDF.
   *
   * @param {ArrayLike<number>} pages
   * @returns {Uint8Array}
   */
  extractPages(pages) {
    this._assertOpen();
    const len = pages?.length ?? 0;
    if (len === 0) {
      throw new FpdfError(ErrorCode.OTHER, "at least one page index is required");
    }
    const byteLen = len * 4;
    const ptr = this._exports.fpdf_alloc(byteLen);
    try {
      const view = new Uint32Array(this._mod._memory.buffer, ptr, len);
      for (let i = 0; i < len; i++) {
        const idx = pages[i];
        if (!Number.isInteger(idx) || idx < 0) {
          throw new FpdfError(ErrorCode.OTHER, `invalid page index: ${idx}`);
        }
        view[i] = idx >>> 0;
      }
      if (!this._exports.fpdf_extract_pages(this._handle, ptr, len)) {
        this._mod._throwLastError();
      }
      return this._readResultBytes(true);
    } finally {
      this._exports.fpdf_free(ptr, byteLen);
    }
  }

  /**
   * Extracts clean UTF-8 plain text for `page`.
   *
   * @param {number} page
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
   * Configures the per-document display-list LRU cache limits and, with `imageBudgetMb`, the
   * budget of the decoded-image cache that all documents of the module share (default 256 MB).
   *
   * @param {{ maxPages?: number, budgetMb?: number, imageBudgetMb?: number }} limits
   */
  setCacheLimits({ maxPages = 16, budgetMb = 32, imageBudgetMb } = {}) {
    this._assertOpen();
    this._exports.fpdf_set_cache_limits(this._handle, maxPages | 0, budgetMb | 0);
    if (imageBudgetMb !== undefined) {
      this._mod.setImageCacheLimit(imageBudgetMb);
    }
  }

  /** Frees this document's cached display lists, text layouts, and decoded images while keeping it open. */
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
}

if (typeof Symbol !== "undefined" && typeof Symbol.dispose === "symbol") {
  FpdfDocument.prototype[Symbol.dispose] = function () {
    this.close();
  };
}
