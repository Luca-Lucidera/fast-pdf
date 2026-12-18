// Browser / Web Worker / bundler-safe ESM entry point for fpdf-wasm (zero node:* imports).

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

/**
 * Instantiates `fpdf_wasm.wasm` from a URL, Response, BufferSource, or WebAssembly.Module.
 * When omitted, resolves `./fpdf_wasm.wasm` relative to this module (statically analyzable by
 * Vite, Webpack 5, Next.js Turbopack, Rollup, and esbuild).
 *
 * @param {string | URL | Response | ArrayBuffer | ArrayBufferView | WebAssembly.Module} [source]
 * @returns {Promise<FpdfModule>}
 */
export async function initFpdf(source) {
  const direct = await instantiateDirect(source);
  if (direct) {
    return new FpdfModule(direct);
  }

  const url = source == null ? new URL("./fpdf_wasm.wasm", import.meta.url) : source;
  const resp = await fetch(url);
  if (!resp.ok) {
    throw new Error(`Failed to fetch fpdf_wasm.wasm (${resp.status} ${resp.statusText})`);
  }
  const { instance } = await instantiateFromResponse(resp);
  return new FpdfModule(instance);
}
