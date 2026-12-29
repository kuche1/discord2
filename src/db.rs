//! The server's database: `<server_data>/data.db` (SQLite).
//!
//! Every chat message and every uploaded file is a row with a timestamp,
//! so history can be shown on join and old messages and files can be
//! deleted with simple queries (see `storage.rs`). File contents stay on
//! disk in the upload folder; only their details are stored here.
//!
//! Calls are synchronous: they are short local writes and reads, and the
//! connection is shared behind a mutex.

use std::{path::Path, sync::Mutex};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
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
        uploaded_at INTEGER NOT NULL, -- unix time, milliseconds
        -- A file can be deleted while the message that shared it stays.
        deleted_at  INTEGER           -- unix time, milliseconds
    );
    CREATE INDEX files_live_uploaded_at ON files (uploaded_at) WHERE deleted_at IS NULL;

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
    CREATE INDEX messages_file_id ON messages (file_id);
    ",
];

/// SQLite first writes changes to a side file (the write-ahead log) and
/// merges them into the database every this many pages (4 KiB each)...
const WAL_AUTOCHECKPOINT_PAGES: i64 = 256;
/// ...after which the side file is truncated back to this size, so it
/// stays around 1 MiB (see `storage::WAL_ALLOWANCE`).
const WAL_SIZE_LIMIT: i64 = 1024 * 1024;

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

/// What a deletion removed, so open rooms can be told and files on disk
/// removed.
#[derive(Default, Debug)]
pub struct Deleted {
    /// Messages that are gone: (room, message id).
    pub messages: Vec<(String, i64)>,
    /// Files that are gone while their message stays: (room, file id).
    pub files: Vec<(String, String)>,
    /// Every file whose contents should be removed from disk.
    pub remove_from_disk: Vec<String>,
}

impl Deleted {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.files.is_empty() && self.remove_from_disk.is_empty()
    }

    pub fn extend(&mut self, other: Deleted) {
        self.messages.extend(other.messages);
        self.files.extend(other.files);
        self.remove_from_disk.extend(other.remove_from_disk);
    }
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
        // Incremental auto-vacuum lets the file shrink after deletions
        // without rewriting it. It must be chosen before the first table is
        // created, so it only applies to new databases.
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        // WAL: readers don't block the writer, and commits are fast.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES)?;
        conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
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

    /// A file's details, including deleted files (see [`FileInfo::deleted`]).
    pub fn file(&self, id: &str) -> rusqlite::Result<Option<FileInfo>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, size, mime, deleted_at IS NOT NULL FROM files WHERE id = ?1",
            params![id],
            |row| {
                Ok(file_info(
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, i64>(2)? as u64,
                    row.get(3)?,
                    row.get(4)?,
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
            "SELECT m.id, m.sent_at, m.author_name, m.text,
                    f.id, f.name, f.size, f.mime, f.deleted_at IS NOT NULL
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
                            row.get(8)?,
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

    // ------------------------------------------------------------ storage

    /// Size of the database in bytes: all its pages, including changes
    /// still waiting in the write-ahead log (not the log itself).
    pub fn size(&self) -> rusqlite::Result<u64> {
        let conn = self.conn.lock().unwrap();
        let pages: i64 = conn.pragma_query_value(None, "page_count", |row| row.get(0))?;
        let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
        Ok((pages * page_size) as u64)
    }

    /// Total size of all uploaded files that have not been deleted.
    pub fn live_upload_bytes(&self) -> rusqlite::Result<u64> {
        let conn = self.conn.lock().unwrap();
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM files WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(total as u64)
    }

    /// Deletes up to `limit` of the oldest messages (sent before
    /// `sent_before`, if given), together with the files they shared.
    pub fn delete_oldest_messages(
        &self,
        limit: usize,
        sent_before: Option<u64>,
    ) -> rusqlite::Result<Deleted> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let rows: Vec<(i64, String, Option<String>)> = tx
            .prepare_cached(
                "SELECT id, room, file_id FROM messages WHERE sent_at < ?1 ORDER BY id LIMIT ?2",
            )?
            .query_map(
                params![sent_before.map_or(i64::MAX, |t| t as i64), limit as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;

        let mut deleted = Deleted::default();
        for (id, room, file_id) in rows {
            tx.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            if let Some(file_id) = file_id {
                tx.execute("DELETE FROM files WHERE id = ?1", params![file_id])?;
                deleted.remove_from_disk.push(file_id);
            }
            deleted.messages.push((room, id));
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Marks up to `limit` of the oldest live files (uploaded before
    /// `uploaded_before`, if given) as deleted, stopping early once
    /// `enough` bytes are freed; their messages stay. Returns them and the
    /// bytes they free.
    pub fn delete_oldest_files(
        &self,
        limit: usize,
        uploaded_before: Option<u64>,
        enough: u64,
        now: u64,
    ) -> rusqlite::Result<(Deleted, u64)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let rows: Vec<(String, i64, Option<String>)> = tx
            .prepare_cached(
                "SELECT f.id, f.size, m.room
                 FROM files f LEFT JOIN messages m ON m.file_id = f.id
                 WHERE f.deleted_at IS NULL AND f.uploaded_at < ?1
                 ORDER BY f.uploaded_at, f.id
                 LIMIT ?2",
            )?
            .query_map(
                params![uploaded_before.map_or(i64::MAX, |t| t as i64), limit as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;

        let mut deleted = Deleted::default();
        let mut freed = 0u64;
        for (id, size, room) in rows {
            if freed >= enough {
                break;
            }
            mark_file_deleted(&tx, &id, now)?;
            freed += size as u64;
            if let Some(room) = room {
                deleted.files.push((room, id.clone()));
            }
            deleted.remove_from_disk.push(id);
        }
        tx.commit()?;
        Ok((deleted, freed))
    }

    /// Ids of all files and whether each is still live, for checking the
    /// upload folder against the database.
    pub fn all_files(&self) -> rusqlite::Result<Vec<(String, bool)>> {
        let conn = self.conn.lock().unwrap();
        conn.prepare("SELECT id, deleted_at IS NULL FROM files")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    /// Marks files as deleted (e.g. their contents went missing).
    pub fn mark_files_deleted(&self, ids: &[String], now: u64) -> rusqlite::Result<Deleted> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut deleted = Deleted::default();
        for id in ids {
            let room: Option<String> = tx
                .query_row(
                    "SELECT room FROM messages WHERE file_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            mark_file_deleted(&tx, id, now)?;
            if let Some(room) = room {
                deleted.files.push((room, id.clone()));
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Gives space freed by deletions back to the file system.
    pub fn reclaim_space(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        // Merge the write-ahead log into the database and truncate it, then
        // cut the free pages off the end of the database file.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        // Frees pages step by step: it has to be run until it is done.
        let mut vacuum = conn.prepare("PRAGMA incremental_vacuum")?;
        let mut rows = vacuum.query([])?;
        while rows.next()?.is_some() {}
        drop(rows);
        drop(vacuum);
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

fn mark_file_deleted(tx: &Transaction, id: &str, now: u64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE files SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
        params![id, now as i64],
    )?;
    Ok(())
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

    fn texts(page: &Page) -> Vec<String> {
        page.messages
            .iter()
            .map(|m| text_of(m).to_owned())
            .collect()
    }

    fn test_file(n: u8, size: u64) -> FileInfo {
        let id = format!("{n:02x}").repeat(16);
        file_info(id, format!("f{n}.png"), size, "image/png".into(), false)
    }

    #[test]
    fn stores_and_lists_messages_per_room() {
        let db = Db::open_in_memory().unwrap();
        db.add_chat("a", "alice", "one", 1).unwrap();
        db.add_chat("b", "bob", "other room", 2).unwrap();
        let file = file_info(
            "f".repeat(32),
            "cat.png".into(),
            5000,
            "image/png".into(),
            false,
        );
        let shared = db.add_file("a", "bob", &file, 3).unwrap();
        db.add_chat("a", "alice", "three", 4).unwrap();

        let all = db.messages_before("a", None, 50).unwrap();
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
        db.delete_oldest_messages(10, None).unwrap();
        let second = db.add_chat("a", "x", "2", 2).unwrap();
        assert!(second.id > first.id);
    }

    #[test]
    fn deleting_messages_takes_their_files_along() {
        let db = Db::open_in_memory().unwrap();
        db.add_chat("a", "x", "old", 10).unwrap();
        db.add_file("b", "x", &test_file(1, 100), 20).unwrap();
        db.add_chat("a", "x", "new", 30).unwrap();

        let deleted = db.delete_oldest_messages(10, Some(25)).unwrap();
        assert_eq!(deleted.messages.len(), 2);
        assert_eq!(deleted.remove_from_disk, [test_file(1, 100).id]);
        assert!(db.file(&test_file(1, 100).id).unwrap().is_none());
        assert_eq!(texts(&db.messages_before("a", None, 10).unwrap()), ["new"]);
        assert_eq!(db.live_upload_bytes().unwrap(), 0);
    }

    #[test]
    fn deleting_files_keeps_their_messages() {
        let db = Db::open_in_memory().unwrap();
        db.add_file("a", "x", &test_file(1, 100), 10).unwrap();
        db.add_file("a", "x", &test_file(2, 200), 20).unwrap();
        assert_eq!(db.live_upload_bytes().unwrap(), 300);

        let (deleted, freed) = db.delete_oldest_files(1, None, u64::MAX, 99).unwrap();
        assert_eq!(freed, 100);
        assert_eq!(deleted.files, [("a".to_owned(), test_file(1, 100).id)]);
        assert_eq!(db.live_upload_bytes().unwrap(), 200);

        let history = db.messages_before("a", None, 10).unwrap();
        assert_eq!(history.messages.len(), 2);
        let MessageBody::File { file } = &history.messages[0].body else {
            panic!("expected a file message");
        };
        assert!(file.deleted);
        assert!(db.file(&file.id).unwrap().unwrap().deleted);

        // Only files uploaded before the cutoff.
        let (deleted, _) = db.delete_oldest_files(10, Some(15), u64::MAX, 99).unwrap();
        assert!(deleted.is_empty());
    }

    #[test]
    fn database_uses_incremental_vacuum_and_reports_its_size() {
        let dir = std::env::temp_dir().join(format!("discord2-db-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("data.db")).unwrap();
        let mode: i64 = db
            .conn
            .lock()
            .unwrap()
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, 2);

        let empty = db.size().unwrap();
        let text = "x".repeat(1000);
        for i in 0..2000 {
            db.add_chat("a", "x", &text, i).unwrap();
        }
        db.reclaim_space().unwrap();
        let full = db.size().unwrap();
        assert!(full > empty + 1_000_000, "{empty} -> {full}");

        while !db.delete_oldest_messages(500, None).unwrap().is_empty() {}
        db.reclaim_space().unwrap();
        let after = db.size().unwrap();
        let file = std::fs::metadata(dir.join("data.db")).unwrap().len();
        assert_eq!(file, after, "the file itself shrank");
        assert!(after < full / 4, "file did not shrink: {full} -> {after}");
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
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
