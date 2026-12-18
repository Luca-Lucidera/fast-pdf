import type { ForwardRefExoticComponent, ReactElement, RefAttributes } from "react";
import type {
  CacheLimits,
  DocumentInfo,
  FallbackFontSlotName,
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
  PageSize,
  PageTextLayout,
  RenderedBitmap,
  SearchMatch,
  SearchOptions,
};

export type PdfSource = string | URL | Uint8Array | ArrayBuffer | null | undefined;

export interface AsyncFpdfDocument {
  readonly pageCount: number;
  readonly sizes: PageSize[];
  readonly info: DocumentInfo;
  pageSize(page: number): PageSize | undefined;
  renderPage(
    page: number,
    scale?: number,
    options?: Pick<RenderOptions, "annotations">
  ): Promise<RenderedBitmap>;
  renderTile(
    page: number,
    scale: number,
    x0: number,
    y0: number,
    x1: number,
    y1: number,
    options?: Pick<RenderOptions, "annotations">
  ): Promise<RenderedBitmap>;
  renderPreview(
    page: number,
    maxDim?: number,
    options?: Pick<RenderOptions, "annotations">
  ): Promise<RenderedBitmap>;
  renderToCanvas(
    canvas: HTMLCanvasElement | OffscreenCanvas | number,
    page: number,
    scale?: number,
    options?: Pick<RenderOptions, "annotations">
  ): Promise<PageSize>;
  renderPagePng(
    page: number,
    scale?: number,
    options?: Pick<RenderOptions, "annotations">
  ): Promise<Uint8Array>;
  setRenderAnnotations(enabled: boolean): Promise<boolean>;
  extractPages(pages: ArrayLike<number>): Promise<Uint8Array>;
  pageText(page: number): Promise<string>;
  pageTextLayout(page: number): Promise<PageTextLayout>;
  search(query: string, options?: SearchOptions): Promise<SearchMatch[]>;
  setCacheLimits(limits?: CacheLimits): Promise<boolean>;
  trimCaches(): Promise<boolean>;
  close(): Promise<void>;
}

export interface UseFpdfDocumentOptions {
  password?: string;
  /** Defaults to `true`. Falls back to main thread automatically if Web Workers are unavailable. */
  useWorker?: boolean;
  workerUrl?: string | URL;
  wasmSource?: string | URL | ArrayBuffer | WebAssembly.Module;
  fallbackFonts?: Partial<Record<FallbackFontSlotName, Uint8Array | ArrayBuffer>>;
}

export interface UseFpdfDocumentResult {
  doc: AsyncFpdfDocument | null;
  pageCount: number;
  sizes: PageSize[];
  info: DocumentInfo | null;
  loading: boolean;
  error: Error | null;
  openMs: number | null;
  mode: "worker" | "direct" | null;
  reload: () => void;
}

export declare function useFpdfDocument(
  source: PdfSource,
  options?: UseFpdfDocumentOptions
): UseFpdfDocumentResult;

export interface PdfPageProps {
  doc: AsyncFpdfDocument | null;
  page: number;
  scale?: number;
  maxDevicePixelRatio?: number;
  highlights?: Array<[number, number, number, number]>;
  className?: string;
  canvasClassName?: string;
  highlightClassName?: string;
  onRendered?: (info: { page: number; width: number; height: number; ms: number }) => void;
}

export declare function PdfPage(props: PdfPageProps): ReactElement;

export interface PdfThumbnailProps {
  doc: AsyncFpdfDocument | null;
  page: number;
  maxDim?: number;
  className?: string;
  canvasClassName?: string;
  onClick?: () => void;
}

export declare function PdfThumbnail(props: PdfThumbnailProps): ReactElement;

export interface PdfViewerHandle {
  scrollToPage: (page1Based: number) => void;
  search: (query: string, options?: SearchOptions) => Promise<SearchMatch[]>;
  doc: AsyncFpdfDocument | null;
}

export interface PdfViewerProps extends UseFpdfDocumentOptions {
  src: PdfSource;
  scale?: number;
  fitWidth?: boolean;
  padding?: number;
  pageGap?: number;
  overscanPx?: number;
  maxDevicePixelRatio?: number;
  /** Optional server-computed page sizes (from `initFpdf()` in a Server Component) for zero-CLS SSR. */
  initialPageSizes?: PageSize[];
  initialPage?: number;
  highlights?: SearchMatch[];
  className?: string;
  pageClassName?: string;
  canvasClassName?: string;
  highlightClassName?: string;
  onDocumentLoad?: (info: {
    doc: AsyncFpdfDocument;
    pageCount: number;
    sizes: PageSize[];
    info: DocumentInfo;
    openMs: number;
  }) => void;
  onPageChange?: (page1Based: number) => void;
  onError?: (error: Error) => void;
}

export declare const PdfViewer: ForwardRefExoticComponent<
  PdfViewerProps & RefAttributes<PdfViewerHandle>
>;
