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
      screenOnWelcome(msg.stun_servers);
      // On a reconnect, only show what was sent while we were away.
      for (const m of msg.history) if (m.id > lastMessageId) addMessage(m, null);
      addSystemLine(`You joined as ${msg.you.name}`);
      break;
    case "joined":
      members.set(msg.member.id, { ...msg.member, sharing: false });
      renderMembers();
      addSystemLine(`${msg.member.name} joined`);
      break;
    case "left": {
      const m = members.get(msg.id);
      members.delete(msg.id);
      renderMembers();
      screenOnLeft(msg.id);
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
    case "signal":
      screenOnSignal(msg.from, msg.data);
      break;
    case "message":
      addMessage(msg.message, msg.author_member);
      break;
    case "error":
      addSystemLine(`Error: ${msg.message}`);
      break;
    default:
      console.warn("unknown message", msg);
  }
}

// ----------------------------------------------------------- rendering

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
}

function addSystemLine(text) {
  const li = document.createElement("li");
  li.className = "system";
  li.textContent = text;
  appendMessage(li);
}

/**
 * Shows a stored message. `authorMember` is the sender's connection id for
 * live messages (to highlight my own), or null for history.
 */
function addMessage(message, authorMember) {
  lastMessageId = Math.max(lastMessageId, message.id);
  if (message.kind === "chat") addChatLine(message, authorMember);
  else if (message.kind === "file") addFileLine(message, authorMember);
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

function addChatLine({ author, text, sent_at }, authorMember) {
  const li = messageItem(author, authorMember, sent_at);
  const body = document.createElement("div");
  body.className = "text";
  body.textContent = text; // textContent, never innerHTML: no HTML injection
  li.append(body);
  appendMessage(li);
}

function addFileLine({ author, file, sent_at }, authorMember) {
  const li = messageItem(author, authorMember, sent_at);
  const stick = isScrolledToBottom();
  // Media changes height once it loads; stay at the bottom if we were there.
  const keepScrolled = () => { if (stick) messagesEl.scrollTop = messagesEl.scrollHeight; };

  if (file.kind === "image") {
    const link = document.createElement("a");
    link.href = file.url;
    link.target = "_blank";
    const img = document.createElement("img");
    img.src = file.url;
    img.alt = file.name;
    img.className = "media";
    img.onload = keepScrolled;
    link.append(img);
    li.append(link);
  } else if (file.kind === "video" || file.kind === "audio") {
    const media = document.createElement(file.kind);
    media.src = file.url;
    media.controls = true;
    media.preload = "metadata";
    media.className = "media";
    media.onloadedmetadata = keepScrolled;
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

  appendMessage(li);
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
      li.textContent = m.name + (m.id === myId ? " (you)" : "") + (m.sharing ? " 🖥" : "");
      if (m.sharing) li.title = "Sharing their screen";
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

// The + button.
const fileInput = $("file-input");
$("attach").onclick = () => fileInput.click();
fileInput.onchange = () => {
  uploadFiles(fileInput.files);
  fileInput.value = ""; // so picking the same file again still triggers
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
  uploadFiles(e.dataTransfer.files);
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
