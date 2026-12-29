"use strict";

// Quota (see src/challenge.rs): this browser solves puzzles (pow.js) in
// the background and deposits them as quota in its pool on the server.
// Joining a room, each message, upload and download is paid from it at
// once; only when the pool runs short does anyone wait. The pool can hold
// only so much quota, and it slowly fades, so the filling continues now
// and then.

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
let maxQuota = 0;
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
  costs = info.costs;
  quota = info.quota;
  fillSignal = signal;
  renderQuota();
  fillPool();
}

/** The server said how much quota is left (after paying for something). */
function setQuota(n) {
  quota = n;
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
  if (response.ok) quota = (await response.json()).quota;
  renderQuota();
}

/** Solves one puzzle and deposits it; `onProgress` gets 0-99. */
async function depositPuzzle(signal, urgent, onProgress) {
  earning++;
  renderQuota();
  try {
    const response = await fetch("/api/quota/challenge", { method: "POST", signal });
    if (!response.ok) throw new Error((await response.text()) || `error ${response.status}`);
    const challenge = await response.json();
    const progress = (p) => {
      earningPercent = p;
      renderQuota();
      onProgress?.(p);
    };
    const nonce = await solveChallenge(challenge, progress, signal, urgent);
    const deposit = await fetch("/api/quota/deposit", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ pool: POOL_ID, challenge: challenge.challenge, nonce }),
      signal,
    });
    if (!deposit.ok) throw new Error((await deposit.text()) || `error ${deposit.status}`);
    quota = (await deposit.json()).quota;
    return challenge.attempts;
  } finally {
    earning--;
    earningPercent = 0;
    renderQuota();
  }
}

/**
 * Sets aside `cost` quota for something about to be paid for, first
 * solving puzzles if there isn't enough (`onProgress` gets 0-99 of the
 * way there). `urgent`: someone is waiting, so it goes before other
 * puzzles.
 */
async function takeQuota(cost, signal, { urgent = true, onProgress } = {}) {
  if (!quotaOn) return;
  let puzzle = PUZZLE_QUOTA; // until the server says
  for (;;) {
    if (quota >= cost) {
      quota -= cost; // at once, so nothing else counts on the same quota
      renderQuota();
      fillPool();
      return;
    }
    const start = quota;
    const progress = (p) => onProgress?.(Math.min(99, Math.floor(((start + (p / 100) * puzzle) / cost) * 100)));
    puzzle = await depositPuzzle(signal, urgent, progress);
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
  const note = document.getElementById("quota-note");
  note.textContent = earning > 0 ? `filling… ${earningPercent}%` : full ? "full" : "";
  note.title = full
    ? `Full: within ${PUZZLE_QUOTA.toLocaleString()} of the maximum (past the mark on the bar).\n` +
      "Quota is topped up a puzzle at a time, and saved quota slowly fades."
    : "";
  if (costs) {
    const n = (x) => x.toLocaleString();
    panel.title =
      "Joining a room, messages, uploads and downloads cost quota. This keeps\n" +
      "the server from being flooded.\n\n" +
      "Your browser fills it by solving puzzles in the background, so it is\n" +
      `ready when you need it. It can save up to ${n(maxQuota)}; saved quota\n` +
      "slowly fades.\n\n" +
      `Joining a room: ${n(costs.join)}\n` +
      `Message: ${n(costs.message)}\n` +
      `Upload: ${n(costs.upload)} + ${n(costs.upload_per_mb)} per MB\n` +
      `Download: ${n(costs.download)} + ${n(costs.download_per_mb)} per MB`;
  }
}

// Quota fade over time: check now and then whether to top the pool up.
setInterval(async () => {
  if (!quotaOn || !fillSignal || fillSignal.aborted) return;
  await refreshQuota(fillSignal).catch(() => {});
  fillPool();
}, 5 * 60 * 1000);
