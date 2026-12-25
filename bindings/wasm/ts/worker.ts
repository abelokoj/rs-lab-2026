/**
 * Web Worker entry point for {@link RenderPool}.
 *
 * Each worker holds its own WASM instance and caches opened {@link Document} handles by `docId`.
 * Rendered RGBA pixel buffers are transferred back to the main thread via `Transferable`
 * `ArrayBuffer`s with zero pixel copying across the worker boundary.
 */

import { Barcode, ColorSpace, Document, Matrix, initRuPdf } from "./index.js";

export type WorkerRequest =
  | { id: number; type: "init"; wasmModuleUrl?: string; wasmBinaryUrl?: string }
  | { id: number; type: "open"; docId: string; bytes: Uint8Array; magic?: string; password?: string }
  | {
      id: number;
      type: "renderPage";
      docId: string;
      pageIndex: number;
      scale: number;
      rotation?: number;
      alpha?: boolean;
      showExtras?: boolean;
    }
  | { id: number; type: "extractText"; docId: string; pageIndex: number; format: "text" | "html" | "markdown" | "json" }
  | { id: number; type: "searchPage"; docId: string; pageIndex: number; needle: string }
  | { id: number; type: "decodeBarcodes"; docId: string; pageIndex: number }
  | { id: number; type: "closeDoc"; docId: string };

export type WorkerResponse =
  | { id: number; ok: true; type: "init" }
  | { id: number; ok: true; type: "open"; pageCount: number; isPdf: boolean }
  | {
      id: number;
      ok: true;
      type: "renderPage";
      pageIndex: number;
      width: number;
      height: number;
      rgba: ArrayBuffer;
    }
  | { id: number; ok: true; type: "extractText"; pageIndex: number; content: string }
  | { id: number; ok: true; type: "searchPage"; pageIndex: number; quads: number[][][] }
  | {
      id: number;
      ok: true;
      type: "decodeBarcodes";
      pageIndex: number;
      barcodes: Array<{ format: string; text: string; quad: number[]; orientationDegrees: number; errorsCorrected: number }>;
    }
  | { id: number; ok: true; type: "closeDoc" }
  | { id: number; ok: false; error: string };

const openDocs = new Map<string, Document>();
let initialized = false;

async function ensureInit(wasmModuleUrl?: string, wasmBinaryUrl?: string): Promise<void> {
  if (!initialized) {
    await initRuPdf(wasmModuleUrl, wasmBinaryUrl);
    initialized = true;
  }
}

export async function handleWorkerMessage(
  req: WorkerRequest,
  post: (msg: WorkerResponse, transfer?: Transferable[]) => void,
): Promise<void> {
  try {
    switch (req.type) {
      case "init": {
        await ensureInit(req.wasmModuleUrl, req.wasmBinaryUrl);
        post({ id: req.id, ok: true, type: "init" });
        return;
      }
      case "open": {
        await ensureInit();
        const existing = openDocs.get(req.docId);
        if (existing) {
          existing.destroy();
          openDocs.delete(req.docId);
        }
        const doc = Document.openDocument(req.bytes, req.magic);
        if (doc.needsPassword() && req.password !== undefined) {
          if (!doc.authenticatePassword(req.password)) {
            doc.destroy();
            throw new Error("Wrong password for encrypted document");
          }
        }
        openDocs.set(req.docId, doc);
        post({ id: req.id, ok: true, type: "open", pageCount: doc.countPages(), isPdf: doc.isPDF() });
        return;
      }
      case "renderPage": {
        const doc = openDocs.get(req.docId);
        if (!doc) throw new Error(`Document '${req.docId}' is not loaded in this worker`);
        const page = doc.loadPage(req.pageIndex);
        try {
          let matrix = Matrix.scale(req.scale);
          if (req.rotation) {
            matrix = matrix.concat(Matrix.rotate(req.rotation));
          }
          const cs = ColorSpace.DeviceRGB;
          try {
            const pix = page.toPixmap(matrix, cs, req.alpha ?? true, req.showExtras ?? true);
            try {
              const width = pix.getWidth();
              const height = pix.getHeight();
              const rgbaBytes = pix.asRgbaBytes();
              const buffer = rgbaBytes.buffer.slice(
                rgbaBytes.byteOffset,
                rgbaBytes.byteOffset + rgbaBytes.byteLength,
              );
              post(
                { id: req.id, ok: true, type: "renderPage", pageIndex: req.pageIndex, width, height, rgba: buffer },
                [buffer],
              );
            } finally {
              pix.destroy();
            }
          } finally {
            cs.destroy();
          }
        } finally {
          page.destroy();
        }
        return;
      }
      case "extractText": {
        const doc = openDocs.get(req.docId);
        if (!doc) throw new Error(`Document '${req.docId}' is not loaded in this worker`);
        const page = doc.loadPage(req.pageIndex);
        try {
          const st = page.toStructuredText();
          try {
            const content =
              req.format === "html"
                ? st.asHTML()
                : req.format === "markdown"
                  ? st.asMarkdown()
                  : req.format === "json"
                    ? st.asJSON()
                    : st.asText();
            post({ id: req.id, ok: true, type: "extractText", pageIndex: req.pageIndex, content });
          } finally {
            st.destroy();
          }
        } finally {
          page.destroy();
        }
        return;
      }
      case "searchPage": {
        const doc = openDocs.get(req.docId);
        if (!doc) throw new Error(`Document '${req.docId}' is not loaded in this worker`);
        const page = doc.loadPage(req.pageIndex);
        try {
          const hits = page.search(req.needle).map((group) => group.map((q) => q.toTuple()));
          post({ id: req.id, ok: true, type: "searchPage", pageIndex: req.pageIndex, quads: hits });
        } finally {
          page.destroy();
        }
        return;
      }
      case "decodeBarcodes": {
        const doc = openDocs.get(req.docId);
        if (!doc) throw new Error(`Document '${req.docId}' is not loaded in this worker`);
        const page = doc.loadPage(req.pageIndex);
        try {
          const barcodes = Barcode.decodePage(page).map((b) => ({
            format: b.format,
            text: b.text,
            quad: b.quad.toTuple(),
            orientationDegrees: b.orientationDegrees,
            errorsCorrected: b.errorsCorrected,
          }));
          post({ id: req.id, ok: true, type: "decodeBarcodes", pageIndex: req.pageIndex, barcodes });
        } finally {
          page.destroy();
        }
        return;
      }
      case "closeDoc": {
        const existing = openDocs.get(req.docId);
        if (existing) {
          existing.destroy();
          openDocs.delete(req.docId);
        }
        post({ id: req.id, ok: true, type: "closeDoc" });
        return;
      }
    }
  } catch (err) {
    post({ id: req.id, ok: false, error: err instanceof Error ? err.message : String(err) });
  }
}

// Auto-bind when executed inside a browser DedicatedWorkerGlobalScope.
const workerGlobal = globalThis as unknown as {
  self?: {
    onmessage: ((ev: MessageEvent<WorkerRequest>) => void) | null;
    postMessage(msg: WorkerResponse, transfer?: Transferable[]): void;
  };
  document?: unknown;
};

if (typeof workerGlobal.document === "undefined" && typeof workerGlobal.self?.postMessage === "function") {
  const scope = workerGlobal.self;
  scope.onmessage = (ev: MessageEvent<WorkerRequest>) => {
    void handleWorkerMessage(ev.data, (msg, transfer) => scope.postMessage(msg, transfer ?? []));
  };
}
