/**
 * Parallel Web Worker page-rendering and text-extraction pool for `@rupdf/wasm`.
 *
 * Distributes independent page renders, text extractions, searches, and barcode scans across a
 * configurable pool of dedicated Web Workers with transferable `ArrayBuffer` RGBA pixel buffers.
 */

import type { WorkerRequest, WorkerResponse } from "./worker.js";
import { DecodedBarcode, Quad } from "./types.js";

const DISPOSE_SYMBOL: typeof Symbol.dispose =
  typeof Symbol.dispose === "symbol"
    ? Symbol.dispose
    : (Symbol.for("Symbol.dispose") as unknown as typeof Symbol.dispose);

/** Minimal Worker interface allowing both browser `Worker` instances and test doubles. */
export interface WorkerLike {
  onmessage: ((ev: { data: WorkerResponse }) => void) | null;
  onerror: ((ev: { message?: string }) => void) | null;
  postMessage(message: WorkerRequest, transfer?: Transferable[]): void;
  terminate(): void;
}

export interface RenderPoolOptions {
  /** Number of concurrent Web Workers (defaults to `navigator.hardwareConcurrency` capped at 8). */
  concurrency?: number;
  /** Optional custom Worker factory (defaults to module `new Worker(workerUrl, { type: "module" })`). */
  createWorker?: () => WorkerLike;
  /** URL to the compiled `worker.js` script when using the default browser `Worker` factory. */
  workerUrl?: string | URL;
  /** Optional explicit URL to the `wasm-bindgen` JS glue module passed to workers on init. */
  wasmModuleUrl?: string;
  /** Optional explicit URL to the `.wasm` binary passed to workers on init. */
  wasmBinaryUrl?: string;
}

export interface RenderPageRequest {
  pageIndex: number;
  scale?: number;
  rotation?: number;
  alpha?: boolean;
  showExtras?: boolean;
}

export interface RenderPageResult {
  pageIndex: number;
  width: number;
  height: number;
  rgba: Uint8ClampedArray;
  /** Convenience helper converting `rgba` into a browser `ImageData`. */
  toImageData(): ImageData;
}

interface PendingTask {
  resolve: (resp: WorkerResponse) => void;
  reject: (err: Error) => void;
}

interface WorkerSlot {
  worker: WorkerLike;
  busy: boolean;
  loadedDocs: Set<string>;
  pending: Map<number, PendingTask>;
}

interface QueuedJob {
  docId: string;
  requestFactory: (id: number) => WorkerRequest;
  resolve: (resp: WorkerResponse) => void;
  reject: (err: Error) => void;
}

interface StoredDoc {
  bytes: Uint8Array;
  magic?: string;
  password?: string;
  pageCount: number;
  isPdf: boolean;
}

/**
 * Parallel Web Worker pool executing RuPDF page renders and extractions off the main UI thread.
 */
export class RenderPool implements Disposable {
  private readonly slots: WorkerSlot[] = [];
  private readonly queue: QueuedJob[] = [];
  private readonly docs = new Map<string, StoredDoc>();
  private nextRequestId = 1;
  private disposed = false;

  public constructor(options: RenderPoolOptions = {}) {
    const defaultThreads =
      typeof navigator !== "undefined" && typeof navigator.hardwareConcurrency === "number"
        ? Math.max(1, Math.min(8, navigator.hardwareConcurrency))
        : 4;
    const count = Math.max(1, options.concurrency ?? defaultThreads);
    const factory =
      options.createWorker ??
      (() => {
        const url = options.workerUrl ?? new URL("./worker.js", import.meta.url);
        return new Worker(url, { type: "module" }) as unknown as WorkerLike;
      });

    for (let i = 0; i < count; i++) {
      const worker = factory();
      const slot: WorkerSlot = {
        worker,
        busy: false,
        loadedDocs: new Set(),
        pending: new Map(),
      };
      worker.onmessage = (ev) => this.onWorkerMessage(slot, ev.data);
      worker.onerror = (ev) => this.onWorkerError(slot, new Error(ev.message ?? "Worker execution error"));
      this.slots.push(slot);
    }
  }

  /** Number of worker threads in this pool. */
  public get size(): number {
    return this.slots.length;
  }

  /** Initializes WASM eagerly inside all workers. */
  public async init(wasmModuleUrl?: string, wasmBinaryUrl?: string): Promise<void> {
    this.ensureOpen();
    await Promise.all(
      this.slots.map((slot) =>
        this.sendDirect(slot, {
          id: this.nextRequestId++,
          type: "init",
          wasmModuleUrl,
          wasmBinaryUrl,
        }),
      ),
    );
  }

  /**
   * Registers document bytes with the pool and opens it on the first worker to verify password and
   * obtain page count. Additional workers load the document lazily when assigned jobs for `docId`.
   */
  public async openDocument(
    bytes: Uint8Array,
    opts?: { docId?: string; magic?: string; password?: string },
  ): Promise<{ docId: string; pageCount: number; isPdf: boolean }> {
    this.ensureOpen();
    const docId = opts?.docId ?? `doc-${this.nextRequestId++}`;
    const storedBytes = bytes.slice();
    const primary = this.slots[0]!;
    const resp = await this.sendDirect(primary, {
      id: this.nextRequestId++,
      type: "open",
      docId,
      bytes: storedBytes.slice(),
      magic: opts?.magic,
      password: opts?.password,
    });
    if (!resp.ok || resp.type !== "open") {
      throw new Error(resp.ok ? "Unexpected worker response" : resp.error);
    }
    primary.loadedDocs.add(docId);
    this.docs.set(docId, {
      bytes: storedBytes,
      magic: opts?.magic,
      password: opts?.password,
      pageCount: resp.pageCount,
      isPdf: resp.isPdf,
    });
    return { docId, pageCount: resp.pageCount, isPdf: resp.isPdf };
  }

  /** Renders a single page on the next available Web Worker. */
  public async renderPage(docId: string, request: RenderPageRequest): Promise<RenderPageResult> {
    this.ensureOpen();
    if (!this.docs.has(docId)) {
      throw new Error(`Document '${docId}' is not registered with RenderPool`);
    }
    const resp = await this.enqueue(docId, (id) => ({
      id,
      type: "renderPage",
      docId,
      pageIndex: request.pageIndex,
      scale: request.scale ?? 1,
      rotation: request.rotation,
      alpha: request.alpha ?? true,
      showExtras: request.showExtras ?? true,
    }));
    if (!resp.ok || resp.type !== "renderPage") {
      throw new Error(resp.ok ? "Unexpected worker response" : resp.error);
    }
    const rgba = new Uint8ClampedArray(resp.rgba);
    const width = resp.width;
    const height = resp.height;
    return {
      pageIndex: resp.pageIndex,
      width,
      height,
      rgba,
      toImageData: () => new ImageData(rgba, width, height),
    };
  }

  /** Renders multiple pages concurrently across all workers in the pool, preserving input order. */
  public async renderPages(
    docId: string,
    pages: readonly number[],
    options?: Omit<RenderPageRequest, "pageIndex">,
  ): Promise<RenderPageResult[]> {
    return Promise.all(
      pages.map((pageIndex) =>
        this.renderPage(docId, {
          pageIndex,
          scale: options?.scale,
          rotation: options?.rotation,
          alpha: options?.alpha,
          showExtras: options?.showExtras,
        }),
      ),
    );
  }

  /** Extracts text from one page on a worker thread. */
  public async extractText(
    docId: string,
    pageIndex: number,
    format: "text" | "html" | "markdown" | "json" = "text",
  ): Promise<string> {
    this.ensureOpen();
    const resp = await this.enqueue(docId, (id) => ({
      id,
      type: "extractText",
      docId,
      pageIndex,
      format,
    }));
    if (!resp.ok || resp.type !== "extractText") {
      throw new Error(resp.ok ? "Unexpected worker response" : resp.error);
    }
    return resp.content;
  }

  /** Searches every page of `docId` in parallel across the worker pool. */
  public async searchAll(docId: string, needle: string): Promise<Array<{ page: number; quads: Quad[][] }>> {
    this.ensureOpen();
    const meta = this.docs.get(docId);
    if (!meta) {
      throw new Error(`Document '${docId}' is not registered with RenderPool`);
    }
    const results = await Promise.all(
      Array.from({ length: meta.pageCount }, (_, pageIndex) =>
        this.enqueue(docId, (id) => ({
          id,
          type: "searchPage",
          docId,
          pageIndex,
          needle,
        })),
      ),
    );
    const hits: Array<{ page: number; quads: Quad[][] }> = [];
    for (const resp of results) {
      if (resp.ok && resp.type === "searchPage" && resp.quads.length > 0) {
        hits.push({
          page: resp.pageIndex,
          quads: resp.quads.map((group) => group.map((q) => Quad.fromArray(q))),
        });
      }
    }
    return hits;
  }

  /** Decodes barcodes on `pageIndex` on a worker thread. */
  public async decodeBarcodes(docId: string, pageIndex: number): Promise<DecodedBarcode[]> {
    this.ensureOpen();
    const resp = await this.enqueue(docId, (id) => ({
      id,
      type: "decodeBarcodes",
      docId,
      pageIndex,
    }));
    if (!resp.ok || resp.type !== "decodeBarcodes") {
      throw new Error(resp.ok ? "Unexpected worker response" : resp.error);
    }
    return resp.barcodes.map((b) => ({
      format: b.format,
      text: b.text,
      quad: Quad.fromArray(b.quad),
      orientationDegrees: b.orientationDegrees,
      errorsCorrected: b.errorsCorrected,
    }));
  }

  /** Releases cached document handles for `docId` across every worker. */
  public async closeDocument(docId: string): Promise<void> {
    this.docs.delete(docId);
    await Promise.all(
      this.slots
        .filter((s) => s.loadedDocs.has(docId))
        .map(async (slot) => {
          slot.loadedDocs.delete(docId);
          await this.sendDirect(slot, { id: this.nextRequestId++, type: "closeDoc", docId });
        }),
    );
  }

  /** Terminates all Web Workers and rejects queued jobs. Safe to call multiple times. */
  public destroy(): void {
    if (this.disposed) return;
    this.disposed = true;
    const err = new Error("RenderPool has been destroyed");
    while (this.queue.length > 0) {
      this.queue.shift()?.reject(err);
    }
    for (const slot of this.slots) {
      for (const task of slot.pending.values()) {
        task.reject(err);
      }
      slot.pending.clear();
      slot.loadedDocs.clear();
      slot.worker.terminate();
    }
    this.slots.length = 0;
    this.docs.clear();
  }

  public [DISPOSE_SYMBOL](): void {
    this.destroy();
  }

  private ensureOpen(): void {
    if (this.disposed) {
      throw new Error("RenderPool has already been destroyed");
    }
  }

  private enqueue(docId: string, requestFactory: (id: number) => WorkerRequest): Promise<WorkerResponse> {
    return new Promise((resolve, reject) => {
      this.queue.push({ docId, requestFactory, resolve, reject });
      this.pump();
    });
  }

  private pump(): void {
    if (this.disposed) return;
    while (this.queue.length > 0) {
      const nextJob = this.queue[0]!;
      // Prefer an idle worker that already has `docId` open to avoid copying document bytes.
      const idle =
        this.slots.find((s) => !s.busy && s.loadedDocs.has(nextJob.docId)) ??
        this.slots.find((s) => !s.busy);
      if (!idle) {
        return;
      }
      this.queue.shift();
      idle.busy = true;
      void this.runJobOnSlot(idle, nextJob);
    }
  }

  private async runJobOnSlot(slot: WorkerSlot, job: QueuedJob): Promise<void> {
    try {
      if (!slot.loadedDocs.has(job.docId)) {
        const stored = this.docs.get(job.docId);
        if (!stored) {
          throw new Error(`Document '${job.docId}' was closed`);
        }
        const openResp = await this.sendDirect(slot, {
          id: this.nextRequestId++,
          type: "open",
          docId: job.docId,
          bytes: stored.bytes.slice(),
          magic: stored.magic,
          password: stored.password,
        });
        if (!openResp.ok) {
          throw new Error(openResp.error);
        }
        slot.loadedDocs.add(job.docId);
      }
      const req = job.requestFactory(this.nextRequestId++);
      const resp = await this.sendDirect(slot, req);
      job.resolve(resp);
    } catch (err) {
      job.reject(err instanceof Error ? err : new Error(String(err)));
    } finally {
      slot.busy = false;
      this.pump();
    }
  }

  private sendDirect(slot: WorkerSlot, req: WorkerRequest): Promise<WorkerResponse> {
    return new Promise((resolve, reject) => {
      slot.pending.set(req.id, { resolve, reject });
      slot.worker.postMessage(req);
    });
  }

  private onWorkerMessage(slot: WorkerSlot, msg: WorkerResponse): void {
    const task = slot.pending.get(msg.id);
    if (!task) return;
    slot.pending.delete(msg.id);
    task.resolve(msg);
  }

  private onWorkerError(slot: WorkerSlot, err: Error): void {
    for (const task of slot.pending.values()) {
      task.reject(err);
    }
    slot.pending.clear();
  }
}
