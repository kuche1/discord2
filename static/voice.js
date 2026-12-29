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

const canUseVoice = !!(navigator.mediaDevices && navigator.mediaDevices.getUserMedia);

let micStream = null;   // my microphone, while I am in voice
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
  if (!canUseVoice) return explainCannotUseVoice();
  micStream ? leaveVoice() : joinVoice();
};
muteButton.onclick = () => setMuted(!micMuted);

function explainCannotUseVoice() {
  if (!window.isSecureContext) {
    addSystemLine(
      `Voice chat is blocked by your browser because this page is not secure ` +
      `(${location.origin}). Browsers only allow the microphone on HTTPS pages or on localhost.`
    );
  } else {
    addSystemLine("Your browser does not support voice chat.");
  }
}

// ------------------------------------------------------ joining/leaving

async function joinVoice() {
  try {
    micStream = await navigator.mediaDevices.getUserMedia({
      audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
    });
  } catch (e) {
    const reasons = {
      NotAllowedError: "Voice chat needs your microphone; your browser did not allow it.",
      NotFoundError: "No microphone found. Plug one in (or check that your system's sound settings show it as an input) and try again.",
      NotReadableError: "Your microphone is in use by another program or could not be opened.",
    };
    addSystemLine(reasons[e.name] ?? `Could not use your microphone: ${e.message}`);
    return;
  }
  // Created on a click, so the browser lets it play sound.
  audioContext ??= new AudioContext();
  audioContext.resume().catch(() => {});
  myMeter = newMeter(micStream);
  micMuted = false;
  announceVoice();
  updateVoiceButtons();
  connectToVoiceMembers();
}

function leaveVoice() {
  if (!micStream) return;
  for (const track of micStream.getTracks()) track.stop();
  micStream = null;
  myMeter?.stop();
  myMeter = null;
  closeAllVoicePeers();
  send({ type: "voice", active: false, muted: false });
  updateVoiceButtons();
}

function setMuted(muted) {
  if (!micStream) return;
  micMuted = muted;
  for (const track of micStream.getAudioTracks()) track.enabled = !muted;
  announceVoice();
  updateVoiceButtons();
}

function announceVoice() {
  send({ type: "voice", active: true, muted: micMuted });
}

function updateVoiceButtons() {
  voiceButton.textContent = micStream ? "Leave voice" : "Join voice";
  voiceButton.classList.toggle("danger", !!micStream);
  muteButton.hidden = !micStream;
  muteButton.textContent = micMuted ? "Unmute" : "Mute";
  muteButton.classList.toggle("danger", micMuted);
}

/** Starts connections to everyone in voice whom I am the one to call. */
function connectToVoiceMembers() {
  if (!micStream) return;
  for (const m of members.values()) {
    if (m.voice?.active && m.id !== myId && myId < m.id && !voicePeers.has(m.id)) callVoice(m.id);
  }
}

// --------------------------------------------------------- connections

function newVoicePeer(id, relay = false) {
  const pc = new RTCPeerConnection(rtcConfig(relay));
  if (relay) watchRelayed(pc);
  const peer = { pc, audio: null, meter: null, sound: null, relay };
  voicePeers.set(id, peer);

  for (const track of micStream.getTracks()) pc.addTrack(track, micStream);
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
  const { pc } = newVoicePeer(id, relay);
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
  if (!micStream) return;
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
  }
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
  return !!micStream && m.id !== myId && !!m.voice?.active;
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
  if (micStream) {
    announceVoice(); // still in voice after a reconnect
    connectToVoiceMembers();
  }
}

function voiceOnDisconnect() {
  closeAllVoicePeers();
}

function voiceOnVoice(id, active) {
  if (!active) closeVoicePeer(id);
  else if (micStream && id !== myId && myId < id && !voicePeers.has(id)) callVoice(id);
}

function voiceOnLeft(id) {
  closeVoicePeer(id);
}
