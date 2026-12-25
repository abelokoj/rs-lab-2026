import assert from "node:assert/strict";
import test from "node:test";

import { Matrix, Point, Quad, Rect, TryLaterError } from "../ts/types.js";
import { RenderPool, type WorkerLike } from "../ts/pool.js";
import type { WorkerRequest, WorkerResponse } from "../ts/worker.js";

test("Matrix, Rect, Quad, and Point match PDF affine transforms", () => {
  const m = Matrix.scale(2, 3).concat(Matrix.translate(10, 20));
  const p = new Point(5, 4).transform(m);
  assert.equal(p.x, 20);
  assert.equal(p.y, 32);

  const r = new Rect(0, 0, 100, 50).transform(Matrix.scale(2));
  assert.equal(r.width, 200);
  assert.equal(r.height, 100);

  const q = Quad.fromRect(r);
  assert.deepEqual(q.toRect().toTuple(), [0, 0, 200, 100]);
});

test("TryLaterError parses structured WASM byte-range markers", () => {
  const parsed = TryLaterError.fromError(new Error("TRY_LATER:4096:8192: bytes 4096..8192 required"));
  assert.ok(parsed instanceof TryLaterError);
  assert.equal(parsed.start, 4096);
  assert.equal(parsed.end, 8192);

  assert.equal(TryLaterError.fromError(new Error("generic failure")), null);
});

test("RenderPool distributes parallel page renders and cleans up workers", async () => {
  const renderedByWorker: number[][] = [[], []];
  let terminated = 0;

  const makeMockWorker = (workerIdx: number): WorkerLike => {
    const worker: WorkerLike = {
      onmessage: null,
      onerror: null,
      postMessage(req: WorkerRequest) {
        queueMicrotask(() => {
          let resp: WorkerResponse;
          if (req.type === "open") {
            resp = { id: req.id, ok: true, type: "open", pageCount: 4, isPdf: true };
          } else if (req.type === "renderPage") {
            renderedByWorker[workerIdx]!.push(req.pageIndex);
            const buf = new Uint8Array([255, 0, 0, 255]).buffer;
            resp = { id: req.id, ok: true, type: "renderPage", pageIndex: req.pageIndex, width: 1, height: 1, rgba: buf };
          } else if (req.type === "closeDoc") {
            resp = { id: req.id, ok: true, type: "closeDoc" };
          } else {
            resp = { id: req.id, ok: true, type: "init" };
          }
          worker.onmessage?.({ data: resp });
        });
      },
      terminate() {
        terminated++;
      },
    };
    return worker;
  };

  let created = 0;
  const pool = new RenderPool({
    concurrency: 2,
    createWorker: () => makeMockWorker(created++),
  });

  try {
    const opened = await pool.openDocument(new Uint8Array([0x25, 0x50, 0x44, 0x46]), {
      docId: "sample",
      magic: "sample.pdf",
    });
    assert.equal(opened.pageCount, 4);
    assert.equal(opened.isPdf, true);

    const results = await pool.renderPages("sample", [0, 1, 2, 3], { scale: 2 });
    assert.equal(results.length, 4);
    assert.deepEqual(
      results.map((r) => r.pageIndex),
      [0, 1, 2, 3],
    );
    assert.equal(results[0]!.rgba[0], 255);
    assert.equal(results[0]!.rgba[3], 255);
    // Both workers received work in parallel.
    assert.ok(renderedByWorker[0]!.length > 0);
    assert.ok(renderedByWorker[1]!.length > 0);

    await pool.closeDocument("sample");
  } finally {
    pool.destroy();
  }

  assert.equal(terminated, 2);
});
