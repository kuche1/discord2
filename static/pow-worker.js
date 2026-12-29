"use strict";

// One processor core's share of a puzzle (see pow.js): tries nonces
// start, start + step, ... until one solves it.

const BATCH = 8; // attempts between progress reports (about 20 ms)
const NONE = -1n; // what solve() returns when no nonce in a batch solves it

onmessage = async ({ data }) => {
  const { exports: wasm } = await WebAssembly.instantiate(data.module);
  const challenge = new TextEncoder().encode(data.challenge);
  new Uint8Array(wasm.memory.buffer, wasm.input(), challenge.length).set(challenge);
  const target = BigInt(data.target);
  const step = BigInt(data.step);
  let nonce = BigInt(data.start);
  for (;;) {
    const found = wasm.solve(challenge.length, data.memory_kib, target, nonce, step, BATCH);
    if (found !== NONE) {
      postMessage({ found: BigInt.asUintN(64, found).toString() });
      return;
    }
    nonce += step * BigInt(BATCH);
    postMessage({ done: BATCH });
  }
};
