"use strict";

const room = decodeURIComponent(location.pathname.split("/")[2] || "");
const $ = (id) => document.getElementById(id);

const messagesEl = $("messages");
const membersEl = $("members");
const statusEl = $("status");
const input = $("message-input");

let nickname = localStorage.getItem("nickname") || "";
let ws = null;
let myId = null;
let myToken = null;        // secret for uploads, given by the server on join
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

function connect() {
  clearTimeout(reconnectTimer);
  if (ws) {
    ws.onclose = null; // this close is intentional; don't auto-reconnect
    ws.close();
  }

  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const url = `${proto}//${location.host}/api/rooms/${encodeURIComponent(room)}/ws` +
              `?name=${encodeURIComponent(nickname)}`;
  setStatus("Connecting…");
  const socket = new WebSocket(url);
  ws = socket;

  socket.onopen = () => setStatus("");
  socket.onmessage = (e) => handle(JSON.parse(e.data));
  socket.onclose = () => {
    if (ws !== socket) return;
    setStatus("Disconnected, reconnecting…");
    members.clear();
    renderMembers();
    screenOnDisconnect();
    voiceOnDisconnect();
    reconnectTimer = setTimeout(connect, 2000);
  };
}

function send(msg) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(msg));
    return true;
  }
  return false;
}

function handle(msg) {
  switch (msg.type) {
    case "welcome":
      myId = msg.you.id;
      myToken = msg.token;
      maxUploadBytes = msg.max_upload_bytes;
      input.maxLength = msg.max_message_chars;
      members.clear();
      for (const m of msg.members) members.set(m.id, m);
      renderMembers();
      screenOnWelcome(...iceServersFrom(msg));
      voiceOnWelcome();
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
      members.set(msg.member.id, { ...msg.member, sharing: false, voice: { active: false, muted: false } });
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
      m.voice = { active: msg.active, muted: msg.muted };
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
      addMessage(msg.message, msg.author_member);
      break;
    case "deleted":
      // Removed by the server's storage cleanup.
      for (const id of msg.messages) messagesEl.querySelector(`li[data-id="${id}"]`)?.remove();
      for (const id of msg.files) {
        const li = messagesEl.querySelector(`li[data-file="${id}"]`);
        if (li) li.replaceWith(buildFileLine({ ...li.message, file: { ...li.message.file, deleted: true } }, li.authorMember));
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

function setStatus(text) {
  statusEl.textContent = text;
}

function isScrolledToBottom() {
  return messagesEl.scrollHeight - messagesEl.scrollTop - messagesEl.clientHeight < 40;
}

function appendMessage(li) {
  const stick = isScrolledToBottom();
  messagesEl.appendChild(li);
  if (stick) messagesEl.scrollTop = messagesEl.scrollHeight;
  // Images and videos grow once loaded; stay at the bottom if we were there.
  const media = li.querySelector(".media");
  if (media && stick) onMediaSized(media, () => { messagesEl.scrollTop = messagesEl.scrollHeight; });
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
    const media = li.querySelector(".media");
    if (!media) continue;
    const height = li.offsetHeight;
    onMediaSized(media, () => {
      if (li.offsetTop < messagesEl.scrollTop) messagesEl.scrollTop += li.offsetHeight - height;
    });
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

function buildMessage(message, authorMember) {
  if (message.kind === "file") return buildFileLine(message, authorMember);
  return buildChatLine(message, authorMember);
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

function buildChatLine({ id, author, text, sent_at }, authorMember) {
  const li = messageItem(author, authorMember, sent_at);
  li.dataset.id = id;
  const body = document.createElement("div");
  body.className = "text";
  body.textContent = text; // textContent, never innerHTML: no HTML injection
  li.append(body);
  return li;
}

function buildFileLine(message, authorMember) {
  const { author, file, sent_at } = message;
  const li = messageItem(author, authorMember, sent_at);
  li.dataset.id = message.id;
  li.dataset.file = file.id;
  // Kept so the line can be rebuilt when the file is deleted.
  li.message = message;
  li.authorMember = authorMember;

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
    li.append(card);
    return li;
  }

  if (file.kind === "image") {
    const link = document.createElement("a");
    link.href = file.url;
    link.target = "_blank";
    const img = document.createElement("img");
    img.src = file.url;
    img.alt = file.name;
    img.className = "media";
    link.append(img);
    li.append(link);
  } else if (file.kind === "video" || file.kind === "audio") {
    const media = document.createElement(file.kind);
    media.src = file.url;
    media.controls = true;
    media.preload = "metadata";
    media.className = "media";
    li.append(media);
  }

  const card = document.createElement("div");
  card.className = "file-card";
  const link = document.createElement("a");
  link.href = file.url;
  link.textContent = file.name;
  if (file.kind === "other") link.download = file.name;
  else link.target = "_blank";
  const size = document.createElement("span");
  size.className = "size";
  size.textContent = formatSize(file.size);
  card.append(link, size);
  li.append(card);
  return li;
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
      const voice = m.voice?.active ? (m.voice.muted ? " 🔇" : " 🎤") : "";
      li.textContent = m.name + (m.id === myId ? " (you)" : "") + voice + (m.sharing ? " 🖥" : "");
      const notes = [];
      if (m.voice?.active) notes.push(m.voice.muted ? "In voice chat (muted)" : "In voice chat");
      if (m.sharing) notes.push("Sharing their screen");
      li.title = notes.join(", ");
      if (speaking.has(m.id)) li.classList.add("speaking");
      return li;
    })
  );
  $("member-count").textContent = members.size;
}

// ------------------------------------------------------------ composer

$("composer").onsubmit = (e) => {
  e.preventDefault();
  const text = input.value.trim();
  if (!text) return;
  if (send({ type: "chat", text })) input.value = "";
};

// ------------------------------------------------------------- uploads

function uploadFile(file) {
  if (!myToken || !ws || ws.readyState !== WebSocket.OPEN) {
    addSystemLine(`Can't upload ${file.name}: not connected`);
    return;
  }
  if (file.size === 0) {
    addSystemLine(`Can't upload ${file.name}: the file is empty`);
    return;
  }
  if (maxUploadBytes && file.size > maxUploadBytes) {
    addSystemLine(`Can't upload ${file.name}: it is ${formatSize(file.size)}, ` +
                  `the limit is ${formatSize(maxUploadBytes)}`);
    return;
  }

  // A progress line that goes away when the upload ends. The file itself
  // appears in the chat when the server announces it to everyone.
  const li = document.createElement("li");
  li.className = "system upload";
  const label = document.createElement("span");
  const cancel = document.createElement("button");
  cancel.textContent = "Cancel";
  cancel.className = "link-button";
  li.append(label, cancel);
  appendMessage(li);

  const form = new FormData();
  form.append("file", file);

  // XMLHttpRequest rather than fetch, because it reports upload progress.
  const xhr = new XMLHttpRequest();
  xhr.open("POST", `/api/rooms/${encodeURIComponent(room)}/files`);
  xhr.setRequestHeader("X-Member-Token", myToken);
  xhr.upload.onprogress = (e) => {
    if (e.lengthComputable) {
      label.textContent = `Uploading ${file.name}… ${Math.floor((e.loaded / e.total) * 100)}%`;
    }
  };
  xhr.onload = () => {
    li.remove();
    if (xhr.status !== 200) {
      addSystemLine(`Upload of ${file.name} failed: ${xhr.responseText || xhr.status}`);
    }
  };
  xhr.onerror = () => {
    li.remove();
    addSystemLine(`Upload of ${file.name} failed: network error`);
  };
  xhr.onabort = () => {
    li.remove();
    addSystemLine(`Upload of ${file.name} cancelled`);
  };
  cancel.onclick = () => xhr.abort();

  label.textContent = `Uploading ${file.name}… 0%`;
  xhr.send(form);
}

function uploadFiles(files) {
  for (const file of files) uploadFile(file);
}

/** Zips a folder in the browser and uploads it as `<name>.zip`. */
async function uploadFolder(name, getEntries) {
  const zipName = `${name}.zip`;
  const li = document.createElement("li");
  li.className = "system upload";
  li.textContent = `Preparing ${zipName}…`;
  appendMessage(li);
  try {
    const entries = await getEntries();
    const total = entries.reduce((sum, e) => sum + (e.file ? e.file.size : 0), 0);
    // Rough check before reading everything (headers add a little).
    if (maxUploadBytes && total > maxUploadBytes) {
      throw new Error(`it is ${formatSize(total)}, the limit is ${formatSize(maxUploadBytes)}`);
    }
    const blob = await buildZip(entries, (done, all) => {
      if (all > 0) li.textContent = `Preparing ${zipName}… ${Math.floor((done / all) * 100)}%`;
    });
    li.remove();
    uploadFile(new File([blob], zipName, { type: "application/zip" }));
  } catch (e) {
    li.remove();
    addSystemLine(`Can't upload ${zipName}: ${e.message}`);
  }
}

// The + button.
const fileInput = $("file-input");
$("attach").onclick = () => fileInput.click();
fileInput.onchange = () => {
  uploadFiles(fileInput.files);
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
  uploadFolder(name, async () => entriesFromPickedFolder(files));
};

// Pasting files (e.g. a screenshot) into the message box.
input.addEventListener("paste", (e) => {
  if (e.clipboardData.files.length > 0) {
    e.preventDefault();
    uploadFiles(e.clipboardData.files);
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
      uploadFolder(entry.name, () => entriesFromDirectory(entry));
    } else {
      const file = item.getAsFile();
      if (file) uploadFile(file);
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
