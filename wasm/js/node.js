// Node.js / Bun ESM entry point for fpdf-wasm (supports local file paths, file:// URLs,
// and Next.js / Webpack / Turbopack server bundles with zero config).

import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  FpdfModule,
  instantiateDirect,
  instantiateFromResponse,
} from "./core.js";

export {
  ErrorCode,
  FallbackFontSlot,
  FpdfDocument,
  FpdfError,
  FpdfModule,
} from "./core.js";

async function readDefaultWasmBytes() {
  const defaultUrl = new URL("./fpdf_wasm.wasm", import.meta.url);
  const href =
    typeof defaultUrl === "string"
      ? defaultUrl
      : defaultUrl && typeof defaultUrl === "object" && typeof defaultUrl.href === "string"
        ? defaultUrl.href
        : "";

  const candidates = [];
  if (href.startsWith("file:")) {
    const p = fileURLToPath(href);
    candidates.push(p);
    // Next.js Webpack server bundles rewrite `new URL(..., import.meta.url)` to
    // `file:///_next/static/media/...` which lives under `<cwd>/.next/static/...`.
    const nextIdx = p.replace(/\\/g, "/").indexOf("/_next/");
    if (nextIdx !== -1) {
      candidates.push(path.join(process.cwd(), ".next", p.slice(nextIdx + "/_next/".length)));
    }
  } else if (href) {
    if (href.startsWith("/_next/")) {
      candidates.push(path.join(process.cwd(), ".next", href.slice("/_next/".length)));
    }
    candidates.push(href);
  }

  try {
    const req = createRequire(import.meta.url);
    candidates.push(req.resolve("fpdf-wasm/fpdf_wasm.wasm"));
  } catch {}
  candidates.push(path.join(process.cwd(), "node_modules", "fpdf-wasm", "fpdf_wasm.wasm"));

  let lastErr;
  for (const cand of candidates) {
    try {
      return await readFile(cand);
    } catch (err) {
      lastErr = err;
    }
  }
  throw lastErr ?? new Error("Unable to locate fpdf_wasm.wasm");
}

/**
 * Instantiates `fpdf_wasm.wasm` in Node.js or Bun from a local file path, URL, Response,
 * BufferSource, or WebAssembly.Module. Defaults to the bundled `./fpdf_wasm.wasm`.
 *
 * @param {string | URL | Response | ArrayBuffer | ArrayBufferView | WebAssembly.Module} [source]
 * @returns {Promise<FpdfModule>}
 */
export async function initFpdf(source) {
  const direct = await instantiateDirect(source);
  if (direct) {
    return new FpdfModule(direct);
  }

  if (source == null) {
    const bytes = await readDefaultWasmBytes();
    const { instance } = await WebAssembly.instantiate(bytes);
    return new FpdfModule(instance);
  }

  const href =
    typeof source === "string"
      ? source
      : source && typeof source === "object" && typeof source.href === "string"
        ? source.href
        : null;

  if (href && (href.startsWith("http://") || href.startsWith("https://"))) {
    const resp = await fetch(href);
    if (!resp.ok) {
      throw new Error(`Failed to fetch fpdf_wasm.wasm (${resp.status} ${resp.statusText})`);
    }
    const { instance } = await instantiateFromResponse(resp);
    return new FpdfModule(instance);
  }

  const filePath = href && href.startsWith("file:") ? fileURLToPath(href) : (href ?? source);
  const bytes = await readFile(filePath);
  const { instance } = await WebAssembly.instantiate(bytes);
  return new FpdfModule(instance);
}
