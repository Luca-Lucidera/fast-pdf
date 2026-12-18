"use client";

// SSR-safe React 18/19 hooks and virtualized components for fpdf-wasm.
// Works directly in Next.js App Router (including imports from Server Components) with zero JSX build step.

import {
  createElement as h,
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";
import { initFpdf } from "./index.js";
import { createFpdfWorker } from "./worker-client.js";

/** @type {Map<string, Promise<any>>} */
const sharedWorkers = new Map();
/** @type {Map<string, Promise<any>>} */
const sharedModules = new Map();

function sourceKey(workerUrl, wasmSource) {
  const w = workerUrl instanceof URL ? workerUrl.href : typeof workerUrl === "string" ? workerUrl : "";
  const m = wasmSource instanceof URL ? wasmSource.href : typeof wasmSource === "string" ? wasmSource : "";
  if ((wasmSource && typeof wasmSource !== "string" && !(wasmSource instanceof URL)) ||
      (workerUrl && typeof workerUrl !== "string" && !(workerUrl instanceof URL))) {
    return null;
  }
  return `${w}|${m}`;
}

function wrapDirectDoc(rawDoc) {
  const sizes = rawDoc.pageSizes();
  const info = rawDoc.info();
  return {
    pageCount: rawDoc.pageCount,
    sizes,
    info,
    pageSize: (page) => sizes[page],
    renderPage: async (page, scale = 1.0, options) => rawDoc.renderPage(page, scale, options),
    renderTile: async (page, scale, x0, y0, x1, y1, options) =>
      rawDoc.renderTile(page, scale, x0, y0, x1, y1, options),
    renderPreview: async (page, maxDim = 320, options) =>
      rawDoc.renderPreview(page, maxDim, options),
    renderToCanvas: async (canvas, page, scale = 1.0, options) =>
      rawDoc.renderToCanvas(canvas, page, scale, options),
    renderPagePng: async (page, scale = 1.0, options) =>
      rawDoc.renderPagePng(page, scale, options),
    setRenderAnnotations: async (enabled) => {
      rawDoc.setRenderAnnotations(enabled);
      return true;
    },
    extractPages: async (pages) => rawDoc.extractPages(pages),
    pageText: async (page) => rawDoc.pageText(page),
    pageTextLayout: async (page) => rawDoc.pageTextLayout(page),
    search: async (query, opts) => rawDoc.search(query, opts),
    setCacheLimits: async (limits) => {
      rawDoc.setCacheLimits(limits);
      return true;
    },
    trimCaches: async () => {
      rawDoc.trimCaches();
      return true;
    },
    close: async () => {
      rawDoc.close();
    },
  };
}

async function getEngine({ useWorker = true, workerUrl, wasmSource } = {}) {
  const key = sourceKey(workerUrl, wasmSource);
  const canUseWorker = useWorker && typeof Worker !== "undefined";

  if (canUseWorker) {
    try {
      if (key !== null) {
        let p = sharedWorkers.get(key);
        if (!p) {
          p = createFpdfWorker({ workerUrl, wasmSource }).catch((err) => {
            sharedWorkers.delete(key);
            throw err;
          });
          sharedWorkers.set(key, p);
        }
        return { kind: "worker", client: await p, owned: false };
      }
      return {
        kind: "worker",
        client: await createFpdfWorker({ workerUrl, wasmSource }),
        owned: true,
      };
    } catch {
      // Fall back to main-thread WASM if Web Workers are blocked by CSP or bundler config.
    }
  }

  if (key !== null) {
    let p = sharedModules.get(key);
    if (!p) {
      p = initFpdf(wasmSource).catch((err) => {
        sharedModules.delete(key);
        throw err;
      });
      sharedModules.set(key, p);
    }
    return { kind: "direct", mod: await p };
  }
  return { kind: "direct", mod: await initFpdf(wasmSource) };
}

/**
 * Loads and opens a PDF document in a Web Worker (with automatic main-thread fallback).
 * Fully SSR-safe: stays idle during server rendering and loads on mount in the browser.
 *
 * @param {string | URL | Uint8Array | ArrayBuffer | null | undefined} source
 * @param {{
 *   password?: string,
 *   useWorker?: boolean,
 *   workerUrl?: string | URL,
 *   wasmSource?: string | URL | ArrayBuffer | WebAssembly.Module,
 *   fallbackFonts?: Record<string, Uint8Array | ArrayBuffer>,
 * }} [options]
 */
export function useFpdfDocument(source, options = {}) {
  const { password, useWorker = true, workerUrl, wasmSource, fallbackFonts } = options;
  const [state, setState] = useState({
    doc: null,
    pageCount: 0,
    sizes: [],
    info: null,
    loading: false,
    error: null,
    openMs: null,
    mode: null,
  });
  const [nonce, setNonce] = useState(0);

  const reload = useCallback(() => setNonce((n) => n + 1), []);

  useEffect(() => {
    if (source == null) {
      setState({
        doc: null,
        pageCount: 0,
        sizes: [],
        info: null,
        loading: false,
        error: null,
        openMs: null,
        mode: null,
      });
      return;
    }

    let cancelled = false;
    let openedDoc = null;
    let ownedWorker = null;
    const ac = new AbortController();

    const disposeResources = () => {
      if (ownedWorker) {
        const w = ownedWorker;
        ownedWorker = null;
        openedDoc = null;
        w.terminate();
      } else if (openedDoc) {
        const toClose = openedDoc;
        openedDoc = null;
        void toClose.close().catch(() => {});
      }
    };

    setState({
      doc: null,
      pageCount: 0,
      sizes: [],
      info: null,
      loading: true,
      error: null,
      openMs: null,
      mode: null,
    });

    (async () => {
      try {
        const engine = await getEngine({ useWorker, workerUrl, wasmSource });
        if (engine.kind === "worker" && engine.owned) {
          ownedWorker = engine.client;
        }
        if (cancelled) {
          disposeResources();
          return;
        }

        if (fallbackFonts) {
          for (const [slot, fontBytes] of Object.entries(fallbackFonts)) {
            if (engine.kind === "worker") {
              await engine.client.registerFallbackFont(slot, fontBytes);
            } else {
              engine.mod.registerFallbackFont(slot, fontBytes);
            }
            if (cancelled) {
              disposeResources();
              return;
            }
          }
        }

        let bytes;
        if (typeof source === "string" || source instanceof URL) {
          const resp = await fetch(source, { signal: ac.signal });
          if (!resp.ok) {
            throw new Error(`Failed to fetch PDF (${resp.status} ${resp.statusText})`);
          }
          bytes = new Uint8Array(await resp.arrayBuffer());
        } else if (source instanceof Uint8Array) {
          bytes = source;
        } else if (source instanceof ArrayBuffer) {
          bytes = new Uint8Array(source);
        } else if (ArrayBuffer.isView(source)) {
          bytes = new Uint8Array(source.buffer, source.byteOffset, source.byteLength);
        } else {
          throw new TypeError("Unsupported PDF source");
        }
        if (cancelled) {
          disposeResources();
          return;
        }

        const t0 = performance.now();
        const doc =
          engine.kind === "worker"
            ? await engine.client.open(bytes, {
                password,
                transfer: typeof source === "string" || source instanceof URL,
              })
            : wrapDirectDoc(engine.mod.open(bytes, { password }));
        const openMs = performance.now() - t0;

        openedDoc = doc;
        if (cancelled) {
          disposeResources();
          return;
        }

        setState({
          doc,
          pageCount: doc.pageCount,
          sizes: doc.sizes,
          info: doc.info,
          loading: false,
          error: null,
          openMs,
          mode: engine.kind,
        });
      } catch (err) {
        disposeResources();
        if (cancelled || err?.name === "AbortError") return;
        setState({
          doc: null,
          pageCount: 0,
          sizes: [],
          info: null,
          loading: false,
          error: err instanceof Error ? err : new Error(String(err)),
          openMs: null,
          mode: null,
        });
      }
    })();

    return () => {
      cancelled = true;
      ac.abort();
      disposeResources();
    };
  }, [source, password, useWorker, workerUrl, wasmSource, fallbackFonts, nonce]);

  return { ...state, reload };
}

function putRgbaOnCanvas(canvas, width, height, rgba) {
  if (canvas.width !== width) canvas.width = width;
  if (canvas.height !== height) canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  const data =
    rgba.buffer instanceof ArrayBuffer
      ? new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.byteLength)
      : new Uint8ClampedArray(rgba);
  ctx.putImageData(new ImageData(data, width, height), 0, 0);
}

/**
 * Renders a single PDF page onto a HiDPI `<canvas>`.
 * Visual styling is controlled via `className`, `canvasClassName`, and `highlightClassName`
 * (Tailwind-friendly: inline styles are limited to computed pixel dimensions and positioning).
 */
export function PdfPage({
  doc,
  page,
  scale = 1.0,
  maxDevicePixelRatio = 2,
  highlights,
  className,
  canvasClassName,
  highlightClassName,
  onRendered,
}) {
  const canvasRef = useRef(null);
  const onRenderedRef = useRef(onRendered);
  onRenderedRef.current = onRendered;
  const [rendered, setRendered] = useState(false);

  const sz = doc?.sizes?.[page];
  const cssW = sz ? Math.round(sz.width * scale) : undefined;
  const cssH = sz ? Math.round(sz.height * scale) : undefined;

  useEffect(() => {
    if (!doc) return;
    let cancelled = false;
    const dpr = Math.min(
      typeof window !== "undefined" ? window.devicePixelRatio || 1 : 1,
      maxDevicePixelRatio
    );
    const t0 = performance.now();

    doc
      .renderPage(page, scale * dpr)
      .then(({ width, height, rgba }) => {
        if (cancelled) return;
        const canvas = canvasRef.current;
        if (!canvas) return;
        putRgbaOnCanvas(canvas, width, height, rgba);
        setRendered(true);
        onRenderedRef.current?.({ page, width, height, ms: performance.now() - t0 });
      })
      .catch(() => {});

    return () => {
      cancelled = true;
    };
  }, [doc, page, scale, maxDevicePixelRatio]);

  return h(
    "div",
    {
      className,
      "data-fpdf-page": page + 1,
      "data-fpdf-rendered": rendered ? "true" : "false",
      style: {
        position: "relative",
        width: cssW,
        height: cssH,
        overflow: "hidden",
      },
    },
    h("canvas", {
      ref: canvasRef,
      className: canvasClassName,
      style: { display: "block", width: "100%", height: "100%" },
    }),
    highlights && highlights.length > 0
      ? highlights.map((r, i) =>
          h("div", {
            key: i,
            className: highlightClassName,
            style: highlightClassName
              ? {
                  position: "absolute",
                  left: r[0] * scale,
                  top: r[1] * scale,
                  width: Math.max(4, (r[2] - r[0]) * scale),
                  height: Math.max(6, (r[3] - r[1]) * scale),
                  pointerEvents: "none",
                }
              : {
                  position: "absolute",
                  left: r[0] * scale,
                  top: r[1] * scale,
                  width: Math.max(4, (r[2] - r[0]) * scale),
                  height: Math.max(6, (r[3] - r[1]) * scale),
                  background: "rgba(250, 204, 21, 0.42)",
                  border: "1px solid rgba(202, 138, 4, 0.75)",
                  borderRadius: 2,
                  pointerEvents: "none",
                },
          })
        )
      : null
  );
}

/**
 * Lazy-rendered thumbnail canvas using IntersectionObserver and `renderPreview()`.
 */
export function PdfThumbnail({ doc, page, maxDim = 180, className, canvasClassName, onClick }) {
  const wrapRef = useRef(null);
  const canvasRef = useRef(null);
  const [visible, setVisible] = useState(false);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el || typeof IntersectionObserver === "undefined") {
      setVisible(true);
      return;
    }
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          setVisible(true);
          io.disconnect();
        }
      },
      { rootMargin: "200px" }
    );
    io.observe(el);
    return () => io.disconnect();
  }, []);

  useEffect(() => {
    if (!visible || !doc) return;
    let cancelled = false;
    doc
      .renderPreview(page, maxDim)
      .then(({ width, height, rgba }) => {
        if (cancelled || !canvasRef.current) return;
        putRgbaOnCanvas(canvasRef.current, width, height, rgba);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [visible, doc, page, maxDim]);

  return h(
    "div",
    { ref: wrapRef, className, onClick },
    h("canvas", {
      ref: canvasRef,
      className: canvasClassName,
      style: { display: "block", maxWidth: "100%", height: "auto" },
    })
  );
}

/**
 * Virtualized continuous-scroll PDF viewer designed for 300+ page documents in React & Next.js.
 * Renders only pages inside the viewport + overscan, keeping memory and CPU minimal.
 * Style freely with Tailwind via `className`, `pageClassName`, `canvasClassName`, and `highlightClassName`.
 */
export const PdfViewer = forwardRef(function PdfViewer(
  {
    src,
    password,
    scale = 1.0,
    fitWidth = false,
    padding = 24,
    pageGap = 16,
    overscanPx = 700,
    maxDevicePixelRatio = 2,
    useWorker = true,
    workerUrl,
    wasmSource,
    fallbackFonts,
    initialPageSizes,
    initialPage = 1,
    highlights,
    className,
    pageClassName,
    canvasClassName,
    highlightClassName,
    onDocumentLoad,
    onPageChange,
    onError,
  },
  ref
) {
  const containerRef = useRef(null);
  const [viewport, setViewport] = useState({ width: 0, height: 800 });
  const [scrollTop, setScrollTop] = useState(0);
  const lastPageRef = useRef(initialPage);
  const initialScrolledRef = useRef(false);

  const onDocumentLoadRef = useRef(onDocumentLoad);
  onDocumentLoadRef.current = onDocumentLoad;
  const onPageChangeRef = useRef(onPageChange);
  onPageChangeRef.current = onPageChange;
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const { doc, sizes: loadedSizes, info, loading, error, openMs, mode } = useFpdfDocument(src, {
    password,
    useWorker,
    workerUrl,
    wasmSource,
    fallbackFonts,
  });

  const sizes = loadedSizes.length > 0 ? loadedSizes : initialPageSizes ?? [];

  useEffect(() => {
    if (doc && info) {
      onDocumentLoadRef.current?.({
        doc,
        pageCount: doc.pageCount,
        sizes: doc.sizes,
        info,
        openMs: openMs ?? 0,
      });
    }
  }, [doc, info, openMs]);

  useEffect(() => {
    if (error) {
      onErrorRef.current?.(error);
    }
  }, [error]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const update = () => {
      setViewport({ width: el.clientWidth, height: el.clientHeight });
    };
    update();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const effectiveScale = useMemo(() => {
    if (!fitWidth || viewport.width <= 0 || sizes.length === 0) return scale;
    const refW = sizes[0]?.width || 595;
    const avail = Math.max(200, viewport.width - padding * 2);
    return Math.min(3.0, Math.max(0.25, avail / refW));
  }, [fitWidth, viewport.width, sizes, padding, scale]);

  const layout = useMemo(() => {
    const n = sizes.length;
    const offsets = new Array(n);
    const widths = new Array(n);
    const heights = new Array(n);
    let y = padding;
    let maxWidth = 0;
    for (let i = 0; i < n; i++) {
      const w = Math.round(sizes[i].width * effectiveScale);
      const h = Math.round(sizes[i].height * effectiveScale);
      offsets[i] = y;
      widths[i] = w;
      heights[i] = h;
      if (w > maxWidth) maxWidth = w;
      y += h + pageGap;
    }
    return {
      offsets,
      widths,
      heights,
      totalHeight: n > 0 ? y - pageGap + padding : 0,
      minWidth: maxWidth > 0 ? maxWidth + padding * 2 : 0,
    };
  }, [sizes, effectiveScale, padding, pageGap]);

  const scrollToPage = useCallback(
    (page1Based) => {
      const el = containerRef.current;
      if (!el || layout.offsets.length === 0) return;
      const idx = Math.max(0, Math.min(layout.offsets.length - 1, (page1Based | 0) - 1));
      const y = Math.max(0, layout.offsets[idx] - padding);
      el.scrollTop = y;
      setScrollTop(y);
      if (lastPageRef.current !== idx + 1) {
        lastPageRef.current = idx + 1;
        onPageChangeRef.current?.(idx + 1);
      }
    },
    [layout.offsets, padding]
  );

  // Jump to initialPage once when layout (and container width for fitWidth) is ready.
  useEffect(() => {
    if (fitWidth && viewport.width <= 0) return;
    if (!initialScrolledRef.current && initialPage > 1 && layout.offsets.length >= initialPage) {
      initialScrolledRef.current = true;
      scrollToPage(initialPage);
    }
  }, [fitWidth, viewport.width, initialPage, layout.offsets.length, scrollToPage]);

  useImperativeHandle(
    ref,
    () => ({
      scrollToPage,
      search: (query, opts) => (doc ? doc.search(query, opts) : Promise.resolve([])),
      doc,
    }),
    [scrollToPage, doc]
  );

  const visiblePages = useMemo(() => {
    const n = layout.offsets.length;
    if (n === 0) return [];
    const viewTop = Math.max(0, scrollTop - overscanPx);
    const viewBottom = scrollTop + viewport.height + overscanPx;
    let lo = 0;
    let hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (layout.offsets[mid] + layout.heights[mid] < viewTop) {
        lo = mid + 1;
      } else {
        hi = mid;
      }
    }
    const out = [];
    for (let p = lo; p < n && layout.offsets[p] <= viewBottom; p++) {
      out.push(p);
    }
    return out;
  }, [layout, scrollTop, viewport.height, overscanPx]);

  const highlightsByPage = useMemo(() => {
    if (!highlights || highlights.length === 0) return null;
    const map = new Map();
    for (const hit of highlights) {
      let arr = map.get(hit.page);
      if (!arr) {
        arr = [];
        map.set(hit.page, arr);
      }
      for (const r of hit.rects) arr.push(r);
    }
    return map;
  }, [highlights]);

  const handleScroll = useCallback(
    (e) => {
      const top = e.currentTarget.scrollTop;
      setScrollTop(top);
      const n = layout.offsets.length;
      if (n === 0) return;
      const center = top + e.currentTarget.clientHeight * 0.35;
      let lo = 0;
      let hi = n - 1;
      while (lo < hi) {
        const mid = (lo + hi + 1) >> 1;
        if (layout.offsets[mid] <= center) lo = mid;
        else hi = mid - 1;
      }
      const pg = lo + 1;
      if (pg !== lastPageRef.current) {
        lastPageRef.current = pg;
        onPageChangeRef.current?.(pg);
      }
    },
    [layout.offsets]
  );

  return h(
    "div",
    {
      ref: containerRef,
      className,
      onScroll: handleScroll,
      "data-fpdf-loading": loading ? "true" : "false",
      "data-fpdf-pages": sizes.length,
      "data-fpdf-mode": mode ?? "",
      style: {
        position: "relative",
        overflow: "auto",
      },
    },
    sizes.length > 0
      ? h(
          "div",
          {
            style: {
              position: "relative",
              width: "100%",
              minWidth: layout.minWidth,
              height: layout.totalHeight,
            },
          },
          visiblePages.map((pageIdx) =>
            h(
              "div",
              {
                key: pageIdx,
                style: {
                  position: "absolute",
                  left: "50%",
                  transform: "translateX(-50%)",
                  top: layout.offsets[pageIdx],
                  width: layout.widths[pageIdx],
                  height: layout.heights[pageIdx],
                },
              },
              doc
                ? h(PdfPage, {
                    doc,
                    page: pageIdx,
                    scale: effectiveScale,
                    maxDevicePixelRatio,
                    highlights: highlightsByPage?.get(pageIdx),
                    className: pageClassName,
                    canvasClassName,
                    highlightClassName,
                  })
                : h("div", {
                    className: pageClassName,
                    "data-fpdf-page": pageIdx + 1,
                    style: pageClassName
                      ? { width: "100%", height: "100%" }
                      : { width: "100%", height: "100%", background: "#ffffff" },
                  })
            )
          )
        )
      : null
  );
});
