//! The server's database: `<server_data>/data.db` (SQLite).
//!
//! Every chat message and every uploaded file is a row with a timestamp,
//! so history can be shown on join and old messages and files can be
//! deleted with simple queries (see `storage.rs`). A message has text,
//! files, or both. File contents stay on disk in the upload folder; only
//! their details are stored here.
//!
//! Calls are synchronous: they are short local writes and reads, and the
//! connection is shared behind a mutex.

use std::{collections::HashMap, path::Path, sync::Mutex};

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
    // 2: a message has text and any number of files (each file belongs to
    // one message, in order). Rebuilds both tables, keeping every id and
    // the message id counter.
    "
    CREATE TABLE messages_new (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        room        TEXT NOT NULL,
        sent_at     INTEGER NOT NULL, -- unix time, milliseconds
        author_name TEXT NOT NULL,    -- guests have no account: the name at the time
        text        TEXT NOT NULL     -- may be empty when there are files
    );
    INSERT INTO messages_new (id, room, sent_at, author_name, text)
        SELECT id, room, sent_at, author_name, COALESCE(text, '') FROM messages;

    CREATE TABLE files_new (
        id          TEXT PRIMARY KEY,
        message_id  INTEGER NOT NULL REFERENCES messages (id),
        position    INTEGER NOT NULL, -- order within the message
        name        TEXT NOT NULL,
        size        INTEGER NOT NULL,
        mime        TEXT NOT NULL,
        uploaded_at INTEGER NOT NULL, -- unix time, milliseconds
        -- A file can be deleted while the message that shared it stays.
        deleted_at  INTEGER           -- unix time, milliseconds
    );
    INSERT INTO files_new (id, message_id, position, name, size, mime, uploaded_at, deleted_at)
        SELECT f.id, m.id, 0, f.name, f.size, f.mime, f.uploaded_at, f.deleted_at
        FROM files f JOIN messages m ON m.file_id = f.id;

    UPDATE sqlite_sequence
        SET seq = (SELECT seq FROM sqlite_sequence WHERE name = 'messages')
        WHERE name = 'messages_new';

    DROP TABLE messages;
    DROP TABLE files;
    ALTER TABLE messages_new RENAME TO messages;
    ALTER TABLE files_new RENAME TO files;

    CREATE INDEX messages_room_id ON messages (room, id);
    CREATE INDEX messages_sent_at ON messages (sent_at);
    CREATE INDEX files_message_id ON files (message_id, position);
    CREATE INDEX files_live_uploaded_at ON files (uploaded_at) WHERE deleted_at IS NULL;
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
    /// May be empty when there are files.
    pub text: String,
    pub files: Vec<FileInfo>,
}

/// A slice of a room's history, oldest first.
pub struct Page {
    pub messages: Vec<StoredMessage>,
    /// Whether there are older messages than these.
    pub more: bool,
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

        // Foreign keys are checked only after migrations, which may rebuild
        // tables that refer to each other (they are on by default in this
        // build of SQLite, and can only be switched outside a transaction).
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        let applied: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        for (i, migration) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
            let tx = conn.transaction()?;
            tx.execute_batch(migration)?;
            let broken: Option<String> = tx
                .query_row("PRAGMA foreign_key_check", [], |row| row.get(0))
                .optional()?;
            if let Some(table) = broken {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
                    Some(format!(
                        "migration {} left broken references in {table}",
                        i + 1
                    )),
                ));
            }
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
            tracing::info!("database: applied migration {}", i + 1);
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    /// Stores a message with its text and files (which may be empty, but
    /// not both).
    pub fn add_message(
        &self,
        room: &str,
        author: &str,
        text: &str,
        files: &[FileInfo],
        sent_at: u64,
    ) -> rusqlite::Result<StoredMessage> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO messages (room, sent_at, author_name, text) VALUES (?1, ?2, ?3, ?4)",
            params![room, sent_at as i64, author, text],
        )?;
        let id = tx.last_insert_rowid();
        for (position, file) in files.iter().enumerate() {
            tx.execute(
                "INSERT INTO files (id, message_id, position, name, size, mime, uploaded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    file.id,
                    id,
                    position as i64,
                    file.name,
                    file.size as i64,
                    file.mime,
                    sent_at as i64
                ],
            )?;
        }
        tx.commit()?;
        Ok(StoredMessage {
            id,
            sent_at,
            author: author.to_owned(),
            text: text.to_owned(),
            files: files.to_vec(),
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
        // One extra row tells whether there is more.
        let mut messages = conn
            .prepare_cached(
                "SELECT id, sent_at, author_name, text FROM messages
                 WHERE room = ?1 AND id < ?2
                 ORDER BY id DESC
                 LIMIT ?3",
            )?
            .query_map(
                params![room, before.unwrap_or(i64::MAX), limit as i64 + 1],
                |row| {
                    Ok(StoredMessage {
                        id: row.get(0)?,
                        sent_at: row.get::<_, i64>(1)? as u64,
                        author: row.get(2)?,
                        text: row.get(3)?,
                        files: Vec::new(),
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = messages.len() > limit;
        messages.truncate(limit);
        messages.reverse();

        // Their files, in one query over the range of their ids.
        if let (Some(first), Some(last)) = (messages.first(), messages.last()) {
            let index: HashMap<i64, usize> = messages
                .iter()
                .enumerate()
                .map(|(i, m)| (m.id, i))
                .collect();
            let mut stmt = conn.prepare_cached(
                "SELECT message_id, id, name, size, mime, deleted_at IS NOT NULL FROM files
                 WHERE message_id BETWEEN ?1 AND ?2
                 ORDER BY message_id, position",
            )?;
            let mut rows = stmt.query(params![first.id, last.id])?;
            while let Some(row) = rows.next()? {
                let Some(&i) = index.get(&row.get::<_, i64>(0)?) else {
                    continue; // a message of another room
                };
                messages[i].files.push(file_info(
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? as u64,
                    row.get(4)?,
                    row.get(5)?,
                ));
            }
        }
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
    /// `sent_before`, if given), together with their files.
    pub fn delete_oldest_messages(
        &self,
        limit: usize,
        sent_before: Option<u64>,
    ) -> rusqlite::Result<Deleted> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let rows: Vec<(i64, String)> = tx
            .prepare_cached(
                "SELECT id, room FROM messages WHERE sent_at < ?1 ORDER BY id LIMIT ?2",
            )?
            .query_map(
                params![sent_before.map_or(i64::MAX, |t| t as i64), limit as i64],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;

        let mut deleted = Deleted::default();
        for (id, room) in rows {
            let files: Vec<String> = tx
                .prepare_cached("SELECT id FROM files WHERE message_id = ?1")?
                .query_map(params![id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            tx.execute("DELETE FROM files WHERE message_id = ?1", params![id])?;
            tx.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            deleted.remove_from_disk.extend(files);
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
        let rows: Vec<(String, i64, String)> = tx
            .prepare_cached(
                "SELECT f.id, f.size, m.room
                 FROM files f JOIN messages m ON m.id = f.message_id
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
            deleted.files.push((room, id.clone()));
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
                    "SELECT m.room FROM files f JOIN messages m ON m.id = f.message_id
                     WHERE f.id = ?1",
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

    /// The text, or for a message with only files, the first file's name.
    fn label(m: &StoredMessage) -> String {
        if m.text.is_empty() {
            m.files.first().map_or(String::new(), |f| f.name.clone())
        } else {
            m.text.clone()
        }
    }

    fn labels(page: &Page) -> Vec<String> {
        page.messages.iter().map(label).collect()
    }

    fn test_file(n: u8, size: u64) -> FileInfo {
        let id = format!("{n:02x}").repeat(16);
        file_info(id, format!("f{n}.png"), size, "image/png".into(), false)
    }

    #[test]
    fn stores_and_lists_messages_per_room() {
        let db = Db::open_in_memory().unwrap();
        db.add_message("a", "alice", "one", &[], 1).unwrap();
        db.add_message("b", "bob", "other room", &[test_file(9, 1)], 2)
            .unwrap();
        let file = file_info(
            "f".repeat(32),
            "cat.png".into(),
            5000,
            "image/png".into(),
            false,
        );
        let shared = db.add_message("a", "bob", "", &[file.clone()], 3).unwrap();
        db.add_message(
            "a",
            "alice",
            "three",
            &[test_file(1, 10), test_file(2, 20)],
            4,
        )
        .unwrap();

        let all = db.messages_before("a", None, 50).unwrap();
        assert_eq!(labels(&all), ["one", "cat.png", "three"]);
        assert!(!all.more);
        assert_eq!(all.messages[1].id, shared.id);
        assert_eq!(all.messages[1].author, "bob");
        // Text with files, in their order; files of other rooms stay out.
        let names: Vec<&str> = all.messages[2]
            .files
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names, ["f1.png", "f2.png"]);
        assert!(all.messages[0].files.is_empty());

        let last_two = db.messages_before("a", None, 2).unwrap();
        assert_eq!(labels(&last_two), ["cat.png", "three"]);
        assert!(last_two.more);

        let older = db
            .messages_before("a", Some(last_two.messages[0].id), 2)
            .unwrap();
        assert_eq!(labels(&older), ["one"]);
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
        let first = db.add_message("a", "x", "1", &[], 1).unwrap();
        db.delete_oldest_messages(10, None).unwrap();
        let second = db.add_message("a", "x", "2", &[], 2).unwrap();
        assert!(second.id > first.id);
    }

    #[test]
    fn deleting_messages_takes_their_files_along() {
        let db = Db::open_in_memory().unwrap();
        db.add_message("a", "x", "old", &[], 10).unwrap();
        db.add_message(
            "b",
            "x",
            "with files",
            &[test_file(1, 100), test_file(2, 50)],
            20,
        )
        .unwrap();
        db.add_message("a", "x", "new", &[], 30).unwrap();

        let deleted = db.delete_oldest_messages(10, Some(25)).unwrap();
        assert_eq!(deleted.messages.len(), 2);
        assert_eq!(
            deleted.remove_from_disk,
            [test_file(1, 100).id, test_file(2, 50).id]
        );
        assert!(db.file(&test_file(1, 100).id).unwrap().is_none());
        assert_eq!(labels(&db.messages_before("a", None, 10).unwrap()), ["new"]);
        assert_eq!(db.live_upload_bytes().unwrap(), 0);
    }

    #[test]
    fn deleting_files_keeps_their_messages() {
        let db = Db::open_in_memory().unwrap();
        db.add_message("a", "x", "look", &[test_file(1, 100)], 10)
            .unwrap();
        db.add_message("a", "x", "", &[test_file(2, 200)], 20)
            .unwrap();
        assert_eq!(db.live_upload_bytes().unwrap(), 300);

        let (deleted, freed) = db.delete_oldest_files(1, None, u64::MAX, 99).unwrap();
        assert_eq!(freed, 100);
        assert_eq!(deleted.files, [("a".to_owned(), test_file(1, 100).id)]);
        assert_eq!(db.live_upload_bytes().unwrap(), 200);

        let history = db.messages_before("a", None, 10).unwrap();
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[0].text, "look");
        assert!(history.messages[0].files[0].deleted);
        assert!(db.file(&test_file(1, 100).id).unwrap().unwrap().deleted);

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
            db.add_message("a", "x", &text, &[], i).unwrap();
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
            .add_message("a", "x", "kept", &[], 1)
            .unwrap();
        let db = Db::open(&path).unwrap();
        assert_eq!(
            label(&db.messages_before("a", None, 10).unwrap().messages[0]),
            "kept"
        );
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_2_keeps_old_messages_files_and_ids() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute_batch(
            "INSERT INTO files (id, name, size, mime, uploaded_at, deleted_at) VALUES
                ('f1', 'cat.png', 10, 'image/png', 2, NULL),
                ('f2', 'old.zip', 20, 'application/zip', 3, 99);
             INSERT INTO messages (id, room, sent_at, author_name, kind, text, file_id) VALUES
                (1, 'a', 1, 'x', 'chat', 'hello', NULL),
                (2, 'a', 2, 'x', 'file', NULL, 'f1'),
                (3, 'a', 3, 'x', 'file', NULL, 'f2'),
                (4, 'a', 4, 'x', 'chat', 'deleted later', NULL);
             DELETE FROM messages WHERE id = 4;",
        )
        .unwrap();
        let db = Db::setup(conn).unwrap();
        let page = db.messages_before("a", None, 10).unwrap();
        assert_eq!(labels(&page), ["hello", "cat.png", "old.zip"]);
        assert!(page.messages[2].files[0].deleted);
        assert_eq!(page.messages[1].id, 2);
        // The counter survived: message 4 was deleted, the next one is 5.
        assert_eq!(db.add_message("a", "x", "next", &[], 5).unwrap().id, 5);
    }
}
