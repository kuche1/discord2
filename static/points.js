"use strict";

// Points (see src/challenge.rs): this browser solves puzzles (pow.js) in
// the background and deposits them as points in its pool on the server.
// Joining a room, each message, upload and download is paid from it at
// once; only when the pool runs short does anyone wait. The pool can hold
// only so many points, and they slowly fade, so the filling continues now
// and then.

/** This browser's pool: a secret id it makes up and keeps. */
const POOL_ID = (() => {
  let id = localStorage.getItem("points-pool");
  if (!/^[0-9a-f]{32}$/.test(id || "")) {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    id = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
    localStorage.setItem("points-pool", id);
  }
  return id;
})();

const MIB = 1024 * 1024;
let pointsOn = false; // the server charges points
let points = 0;       // our idea of the pool's points; the server's word wins
let maxPoints = 0;
let costs = null;     // what things cost, from the server
let filling = false;  // the background filling is running
let earning = 0;      // puzzles being solved right now
let earningPercent = 0; // of the current puzzle
let fillSignal = null; // stops the filling when the connection ends

const uploadCost = (bytes) => costs.upload + costs.upload_per_mb * Math.ceil(bytes / MIB);
const downloadCost = (bytes) => costs.download + costs.download_per_mb * Math.ceil(bytes / MIB);

/** Called on joining a room, with the welcome's `points` (or null). */
function pointsOnWelcome(info, signal) {
  pointsOn = info != null;
  if (!pointsOn) return;
  maxPoints = info.max_points;
  costs = info.costs;
  points = info.points;
  fillSignal = signal;
  renderPoints();
  fillPool();
}

/** The server said how many points are left (after paying for something). */
function setPoints(n) {
  points = n;
  renderPoints();
  fillPool();
}

async function refreshPoints(signal) {
  const response = await fetch("/api/points/balance", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ pool: POOL_ID }),
    signal,
  });
  if (response.ok) points = (await response.json()).points;
  renderPoints();
}

/** Solves one puzzle and deposits it; `onProgress` gets 0-99. */
async function depositPuzzle(signal, urgent, onProgress) {
  earning++;
  renderPoints();
  try {
    const response = await fetch("/api/points/challenge", { method: "POST", signal });
    if (!response.ok) throw new Error((await response.text()) || `error ${response.status}`);
    const challenge = await response.json();
    const progress = (p) => {
      earningPercent = p;
      renderPoints();
      onProgress?.(p);
    };
    const nonce = await solveChallenge(challenge, progress, signal, urgent);
    const deposit = await fetch("/api/points/deposit", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ pool: POOL_ID, challenge: challenge.challenge, nonce }),
      signal,
    });
    if (!deposit.ok) throw new Error((await deposit.text()) || `error ${deposit.status}`);
    points = (await deposit.json()).points;
    return challenge.attempts;
  } finally {
    earning--;
    earningPercent = 0;
    renderPoints();
  }
}

/**
 * Sets aside `cost` points for something about to be paid for, first
 * solving puzzles if there aren't enough (`onProgress` gets 0-99 of the
 * way there). `urgent`: someone is waiting, so it goes before other
 * puzzles.
 */
async function takePoints(cost, signal, { urgent = true, onProgress } = {}) {
  if (!pointsOn) return;
  let puzzle = 1000; // points per puzzle, until we know
  for (;;) {
    if (points >= cost) {
      points -= cost; // at once, so nothing else counts on the same points
      renderPoints();
      fillPool();
      return;
    }
    const start = points;
    const progress = (p) => onProgress?.(Math.min(99, Math.floor(((start + (p / 100) * puzzle) / cost) * 100)));
    puzzle = await depositPuzzle(signal, urgent, progress);
  }
}

/** Solves puzzles (urgently) until there are `cost` points. */
async function waitForPoints(cost, signal) {
  while (pointsOn && points < cost) await depositPuzzle(signal, true);
}

/** Fills the pool up in the background, a puzzle at a time. */
async function fillPool() {
  const signal = fillSignal;
  if (!pointsOn || filling || !signal) return;
  filling = true;
  try {
    while (!signal.aborted && points + 1000 <= maxPoints) {
      await depositPuzzle(signal, false);
    }
  } catch {
    // Disconnected, or refused (e.g. too many answers): tried again later.
  } finally {
    filling = false;
  }
}

/** Shows the pool at the bottom of the side panel. */
function renderPoints() {
  const panel = document.getElementById("points");
  panel.hidden = !pointsOn;
  if (!pointsOn) return;
  const shown = Math.max(0, Math.floor(points));
  document.getElementById("points-value").textContent = maxPoints
    ? `${shown.toLocaleString()} / ${maxPoints.toLocaleString()}`
    : shown.toLocaleString();
  document.getElementById("points-fill").style.width = maxPoints
    ? `${Math.min(100, (shown / maxPoints) * 100)}%`
    : "0";
  let note = "";
  if (earning > 0) note = `earning… ${earningPercent}%`;
  else if (maxPoints && shown + 1000 > maxPoints) note = "full";
  document.getElementById("points-note").textContent = note;
  if (costs) {
    const n = (x) => x.toLocaleString();
    panel.title =
      "Joining a room, messages, uploads and downloads cost points. Your browser\n" +
      "earns them by solving puzzles in the background, so they are ready when\n" +
      `you need them. It can save up to ${n(maxPoints)}; saved points slowly fade.\n\n` +
      `Joining a room: ${n(costs.join)}\n` +
      `Message: ${n(costs.message)}\n` +
      `Upload: ${n(costs.upload)} + ${n(costs.upload_per_mb)} per MB\n` +
      `Download: ${n(costs.download)} + ${n(costs.download_per_mb)} per MB`;
  }
}

// Points fade over time: check now and then whether to top the pool up.
setInterval(async () => {
  if (!pointsOn || !fillSignal || fillSignal.aborted) return;
  await refreshPoints(fillSignal).catch(() => {});
  fillPool();
}, 5 * 60 * 1000);
