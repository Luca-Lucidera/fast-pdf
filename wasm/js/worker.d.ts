import type {
  CacheLimits,
  DocumentInfo,
  FallbackFontSlotName,
  OpenOptions,
  PageSize,
  PageTextLayout,
  RenderedBitmap,
  SearchMatch,
  SearchOptions,
} from "./index.js";

export type {
  CacheLimits,
  DocumentInfo,
  FallbackFontSlotName,
  OpenOptions,
  PageSize,
  PageTextLayout,
  RenderedBitmap,
  SearchMatch,
  SearchOptions,
};

export interface WorkerOptions {
  workerUrl?: string | URL;
  wasmSource?: string | URL | ArrayBuffer | WebAssembly.Module;
}

export declare function createFpdfWorker(options?: WorkerOptions): Promise<FpdfWorkerClient>;

export declare class FpdfWorkerClient {
  registerFallbackFont(
    slot: FallbackFontSlotName | number,
    bytes: Uint8Array | ArrayBuffer
  ): Promise<boolean>;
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
