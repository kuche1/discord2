//! Rooms, members and the WebSocket chat protocol.
//!
//! Every connected browser holds one WebSocket. Each member has a small
//! outgoing queue; the server pushes JSON messages into it and the
//! connection task writes them to the socket.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{
        Path, Query, State,
        ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::is_valid_room_name;

pub type MemberId = u64;

const MAX_NAME_CHARS: usize = 32;
const MAX_CHAT_CHARS: usize = 2000;
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024;
/// Messages queued for one member before we start dropping them for that
/// member (protects the server from a client that stops reading).
const OUTGOING_QUEUE: usize = 256;

#[derive(Default)]
pub struct AppState {
    rooms: Mutex<HashMap<String, Room>>,
    next_id: AtomicU64,
}

#[derive(Default)]
struct Room {
    members: HashMap<MemberId, Member>,
}

struct Member {
    name: String,
    tx: mpsc::Sender<Utf8Bytes>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MemberInfo {
    pub id: MemberId,
    pub name: String,
}

/// Messages the server sends to browsers.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMsg<'a> {
    /// Sent once to a member right after they connect. `members` includes them.
    Welcome {
        you: &'a MemberInfo,
        members: Vec<MemberInfo>,
    },
    Joined {
        member: &'a MemberInfo,
    },
    Left {
        id: MemberId,
    },
    Chat {
        from: &'a MemberInfo,
        text: &'a str,
        /// Unix time in milliseconds, set by the server.
        ts: u64,
    },
    Error {
        message: &'a str,
    },
}

/// Messages browsers send to the server.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMsg {
    Chat { text: String },
}

fn encode(msg: &ServerMsg) -> Utf8Bytes {
    serde_json::to_string(msg)
        .expect("ServerMsg always serializes")
        .into()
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

impl AppState {
    fn join(&self, room_name: &str, name: String, tx: mpsc::Sender<Utf8Bytes>) -> MemberInfo {
        let me = MemberInfo {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            name,
        };
        let mut rooms = self.rooms.lock().unwrap();
        let room = rooms.entry(room_name.to_owned()).or_default();

        room.broadcast(&ServerMsg::Joined { member: &me }, None);

        let member = Member {
            name: me.name.clone(),
            tx,
        };
        room.members.insert(me.id, member);

        let mut members: Vec<MemberInfo> = room
            .members
            .iter()
            .map(|(&id, m)| MemberInfo {
                id,
                name: m.name.clone(),
            })
            .collect();
        members.sort_by_key(|m| m.id);
        room.members[&me.id].send(me.id, encode(&ServerMsg::Welcome { you: &me, members }));

        tracing::info!(room = room_name, member = me.id, name = %me.name, "joined");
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

    fn handle_client_text(&self, room_name: &str, me: &MemberInfo, raw: &str) {
        let rooms = self.rooms.lock().unwrap();
        let Some(room) = rooms.get(room_name) else {
            return;
        };
        let reply_error = |message: &str| {
            if let Some(m) = room.members.get(&me.id) {
                m.send(me.id, encode(&ServerMsg::Error { message }));
            }
        };

        let msg: ClientMsg = match serde_json::from_str(raw) {
            Ok(msg) => msg,
            Err(_) => return reply_error("malformed message"),
        };

        match msg {
            ClientMsg::Chat { text } => {
                let text = text.trim();
                if text.is_empty() {
                    return;
                }
                if text.chars().count() > MAX_CHAT_CHARS {
                    return reply_error("message too long");
                }
                let chat = ServerMsg::Chat {
                    from: me,
                    text,
                    ts: now_millis(),
                };
                room.broadcast(&chat, None);
            }
        }
    }
}

fn now_millis() -> u64 {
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
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, room, name))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>, room: String, name: String) {
    let (tx, mut rx) = mpsc::channel(OUTGOING_QUEUE);
    let me = state.join(&room, name, tx);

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
                Some(Ok(Message::Text(text))) => state.handle_client_text(&room, &me, &text),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {} // ping/pong handled by axum; binary ignored
            },
        }
    }

    state.leave(&room, me.id);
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
