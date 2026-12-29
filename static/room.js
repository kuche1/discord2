"use strict";

const room = decodeURIComponent(location.pathname.split("/")[2] || "");
const $ = (id) => document.getElementById(id);

const messagesEl = $("messages");
const membersEl = $("members");
const input = $("message-input");

let nickname = localStorage.getItem("nickname") || "";
let ws = null;
let myId = null;
let myToken = null;        // secret for uploads, given by the server on join
let joined = false;        // welcomed into the room on the current connection
let notLetIn = null;       // why the server refused the current connection
let connection = null;     // aborts work for the current connection when it ends
let maxUploadBytes = 0;
let lastMessageId = 0;     // newest stored message shown, to skip repeats after a reconnect
let oldestMessageId = null; // oldest stored message shown, for loading older ones
let hasOlder = false;       // the server has messages older than oldestMessageId
let loadingOlder = false;   // a history request is on its way
const members = new Map(); // id -> { id, name, sharing }

$("room-title").textContent = "#" + room;
document.title = "#" + room + " · discord2";

// ---------------------------------------------------------------- name

function askName() {
  $("name-input").value = nickname;
  $("name-dialog").showModal();
}

$("name-form").onsubmit = () => {
  const name = $("name-input").value.trim();
  if (!name) return false;
  nickname = name;
  localStorage.setItem("nickname", nickname);
  connect(); // reconnects with the new name if already connected
};

$("name-dialog").oncancel = (e) => {
  if (!nickname) e.preventDefault(); // a name is required the first time
};

$("change-name").onclick = askName;

// ---------------------------------------------------------- connection

let reconnectTimer = null;

let joiningText = ""; // what the joining screen says during this attempt

/** Connects to the room; `text` is shown until it is joined. */
function connect(text = everJoined ? "Reconnecting…" : "Joining…") {
  clearTimeout(reconnectTimer);
  if (ws) {
    ws.onclose = null; // this close is intentional; don't auto-reconnect
    ws.close();
  }

  joined = false;
  notLetIn = null;
  connection?.abort();
  connection = new AbortController();

  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const url = `${proto}//${location.host}/api/rooms/${encodeURIComponent(room)}/ws` +
              `?name=${encodeURIComponent(nickname)}`;
  joiningText = text;
  showJoining(text);
  const socket = new WebSocket(url);
  ws = socket;

  socket.onmessage = (e) => handle(JSON.parse(e.data));
  socket.onclose = () => {
    if (ws !== socket) return;
    joined = false;
    connection.abort();
    members.clear();
    renderMembers();
    screenOnDisconnect();
    voiceOnDisconnect();
    if (notLetIn) {
      showJoining(`Couldn't join: ${notLetIn}. Trying again in 30 seconds…`, { failed: true });
      reconnectTimer = setTimeout(connect, 30000);
    } else {
      // The same text through every attempt until it's back.
      const lost = "Connection lost, reconnecting…";
      showJoining(lost);
      reconnectTimer = setTimeout(() => connect(lost), 2000);
    }
  };
}

function send(msg) {
  if (joined && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(msg));
    return true;
  }
  return false;
}

function handle(msg) {
  switch (msg.type) {
    case "pay": {
      // Joining costs quota (see quota.js): proof that this is a
      // person's browser and not a script opening connections in bulk.
      const socket = ws;
      const signal = connection.signal;
      (async () => {
        quotaOn = true;
        await refreshQuota(signal);
        await takeQuota(msg.cost, signal, {
          onProgress: (p) => showJoining(`Filling quota… ${p}%`, { progress: p }),
        });
        if (ws !== socket || socket.readyState !== WebSocket.OPEN) return;
        socket.send(JSON.stringify({ type: "pay", pool: POOL_ID }));
        showJoining(joiningText);
      })().catch((e) => {
        if (e.name !== "AbortError") showJoining(`Couldn't join: ${e.message}`, { failed: true });
      });
      break;
    }
    case "quota":
      setBalance(msg);
      break;
    case "refused":
      notLetIn = msg.reason;
      break;
    case "welcome":
      joined = true;
      everJoined = true;
      hideJoining();
      quotaOnWelcome(msg.quota, connection.signal);
      retryFileUnlocks();
      myId = msg.you.id;
      myToken = msg.token;
      maxUploadBytes = msg.max_upload_bytes;
      input.maxLength = msg.max_message_chars;
      members.clear();
      for (const m of msg.members) members.set(m.id, m);
      renderMembers();
      screenOnWelcome(...iceServersFrom(msg));
      voiceOnWelcome();
      attachmentsOnWelcome();
      unconfirmed.length = 0;
      loadingOlder = false;
      if (oldestMessageId === null) {
        // Nothing shown yet: this is the start of the visible history.
        hasOlder = msg.history_more;
        if (!hasOlder) showBeginning();
      }
      // On a reconnect, only show what was sent while we were away.
      for (const m of msg.history) if (m.id > lastMessageId) addMessage(m, null);
      addSystemLine(`You joined as ${msg.you.name}`);
      loadOlderIfNeeded();
      break;
    case "history":
      if (msg.before !== oldestMessageId) break; // an answer to an old request
      loadingOlder = false;
      prependMessages(msg.messages);
      hasOlder = msg.more;
      if (!hasOlder) showBeginning();
      loadOlderIfNeeded();
      break;
    case "joined":
      members.set(msg.member.id, { ...msg.member, sharing: false, voice: { active: false, muted: false, no_mic: false } });
      renderMembers();
      addSystemLine(`${msg.member.name} joined`);
      break;
    case "left": {
      const m = members.get(msg.id);
      members.delete(msg.id);
      renderMembers();
      screenOnLeft(msg.id);
      voiceOnLeft(msg.id);
      if (m) addSystemLine(`${m.name} left`);
      break;
    }
    case "sharing": {
      const m = members.get(msg.id);
      if (!m) break;
      m.sharing = msg.active;
      renderMembers();
      screenOnSharing(msg.id, msg.active);
      if (msg.id !== myId) {
        addSystemLine(`${m.name} ${msg.active ? "started" : "stopped"} sharing their screen`);
      }
      break;
    }
    case "voice": {
      const m = members.get(msg.id);
      if (!m) break;
      const wasActive = m.voice.active;
      m.voice = { active: msg.active, muted: msg.muted, no_mic: msg.no_mic };
      renderMembers();
      voiceOnVoice(msg.id, msg.active);
      if (msg.id !== myId && wasActive !== msg.active) {
        addSystemLine(`${m.name} ${msg.active ? "joined" : "left"} voice chat`);
      }
      break;
    }
    case "signal":
      if (msg.data?.pc === "voice") voiceOnSignal(msg.from, msg.data);
      else screenOnSignal(msg.from, msg.data);
      break;
    case "message":
      if (msg.author_member === myId) unconfirmed.shift();
      addMessage(msg.message, msg.author_member);
      break;
    case "rejected":
      giveBack(unconfirmed.shift(), msg);
      break;
    case "deleted":
      // Removed by the server's storage cleanup.
      for (const id of msg.messages) messagesEl.querySelector(`li[data-id="${id}"]`)?.remove();
      for (const id of msg.files) {
        const el = messagesEl.querySelector(`.file[data-file="${id}"]`);
        if (el) el.replaceWith(buildFile({ ...el.file, deleted: true }));
      }
      break;
    case "error":
      addSystemLine(`Error: ${msg.message}`);
      break;
    default:
      console.warn("unknown message", msg);
  }
}

// ----------------------------------------------------------- rendering

/**
 * The STUN servers and the TURN server (or null) for screen sharing and
 * voice chat. The built-in ones are at the same host name as this page.
 */
function iceServersFrom(welcome) {
  const host = location.hostname;
  const stun = [];
  if (welcome.stun_port) stun.push({ urls: `stun:${host}:${welcome.stun_port}` });
  for (const url of welcome.stun_servers) stun.push({ urls: url });
  const turn = welcome.turn && {
    urls: `turn:${host}:${welcome.turn.port}?transport=udp`,
    username: welcome.turn.username,
    credential: welcome.turn.credential,
  };
  return [stun, turn];
}

// ------------------------------------------------------------ joining

let everJoined = false; // the room has been shown: later joins are reconnects
const joiningEl = $("joining");
$("joining-room").textContent = "#" + room;

/**
 * Covers the page (or, after the first join, the chat, dimmed) with a card
 * saying what's happening; `progress` (0-100) shows a bar.
 */
function showJoining(text, { progress = null, failed = false } = {}) {
  joiningEl.classList.remove("gone");
  joiningEl.classList.toggle("over-content", everJoined);
  joiningEl.classList.toggle("failed", failed);
  $("joining-text").textContent = text;
  joiningEl.querySelector(".joining-bar").hidden = progress === null;
  if (progress !== null) $("joining-fill").style.width = `${progress}%`;
}

function hideJoining() {
  joiningEl.classList.add("gone");
}

function isScrolledToBottom() {
  return messagesEl.scrollHeight - messagesEl.scrollTop - messagesEl.clientHeight < 40;
}

function appendMessage(li) {
  const stick = isScrolledToBottom();
  messagesEl.appendChild(li);
  if (stick) messagesEl.scrollTop = messagesEl.scrollHeight;
  // Images and videos grow once loaded; stay at the bottom if we were there.
  if (!stick) return;
  for (const media of li.querySelectorAll(".media")) {
    onMediaSized(media, () => { messagesEl.scrollTop = messagesEl.scrollHeight; });
  }
}

function addSystemLine(text) {
  const li = document.createElement("li");
  li.className = "system";
  li.textContent = text;
  appendMessage(li);
}

/**
 * Shows a new stored message at the bottom. `authorMember` is the sender's
 * connection id for live messages (to highlight my own), or null for history.
 */
function addMessage(message, authorMember) {
  lastMessageId = Math.max(lastMessageId, message.id);
  if (oldestMessageId === null) oldestMessageId = message.id;
  appendMessage(buildMessage(message, authorMember));
}

/** Shows older messages (oldest first) above the ones already shown. */
function prependMessages(messages) {
  if (messages.length === 0) return;
  oldestMessageId = messages[0].id;
  const items = messages.map((m) => buildMessage(m, null));

  // Keep what the user is looking at in place while content is added above.
  const heightBefore = messagesEl.scrollHeight;
  const first = messagesEl.querySelector("li:not(.beginning)");
  for (const li of items) messagesEl.insertBefore(li, first);
  messagesEl.scrollTop += messagesEl.scrollHeight - heightBefore;

  // Media above the view grows when it loads; shift by the same amount.
  for (const li of items) {
    let height = li.offsetHeight;
    for (const media of li.querySelectorAll(".media")) {
      onMediaSized(media, () => {
        if (li.offsetTop < messagesEl.scrollTop) messagesEl.scrollTop += li.offsetHeight - height;
        height = li.offsetHeight;
      });
    }
  }
}

function onMediaSized(media, callback) {
  media.addEventListener(media.tagName === "IMG" ? "load" : "loadedmetadata", callback, { once: true });
}

/** Asks for older messages when the user is near the top (or the list is short). */
function loadOlderIfNeeded() {
  if (!hasOlder || loadingOlder || oldestMessageId === null) return;
  if (messagesEl.scrollTop > 300 && messagesEl.scrollHeight > messagesEl.clientHeight + 300) return;
  loadingOlder = send({ type: "history", before: oldestMessageId });
}

messagesEl.addEventListener("scroll", loadOlderIfNeeded);

function showBeginning() {
  if (messagesEl.querySelector(".beginning")) return;
  const li = document.createElement("li");
  li.className = "system beginning";
  li.textContent = `This is the beginning of #${room}`;
  messagesEl.prepend(li);
}

/** A message: its text (if any), then its files. */
function buildMessage({ id, author, text, files, sent_at }, authorMember) {
  const li = messageItem(author, authorMember, sent_at);
  li.dataset.id = id;
  if (text) {
    const body = document.createElement("div");
    body.className = "text";
    body.textContent = text; // textContent, never innerHTML: no HTML injection
    li.append(body);
  }
  for (const file of files) li.append(buildFile(file));
  return li;
}

/** Creates a message item with the author and time line filled in. */
function messageItem(authorName, authorMember, sentAt) {
  const li = document.createElement("li");
  li.className = "chat";

  const meta = document.createElement("div");
  meta.className = "meta";
  const author = document.createElement("span");
  author.className = "author" + (authorMember !== null && authorMember === myId ? " me" : "");
  author.textContent = authorName;
  const time = document.createElement("time");
  time.textContent = formatTime(sentAt);
  time.title = new Date(sentAt).toLocaleString();
  meta.append(author, time);
  li.append(meta);
  return li;
}

/** "14:05" for today, "28 Dec 14:05" for earlier days. */
function formatTime(ms) {
  const date = new Date(ms);
  const time = date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (date.toDateString() === new Date().toDateString()) return time;
  return date.toLocaleDateString([], { day: "numeric", month: "short" }) + " " + time;
}

/**
 * One file of a message: a preview for images, video and audio, and a link.
 * Downloads need a solved puzzle, so the addresses are filled in once it
 * comes into view and its puzzle is solved (see unlockFile).
 */
function buildFile(file) {
  const el = document.createElement("div");
  el.className = "file";
  el.dataset.file = file.id;
  el.file = file; // kept so it can be rebuilt when the file is deleted

  if (file.deleted) {
    const card = document.createElement("div");
    card.className = "file-card deleted";
    const name = document.createElement("span");
    name.className = "name";
    name.textContent = file.name;
    const note = document.createElement("span");
    note.className = "size";
    note.textContent = "file deleted";
    card.append(name, note);
    el.append(card);
    return el;
  }

  const setUrl = []; // what to do with the address once unlocked
  if (file.kind === "image") {
    const link = document.createElement("a");
    link.target = "_blank";
    const img = document.createElement("img");
    img.alt = file.name;
    img.className = "media";
    link.append(img);
    el.append(link);
    setUrl.push((url) => { link.href = url; img.src = url; });
  } else if (file.kind === "video" || file.kind === "audio") {
    const media = document.createElement(file.kind);
    media.controls = true;
    media.preload = "metadata";
    media.className = "media";
    el.append(media);
    setUrl.push((url) => { media.src = url; });
  }

  const card = document.createElement("div");
  card.className = "file-card";
  const link = document.createElement("a");
  link.textContent = file.name;
  link.href = "#";
  link.onclick = (e) => { if (link.getAttribute("href") === "#") e.preventDefault(); };
  if (file.kind === "other") link.download = file.name;
  else link.target = "_blank";
  const size = document.createElement("span");
  size.className = "size";
  size.textContent = formatSize(file.size);
  card.append(link, size);
  el.append(card);
  setUrl.push((url) => { link.href = url; });

  el.unlock = () => {
    el.unlocking = true;
    size.textContent = `${formatSize(file.size)} · loading…`;
    const onProgress = (p) => { size.textContent = `${formatSize(file.size)} · filling quota ${p}%`; };
    unlockFile(file, onProgress)
      .then((url) => {
        size.textContent = formatSize(file.size);
        for (const set of setUrl) set(url);
      })
      .catch((e) => {
        if (e.name === "AbortError") { // disconnected: try again on reconnecting
          el.unlocking = false;
          size.textContent = formatSize(file.size);
          fileObserver.observe(el);
        } else {
          size.textContent = `${formatSize(file.size)} · could not open: ${e.message}`;
        }
      });
  };
  // One costing more than the maximum quota takes a while to save up for,
  // so it is opened on click rather than as it comes into view.
  el.waitForClick = () => {
    size.textContent = `${formatSize(file.size)} · click to open (${downloadCost(file.size).toLocaleString()} quota)`;
    link.onclick = (e) => {
      if (link.getAttribute("href") !== "#") return;
      e.preventDefault();
      if (!el.unlocking) el.unlock();
    };
  };
  fileObserver.observe(el);
  return el;
}

/** Unlocks files as they come into view (or nearly). */
const fileObserver = new IntersectionObserver((entries) => {
  for (const entry of entries) {
    if (!entry.isIntersecting || !joined) continue;
    fileObserver.unobserve(entry.target);
    if (quotaOn && downloadCost(entry.target.file.size) > maxQuota) entry.target.waitForClick();
    else entry.target.unlock();
  }
}, { root: messagesEl, rootMargin: "300px" });

/** After a reconnect: files still to unlock get another look. */
function retryFileUnlocks() {
  for (const el of messagesEl.querySelectorAll(".file")) {
    if (!el.unlock || el.unlocking) continue;
    fileObserver.unobserve(el);
    fileObserver.observe(el); // reports right away whether it is in view
  }
}

/** File id -> { at, url: Promise of its unlocked address }. */
const unlockedFiles = new Map();

/**
 * The address to download a file with: paid for with quota (more for
 * bigger files), it works from this browser's address for an hour.
 */
function unlockFile(file, onProgress) {
  if (!quotaOn) return Promise.resolve(file.url);
  const known = unlockedFiles.get(file.id);
  if (known && Date.now() - known.at < 50 * 60 * 1000) return known.url;
  const signal = connection.signal;
  const url = (async () => {
    const cost = downloadCost(file.size);
    await takeQuota(cost, signal, { urgent: cost > maxQuota, onProgress }); // big ones: clicked
    const response = await fetch(
      `/api/rooms/${encodeURIComponent(room)}/files/${file.id}/unlock`,
      { method: "POST", headers: { "X-Member-Token": myToken }, signal },
    );
    if (!response.ok) {
      await refreshQuota(signal).catch(() => {});
      throw new Error((await response.text()) || `error ${response.status}`);
    }
    const unlocked = await response.json();
    setBalance(unlocked);
    return unlocked.url;
  })();
  unlockedFiles.set(file.id, { at: Date.now(), url });
  url.catch(() => unlockedFiles.delete(file.id));
  return url;
}

function formatSize(bytes) {
  const units = ["B", "KB", "MB", "GB"];
  let i = 0;
  while (bytes >= 1024 && i < units.length - 1) { bytes /= 1024; i++; }
  return `${bytes.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

function renderMembers() {
  membersEl.replaceChildren(
    ...[...members.values()].map((m) => {
      const li = document.createElement("li");
      li.dataset.id = m.id;
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = m.name + (m.id === myId ? " (you)" : "");
      li.append(name);
      if (m.voice?.active) li.append(voiceIcon(m.voice));
      if (m.sharing) li.append(" 🖥");
      const notes = [];
      if (m.voice?.active) {
        notes.push(m.voice.no_mic ? "In voice chat, listening only (no microphone)"
          : m.voice.muted ? "In voice chat, muted" : "In voice chat");
      }
      if (m.sharing) notes.push("Sharing their screen");
      if (canSetVolume(m)) {
        const volume = Math.round(volumeOf(m.id) * 100);
        notes.push("Click to change their volume");
        li.classList.add("adjustable");
        li.onclick = () => toggleVolumeControl(m.id);
        if (volumeOpenFor === m.id) li.append(volumeControl(m.id));
        else if (volume !== 100) li.append(` ${volume}%`);
      }
      li.title = notes.join(", ");
      if (speaking.has(m.id)) li.classList.add("speaking");
      return li;
    })
  );
  $("member-count").textContent = members.size;
}

// ------------------------------------------------------------ composer
//
// Files are attached to the message being written: they upload in the
// background (shown as chips above the message box) and appear in the chat
// only when the message is sent, together with its text.

const MAX_ATTACHMENTS = 10;
const attachmentsEl = $("attachments");
/** { name, el, status, xhr (while uploading), id (once uploaded), removed } */
const attachments = [];
let sendQueued = false; // Enter was pressed while files were still uploading
/** Sent messages the server has not answered yet, oldest first: { text, files }. */
const unconfirmed = [];

$("composer").onsubmit = (e) => {
  e.preventDefault();
  if (!input.value.trim() && attachments.length === 0) return;
  if (attachments.some((a) => !a.id) || !messageQuotaReady()) {
    // Sent by updateAttachments once the uploads are done and the quota there.
    sendQueued = true;
    updateAttachments();
    return;
  }
  sendMessage();
};

// Each message costs quota (see quota.js), usually already there.
let gettingMessageQuota = false;

/** Whether there are quota for a message; if not, gets them, then sends. */
function messageQuotaReady() {
  if (!quotaOn || quota >= costs.message) return true;
  if (!gettingMessageQuota) {
    gettingMessageQuota = true;
    waitForQuota(costs.message, connection.signal)
      .then(() => {
        gettingMessageQuota = false;
        updateAttachments();
      })
      .catch((e) => {
        gettingMessageQuota = false;
        if (sendQueued && e.name !== "AbortError") {
          sendQueued = false;
          addSystemLine(`Not sent: ${e.message}.`);
          updateAttachments();
        }
      });
  }
  return false;
}

function sendMessage() {
  sendQueued = false;
  const text = input.value.trim();
  const files = attachments.map((a) => a.id);
  if ((text || files.length > 0) && send({ type: "chat", text, files })) {
    if (quotaOn) quota -= costs.message; // the server confirms with "quota" 
    unconfirmed.push({ text, files: attachments.map(({ id, name, size }) => ({ id, name, size })) });
    input.value = "";
    for (const a of [...attachments]) removeAttachment(a, false);
  }
  updateAttachments();
}

/** Puts a message the server refused back into the composer. */
function giveBack(sent, { reason, retry_after_ms, files_kept }) {
  if (retry_after_ms != null) {
    addSystemLine(`Not sent: ${reason}. Try again in ${Math.ceil(retry_after_ms / 1000)} s.`);
  } else {
    addSystemLine(`Not sent: ${reason}.`);
  }
  if (reason === "not enough quota") refreshQuota().catch(() => {}); // e.g. spent in another tab
  if (!sent) return;
  if (sent.text) input.value = input.value ? `${sent.text} ${input.value}` : sent.text;
  if (files_kept) {
    sent.files.forEach((f, i) => {
      const a = addAttachment(f.name);
      a.id = f.id;
      a.size = f.size;
      a.status.textContent = formatSize(f.size);
      a.el.classList.add("ready");
      // Back in front of anything attached since.
      attachmentsEl.insertBefore(a.el, attachmentsEl.children[i]);
      attachments.splice(attachments.indexOf(a), 1);
      attachments.splice(i, 0, a);
    });
  } else if (sent.files.length > 0) {
    addSystemLine("Its files are gone: attach them again.");
  }
  updateAttachments();
  input.focus();
}

/** Shows or hides the chips, and sends a waiting message once it can. */
function updateAttachments() {
  if (sendQueued && attachments.every((a) => a.id) && messageQuotaReady()) return sendMessage();
  attachmentsEl.hidden = attachments.length === 0 && !sendQueued;
  attachmentsEl.classList.toggle("queued", sendQueued);
  input.readOnly = sendQueued; // what is sent is what was there on Enter
}

function addAttachment(name) {
  const a = { name, id: null, xhr: null, removed: false };
  a.el = document.createElement("div");
  a.el.className = "attachment";
  const label = document.createElement("span");
  label.className = "name";
  label.textContent = name;
  label.title = name;
  a.status = document.createElement("span");
  a.status.className = "status";
  const remove = document.createElement("button");
  remove.type = "button";
  remove.className = "remove";
  remove.textContent = "×";
  remove.title = "Remove";
  remove.onclick = () => removeAttachment(a, true);
  a.el.append(label, a.status, remove);
  attachments.push(a);
  attachmentsEl.append(a.el);
  updateAttachments();
  return a;
}

/** Takes a file off the message; `discard` deletes it on the server too. */
function removeAttachment(a, discard) {
  if (a.removed) return;
  a.removed = true;
  attachments.splice(attachments.indexOf(a), 1);
  a.el.remove();
  if (a.xhr) a.xhr.abort();
  else if (a.id && discard) send({ type: "discard", file: a.id });
  a.abort?.abort(); // stops solving its puzzle
  updateAttachments();
}

function attachmentFailed(a, reason) {
  addSystemLine(`Can't attach ${a.name}: ${reason}`);
  if (sendQueued) addSystemLine("The message was not sent.");
  sendQueued = false;
  a.xhr = null;
  removeAttachment(a, false);
}

/** Whether another file of `size` bytes may be attached; says why not. */
function canAttach(name, size) {
  let reason = null;
  if (!joined) reason = "not connected";
  else if (size === 0) reason = "the file is empty";
  else if (maxUploadBytes && size > maxUploadBytes) {
    reason = `it is ${formatSize(size)}, the limit is ${formatSize(maxUploadBytes)}`;
  } else if (attachments.length >= MAX_ATTACHMENTS) {
    reason = `a message can have at most ${MAX_ATTACHMENTS} files`;
  }
  if (reason) addSystemLine(`Can't attach ${name}: ${reason}`);
  return !reason;
}

/** Called on (re)joining: files uploaded before were dropped by the server. */
function attachmentsOnWelcome() {
  if (attachments.length === 0) return;
  for (const a of [...attachments]) removeAttachment(a, false);
  sendQueued = false;
  updateAttachments();
  addSystemLine("The connection dropped, so the attached files were lost: attach them again.");
}

// ------------------------------------------------------------- uploads

function attachFile(file) {
  if (!canAttach(file.name, file.size)) return;
  uploadAttachment(addAttachment(file.name), file);
}

function attachFiles(files) {
  for (const file of files) attachFile(file);
}

async function uploadAttachment(a, file) {
  // Paid with quota, more for bigger files. The server charges by the
  // request's size, a little more than the file's.
  const headers = { "X-Member-Token": myToken };
  a.abort = new AbortController();
  a.status.textContent = "filling quota…";
  try {
    await takeQuota(uploadCost(file.size + 64 * 1024), a.abort.signal, {
      onProgress: (p) => { a.status.textContent = `filling quota ${p}%`; },
    });
  } catch (e) {
    if (!a.removed) attachmentFailed(a, e.message);
    return;
  }
  if (a.removed) return;

  const form = new FormData();
  form.append("file", file);

  // XMLHttpRequest rather than fetch, because it reports upload progress.
  const xhr = new XMLHttpRequest();
  a.xhr = xhr;
  xhr.open("POST", `/api/rooms/${encodeURIComponent(room)}/files`);
  for (const [name, value] of Object.entries(headers)) xhr.setRequestHeader(name, value);
  xhr.upload.onprogress = (e) => {
    if (e.lengthComputable) a.status.textContent = `${Math.floor((e.loaded / e.total) * 100)}%`;
  };
  xhr.onload = () => {
    if (a.removed) return;
    if (xhr.status !== 200) {
      refreshQuota().catch(() => {});
      return attachmentFailed(a, xhr.responseText || `error ${xhr.status}`);
    }
    const left = xhr.getResponseHeader("X-Quota");
    if (left !== null) {
      setBalance({ quota: Number(left), extra: Number(xhr.getResponseHeader("X-Quota-Extra") || 0) });
    }
    a.xhr = null;
    a.id = JSON.parse(xhr.responseText).id;
    a.size = file.size;
    a.status.textContent = formatSize(file.size);
    a.el.classList.add("ready");
    updateAttachments();
  };
  xhr.onerror = () => { if (!a.removed) attachmentFailed(a, "network error"); };
  a.status.textContent = "0%";
  xhr.send(form);
}

/** Zips a folder in the browser and attaches it as `<name>.zip`. */
async function attachFolder(name, getEntries) {
  const zipName = `${name}.zip`;
  if (!canAttach(zipName, 1)) return;
  const a = addAttachment(zipName);
  a.status.textContent = "zipping…";
  try {
    const entries = await getEntries();
    const total = entries.reduce((sum, e) => sum + (e.file ? e.file.size : 0), 0);
    // Rough check before reading everything (headers add a little).
    if (maxUploadBytes && total > maxUploadBytes) {
      throw new Error(`it is ${formatSize(total)}, the limit is ${formatSize(maxUploadBytes)}`);
    }
    const blob = await buildZip(entries, (done, all) => {
      if (all > 0) a.status.textContent = `zipping ${Math.floor((done / all) * 100)}%`;
    });
    if (a.removed) return;
    if (maxUploadBytes && blob.size > maxUploadBytes) {
      throw new Error(`it is ${formatSize(blob.size)}, the limit is ${formatSize(maxUploadBytes)}`);
    }
    uploadAttachment(a, new File([blob], zipName, { type: "application/zip" }));
  } catch (e) {
    if (!a.removed) attachmentFailed(a, e.message);
  }
}

// The + button.
const fileInput = $("file-input");
$("attach").onclick = () => fileInput.click();
fileInput.onchange = () => {
  attachFiles(fileInput.files);
  fileInput.value = ""; // so picking the same file again still triggers
};

// The folder button.
const folderInput = $("folder-input");
$("attach-folder").onclick = () => folderInput.click();
folderInput.onchange = () => {
  const files = Array.from(folderInput.files);
  folderInput.value = "";
  if (files.length === 0) return; // an empty folder: the browser gives us nothing
  const name = files[0].webkitRelativePath.split("/")[0] || "folder";
  attachFolder(name, async () => entriesFromPickedFolder(files));
};

// Pasting files (e.g. a screenshot) into the message box.
input.addEventListener("paste", (e) => {
  if (e.clipboardData.files.length > 0) {
    e.preventDefault();
    attachFiles(e.clipboardData.files);
  }
});

// Dragging files anywhere onto the page.
const overlay = $("drop-overlay");
let dragDepth = 0; // dragenter/dragleave fire for every child element
const isFileDrag = (e) => e.dataTransfer && e.dataTransfer.types.includes("Files");

document.addEventListener("dragenter", (e) => {
  if (!isFileDrag(e)) return;
  dragDepth++;
  overlay.hidden = false;
});
document.addEventListener("dragleave", (e) => {
  if (!isFileDrag(e)) return;
  if (--dragDepth <= 0) { dragDepth = 0; overlay.hidden = true; }
});
document.addEventListener("dragover", (e) => {
  if (isFileDrag(e)) e.preventDefault(); // allows dropping
});
document.addEventListener("drop", (e) => {
  if (!isFileDrag(e)) return;
  e.preventDefault();
  dragDepth = 0;
  overlay.hidden = true;
  // Folders can only be told apart from files through their entries, and
  // those must be read now: the drop data is gone after this handler.
  for (const item of e.dataTransfer.items) {
    if (item.kind !== "file") continue;
    const entry = item.webkitGetAsEntry ? item.webkitGetAsEntry() : null;
    if (entry && entry.isDirectory) {
      attachFolder(entry.name, () => entriesFromDirectory(entry));
    } else {
      const file = item.getAsFile();
      if (file) attachFile(file);
    }
  }
});

// --------------------------------------------------------------- misc

$("copy-link").onclick = async (e) => {
  try {
    await navigator.clipboard.writeText(location.href);
    e.target.textContent = "Copied!";
  } catch {
    // The clipboard API needs HTTPS or localhost; fall back to a prompt.
    prompt("Copy this link:", location.href);
  }
  setTimeout(() => (e.target.textContent = "Copy invite link"), 1500);
};

// --------------------------------------------------------------- start

if (nickname) connect();
else askName();
