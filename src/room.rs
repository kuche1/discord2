//! Rooms, members and the WebSocket protocol (chat, presence, screen share
//! signaling).
//!
//! Every connected browser holds one WebSocket. Each member has a small
//! outgoing queue; the server pushes JSON messages into it and the
//! connection task writes them to the socket.
//!
//! Screen sharing and voice chat use WebRTC: video and sound flow directly
//! between browsers. The server only tracks who is sharing and who is in
//! voice, and relays the connection setup messages ("signals") between two
//! members of the same room, without looking inside them.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension,
    extract::{
        Path, Query, State,
        ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::{
    AppState,
    challenge::{Challenge, Challenges, JOIN_ANSWER_TIMEOUT, Purpose},
    db::{Deleted, Page, StoredMessage},
    files::{FileInfo, PendingFile},
    is_valid_room_name,
    spam::RateLimiter,
    storage::Storage,
    throttle::ClientIp,
    turn,
};

pub type MemberId = u64;

const MAX_NAME_CHARS: usize = 32;
/// How many of the newest messages a member gets when joining.
const HISTORY_ON_JOIN: usize = 50;
/// How many older messages are sent per "load more" request.
const HISTORY_PAGE: usize = 50;
/// Most files one message can have, and most uploaded files one member
/// can have waiting to be sent.
const MAX_FILES_PER_MESSAGE: usize = 10;
/// Large enough for WebRTC session descriptions, which can be several KiB.
/// Raised automatically if the chat message limit needs more.
const MIN_WS_MESSAGE_BYTES: usize = 64 * 1024;
/// Messages queued for one member before we start dropping them for that
/// member (protects the server from a client that stops reading).
const OUTGOING_QUEUE: usize = 256;

/// The rooms people are connected to right now. Rooms with nobody in them
/// are not kept in memory; their history lives in the database.
pub struct Rooms {
    rooms: Mutex<HashMap<String, Room>>,
    next_id: AtomicU64,
    storage: Arc<Storage>,
    max_message_chars: usize,
    limiter: RateLimiter,
    /// Proof of work, if required (see `challenge.rs`).
    challenges: Option<Arc<Challenges>>,
}

#[derive(Default)]
struct Room {
    members: HashMap<MemberId, Member>,
}

struct Member {
    name: String,
    /// Secret given only to this member; proves who they are on HTTP
    /// requests such as file uploads.
    token: String,
    /// Whether this member is currently sharing their screen.
    sharing: bool,
    voice: Voice,
    /// Their address, for the chat rate limit.
    ip: IpAddr,
    /// Files they uploaded that wait to be sent with a message, by id.
    pending: HashMap<String, PendingFile>,
    tx: mpsc::Sender<Utf8Bytes>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MemberInfo {
    pub id: MemberId,
    pub name: String,
}

/// Whether a member is in the room's voice chat, and muted there.
#[derive(Clone, Copy, Default, PartialEq, Serialize)]
struct Voice {
    active: bool,
    muted: bool,
}

/// A member as listed in the welcome message.
#[derive(Serialize)]
struct MemberState {
    id: MemberId,
    name: String,
    sharing: bool,
    voice: Voice,
}

/// Settings the browser needs, sent in the welcome message.
pub struct ClientSettings<'a> {
    pub max_upload_bytes: u64,
    /// STUN servers that help browsers find a direct route to each other.
    pub stun_servers: &'a [String],
    /// Port of the built-in STUN server, if it runs. Browsers reach it at
    /// the website's host name, which only they know for sure.
    pub stun_port: Option<u16>,
    /// This member's credentials for the built-in TURN server (same host
    /// name and port).
    pub turn: Option<&'a turn::Credentials>,
}

/// Messages the server sends to browsers.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMsg<'a> {
    /// Sent once to a member right after they connect. `members` includes them.
    Welcome {
        you: &'a MemberInfo,
        /// Secret for HTTP requests on this member's behalf (e.g. uploads).
        token: &'a str,
        members: Vec<MemberState>,
        /// The newest messages of the room, oldest first.
        history: Vec<StoredMessage>,
        /// Whether the room has older messages than `history`.
        history_more: bool,
        max_message_chars: usize,
        max_upload_bytes: u64,
        stun_servers: &'a [String],
        stun_port: Option<u16>,
        turn: Option<&'a turn::Credentials>,
        /// Whether each message and download needs a solved challenge.
        challenges: bool,
    },
    Joined {
        member: &'a MemberInfo,
    },
    Left {
        id: MemberId,
    },
    /// Older messages, in answer to a history request; oldest first.
    History {
        before: i64,
        messages: Vec<StoredMessage>,
        /// Whether there are even older messages.
        more: bool,
    },
    /// A new chat message or shared file, already stored.
    Message {
        message: &'a StoredMessage,
        /// The connected member who sent it (history entries don't have one).
        author_member: MemberId,
    },
    /// Messages and files removed by the storage cleanup. Deleted files'
    /// messages stay and should show that the file is gone.
    Deleted {
        messages: Vec<i64>,
        files: Vec<&'a str>,
    },
    /// A member started or stopped sharing their screen.
    Sharing {
        id: MemberId,
        active: bool,
    },
    /// A member joined or left voice chat, or (un)muted.
    Voice {
        id: MemberId,
        active: bool,
        muted: bool,
    },
    /// A WebRTC setup message from another member, passed on unchanged.
    Signal {
        from: MemberId,
        data: &'a serde_json::Value,
    },
    /// My chat message was not sent; the browser gives it back to me to
    /// edit or send again.
    Rejected {
        reason: &'a str,
        /// When the rate limit was hit: when to try again.
        retry_after_ms: Option<u64>,
        /// Whether its files are still waiting on the server (they can be
        /// sent with the next try).
        files_kept: bool,
    },
    /// Solve this before joining (see `challenge.rs`).
    Challenge {
        #[serde(flatten)]
        challenge: &'a Challenge,
    },
    /// Solve this before sending a message (asked for with NewChallenge).
    MessageChallenge {
        #[serde(flatten)]
        challenge: &'a Challenge,
    },
    /// Not let in; the connection closes.
    Refused {
        reason: &'a str,
    },
    Error {
        message: &'a str,
    },
}

/// The answer to the join challenge: the nonce, as a string because
/// JavaScript numbers can't hold every u64.
#[derive(Deserialize)]
#[serde(tag = "type", rename = "proof")]
struct Proof {
    nonce: String,
}

/// Messages browsers send to the server.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMsg {
    /// A message: text, files uploaded for it (by id, in order), or both.
    Chat {
        text: String,
        #[serde(default)]
        files: Vec<String>,
        // Also `challenge` and `nonce`: the solved message challenge,
        // checked before (see `check_message_proof`).
    },
    /// Give me a challenge for my next message.
    NewChallenge,
    /// Send me the messages older than message id `before`.
    History { before: i64 },
    /// Delete a file I uploaded but no longer want to send.
    Discard { file: String },
    /// I started or stopped sharing my screen.
    Sharing { active: bool },
    /// I joined or left voice chat, or (un)muted.
    Voice { active: bool, muted: bool },
    /// Pass `data` on to member `to` in the same room.
    Signal {
        to: MemberId,
        data: serde_json::Value,
    },
}

fn encode(msg: &ServerMsg) -> Utf8Bytes {
    serde_json::to_string(msg)
        .expect("ServerMsg always serializes")
        .into()
}

/// Tells each open room about its deleted messages and files.
fn announce_deleted(rooms: &HashMap<String, Room>, deleted: &Deleted) {
    if deleted.messages.is_empty() && deleted.files.is_empty() {
        return;
    }
    for (name, room) in rooms {
        let messages: Vec<i64> = deleted
            .messages
            .iter()
            .filter(|(r, _)| r == name)
            .map(|&(_, id)| id)
            .collect();
        let files: Vec<&str> = deleted
            .files
            .iter()
            .filter(|(r, _)| r == name)
            .map(|(_, id)| id.as_str())
            .collect();
        if !messages.is_empty() || !files.is_empty() {
            room.broadcast(&ServerMsg::Deleted { messages, files }, None);
        }
    }
}

impl Room {
    /// Queue a message for every member except `except`.
    fn broadcast(&self, msg: &ServerMsg, except: Option<MemberId>) {
        let text = encode(msg);
        for (&id, member) in &self.members {
            if Some(id) != except {
                member.send(id, text.clone());
            }
        }
    }
}

impl Member {
    fn send(&self, id: MemberId, text: Utf8Bytes) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(text) {
            tracing::warn!(member = id, "outgoing queue full, dropping message");
        }
        // A closed channel means the member is disconnecting; nothing to do.
    }
}

impl Rooms {
    pub fn new(
        storage: Arc<Storage>,
        max_message_chars: usize,
        limiter: RateLimiter,
        challenges: Option<Arc<Challenges>>,
    ) -> Rooms {
        Rooms {
            rooms: Mutex::default(),
            next_id: AtomicU64::new(0),
            storage,
            max_message_chars,
            limiter,
            challenges,
        }
    }

    /// Tells everyone in the open rooms which messages and files were
    /// deleted (by the storage cleanup).
    pub fn announce_deleted(&self, deleted: &Deleted) {
        announce_deleted(&self.rooms.lock().unwrap(), deleted);
    }

    /// Largest WebSocket message we accept: room for the longest chat
    /// message (up to 4 bytes per character, plus JSON) or a WebRTC signal.
    fn max_ws_message_bytes(&self) -> usize {
        MIN_WS_MESSAGE_BYTES.max(self.max_message_chars * 4 + 1024)
    }

    fn join(
        &self,
        room_name: &str,
        name: String,
        tx: mpsc::Sender<Utf8Bytes>,
        settings: &ClientSettings,
        ip: IpAddr,
    ) -> MemberInfo {
        let me = MemberInfo {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            name,
        };
        let mut rooms = self.rooms.lock().unwrap();
        let room = rooms.entry(room_name.to_owned()).or_default();

        room.broadcast(&ServerMsg::Joined { member: &me }, None);

        let token = uuid::Uuid::new_v4().simple().to_string();
        let member = Member {
            name: me.name.clone(),
            token: token.clone(),
            sharing: false,
            voice: Voice::default(),
            ip,
            pending: HashMap::new(),
            tx,
        };
        room.members.insert(me.id, member);

        let mut members: Vec<MemberState> = room
            .members
            .iter()
            .map(|(&id, m)| MemberState {
                id,
                name: m.name.clone(),
                sharing: m.sharing,
                voice: m.voice,
            })
            .collect();
        members.sort_by_key(|m| m.id);
        let history = self
            .storage
            .db
            .messages_before(room_name, None, HISTORY_ON_JOIN)
            .unwrap_or_else(|e| {
                tracing::error!(room = room_name, "failed to load history: {e}");
                Page {
                    messages: Vec::new(),
                    more: false,
                }
            });
        let welcome = ServerMsg::Welcome {
            you: &me,
            token: &token,
            members,
            history: history.messages,
            history_more: history.more,
            max_message_chars: self.max_message_chars,
            max_upload_bytes: settings.max_upload_bytes,
            stun_servers: settings.stun_servers,
            stun_port: settings.stun_port,
            turn: settings.turn,
            challenges: self.challenges.is_some(),
        };
        room.members[&me.id].send(me.id, encode(&welcome));

        tracing::info!(room = room_name, member = me.id, name = %me.name, %ip, "joined");
        me
    }

    fn leave(&self, room_name: &str, id: MemberId) {
        let mut rooms = self.rooms.lock().unwrap();
        let Some(room) = rooms.get_mut(room_name) else {
            return;
        };
        if room.members.remove(&id).is_none() {
            return;
        }
        tracing::info!(room = room_name, member = id, "left");
        room.broadcast(&ServerMsg::Left { id }, None);
        if room.members.is_empty() {
            rooms.remove(room_name);
            tracing::info!(room = room_name, "room empty, removed");
        }
    }

    /// Finds the connected member of `room_name` that holds `token`.
    pub fn member_by_token(&self, room_name: &str, token: &str) -> Option<MemberInfo> {
        if token.is_empty() {
            return None;
        }
        let rooms = self.rooms.lock().unwrap();
        let room = rooms.get(room_name)?;
        room.members
            .iter()
            .find(|(_, m)| m.token == token)
            .map(|(&id, m)| MemberInfo {
                id,
                name: m.name.clone(),
            })
    }

    /// Tells a member their chat message was refused (see `ServerMsg::Rejected`).
    pub fn reject_chat(&self, room_name: &str, id: MemberId, reason: &str) {
        let rooms = self.rooms.lock().unwrap();
        if let Some(m) = rooms.get(room_name).and_then(|r| r.members.get(&id)) {
            let msg = ServerMsg::Rejected {
                reason,
                retry_after_ms: None,
                files_kept: true,
            };
            m.send(id, encode(&msg));
        }
    }

    /// Keeps an uploaded file until its uploader (the member holding
    /// `token`) sends it with a message.
    pub fn add_pending(
        &self,
        room_name: &str,
        token: &str,
        file: PendingFile,
    ) -> Result<(), &'static str> {
        let mut rooms = self.rooms.lock().unwrap();
        let member = rooms
            .get_mut(room_name)
            .and_then(|room| room.members.values_mut().find(|m| m.token == token))
            .ok_or("you left the room before the upload finished")?;
        if member.pending.len() >= MAX_FILES_PER_MESSAGE {
            return Err("too many files waiting to be sent");
        }
        member.pending.insert(file.info.id.clone(), file);
        Ok(())
    }

    fn handle_client_text(&self, room_name: &str, me: &MemberInfo, raw: &str) {
        let mut rooms = self.rooms.lock().unwrap();
        let rooms = &mut *rooms;
        let Some(room) = rooms.get_mut(room_name) else {
            return;
        };
        let reply_error = |room: &Room, message: &str| {
            if let Some(m) = room.members.get(&me.id) {
                m.send(me.id, encode(&ServerMsg::Error { message }));
            }
        };
        let reject = |room: &Room, reason: &str, retry_after_ms: Option<u64>, files_kept: bool| {
            if let Some(m) = room.members.get(&me.id) {
                let msg = ServerMsg::Rejected {
                    reason,
                    retry_after_ms,
                    files_kept,
                };
                m.send(me.id, encode(&msg));
            }
        };

        let msg: ClientMsg = match serde_json::from_str(raw) {
            Ok(msg) => msg,
            Err(_) => return reply_error(room, "malformed message"),
        };

        match msg {
            ClientMsg::NewChallenge => {
                if let (Some(challenges), Some(m)) = (&self.challenges, room.members.get(&me.id)) {
                    let challenge = challenges.issue(Purpose::Message, 0);
                    let msg = ServerMsg::MessageChallenge {
                        challenge: &challenge,
                    };
                    m.send(me.id, encode(&msg));
                }
            }
            ClientMsg::Chat { text, files } => {
                let text = text.trim();
                if text.is_empty() && files.is_empty() {
                    return;
                }
                if text.chars().count() > self.max_message_chars {
                    return reject(room, "the message is too long", None, true);
                }
                if files.len() > MAX_FILES_PER_MESSAGE {
                    return reject(room, "too many files in one message", None, true);
                }
                let Some(member) = room.members.get(&me.id) else {
                    return;
                };
                let unique: HashSet<&String> = files.iter().collect();
                if unique.len() != files.len()
                    || !files.iter().all(|id| member.pending.contains_key(id))
                {
                    return reject(room, "a file of the message is missing", None, false);
                }
                if let Err(wait) = self.limiter.check(member.ip, Instant::now()) {
                    let wait_ms = wait.as_millis() as u64;
                    tracing::debug!(room = room_name, member = me.id, ip = %member.ip, wait_ms, "message refused: rate limit");
                    return reject(
                        room,
                        "you are sending messages too fast",
                        Some(wait_ms),
                        true,
                    );
                }
                let Some(member) = room.members.get_mut(&me.id) else {
                    return;
                };
                let attached: Vec<PendingFile> = files
                    .iter()
                    .filter_map(|id| member.pending.remove(id))
                    .collect();
                let infos: Vec<FileInfo> = attached.iter().map(|f| f.info.clone()).collect();
                let (message, deleted) =
                    match self.storage.add_message(room_name, &me.name, text, &infos) {
                        Ok(stored) => stored,
                        Err(e) => {
                            tracing::error!(room = room_name, "failed to store message: {e}");
                            // Keep the files, so sending can be tried again.
                            for file in attached {
                                member.pending.insert(file.info.id.clone(), file);
                            }
                            return reject(room, "the server could not save it", None, true);
                        }
                    };
                for file in attached {
                    file.sent();
                }
                announce_deleted(rooms, &deleted);
                let Some(room) = rooms.get(room_name) else {
                    return;
                };
                room.broadcast(
                    &ServerMsg::Message {
                        message: &message,
                        author_member: me.id,
                    },
                    None,
                );
            }
            ClientMsg::Discard { file } => {
                // Dropping it deletes it from disk and frees its space.
                if let Some(member) = room.members.get_mut(&me.id) {
                    member.pending.remove(&file);
                }
            }
            ClientMsg::History { before } => {
                let page =
                    match self
                        .storage
                        .db
                        .messages_before(room_name, Some(before), HISTORY_PAGE)
                    {
                        Ok(page) => page,
                        Err(e) => {
                            tracing::error!(room = room_name, "failed to load history: {e}");
                            return reply_error(room, "could not load older messages");
                        }
                    };
                if let Some(m) = room.members.get(&me.id) {
                    let msg = ServerMsg::History {
                        before,
                        messages: page.messages,
                        more: page.more,
                    };
                    m.send(me.id, encode(&msg));
                }
            }
            ClientMsg::Sharing { active } => {
                let Some(member) = room.members.get_mut(&me.id) else {
                    return;
                };
                if member.sharing == active {
                    return;
                }
                member.sharing = active;
                tracing::info!(room = room_name, member = me.id, active, "screen sharing");
                room.broadcast(&ServerMsg::Sharing { id: me.id, active }, None);
            }
            ClientMsg::Voice { active, muted } => {
                let Some(member) = room.members.get_mut(&me.id) else {
                    return;
                };
                let voice = Voice {
                    active,
                    muted: active && muted,
                };
                if member.voice == voice {
                    return;
                }
                if member.voice.active != voice.active {
                    tracing::info!(room = room_name, member = me.id, active, "voice chat");
                }
                member.voice = voice;
                let msg = ServerMsg::Voice {
                    id: me.id,
                    active: voice.active,
                    muted: voice.muted,
                };
                room.broadcast(&msg, None);
            }
            ClientMsg::Signal { to, data } => {
                // Only to someone else in the same room; if they just left, drop it.
                if to == me.id {
                    return;
                }
                if let Some(target) = room.members.get(&to) {
                    let msg = ServerMsg::Signal {
                        from: me.id,
                        data: &data,
                    };
                    target.send(to, encode(&msg));
                }
            }
        }
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Trims a display name and checks it; returns `None` if it is unusable.
pub fn clean_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let len = name.chars().count();
    if len == 0 || len > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return None;
    }
    Some(name.to_owned())
}

#[derive(Deserialize)]
pub struct JoinQuery {
    name: String,
}

/// `GET /api/rooms/{room}/ws?name=...`: upgrades to a WebSocket and joins the room.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    Path(room): Path<String>,
    Query(q): Query<JoinQuery>,
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    if !is_valid_room_name(&room) {
        return (StatusCode::BAD_REQUEST, "invalid room name").into_response();
    }
    let Some(name) = clean_name(&q.name) else {
        return (
            StatusCode::BAD_REQUEST,
            "name must be 1-32 characters with no control characters",
        )
            .into_response();
    };
    // TURN relays are at the address the browser reached us at.
    let turn = match &state.turn {
        Some(turn) => {
            let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
            turn.credentials_for(host).await
        }
        None => None,
    };
    ws.max_message_size(state.rooms.max_ws_message_bytes())
        .on_upgrade(move |socket| handle_socket(socket, state, room, name, ip, turn))
}

async fn handle_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    room: String,
    name: String,
    ip: IpAddr,
    turn: Option<turn::Credentials>,
) {
    if let Some(challenges) = &state.challenges {
        if let Err(reason) = prove_join(&mut socket, challenges, ip).await {
            tracing::debug!(room, %ip, reason, "not let in");
            let refused = encode(&ServerMsg::Refused { reason });
            let _ = socket.send(Message::Text(refused)).await;
            return;
        }
    }

    let (tx, mut rx) = mpsc::channel(OUTGOING_QUEUE);
    let settings = ClientSettings {
        max_upload_bytes: state.max_upload_bytes,
        stun_servers: &state.stun_servers,
        stun_port: state.stun_port,
        turn: turn.as_ref(),
    };
    let me = state.rooms.join(&room, name, tx, &settings, ip);

    loop {
        tokio::select! {
            outgoing = rx.recv() => match outgoing {
                Some(text) => {
                    if socket.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if let Err(reason) = check_message_proof(&state, &text, ip).await {
                        state.rooms.reject_chat(&room, me.id, reason);
                        continue;
                    }
                    state.rooms.handle_client_text(&room, &me, &text);
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {} // ping/pong handled by axum; binary ignored
            },
        }
    }

    state.rooms.leave(&room, me.id);
}

/// For a chat message: checks its solved challenge, if they are required.
/// It is checked here, before the rooms are locked, as checking takes a
/// moment.
async fn check_message_proof(state: &AppState, raw: &str, ip: IpAddr) -> Result<(), &'static str> {
    let Some(challenges) = &state.challenges else {
        return Ok(());
    };
    #[derive(Deserialize)]
    struct Peek {
        #[serde(rename = "type")]
        kind: String,
        challenge: Option<String>,
        nonce: Option<String>,
    }
    let Ok(peek) = serde_json::from_str::<Peek>(raw) else {
        return Ok(()); // malformed: refused later
    };
    if peek.kind != "chat" {
        return Ok(());
    }
    let (Some(challenge), Some(nonce)) = (peek.challenge, peek.nonce.and_then(|n| n.parse().ok()))
    else {
        return Err("the message has no solved challenge");
    };
    match challenges.check(&challenge, nonce, ip).await? {
        Purpose::Message => Ok(()),
        _ => Err("wrong challenge"),
    }
}

/// Sends the join challenge and checks the browser's answer.
async fn prove_join(
    socket: &mut WebSocket,
    challenges: &Arc<Challenges>,
    ip: IpAddr,
) -> Result<(), &'static str> {
    let challenge = challenges.issue(Purpose::Join, 0);
    let msg = encode(&ServerMsg::Challenge {
        challenge: &challenge,
    });
    socket
        .send(Message::Text(msg))
        .await
        .map_err(|_| "disconnected")?;
    let answer = tokio::time::timeout(JOIN_ANSWER_TIMEOUT, async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Text(text))) => return Some(text),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .map_err(|_| "took too long to answer the challenge")?
    .ok_or("disconnected")?;
    let nonce = serde_json::from_str::<Proof>(&answer)
        .ok()
        .and_then(|p| p.nonce.parse().ok())
        .ok_or("expected the answer to the challenge")?;
    match challenges.check(&challenge.challenge, nonce, ip).await? {
        Purpose::Join => Ok(()),
        _ => Err("wrong challenge"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(clean_name("  bob  ").as_deref(), Some("bob"));
        assert_eq!(clean_name("Иван 🎮").as_deref(), Some("Иван 🎮"));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name("a\nb"), None);
        assert_eq!(clean_name(&"x".repeat(33)), None);
    }
}
