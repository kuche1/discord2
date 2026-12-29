"use strict";

// Proof of work (see src/challenge.rs): the server's puzzles, solved
// before joining a room and before each upload. The attempts run in
// WebAssembly (static/pow.wasm, built from the pow crate) on several
// processor cores at once, in background workers so the page stays usable.

const POW_WORKERS = Math.max(1, Math.min(navigator.hardwareConcurrency || 2, 8));
let powModule = null;              // the compiled WebAssembly, shared by the workers
// One puzzle at a time, as each uses every core; urgent ones go first.
const powJobs = [];
let powBusy = false;

/**
 * Solves `{ challenge, attempts, memory_kib }`, reporting progress (0-99,
 * an estimate: the number of attempts it takes varies). Resolves to the
 * answer (a nonce, as a string); rejects with an AbortError if `signal`
 * aborts first. `urgent` puzzles (someone is waiting) skip the queue.
 */
function solveChallenge(c, onProgress, signal, urgent = false) {
  return new Promise((resolve, reject) => {
    const job = { run: () => runPuzzle(c, onProgress, signal).then(resolve, reject) };
    if (urgent) {
      // After other urgent ones, before the rest.
      const firstOther = powJobs.findIndex((j) => !j.urgent);
      powJobs.splice(firstOther === -1 ? powJobs.length : firstOther, 0, { ...job, urgent });
    } else {
      powJobs.push(job);
    }
    nextPuzzle();
  });
}

function nextPuzzle() {
  if (powBusy || powJobs.length === 0) return;
  powBusy = true;
  powJobs.shift().run().finally(() => {
    powBusy = false;
    nextPuzzle();
  });
}

let powWorkers = null; // started on the first puzzle, then kept
let powJobId = 0;

async function startWorkers() {
  powModule ??= WebAssembly.compileStreaming(fetch("/static/pow.wasm"));
  const module = await powModule.catch((e) => {
    powModule = null; // try again next time
    throw new Error(`could not load the puzzle solver (${e.message})`);
  });
  if (!powWorkers) {
    powWorkers = [];
    for (let i = 0; i < POW_WORKERS; i++) {
      const worker = new Worker("/static/pow-worker.js");
      worker.postMessage({ module });
      powWorkers.push(worker);
    }
  }
  return powWorkers;
}

async function runPuzzle(c, onProgress, signal) {
  if (signal?.aborted) throw new DOMException("cancelled", "AbortError");
  const workers = await startWorkers();
  const id = ++powJobId;
  return new Promise((resolve, reject) => {
    const target = ((1n << 64n) - 1n) / BigInt(Math.max(1, c.attempts));
    let done = 0;
    const finish = (callback, value) => {
      for (const w of workers) {
        w.postMessage({ stop: id });
        w.removeEventListener("message", onMessage);
        w.removeEventListener("error", onError);
      }
      signal?.removeEventListener("abort", abort);
      callback(value);
    };
    const onMessage = ({ data }) => {
      if (data.id !== id) return; // from an earlier puzzle
      if (data.found !== undefined) return finish(resolve, data.found);
      done += data.done;
      onProgress?.(Math.min(99, Math.floor((done / c.attempts) * 100)));
    };
    const onError = (e) => {
      powWorkers = null; // start fresh ones next time
      for (const w of workers) w.terminate();
      finish(reject, new Error(`the puzzle solver failed (${e.message})`));
    };
    const abort = () => finish(reject, new DOMException("cancelled", "AbortError"));
    signal?.addEventListener("abort", abort);
    // Each worker tries every POW_WORKERS-th nonce, from its own start.
    workers.forEach((w, i) => {
      w.addEventListener("message", onMessage);
      w.addEventListener("error", onError);
      w.postMessage({
        id, challenge: c.challenge, memory_kib: c.memory_kib,
        target: target.toString(), start: i, step: POW_WORKERS,
      });
    });
  });
}
