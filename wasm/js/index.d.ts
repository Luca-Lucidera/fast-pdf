export declare const ErrorCode: {
  readonly OK: 0;
  readonly PASSWORD_REQUIRED: 1;
  readonly WRONG_PASSWORD: 2;
  readonly UNSUPPORTED_ENCRYPTION: 3;
  readonly OTHER: 4;
};

export type ErrorCodeValue = (typeof ErrorCode)[keyof typeof ErrorCode];
export type ErrorCodeName = keyof typeof ErrorCode;

export type FallbackFontSlotName =
  | "sans"
  | "sans-bold"
  | "sans-italic"
  | "sans-bold-italic"
  | "serif"
  | "serif-bold"
  | "serif-italic"
  | "serif-bold-italic"
  | "mono"
  | "mono-bold"
  | "mono-italic"
  | "mono-bold-italic"
  | "symbol"
  | "dingbats";

export declare const FallbackFontSlot: Record<FallbackFontSlotName, number>;

export declare class FpdfError extends Error {
  readonly code: ErrorCodeValue;
  readonly codeName: ErrorCodeName;
  constructor(code: number, message: string);
}

export interface PageSize {
  width: number;
  height: number;
}

export interface DocumentInfo {
  pageCount: number;
  version: string;
  encrypted: boolean;
  rebuilt: boolean;
  fileSize: number;
  title: string | null;
  author: string | null;
  subject: string | null;
  creator: string | null;
  producer: string | null;
}

export interface RenderedBitmap {
  width: number;
  height: number;
  rgba: Uint8ClampedArray;
}

export interface TextLine {
  text: string;
  rect: [number, number, number, number];
  fontSize: number;
  origin: [number, number];
  dir: [number, number];
}

export interface PageTextLayout {
  lines: TextLine[];
}

export interface SearchOptions {
  startPage?: number;
  endPage?: number;
  caseSensitive?: boolean;
  maxMatches?: number;
}

export interface SearchMatch {
  page: number;
  start: number;
  end: number;
  rects: Array<[number, number, number, number]>;
  snippet: string;
}

export interface OpenOptions {
  password?: string;
}

export interface RenderOptions {
  /** Defaults to `true`. Set `false` for a zero-copy view valid until the next WASM call. */
  copy?: boolean;
}

export interface CacheLimits {
  maxPages?: number;
  budgetMb?: number;
}

export type WasmSource =
  | string
  | URL
  | Response
  | ArrayBuffer
  | ArrayBufferView
  | WebAssembly.Module;

export declare function initFpdf(source?: WasmSource): Promise<FpdfModule>;

export declare class FpdfModule {
  registerFallbackFont(slot: FallbackFontSlotName | number, fontBytes: Uint8Array | ArrayBuffer): void;
  open(pdfBytes: Uint8Array | ArrayBuffer, options?: OpenOptions): FpdfDocument;
  releaseResultBuffer(): void;
}

export declare class FpdfDocument {
  readonly pageCount: number;
  readonly closed: boolean;
  info(): DocumentInfo;
  pageSizes(): PageSize[];
  pageSize(page: number): PageSize;
  renderPage(page: number, scale?: number, options?: RenderOptions): RenderedBitmap;
  renderTile(
    page: number,
    scale: number,
    x0: number,
    y0: number,
    x1: number,
    y1: number,
    options?: RenderOptions
  ): RenderedBitmap;
  renderPreview(page: number, maxDim?: number, options?: RenderOptions): RenderedBitmap;
  renderToCanvas(
    canvas: HTMLCanvasElement | OffscreenCanvas,
    page: number,
    scale?: number
  ): PageSize;
  renderPagePng(page: number, scale?: number): Uint8Array;
  pageText(page: number): string;
  pageTextLayout(page: number): PageTextLayout;
  search(query: string, options?: SearchOptions): SearchMatch[];
  setCacheLimits(limits?: CacheLimits): void;
  trimCaches(): void;
  close(): void;
  [Symbol.dispose](): void;
}

export interface WorkerOptions {
  workerUrl?: string | URL;
  wasmSource?: string | URL | ArrayBuffer | WebAssembly.Module;
}

export declare function createFpdfWorker(options?: WorkerOptions): Promise<FpdfWorkerClient>;

export declare class FpdfWorkerClient {
  registerFallbackFont(slot: FallbackFontSlotName | number, bytes: Uint8Array | ArrayBuffer): Promise<boolean>;
  open(
    bytes: Uint8Array | ArrayBuffer,
    options?: OpenOptions & { transfer?: boolean }
  ): Promise<FpdfWorkerDocument>;
  terminate(): void;
}

export declare class FpdfWorkerDocument {
  readonly pageCount: number;
  readonly sizes: PageSize[];
  readonly info: DocumentInfo;
  pageSize(page: number): PageSize | undefined;
  renderPage(page: number, scale?: number): Promise<RenderedBitmap>;
  renderTile(
    page: number,
    scale: number,
    x0: number,
    y0: number,
    x1: number,
    y1: number
  ): Promise<RenderedBitmap>;
  renderPreview(page: number, maxDim?: number): Promise<RenderedBitmap>;
  renderToCanvas(
    canvas: HTMLCanvasElement | OffscreenCanvas,
    page: number,
    scale?: number
  ): Promise<PageSize>;
  renderPagePng(page: number, scale?: number): Promise<Uint8Array>;
  pageText(page: number): Promise<string>;
  pageTextLayout(page: number): Promise<PageTextLayout>;
  search(query: string, options?: SearchOptions): Promise<SearchMatch[]>;
  setCacheLimits(limits?: CacheLimits): Promise<boolean>;
  trimCaches(): Promise<boolean>;
  close(): Promise<void>;
}
