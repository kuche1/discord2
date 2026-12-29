"use strict";

// Proof of work (see src/challenge.rs): the server's puzzles, solved
// before joining a room and before each upload. The attempts run in
// WebAssembly (static/pow.wasm, built from the pow crate) on several
// processor cores at once, in background workers so the page stays usable.

const POW_WORKERS = Math.max(1, Math.min(navigator.hardwareConcurrency || 2, 8));
let powModule = null;              // the compiled WebAssembly, shared by the workers
let powQueue = Promise.resolve();  // one puzzle at a time: each uses every core

/**
 * Solves `{ challenge, attempts, memory_kib }`, reporting progress (0-99,
 * an estimate: the number of attempts it takes varies). Resolves to the
 * answer (a nonce, as a string); rejects with an AbortError if `signal`
 * aborts first.
 */
function solveChallenge(c, onProgress, signal) {
  const run = async () => {
    if (signal?.aborted) throw new DOMException("cancelled", "AbortError");
    powModule ??= WebAssembly.compileStreaming(fetch("/static/pow.wasm"));
    const module = await powModule.catch((e) => {
      powModule = null; // try again next time
      throw new Error(`could not load the puzzle solver (${e.message})`);
    });
    return new Promise((resolve, reject) => {
      const target = ((1n << 64n) - 1n) / BigInt(Math.max(1, c.attempts));
      const workers = [];
      let done = 0;
      const finish = (callback, value) => {
        for (const w of workers) w.terminate();
        signal?.removeEventListener("abort", abort);
        callback(value);
      };
      const abort = () => finish(reject, new DOMException("cancelled", "AbortError"));
      signal?.addEventListener("abort", abort);
      for (let i = 0; i < POW_WORKERS; i++) {
        const worker = new Worker("/static/pow-worker.js");
        worker.onmessage = ({ data }) => {
          if (data.found !== undefined) return finish(resolve, data.found);
          done += data.done;
          onProgress?.(Math.min(99, Math.floor((done / c.attempts) * 100)));
        };
        worker.onerror = (e) => finish(reject, new Error(`the puzzle solver failed (${e.message})`));
        // Each worker tries every POW_WORKERS-th nonce, from its own start.
        worker.postMessage({
          module, challenge: c.challenge, memory_kib: c.memory_kib,
          target: target.toString(), start: i, step: POW_WORKERS,
        });
        workers.push(worker);
      }
    });
  };
  const result = powQueue.then(run, run);
  powQueue = result.catch(() => {});
  return result;
}
