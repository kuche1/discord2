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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    challenge::{Balance, Challenges, Costs, JOIN_PAY_TIMEOUT, is_valid_pool_id},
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

/// How often the server pings each WebSocket. Reverse proxies (lighttpd,
/// nginx) close connections that are quiet for a while, often a minute;
/// the pings (and the browser's answers) keep a quiet room's open.
const PING_EVERY: Duration = Duration::from_secs(30);

/// A connection we hear nothing from (not even answers to pings) for this
/// long is gone, e.g. a laptop that went to sleep: the member is let go.
const SILENT_LIMIT: Duration = Duration::from_secs(90);

fn ping_timer() -> tokio::time::Interval {
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

fn ping() -> Message {
    Message::Ping(Default::default())
}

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
    /// The quota pool they pay from.
    pool: Option<String>,
    /// Files they uploaded that wait to be sent with a message, by id.
    pending: HashMap<String, PendingFile>,
    tx: mpsc::Sender<Utf8Bytes>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MemberInfo {
    pub id: MemberId,
    pub name: String,
    /// The quota pool they pay from (see `challenge.rs`); a secret.
    #[serde(skip)]
    pub pool: Option<String>,
}

/// Whether a member is in the room's voice chat, muted there, or only
/// listening (joined without a microphone).
#[derive(Clone, Copy, Default, PartialEq, Serialize)]
struct Voice {
    active: bool,
    muted: bool,
    no_mic: bool,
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
        /// The quota pool, if joining, messages and files cost quota.
        quota: Option<QuotaInfo<'a>>,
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
        #[serde(flatten)]
        voice: Voice,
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
    /// Pay this much quota to join (see `challenge.rs`).
    Pay {
        cost: u64,
    },
    /// What is left in my pool, after paying for something.
    Quota(Balance),
    /// Not let in; the connection closes.
    Refused {
        reason: &'a str,
    },
    Error {
        message: &'a str,
    },
}

/// Paying for joining: the pool to pay from.
#[derive(Deserialize)]
#[serde(tag = "type", rename = "pay")]
struct PayMsg {
    pool: String,
}

#[derive(Serialize)]
struct QuotaInfo<'a> {
    #[serde(flatten)]
    balance: Balance,
    max_quota: u64,
    /// What the most expensive action costs (see `challenge.rs`).
    max_cost: u64,
    costs: &'a Costs,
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
    },
    /// Send me the messages older than message id `before`.
    History { before: i64 },
    /// Delete a file I uploaded but no longer want to send.
    Discard { file: String },
    /// I started or stopped sharing my screen.
    Sharing { active: bool },
    /// I joined or left voice chat, or (un)muted. `no_mic`: listening only.
    Voice {
        active: bool,
        muted: bool,
        #[serde(default)]
        no_mic: bool,
    },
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
        pool: Option<String>,
    ) -> MemberInfo {
        let me = MemberInfo {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            name,
            pool,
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
            pool: me.pool.clone(),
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
            quota: self.challenges.as_ref().map(|c| QuotaInfo {
                balance: me.pool.as_deref().map(|p| c.balance(p)).unwrap_or_default(),
                max_quota: c.max_quota(),
                max_cost: c.max_cost(),
                costs: c.costs(),
            }),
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
                pool: m.pool.clone(),
            })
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
                // Paid from their quota (see challenge.rs).
                let mut paid = None;
                if let (Some(challenges), Some(pool)) = (&self.challenges, &member.pool) {
                    let cost = challenges.costs().message;
                    match challenges.spend(pool, cost) {
                        Ok(left) => paid = Some((challenges, pool.clone(), cost, left)),
                        Err(_) => return reject(room, "not enough quota", None, true),
                    }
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
                            if let Some((challenges, pool, cost, _)) = paid {
                                challenges.refund(&pool, cost);
                            }
                            return reject(room, "the server could not save it", None, true);
                        }
                    };
                for file in attached {
                    file.sent();
                }
                if let Some((_, _, _, left)) = paid {
                    member.send(me.id, encode(&ServerMsg::Quota(left)));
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
            ClientMsg::Voice {
                active,
                muted,
                no_mic,
            } => {
                let Some(member) = room.members.get_mut(&me.id) else {
                    return;
                };
                let voice = Voice {
                    active,
                    muted: active && (muted || no_mic),
                    no_mic: active && no_mic,
                };
                if member.voice == voice {
                    return;
                }
                if member.voice.active != voice.active {
                    tracing::info!(room = room_name, member = me.id, active, "voice chat");
                }
                member.voice = voice;
                let msg = ServerMsg::Voice { id: me.id, voice };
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
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned);
    ws.max_message_size(state.rooms.max_ws_message_bytes())
        .on_upgrade(move |socket| handle_socket(socket, state, room, name, ip, host))
}

async fn handle_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    room: String,
    name: String,
    ip: IpAddr,
    host: Option<String>,
) {
    let mut pool = None;
    if let Some(challenges) = &state.challenges {
        match pay_join(&mut socket, challenges).await {
            Ok(paid_from) => pool = Some(paid_from),
            Err(reason) => {
                tracing::debug!(room, %ip, reason, "not let in");
                let refused = encode(&ServerMsg::Refused { reason });
                let _ = socket.send(Message::Text(refused)).await;
                return;
            }
        }
    }

    // Relays are paid from the same pool as joining.
    let turn = match &state.turn {
        Some(turn) => turn.credentials_for(host.as_deref(), pool.as_deref()).await,
        None => None,
    };

    let (tx, mut rx) = mpsc::channel(OUTGOING_QUEUE);
    let settings = ClientSettings {
        max_upload_bytes: state.max_upload_bytes,
        stun_servers: &state.stun_servers,
        stun_port: state.stun_port,
        turn: turn.as_ref(),
    };
    let me = state.rooms.join(&room, name, tx, &settings, ip, pool);

    let mut pings = ping_timer();
    let mut last_heard = Instant::now();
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
            incoming = socket.recv() => {
                if let Some(Ok(_)) = &incoming {
                    last_heard = Instant::now();
                }
                match incoming {
                    Some(Ok(Message::Text(text))) => state.rooms.handle_client_text(&room, &me, &text),
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {} // pongs; pings are answered by axum; binary ignored
                }
            }
            _ = pings.tick() => {
                if last_heard.elapsed() > SILENT_LIMIT {
                    tracing::debug!(room, member = me.id, "connection went silent, letting go");
                    break;
                }
                if socket.send(ping()).await.is_err() {
                    break;
                }
            }
        }
    }

    state.rooms.leave(&room, me.id);
}

/// Asks the browser to pay for joining (see `challenge.rs`); returns the
/// pool it paid from, which pays for the member's messages and files too.
async fn pay_join(socket: &mut WebSocket, challenges: &Challenges) -> Result<String, &'static str> {
    let cost = challenges.costs().join;
    let msg = encode(&ServerMsg::Pay { cost });
    socket
        .send(Message::Text(msg))
        .await
        .map_err(|_| "disconnected")?;
    // Pinged meanwhile too: filling the quota to pay can take a while.
    let mut pings = ping_timer();
    let answer = tokio::time::timeout(JOIN_PAY_TIMEOUT, async {
        loop {
            tokio::select! {
                incoming = socket.recv() => match incoming {
                    Some(Ok(Message::Text(text))) => return Some(text),
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                    Some(Ok(_)) => {}
                },
                _ = pings.tick() => {
                    if socket.send(ping()).await.is_err() {
                        return None;
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| "took too long to pay for joining")?
    .ok_or("disconnected")?;
    let pool = serde_json::from_str::<PayMsg>(&answer)
        .ok()
        .map(|p| p.pool)
        .filter(|p| is_valid_pool_id(p))
        .ok_or("expected payment for joining")?;
    challenges
        .spend(&pool, cost)
        .map_err(|_| "not enough quota")?;
    Ok(pool)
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
