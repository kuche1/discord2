"use strict";

// Quota (see src/challenge.rs): this browser solves puzzles (pow.js) in
// the background and deposits them as quota in its pool on the server.
// Joining a room, each message, upload and download is paid from it at
// once; only when the pool runs short does anyone wait. The pool can hold
// only so much quota, and it slowly fades, so the filling continues now
// and then. Something costing more than the maximum (a big file) is saved
// up for past it: that extra can only pay for such things.

/** This browser's pool: a secret id it makes up and keeps. */
const POOL_ID = (() => {
  let id = localStorage.getItem("quota-pool");
  if (!/^[0-9a-f]{32}$/.test(id || "")) {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    id = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
    localStorage.setItem("quota-pool", id);
  }
  return id;
})();

const MIB = 1024 * 1024;
const PUZZLE_QUOTA = 1000; // quota per puzzle (see PUZZLE_ATTEMPTS in challenge.rs)
let quotaOn = false; // the server charges quota
let quota = 0;       // our idea of the pool's quota; the server's word wins
let extra = 0;       // saved up past the maximum, for things that cost more
let maxQuota = 0;
let maxCost = 0;     // what the most expensive thing costs
let savingFor = 0;   // the cost of the big thing being saved up for, if any
let costs = null;     // what things cost, from the server
let filling = false;  // the background filling is running
let earning = 0;      // puzzles being solved right now
let earningPercent = 0; // of the current puzzle
let fillSignal = null; // stops the filling when the connection ends

const uploadCost = (bytes) => costs.upload + costs.upload_per_mb * Math.ceil(bytes / MIB);
const downloadCost = (bytes) => costs.download + costs.download_per_mb * Math.ceil(bytes / MIB);

/** Called on joining a room, with the welcome's `quota` (or null). */
function quotaOnWelcome(info, signal) {
  quotaOn = info != null;
  if (!quotaOn) return;
  maxQuota = info.max_quota;
  maxCost = info.max_cost;
  costs = info.costs;
  quota = info.quota;
  extra = info.extra;
  fillSignal = signal;
  renderQuota();
  fillPool();
}

/** The server said what is left (after paying for something). */
function setBalance(balance) {
  quota = balance.quota;
  extra = balance.extra;
  renderQuota();
  fillPool();
}

async function refreshQuota(signal) {
  const response = await fetch("/api/quota/balance", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ pool: POOL_ID }),
    signal,
  });
  if (response.ok) ({ quota, extra } = await response.json());
  renderQuota();
}

/**
 * Solves one puzzle and deposits it; `onProgress` gets 0-99. `forCost`:
 * what it saves up for, when that costs more than the maximum.
 */
async function depositPuzzle(signal, urgent, onProgress, forCost = 0) {
  earning++;
  renderQuota();
  try {
    // Too many challenges at once (e.g. many tabs): wait a little.
    let response;
    while ((response = await fetch("/api/quota/challenge", { method: "POST", signal })).status === 429) {
      await sleepFor(5000 + Math.random() * 5000, signal);
    }
    if (!response.ok) throw new Error((await response.text()) || `error ${response.status}`);
    const challenge = await response.json();
    const progress = (p) => {
      earningPercent = p;
      renderQuota();
      onProgress?.(p);
    };
    const nonce = await solveChallenge(challenge, progress, signal, urgent);
    const send = () => fetch("/api/quota/deposit", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ pool: POOL_ID, challenge: challenge.challenge, nonce, saving_for: forCost }),
      signal,
    });
    // The server is busy checking answers: it wasn't checked, so send it
    // again in a moment.
    let deposit;
    while ((deposit = await send()).status === 503) await sleepFor(1000 + Math.random() * 2000, signal);
    if (!deposit.ok) throw new Error((await deposit.text()) || `error ${deposit.status}`);
    ({ quota, extra } = await deposit.json());
    return challenge.attempts;
  } finally {
    earning--;
    earningPercent = 0;
    renderQuota();
  }
}

/** Waits `ms`, or until `signal` aborts (then throws AbortError). */
function sleepFor(ms, signal) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(signal.reason);
    const timer = setTimeout(resolve, ms);
    signal?.addEventListener("abort", () => { clearTimeout(timer); reject(signal.reason); }, { once: true });
  });
}

/**
 * Sets aside `cost` quota for something about to be paid for, first
 * solving puzzles if there isn't enough (`onProgress` gets 0-99 of the
 * way there). `urgent`: someone is waiting, so it goes before other
 * puzzles.
 */
async function takeQuota(cost, signal, { urgent = true, onProgress } = {}) {
  if (!quotaOn) return;
  // Nothing is charged more than that (an upload's guess can be a bit
  // over). Both are unknown until joined, but joining is never big.
  if (maxCost > 0) cost = Math.min(cost, maxCost);
  const big = maxQuota > 0 && cost > maxQuota; // can use (and save up) the extra
  let puzzle = PUZZLE_QUOTA; // until the server says
  try {
    for (;;) {
      const usableExtra = big ? extra : 0;
      if (quota + usableExtra >= cost) {
        // At once, so nothing else counts on the same quota (extra first,
        // as the server does).
        const fromExtra = Math.min(usableExtra, cost);
        extra -= fromExtra;
        quota -= cost - fromExtra;
        return;
      }
      if (big) savingFor = Math.max(savingFor, cost);
      const start = quota + usableExtra;
      const progress = (p) => onProgress?.(Math.min(99, Math.floor(((start + (p / 100) * puzzle) / cost) * 100)));
      puzzle = await depositPuzzle(signal, urgent, progress, big ? cost : 0);
    }
  } finally {
    if (big) savingFor = 0;
    renderQuota();
    fillPool();
  }
}

/** Solves puzzles (urgently) until there are `cost` quota. */
async function waitForQuota(cost, signal) {
  while (quotaOn && quota < cost) await depositPuzzle(signal, true);
}

/** Fills the pool up in the background, a puzzle at a time. */
async function fillPool() {
  const signal = fillSignal;
  if (!quotaOn || filling || !signal) return;
  filling = true;
  try {
    while (!signal.aborted && quota + PUZZLE_QUOTA <= maxQuota) {
      await depositPuzzle(signal, false);
    }
  } catch {
    // Disconnected, or refused (e.g. too many answers): tried again later.
  } finally {
    filling = false;
  }
}

/** Shows the pool at the bottom of the side panel. */
function renderQuota() {
  const panel = document.getElementById("quota");
  panel.hidden = !quotaOn;
  if (!quotaOn) return;
  const shown = Math.max(0, Math.floor(quota));
  document.getElementById("quota-value").textContent = maxQuota
    ? `${shown.toLocaleString()} / ${maxQuota.toLocaleString()}`
    : shown.toLocaleString();
  document.getElementById("quota-fill").style.width = maxQuota
    ? `${Math.min(100, (shown / maxQuota) * 100)}%`
    : "0";
  // Topped up a puzzle at a time, so within one puzzle of the maximum
  // counts as full (marked on the bar).
  const fullFrom = Math.max(0, maxQuota - PUZZLE_QUOTA);
  const full = maxQuota > 0 && earning === 0 && shown > fullFrom;
  panel.classList.toggle("full", full);
  const mark = document.getElementById("quota-full-mark");
  const markPercent = maxQuota ? (fullFrom / maxQuota) * 100 : 100;
  const fillPercent = maxQuota ? Math.min(100, (shown / maxQuota) * 100) : 0;
  mark.style.left = `${markPercent}%`;
  const zone = document.getElementById("quota-full-zone");
  zone.style.left = `${markPercent}%`;
  zone.style.width = `${Math.max(0, fillPercent - markPercent)}%`;
  const n = (x) => Math.floor(x).toLocaleString();
  const note = document.getElementById("quota-note");
  if (savingFor > 0) {
    note.textContent = `filling for a big file… ${n(quota + extra)} / ${n(savingFor)}`;
  } else if (earning > 0) {
    note.textContent = `filling… ${earningPercent}%`;
  } else {
    note.textContent = full ? "full" : "";
  }
  if (extra >= 1 && savingFor === 0) note.textContent += `${note.textContent ? " · " : ""}+${n(extra)} for big files`;
  note.title = savingFor > 0 || extra >= 1
    ? "A file that costs more than the maximum is saved up for past it.\n" +
      "That extra quota only pays for such files, and slowly fades."
    : full
      ? `Full: within ${PUZZLE_QUOTA.toLocaleString()} of the maximum (past the mark on the bar).\n` +
        "Quota is topped up a puzzle at a time, and saved quota slowly fades."
      : "";
  if (costs) {
    panel.title =
      "Joining a room, messages, uploads and downloads cost quota. This keeps\n" +
      "the server from being flooded.\n\n" +
      "Your browser fills it by solving puzzles in the background, so it is\n" +
      `ready when you need it. It can save up to ${n(maxQuota)}; saved quota\n` +
      "slowly fades. A file that costs more is saved up for when you send or\n" +
      "open it.\n\n" +
      `Joining a room: ${n(costs.join)}\n` +
      `Message: ${n(costs.message)}\n` +
      `Upload: ${n(costs.upload)} + ${n(costs.upload_per_mb)} per MB\n` +
      `Download: ${n(costs.download)} + ${n(costs.download_per_mb)} per MB\n` +
      `Call through the server (when a direct connection fails): ${n(costs.relay)} + ${n(costs.relay_per_mb)} per MB`;
  }
}

// Connections through the server's relay are paid per MB as they go, so
// while there are any, the balance is checked often (to fill up in time).
const relayedConnections = new Set();

function watchRelayed(pc) {
  relayedConnections.add(pc);
}

setInterval(async () => {
  for (const pc of relayedConnections) {
    if (pc.connectionState === "closed" || pc.connectionState === "failed") relayedConnections.delete(pc);
  }
  if (!quotaOn || !relayedConnections.size || !fillSignal || fillSignal.aborted) return;
  await refreshQuota(fillSignal).catch(() => {});
  fillPool();
}, 5000);

// Quota fade over time: check now and then whether to top the pool up.
setInterval(async () => {
  if (!quotaOn || !fillSignal || fillSignal.aborted) return;
  await refreshQuota(fillSignal).catch(() => {});
  fillPool();
}, 5 * 60 * 1000);
