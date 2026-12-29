"use strict";

// Screen sharing with WebRTC. Video goes directly between browsers; the
// server only relays the setup messages ("signals") over the WebSocket.
//
// Viewers choose what to watch: a viewer sends "watch" to a sharer, the
// sharer opens a connection to that viewer and sends an offer, the viewer
// answers, and both exchange network candidates. Each direction is its own
// RTCPeerConnection, so two people can share to each other at once:
//   outgoing: viewer id -> connection carrying my screen to them
//   incoming: sharer id -> { pc, stream } for a screen I am watching
//
// Every signal carries `pc`: the sender's side, "share" or "view".
//
// Connections first try without the TURN server (relays are a scarce
// server resource, and browsers reserve one for every connection given a
// TURN server, even if it ends up unused). A connection that fails, or
// isn't up within CONNECT_TIMEOUT, is rebuilt with TURN on both sides.

const canShareScreen = !!(navigator.mediaDevices && navigator.mediaDevices.getDisplayMedia);

let iceServers = []; // STUN servers, from the welcome message
let turnServer = null; // the TURN server and my credentials for it, if any
const CONNECT_TIMEOUT = 10000;
let localStream = null;   // my screen, while I am sharing
const outgoing = new Map();
const incoming = new Map();
const videoEls = new Map(); // tile key -> <video>, kept so streams don't restart on re-render

const shareButton = document.getElementById("share-screen");
const streamsEl = document.getElementById("streams");

if (!canShareScreen) shareButton.classList.add("unavailable");
shareButton.onclick = () => {
  if (!canShareScreen) return explainCannotShare();
  localStream ? stopSharing() : startSharing();
};

function explainCannotShare() {
  if (!window.isSecureContext) {
    addSystemLine(
      `Screen sharing is blocked by your browser because this page is not secure ` +
      `(${location.origin}). Browsers only allow it on HTTPS pages or on localhost. ` +
      `You can still watch other people's screens.`
    );
  } else {
    addSystemLine("Your browser does not support screen sharing. You can still watch other people's screens.");
  }
}

// ------------------------------------------------------------- sharing

// The sound of what is shared, where the browser can: Chrome and Edge share
// a tab's sound, and on Windows the whole computer's when sharing a screen
// or window. Firefox and Safari share no sound at all.
const SCREEN_AUDIO = {
  // Played as it is: voice processing would make music and games sound bad.
  echoCancellation: false,
  noiseSuppression: false,
  autoGainControl: false,
  // Leave this page's own sound (the voice chat) out of the computer's
  // sound, or the others would hear themselves.
  restrictOwnAudio: true,
};

async function startSharing() {
  try {
    localStream = await navigator.mediaDevices.getDisplayMedia({
      video: true,
      audio: SCREEN_AUDIO,
      systemAudio: "include", // offer the computer's sound for a whole screen
      windowAudio: "system",  // and for a window
    });
  } catch (e) {
    if (e.name !== "NotAllowedError") addSystemLine(`Could not share your screen: ${e.message}`);
    return; // NotAllowedError: the user closed the picker
  }
  // The browser's own "Stop sharing" bar ends the video track.
  localStream.getVideoTracks()[0].addEventListener("ended", stopSharing);
  for (const track of localStream.getAudioTracks()) track.contentHint = "music";
  if (localStream.getAudioTracks().length === 0) explainNoSound();
  send({ type: "sharing", active: true });
  updateShareButton();
  renderStreams();
}

function explainNoSound() {
  if (navigator.userAgentData) { // Chrome, Edge and the like
    addSystemLine(
      `Your screen is shared without sound. To share sound too, pick a browser tab with ` +
      `"Also share tab audio" on, or on Windows the entire screen with "Also share system audio" on.`
    );
  } else {
    addSystemLine("Your screen is shared without sound: this browser can't share sound. Chrome and Edge can.");
  }
}

function stopSharing() {
  if (!localStream) return;
  for (const track of localStream.getTracks()) track.stop();
  localStream = null;
  for (const pc of outgoing.values()) pc.close();
  outgoing.clear();
  send({ type: "sharing", active: false });
  updateShareButton();
  renderStreams();
}

function updateShareButton() {
  shareButton.textContent = localStream ? "Stop sharing" : "Share screen";
  shareButton.classList.toggle("danger", !!localStream);
}

// ------------------------------------------------------------ watching

function watch(sharerId, relay = false) {
  if (incoming.has(sharerId)) return;
  const pc = newPeerConnection(sharerId, "view", relay);
  const entry = { pc, stream: null };
  incoming.set(sharerId, entry);
  pc.ontrack = (e) => {
    entry.stream = e.streams[0];
    renderStreams();
  };
  onConnectionTrouble(pc, () => {
    if (incoming.get(sharerId) !== entry) return; // already replaced or stopped
    stopWatching(sharerId);
    if (!relay && turnServer) {
      watch(sharerId, true); // try again through the TURN server
    } else {
      const name = members.get(sharerId)?.name ?? "someone";
      addSystemLine(`Could not connect to ${name}'s screen`);
    }
  });
  signal(sharerId, { pc: "view", type: "watch", relay });
  renderStreams();
}

function stopWatching(sharerId, tellSharer = true) {
  const entry = incoming.get(sharerId);
  if (!entry) return;
  entry.pc.close();
  incoming.delete(sharerId);
  if (tellSharer) signal(sharerId, { pc: "view", type: "stop" });
  renderStreams();
}

// ------------------------------------------------------------ signaling

/** The configuration for a new connection, with the TURN server if `relay`. */
function rtcConfig(relay) {
  return { iceServers: relay && turnServer ? [...iceServers, turnServer] : iceServers };
}

/** Calls `onTrouble` once if `pc` fails or isn't connected in time. */
function onConnectionTrouble(pc, onTrouble) {
  let done = false;
  const trouble = () => {
    if (done || pc.connectionState === "closed") return;
    done = true;
    clearTimeout(timer);
    onTrouble();
  };
  const timer = setTimeout(() => {
    if (pc.connectionState !== "connected") trouble();
  }, CONNECT_TIMEOUT);
  pc.addEventListener("connectionstatechange", () => {
    if (pc.connectionState === "connected") clearTimeout(timer);
    if (pc.connectionState === "failed") trouble();
  });
}

function newPeerConnection(remoteId, side, relay = false) {
  const pc = new RTCPeerConnection(rtcConfig(relay));
  if (relay) watchRelayed(pc);
  pc.onicecandidate = (e) => {
    if (e.candidate) signal(remoteId, { pc: side, type: "candidate", candidate: e.candidate.toJSON() });
  };
  return pc;
}

function signal(to, data) {
  send({ type: "signal", to, data });
}

// Signals are handled one at a time, in order: a candidate must not be
// applied before the description it belongs to has finished applying.
let signalQueue = Promise.resolve();

function screenOnSignal(from, data) {
  signalQueue = signalQueue
    .then(() => handleSignal(from, data))
    .catch((e) => console.warn("screen share signal failed", e));
}

async function handleSignal(from, data) {
  if (data.pc === "view") {
    // From a viewer of my screen.
    if (data.type === "watch") {
      if (!localStream) return;
      outgoing.get(from)?.close();
      const pc = newPeerConnection(from, "share", !!data.relay);
      outgoing.set(from, pc);
      for (const track of localStream.getTracks()) pc.addTrack(track, localStream);
      await pc.setLocalDescription(); // creates the offer
      signal(from, { pc: "share", type: "offer", sdp: pc.localDescription.toJSON() });
    } else if (data.type === "answer") {
      await outgoing.get(from)?.setRemoteDescription(data.sdp);
    } else if (data.type === "candidate") {
      await outgoing.get(from)?.addIceCandidate(data.candidate);
    } else if (data.type === "stop") {
      outgoing.get(from)?.close();
      outgoing.delete(from);
    }
  } else if (data.pc === "share") {
    // From someone whose screen I am watching.
    const entry = incoming.get(from);
    if (!entry) return;
    if (data.type === "offer") {
      await entry.pc.setRemoteDescription(data.sdp);
      await entry.pc.setLocalDescription(); // creates the answer
      signal(from, { pc: "view", type: "answer", sdp: entry.pc.localDescription.toJSON() });
    } else if (data.type === "candidate") {
      await entry.pc.addIceCandidate(data.candidate);
    }
  }
}

// -------------------------------------------- hooks called by room.js

/** Connected (or reconnected): member ids are new, so start over. */
function screenOnWelcome(servers, turn) {
  iceServers = servers;
  turnServer = turn;
  closeAllConnections();
  if (localStream) send({ type: "sharing", active: true }); // still sharing after a reconnect
  renderStreams();
}

/** The WebSocket closed: nobody can be reached until we reconnect. */
function screenOnDisconnect() {
  closeAllConnections();
  renderStreams();
}

function screenOnSharing(id, active) {
  if (!active) stopWatching(id, false);
  renderStreams();
}

function screenOnLeft(id) {
  stopWatching(id, false);
  outgoing.get(id)?.close();
  outgoing.delete(id);
  renderStreams();
}

function closeAllConnections() {
  for (const pc of outgoing.values()) pc.close();
  outgoing.clear();
  for (const entry of incoming.values()) entry.pc.close();
  incoming.clear();
}

// ------------------------------------------------------------ rendering

function renderStreams() {
  const tiles = [];
  const keys = new Set();

  if (localStream) {
    keys.add("local");
    tiles.push(streamTile("local", "Your screen" + noSound(localStream), localStream, true, [["Stop sharing", stopSharing]]));
  }
  for (const m of members.values()) {
    if (!m.sharing || m.id === myId) continue;
    const entry = incoming.get(m.id);
    if (entry) {
      keys.add(m.id);
      const title = entry.stream ? `${m.name}'s screen${noSound(entry.stream)}` : `Connecting to ${m.name}'s screen…`;
      tiles.push(streamTile(m.id, title, entry.stream, false, [["Stop watching", () => stopWatching(m.id)]]));
    } else {
      tiles.push(streamTile(null, `${m.name} is sharing their screen`, null, false, [["Watch", () => watch(m.id)]]));
    }
  }

  for (const key of videoEls.keys()) if (!keys.has(key)) videoEls.delete(key);
  streamsEl.replaceChildren(...tiles);
  streamsEl.hidden = tiles.length === 0;
}

function noSound(stream) {
  return stream.getAudioTracks().length ? "" : " (no sound)";
}

function streamTile(key, title, stream, isLocal, actions) {
  const tile = document.createElement("div");
  tile.className = "stream-tile";

  const bar = document.createElement("div");
  bar.className = "stream-bar";
  const label = document.createElement("span");
  label.textContent = title;
  bar.append(label);
  for (const [text, onClick] of actions) {
    const button = document.createElement("button");
    button.textContent = text;
    button.className = "secondary";
    button.onclick = onClick;
    bar.append(button);
  }
  tile.append(bar);

  if (stream) {
    let video = videoEls.get(key);
    if (!video) {
      video = document.createElement("video");
      video.autoplay = true;
      video.playsInline = true;
      video.muted = isLocal; // never play my own shared audio back to me
      video.controls = !isLocal; // volume and fullscreen for viewers
      videoEls.set(key, video);
    }
    if (video.srcObject !== stream) video.srcObject = stream;
    tile.append(video);
  }
  return tile;
}
