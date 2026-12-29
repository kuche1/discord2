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
const members = new Map(); // id -> { id, name }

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
      members.clear();
      for (const m of msg.members) members.set(m.id, m);
      renderMembers();
      addSystemLine(`You joined as ${msg.you.name}`);
      break;
    case "joined":
      members.set(msg.member.id, msg.member);
      renderMembers();
      addSystemLine(`${msg.member.name} joined`);
      break;
    case "left": {
      const m = members.get(msg.id);
      members.delete(msg.id);
      renderMembers();
      if (m) addSystemLine(`${m.name} left`);
      break;
    }
    case "chat":
      addChatLine(msg);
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

function addChatLine({ from, text, ts }) {
  const li = document.createElement("li");
  li.className = "chat";

  const meta = document.createElement("div");
  meta.className = "meta";
  const author = document.createElement("span");
  author.className = "author" + (from.id === myId ? " me" : "");
  author.textContent = from.name;
  const time = document.createElement("time");
  time.textContent = new Date(ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  meta.append(author, time);

  const body = document.createElement("div");
  body.className = "text";
  body.textContent = text; // textContent, never innerHTML: no HTML injection

  li.append(meta, body);
  appendMessage(li);
}

function renderMembers() {
  membersEl.replaceChildren(
    ...[...members.values()].map((m) => {
      const li = document.createElement("li");
      li.textContent = m.name + (m.id === myId ? " (you)" : "");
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
