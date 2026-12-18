import type {
  CacheLimits,
  DocumentInfo,
  FallbackFontSlotName,
  OpenOptions,
  PageSize,
  PageTextLayout,
  RenderedBitmap,
  RenderOptions,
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
  RenderOptions,
  SearchMatch,
  SearchOptions,
};

export type WorkerRenderOptions = Pick<RenderOptions, "annotations">;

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
  attachCanvas(canvas: OffscreenCanvas): Promise<number>;
  detachCanvas(canvasId: number): Promise<boolean>;
  /** Budget of the decoded-image cache shared by every document in the worker (default 256 MB). */
  setImageCacheLimit(budgetMb: number): Promise<boolean>;
  clearImageCache(): Promise<boolean>;
  imageCacheBytes(): Promise<number>;
  terminate(): void;
}

export declare class FpdfWorkerDocument {
  readonly pageCount: number;
  readonly sizes: PageSize[];
  readonly info: DocumentInfo;
  pageSize(page: number): PageSize | undefined;
  renderPage(page: number, scale?: number, options?: WorkerRenderOptions): Promise<RenderedBitmap>;
  renderTile(
    page: number,
    scale: number,
    x0: number,
    y0: number,
    x1: number,
    y1: number,
    options?: WorkerRenderOptions
  ): Promise<RenderedBitmap>;
  renderPreview(
    page: number,
    maxDim?: number,
    options?: WorkerRenderOptions
  ): Promise<RenderedBitmap>;
  renderToCanvas(
    canvas: HTMLCanvasElement | OffscreenCanvas | number,
    page: number,
    scale?: number,
    options?: WorkerRenderOptions
  ): Promise<PageSize>;
  renderPagePng(page: number, scale?: number, options?: WorkerRenderOptions): Promise<Uint8Array>;
  setRenderAnnotations(enabled: boolean): Promise<boolean>;
  extractPages(pages: ArrayLike<number>): Promise<Uint8Array>;
  pageText(page: number): Promise<string>;
  pageTextLayout(page: number): Promise<PageTextLayout>;
  search(query: string, options?: SearchOptions): Promise<SearchMatch[]>;
  setCacheLimits(limits?: CacheLimits): Promise<boolean>;
  trimCaches(): Promise<boolean>;
  close(): Promise<void>;
}
