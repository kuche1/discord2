"use strict";

// One processor core's share of the puzzles (see pow.js). Kept running
// between puzzles; tries nonces start, start + step, ... of the current
// puzzle until one solves it or pow.js moves on to another.

const BATCH = 8; // attempts between progress reports (about 20 ms)
const NONE = -1n; // what solve() returns when no nonce in a batch solves it

let wasm = null;
let job = null; // { id, challenge (bytes), memory_kib, target, nonce, step }
let running = false; // the work loop is going (one at most)

onmessage = async ({ data }) => {
  if (data.module) {
    wasm = (await WebAssembly.instantiate(data.module)).exports;
    return;
  }
  if (data.stop) {
    if (job && job.id <= data.stop) job = null;
    return;
  }
  job = {
    id: data.id,
    challenge: new TextEncoder().encode(data.challenge),
    memory_kib: data.memory_kib,
    target: BigInt(data.target),
    nonce: BigInt(data.start),
    step: BigInt(data.step),
  };
  if (!running) work();
};

async function work() {
  running = true;
  while (job) {
    while (!wasm) await new Promise((r) => setTimeout(r, 10));
    const j = job;
    if (!j) break; // stopped while loading
    new Uint8Array(wasm.memory.buffer, wasm.input(), j.challenge.length).set(j.challenge);
    const found = wasm.solve(j.challenge.length, j.memory_kib, j.target, j.nonce, j.step, BATCH);
    if (found !== NONE) {
      postMessage({ id: j.id, found: BigInt.asUintN(64, found).toString() });
      if (job === j) job = null;
      continue;
    }
    j.nonce += j.step * BigInt(BATCH);
    postMessage({ id: j.id, done: BATCH });
    // Let messages in (a stop, or the next puzzle).
    await new Promise((r) => setTimeout(r, 0));
  }
  running = false;
}
