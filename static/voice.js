"use strict";

// Voice chat with WebRTC. Everyone in a room's voice chat is connected
// directly to everyone else in it (a "mesh"), which works well for a small
// group. The server only tracks who is in voice and relays the setup
// messages ("signals").
//
// For each pair of people in voice, the one with the lower member id
// starts the connection (sends the offer), so two people joining at the
// same moment never both or neither start it. Every signal carries
// `pc: "voice"`.
//
// Like screen sharing, a call first tries without the TURN server; if it
// fails, the caller calls again with it (see screen.js).
//
// No microphone is needed: without one (none found, not allowed, or a page
// that isn't secure) I join to listen only, and "Unmute" asks for it again.

const canUseVoice = !!window.RTCPeerConnection;
const canUseMic = !!(navigator.mediaDevices && navigator.mediaDevices.getUserMedia);

let inVoice = false;
let micStream = null;   // my microphone, while I am in voice with one
let micMuted = false;
const voicePeers = new Map(); // member id -> { pc, audio, meter, sound }
let audioContext = null;
let myMeter = null;
const speaking = new Set(); // member ids currently speaking

const voiceButton = document.getElementById("voice");
const muteButton = document.getElementById("mute");
const voiceAudioEl = document.getElementById("voice-audio");

if (!canUseVoice) voiceButton.classList.add("unavailable");
voiceButton.onclick = () => {
  if (!canUseVoice) return addSystemLine("Your browser does not support voice chat.");
  inVoice ? leaveVoice() : joinVoice();
};
muteButton.onclick = () => setMuted(!(micMuted || !micStream));

// ------------------------------------------------------ joining/leaving

/** My microphone, or null (said why in the chat) to listen only. */
async function getMic() {
  const listening = "You can still listen; click Unmute to try again.";
  if (!canUseMic) {
    addSystemLine(window.isSecureContext
      ? `Your browser can't use a microphone. You can still listen.`
      : `Browsers only allow the microphone on secure (HTTPS) pages, and this one ` +
        `(${location.origin}) isn't. You can still listen.`);
    return null;
  }
  try {
    return await navigator.mediaDevices.getUserMedia({
      audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
    });
  } catch (e) {
    const reasons = {
      NotAllowedError: "Your browser did not allow the microphone.",
      NotFoundError: "No microphone found (check that your system's sound settings show one as an input).",
      NotReadableError: "Your microphone is in use by another program or could not be opened.",
    };
    addSystemLine(`${reasons[e.name] ?? `Could not use your microphone: ${e.message}.`} ${listening}`);
    return null;
  }
}

async function joinVoice() {
  // Created on a click, so the browser lets it play sound.
  audioContext ??= new AudioContext();
  audioContext.resume().catch(() => {});
  voiceButton.disabled = true; // while the browser asks for the microphone
  const mic = await getMic();
  voiceButton.disabled = false;
  inVoice = true;
  micMuted = false;
  useMic(mic);
  announceVoice();
  updateVoiceButtons();
  connectToVoiceMembers();
}

function useMic(mic) {
  micStream = mic;
  myMeter = mic && newMeter(mic);
}

function leaveVoice() {
  if (!inVoice) return;
  inVoice = false;
  for (const track of micStream?.getTracks() ?? []) track.stop();
  micStream = null;
  myMeter?.stop();
  myMeter = null;
  closeAllVoicePeers();
  send({ type: "voice", active: false, muted: false });
  updateVoiceButtons();
}

async function setMuted(muted) {
  if (!inVoice) return;
  if (!muted && !micStream) {
    // Listening only: ask for the microphone again, and if I get it, call
    // everyone again so they hear me.
    const mic = await getMic();
    if (!mic) return;
    if (!inVoice || micStream) { for (const track of mic.getTracks()) track.stop(); return; }
    useMic(mic);
    micMuted = false;
    announceVoice();
    updateVoiceButtons();
    recallVoicePeers();
    return;
  }
  if (!micStream) return;
  micMuted = muted;
  for (const track of micStream.getAudioTracks()) track.enabled = !muted;
  announceVoice();
  updateVoiceButtons();
}

function announceVoice() {
  send({ type: "voice", active: true, muted: micMuted, no_mic: !micStream });
}

function updateVoiceButtons() {
  voiceButton.textContent = inVoice ? "Leave voice" : "Join voice";
  voiceButton.classList.toggle("danger", inVoice);
  muteButton.hidden = !inVoice;
  const muted = micMuted || !micStream;
  muteButton.replaceChildren(micIcon(muted), muted ? "Unmute" : "Mute");
  muteButton.classList.toggle("danger", muted);
  muteButton.title = !micStream
    ? "You are listening only, without a microphone. Click to use one."
    : muted ? "Nobody hears you. Click to unmute." : "Click to mute your microphone.";
}

/** Starts connections to everyone in voice whom I am the one to call. */
function connectToVoiceMembers() {
  if (!inVoice) return;
  for (const m of members.values()) {
    if (m.voice?.active && m.id !== myId && myId < m.id && !voicePeers.has(m.id)) callVoice(m.id);
  }
}

// --------------------------------------------------------- connections

/** `calling`: I make the offer (else I answer one). */
function newVoicePeer(id, relay = false, calling = false) {
  const pc = new RTCPeerConnection(rtcConfig(relay));
  if (relay) watchRelayed(pc);
  const peer = { pc, audio: null, meter: null, sound: null, relay };
  voicePeers.set(id, peer);

  if (micStream) {
    for (const track of micStream.getTracks()) pc.addTrack(track, micStream);
  } else if (calling) {
    pc.addTransceiver("audio", { direction: "recvonly" }); // listening only
  }
  pc.onicecandidate = (e) => {
    if (e.candidate) signal(id, { pc: "voice", type: "candidate", candidate: e.candidate.toJSON() });
  };
  pc.ontrack = (e) => {
    const stream = e.streams[0];
    if (!peer.audio) {
      // Muted: the sound is played through `peer.sound` (for its volume),
      // but Chrome only hands a call's audio to it while it is also
      // attached to an element.
      peer.audio = document.createElement("audio");
      peer.audio.autoplay = true;
      peer.audio.muted = true;
      voiceAudioEl.append(peer.audio);
    }
    peer.audio.srcObject = stream;
    peer.audio.play().catch(() => {});
    peer.sound?.stop();
    peer.sound = newSound(stream, id);
    peer.meter?.stop();
    peer.meter = newMeter(stream, id);
  };
  onConnectionTrouble(pc, () => {
    if (voicePeers.get(id) !== peer) return; // already replaced or closed
    closeVoicePeer(id);
    if (relay || !turnServer) {
      const name = members.get(id)?.name ?? "someone";
      addSystemLine(`Could not connect to ${name} in voice chat`);
    } else if (myId < id) {
      callVoice(id, true); // call again through the TURN server
    } else {
      signal(id, { pc: "voice", type: "retry" }); // ask the caller to
    }
  });
  return peer;
}

async function callVoice(id, relay = false) {
  const { pc } = newVoicePeer(id, relay, true);
  await pc.setLocalDescription(); // creates the offer
  signal(id, { pc: "voice", type: "offer", sdp: pc.localDescription.toJSON(), relay });
}

function closeVoicePeer(id) {
  const peer = voicePeers.get(id);
  if (!peer) return;
  peer.pc.close();
  peer.meter?.stop();
  peer.sound?.stop();
  peer.audio?.remove();
  voicePeers.delete(id);
  setSpeaking(id, false);
}

/** Connects to everyone again, e.g. to send them my microphone. */
function recallVoicePeers() {
  for (const [id, peer] of [...voicePeers]) {
    if (myId < id) {
      closeVoicePeer(id);
      callVoice(id, peer.relay);
    } else {
      signal(id, { pc: "voice", type: "call-again" }); // the caller is them
    }
  }
}

function closeAllVoicePeers() {
  for (const id of [...voicePeers.keys()]) closeVoicePeer(id);
  speaking.clear();
  renderMembers();
}

let voiceSignalQueue = Promise.resolve();

function voiceOnSignal(from, data) {
  // One at a time, in order (see screen.js).
  voiceSignalQueue = voiceSignalQueue
    .then(() => handleVoiceSignal(from, data))
    .catch((e) => console.warn("voice signal failed", e));
}

async function handleVoiceSignal(from, data) {
  if (!inVoice) return;
  if (data.type === "offer") {
    closeVoicePeer(from); // a fresh call replaces an old one
    const { pc } = newVoicePeer(from, !!data.relay);
    await pc.setRemoteDescription(data.sdp);
    await pc.setLocalDescription(); // creates the answer
    signal(from, { pc: "voice", type: "answer", sdp: pc.localDescription.toJSON() });
  } else if (data.type === "answer") {
    await voicePeers.get(from)?.pc.setRemoteDescription(data.sdp);
  } else if (data.type === "candidate") {
    await voicePeers.get(from)?.pc.addIceCandidate(data.candidate);
  } else if (data.type === "retry") {
    // The call to them failed on their side: call again with TURN.
    if (myId < from && turnServer && !voicePeers.get(from)?.relay) {
      closeVoicePeer(from);
      callVoice(from, true);
    }
  } else if (data.type === "call-again") {
    // They got a microphone since: call again so it is sent.
    if (myId < from) {
      const relay = !!voicePeers.get(from)?.relay;
      closeVoicePeer(from);
      callVoice(from, relay);
    }
  }
}

// ---------------------------------------------------------------- icons

const SVG_NS = "http://www.w3.org/2000/svg";

function svgIcon(className, paths) {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("icon", className);
  for (const [tag, attrs] of paths) {
    const el = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
    svg.append(el);
  }
  return svg;
}

const MIC_PATH = "M12 14a3 3 0 0 0 3-3V5a3 3 0 0 0-6 0v6a3 3 0 0 0 3 3zm5-3a5 5 0 0 1-10 0H5a7 7 0 0 0 6 6.93V21h2v-3.07A7 7 0 0 0 19 11h-2z";
const HEADPHONES_PATH = "M12 3a9 9 0 0 0-9 9v6a3 3 0 0 0 3 3h2v-8H5v-1a7 7 0 0 1 14 0v1h-3v8h2a3 3 0 0 0 3-3v-6a9 9 0 0 0-9-9z";

/** A microphone, struck through (and red) if `muted`. */
function micIcon(muted) {
  const paths = [["path", { d: MIC_PATH, fill: "currentColor" }]];
  if (muted) {
    // A gap around the line, so it reads as a strike, not part of the mic.
    paths.push(["line", { x1: 4, y1: 3, x2: 20, y2: 21, class: "strike-gap" }]);
    paths.push(["line", { x1: 4, y1: 3, x2: 20, y2: 21, class: "strike" }]);
  }
  return svgIcon(muted ? "mic-muted" : "mic", paths);
}

/** How someone is in voice: talking, muted, or listening only. */
function voiceIcon(voice) {
  if (voice.no_mic) {
    return svgIcon("listening", [["path", { d: HEADPHONES_PATH, fill: "currentColor" }]]);
  }
  return micIcon(voice.muted);
}

// --------------------------------------------------------------- volume
//
// Each person's volume is only for what I hear, remembered per name (member
// ids change on every reconnect). Up to 200%, for quiet microphones.

const VOLUMES_KEY = "voice-volumes";
const volumes = (() => {
  try { return JSON.parse(localStorage.getItem(VOLUMES_KEY)) ?? {}; } catch { return {}; }
})();
let volumeOpenFor = null; // member id whose volume slider is shown

function volumeOf(id) {
  return volumes[members.get(id)?.name] ?? 1;
}

function setVolume(id, volume) {
  const name = members.get(id)?.name;
  if (name === undefined) return;
  if (volume === 1) delete volumes[name];
  else volumes[name] = volume;
  localStorage.setItem(VOLUMES_KEY, JSON.stringify(volumes));
  voicePeers.get(id)?.sound?.setVolume(volume);
}

/** Plays a stream at member `id`'s volume. */
function newSound(stream, id) {
  const source = audioContext.createMediaStreamSource(stream);
  const gain = audioContext.createGain();
  gain.gain.value = volumeOf(id);
  source.connect(gain).connect(audioContext.destination);
  return {
    setVolume(volume) { gain.gain.value = volume; },
    stop() {
      source.disconnect();
      gain.disconnect();
    },
  };
}

/** Whether I can change member `id`'s volume: both of us are in voice. */
function canSetVolume(m) {
  return inVoice && m.id !== myId && !!m.voice?.active;
}

function toggleVolumeControl(id) {
  volumeOpenFor = volumeOpenFor === id ? null : id;
  renderMembers();
}

/** The slider shown under member `id` in the member list. */
function volumeControl(id) {
  const row = document.createElement("div");
  row.className = "volume";
  row.onclick = (e) => e.stopPropagation(); // not a click on the name
  const slider = document.createElement("input");
  slider.type = "range";
  slider.min = 0;
  slider.max = 200;
  slider.step = 5;
  slider.value = Math.round(volumeOf(id) * 100);
  const label = document.createElement("span");
  const show = () => { label.textContent = `${slider.value}%`; };
  show();
  slider.oninput = () => {
    show();
    setVolume(id, slider.value / 100);
  };
  slider.ondblclick = () => { // back to normal
    slider.value = 100;
    slider.oninput();
  };
  slider.title = "Double-click for 100%";
  row.append(slider, label);
  return row;
}

// ------------------------------------------------------------- speaking

/**
 * Watches the loudness of a stream and marks member `id` (me if omitted)
 * as speaking while it is above a threshold.
 */
function newMeter(stream, id) {
  const source = audioContext.createMediaStreamSource(stream);
  const analyser = audioContext.createAnalyser();
  analyser.fftSize = 512;
  source.connect(analyser);
  const samples = new Float32Array(analyser.fftSize);
  let quietSince = 0;
  const timer = setInterval(() => {
    const who = id ?? myId;
    analyser.getFloatTimeDomainData(samples);
    let sum = 0;
    for (const x of samples) sum += x * x;
    const loud = Math.sqrt(sum / samples.length) > 0.02 && !(id === undefined && micMuted);
    // Stay "speaking" briefly after it goes quiet, so it doesn't flicker.
    const now = performance.now();
    if (loud) quietSince = 0;
    else if (!quietSince) quietSince = now;
    setSpeaking(who, loud || now - quietSince < 300);
  }, 100);
  return {
    stop() {
      clearInterval(timer);
      source.disconnect();
      setSpeaking(id ?? myId, false);
    },
  };
}

function setSpeaking(id, isSpeaking) {
  if (speaking.has(id) === isSpeaking) return;
  isSpeaking ? speaking.add(id) : speaking.delete(id);
  membersEl.querySelector(`li[data-id="${id}"]`)?.classList.toggle("speaking", isSpeaking);
}

// -------------------------------------------- hooks called by room.js

/** Connected (or reconnected): member ids are new, so start over. */
function voiceOnWelcome() {
  closeAllVoicePeers();
  if (inVoice) {
    announceVoice(); // still in voice after a reconnect
    connectToVoiceMembers();
  }
}

function voiceOnDisconnect() {
  closeAllVoicePeers();
}

function voiceOnVoice(id, active) {
  if (!active) closeVoicePeer(id);
  else if (inVoice && id !== myId && myId < id && !voicePeers.has(id)) callVoice(id);
}

function voiceOnLeft(id) {
  closeVoicePeer(id);
}
