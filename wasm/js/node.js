// Node.js / Bun ESM entry point for fpdf-wasm (supports local file paths and file:// URLs).

import { readFile } from "node:fs/promises";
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

  const target = source == null ? new URL("./fpdf_wasm.wasm", import.meta.url) : source;
  const isRemote =
    (target instanceof URL && (target.protocol === "http:" || target.protocol === "https:")) ||
    (typeof target === "string" && (target.startsWith("http://") || target.startsWith("https://")));

  if (isRemote) {
    const resp = await fetch(target);
    if (!resp.ok) {
      throw new Error(`Failed to fetch fpdf_wasm.wasm (${resp.status} ${resp.statusText})`);
    }
    const { instance } = await instantiateFromResponse(resp);
    return new FpdfModule(instance);
  }

  const bytes = await readFile(target);
  const { instance } = await WebAssembly.instantiate(bytes);
  return new FpdfModule(instance);
}
