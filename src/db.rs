//! The server's database: `<server_data>/data.db` (SQLite).
//!
//! Every chat message and every uploaded file is a row with a timestamp,
//! so history can be shown on join and old messages and files can later be
//! deleted with a simple query. File contents stay on disk in the upload
//! folder; only their details are stored here.
//!
//! Calls are synchronous: they are short local writes and reads, and the
//! connection is shared behind a mutex.

use std::{path::Path, sync::Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::files::{FileInfo, file_info};

/// Schema changes are applied in order; `PRAGMA user_version` records how
/// many have been applied. Never edit an entry, only append new ones.
const MIGRATIONS: &[&str] = &[
    // 1: messages and files
    "
    CREATE TABLE files (
        id          TEXT PRIMARY KEY,
        name        TEXT NOT NULL,
        size        INTEGER NOT NULL,
        mime        TEXT NOT NULL,
        uploaded_at INTEGER NOT NULL -- unix time, milliseconds
    );
    CREATE INDEX files_uploaded_at ON files (uploaded_at);

    CREATE TABLE messages (
        -- AUTOINCREMENT: ids are never reused, even after old messages are
        -- deleted, so an id always means the same message.
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        room        TEXT NOT NULL,
        sent_at     INTEGER NOT NULL, -- unix time, milliseconds
        author_name TEXT NOT NULL,    -- guests have no account: the name at the time
        kind        TEXT NOT NULL CHECK (kind IN ('chat', 'file')),
        text        TEXT,
        file_id     TEXT REFERENCES files (id),
        CHECK ((kind = 'chat' AND text IS NOT NULL AND file_id IS NULL)
            OR (kind = 'file' AND file_id IS NOT NULL AND text IS NULL))
    );
    CREATE INDEX messages_room_id ON messages (room, id);
    CREATE INDEX messages_sent_at ON messages (sent_at);
    ",
];

pub struct Db {
    conn: Mutex<Connection>,
}

/// A stored message, as sent to browsers.
#[derive(Clone, Debug, Serialize)]
pub struct StoredMessage {
    pub id: i64,
    /// Unix time in milliseconds.
    pub sent_at: u64,
    pub author: String,
    #[serde(flatten)]
    pub body: MessageBody,
}

/// A slice of a room's history, oldest first.
pub struct Page {
    pub messages: Vec<StoredMessage>,
    /// Whether there are older messages than these.
    pub more: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageBody {
    Chat { text: String },
    File { file: FileInfo },
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Db> {
        Self::setup(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> rusqlite::Result<Db> {
        Self::setup(Connection::open_in_memory()?)
    }

    fn setup(mut conn: Connection) -> rusqlite::Result<Db> {
        // WAL: readers don't block the writer, and commits are fast.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let applied: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        for (i, migration) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
            let tx = conn.transaction()?;
            tx.execute_batch(migration)?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
            tracing::info!("database: applied migration {}", i + 1);
        }
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    pub fn add_chat(
        &self,
        room: &str,
        author: &str,
        text: &str,
        sent_at: u64,
    ) -> rusqlite::Result<StoredMessage> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (room, sent_at, author_name, kind, text)
             VALUES (?1, ?2, ?3, 'chat', ?4)",
            params![room, sent_at as i64, author, text],
        )?;
        Ok(StoredMessage {
            id: conn.last_insert_rowid(),
            sent_at,
            author: author.to_owned(),
            body: MessageBody::Chat {
                text: text.to_owned(),
            },
        })
    }

    /// Records an uploaded file and the message that shares it, together.
    pub fn add_file(
        &self,
        room: &str,
        author: &str,
        file: &FileInfo,
        sent_at: u64,
    ) -> rusqlite::Result<StoredMessage> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO files (id, name, size, mime, uploaded_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                file.id,
                file.name,
                file.size as i64,
                file.mime,
                sent_at as i64
            ],
        )?;
        tx.execute(
            "INSERT INTO messages (room, sent_at, author_name, kind, file_id)
             VALUES (?1, ?2, ?3, 'file', ?4)",
            params![room, sent_at as i64, author, file.id],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(StoredMessage {
            id,
            sent_at,
            author: author.to_owned(),
            body: MessageBody::File { file: file.clone() },
        })
    }

    pub fn file(&self, id: &str) -> rusqlite::Result<Option<FileInfo>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, size, mime FROM files WHERE id = ?1",
            params![id],
            |row| {
                Ok(file_info(
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, i64>(2)? as u64,
                    row.get(3)?,
                ))
            },
        )
        .optional()
    }

    /// Up to `limit` messages of a room, oldest first: the newest ones, or
    /// with `before`, the newest ones older than that message id. Also says
    /// whether there are even older messages.
    pub fn messages_before(
        &self,
        room: &str,
        before: Option<i64>,
        limit: usize,
    ) -> rusqlite::Result<Page> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(
            "SELECT m.id, m.sent_at, m.author_name, m.text, f.id, f.name, f.size, f.mime
             FROM messages m LEFT JOIN files f ON f.id = m.file_id
             WHERE m.room = ?1 AND m.id < ?2
             ORDER BY m.id DESC
             LIMIT ?3",
        )?;
        // One extra row tells whether there is more.
        let before = before.unwrap_or(i64::MAX);
        let mut messages = stmt
            .query_map(params![room, before, limit as i64 + 1], |row| {
                let body = match row.get::<_, Option<String>>(4)? {
                    Some(file_id) => MessageBody::File {
                        file: file_info(
                            file_id,
                            row.get(5)?,
                            row.get::<_, i64>(6)? as u64,
                            row.get(7)?,
                        ),
                    },
                    None => MessageBody::Chat {
                        text: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    },
                };
                Ok(StoredMessage {
                    id: row.get(0)?,
                    sent_at: row.get::<_, i64>(1)? as u64,
                    author: row.get(2)?,
                    body,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = messages.len() > limit;
        messages.truncate(limit);
        messages.reverse();
        Ok(Page { messages, more })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(m: &StoredMessage) -> &str {
        match &m.body {
            MessageBody::Chat { text } => text,
            MessageBody::File { file } => &file.name,
        }
    }

    #[test]
    fn stores_and_lists_messages_per_room() {
        let db = Db::open_in_memory().unwrap();
        db.add_chat("a", "alice", "one", 1).unwrap();
        db.add_chat("b", "bob", "other room", 2).unwrap();
        let file = file_info("f".repeat(32), "cat.png".into(), 5000, "image/png".into());
        let shared = db.add_file("a", "bob", &file, 3).unwrap();
        db.add_chat("a", "alice", "three", 4).unwrap();

        let all = db.messages_before("a", None, 50).unwrap();
        let texts = |page: &Page| {
            page.messages
                .iter()
                .map(text_of)
                .map(String::from)
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&all), ["one", "cat.png", "three"]);
        assert!(!all.more);
        assert_eq!(all.messages[1].id, shared.id);
        assert_eq!(all.messages[1].author, "bob");

        let last_two = db.messages_before("a", None, 2).unwrap();
        assert_eq!(texts(&last_two), ["cat.png", "three"]);
        assert!(last_two.more);

        let older = db
            .messages_before("a", Some(last_two.messages[0].id), 2)
            .unwrap();
        assert_eq!(texts(&older), ["one"]);
        assert!(!older.more);

        assert_eq!(db.file(&file.id).unwrap().unwrap().size, 5000);
        assert!(db.file("nope").unwrap().is_none());
        assert!(
            db.messages_before("empty", None, 50)
                .unwrap()
                .messages
                .is_empty()
        );
    }

    #[test]
    fn ids_are_never_reused() {
        let db = Db::open_in_memory().unwrap();
        let first = db.add_chat("a", "x", "1", 1).unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM messages", [])
            .unwrap();
        let second = db.add_chat("a", "x", "2", 2).unwrap();
        assert!(second.id > first.id);
    }

    #[test]
    fn reopening_keeps_data_and_does_not_rerun_migrations() {
        let dir = std::env::temp_dir().join(format!("discord2-db-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.db");
        Db::open(&path)
            .unwrap()
            .add_chat("a", "x", "kept", 1)
            .unwrap();
        let db = Db::open(&path).unwrap();
        assert_eq!(
            text_of(&db.messages_before("a", None, 10).unwrap().messages[0]),
            "kept"
        );
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
