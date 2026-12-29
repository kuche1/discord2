//! Storage limits and cleanup.
//!
//! Two kinds of data are limited, each by age and by total size:
//! - chat: the database (`data.db`), which holds all messages and the
//!   details of every upload;
//! - uploads: the contents of uploaded files.
//!
//! Size limits work in two steps:
//! - When usage reaches `cleanup_start_percent` of a limit, a background
//!   cleanup deletes the oldest items until usage is back down to
//!   `cleanup_target_percent`. Normally this keeps usage well below the
//!   limit.
//! - The limit itself is never exceeded. An upload reserves its size before
//!   it starts, and is refused if that doesn't fit (the cleanup then runs
//!   right away). A chat message makes room for itself by deleting the
//!   oldest messages, since refusing chat would make the app unusable.
//!
//! Deleting a message also deletes the file it shared. Deleting only a file
//! (when uploads run out of space or get too old) keeps its message, which
//! then shows that the file was deleted.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::Notify;

use crate::{
    AppState,
    db::{Db, Deleted, StoredMessage},
    files::FileInfo,
    room::now_millis,
};

/// How often the cleanup runs when nothing wakes it earlier.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
/// Rows deleted per database transaction while cleaning up.
const BATCH: usize = 200;
/// Space set aside for SQLite's side files (the write-ahead log, kept
/// around 1 MiB by `db.rs`, and its small index file).
pub const WAL_ALLOWANCE: u64 = 4 * 1024 * 1024;
/// Room a new message may need: its text plus a few new pages (4 KiB each)
/// in the messages table and its indexes.
const NEW_ROW_ALLOWANCE: u64 = 32 * 1024;
const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;

/// The limits from the config, in bytes and days. A `keep_days` of 0 means
/// no age limit.
#[derive(Clone, Debug)]
pub struct Limits {
    pub chat_keep_days: u64,
    pub chat_max_bytes: u64,
    pub uploads_keep_days: u64,
    pub uploads_max_bytes: u64,
    pub cleanup_start_percent: u64,
    pub cleanup_target_percent: u64,
}

impl Limits {
    fn start(&self, max: u64) -> u64 {
        max / 100 * self.cleanup_start_percent
    }

    fn target(&self, max: u64) -> u64 {
        max / 100 * self.cleanup_target_percent
    }
}

/// An upload was refused because it doesn't fit in the upload limit.
#[derive(Debug)]
pub struct StorageFull;

#[derive(Debug)]
pub enum StoreError {
    /// Even with every older message deleted the new one would not fit
    /// (only possible with a tiny chat limit).
    Full,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Db(e)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            StoreError::Full => write!(f, "chat storage is full"),
            StoreError::Db(e) => write!(f, "{e}"),
        }
    }
}

pub struct Storage {
    pub db: Arc<Db>,
    upload_dir: PathBuf,
    limits: Limits,
    /// Held while the database grows or is cleaned up, so a size check and
    /// the write that follows it can't be interleaved with another.
    chat: Mutex<()>,
    /// Held while upload space is reserved or freed.
    uploads: Mutex<UploadSpace>,
    /// Wakes the cleanup early.
    wake: Notify,
}

#[derive(Default)]
struct UploadSpace {
    /// Space promised to uploads in progress.
    reserved: u64,
    /// The largest upload refused since the last cleanup: the cleanup frees
    /// at least this much.
    needed: u64,
}

/// Space reserved for one upload; given back when dropped. By then the
/// upload is either recorded in the database (and counted there) or gone.
/// Kept while an uploaded file waits to be sent with a message.
pub struct Reservation {
    storage: Arc<Storage>,
    bytes: u64,
}

impl Reservation {
    /// Gives back what the upload turned out not to need.
    pub fn shrink_to(&mut self, bytes: u64) {
        if bytes < self.bytes {
            self.storage.uploads.lock().unwrap().reserved -= self.bytes - bytes;
            self.bytes = bytes;
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.storage.uploads.lock().unwrap().reserved -= self.bytes;
    }
}

// Lock order, to avoid deadlocks: rooms -> chat -> uploads -> database.
impl Storage {
    pub fn new(db: Arc<Db>, upload_dir: PathBuf, limits: Limits) -> Storage {
        Storage {
            db,
            upload_dir,
            limits,
            chat: Mutex::new(()),
            uploads: Mutex::default(),
            wake: Notify::new(),
        }
    }

    /// Bytes the database counts as using: its pages plus room for its
    /// side files.
    fn chat_usage(&self) -> rusqlite::Result<u64> {
        Ok(self.db.size()? + WAL_ALLOWANCE)
    }

    // ------------------------------------------------------------ writes

    /// Stores a message with its text and uploaded files, first deleting
    /// the oldest messages if the database would otherwise grow past its
    /// limit.
    pub fn add_message(
        &self,
        room: &str,
        author: &str,
        text: &str,
        files: &[FileInfo],
    ) -> Result<(StoredMessage, Deleted), StoreError> {
        let _chat = self.chat.lock().unwrap();
        let file_rows: u64 = files.iter().map(|f| f.name.len() as u64 + 128).sum();
        let deleted = self.make_room(text.len() as u64 + author.len() as u64 + file_rows)?;
        let message = self
            .db
            .add_message(room, author, text, files, now_millis())?;
        self.wake_if_over_start()?;
        Ok((message, deleted))
    }

    /// Deletes the oldest messages until a new row of about `bytes` fits
    /// in the chat limit. Call with the chat lock held.
    fn make_room(&self, bytes: u64) -> Result<Deleted, StoreError> {
        let need = bytes + NEW_ROW_ALLOWANCE;
        let mut deleted = Deleted::default();
        while self.chat_usage()? + need > self.limits.chat_max_bytes {
            let batch = self.delete_messages(BATCH, None)?;
            if batch.is_empty() {
                return Err(StoreError::Full);
            }
            deleted.extend(batch);
            self.db.reclaim_space()?;
        }
        if !deleted.is_empty() {
            tracing::warn!(
                messages = deleted.messages.len(),
                "chat storage limit reached, deleted the oldest messages to make room"
            );
        }
        Ok(deleted)
    }

    fn wake_if_over_start(&self) -> rusqlite::Result<()> {
        if self.chat_usage()? >= self.limits.start(self.limits.chat_max_bytes) {
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Reserves space for an upload of up to `bytes`, or refuses it if that
    /// would go over the upload limit; the cleanup then frees space at once.
    pub fn reserve_upload(self: &Arc<Self>, bytes: u64) -> Result<Reservation, StorageFull> {
        let mut space = self.uploads.lock().unwrap();
        let live = self.db.live_upload_bytes().map_err(|e| {
            tracing::error!("failed to measure uploads: {e}");
            StorageFull
        })?;
        let max = self.limits.uploads_max_bytes;
        if live + space.reserved + bytes > max {
            space.needed = space.needed.max(bytes);
            self.wake.notify_one();
            tracing::warn!(bytes, "upload refused: upload storage limit reached");
            return Err(StorageFull);
        }
        space.reserved += bytes;
        if live + space.reserved >= self.limits.start(max) {
            self.wake.notify_one();
        }
        Ok(Reservation {
            storage: self.clone(),
            bytes,
        })
    }

    // ----------------------------------------------------------- deleting

    /// Deletes the oldest messages (and the files they shared, from disk
    /// too). The uploads lock is held until the files are gone from disk,
    /// so their space can't be promised to a new upload before then.
    fn delete_messages(&self, limit: usize, sent_before: Option<u64>) -> rusqlite::Result<Deleted> {
        let _uploads = self.uploads.lock().unwrap();
        let deleted = self.db.delete_oldest_messages(limit, sent_before)?;
        self.remove_from_disk(&deleted.remove_from_disk);
        Ok(deleted)
    }

    /// Deletes the oldest files, keeping their messages, until `enough`
    /// bytes are freed. Returns what was deleted and the bytes freed.
    fn delete_files(
        &self,
        limit: usize,
        uploaded_before: Option<u64>,
        enough: u64,
    ) -> rusqlite::Result<(Deleted, u64)> {
        let _uploads = self.uploads.lock().unwrap();
        let (deleted, freed) =
            self.db
                .delete_oldest_files(limit, uploaded_before, enough, now_millis())?;
        self.remove_from_disk(&deleted.remove_from_disk);
        Ok((deleted, freed))
    }

    fn remove_from_disk(&self, ids: &[String]) {
        for id in ids {
            match std::fs::remove_file(self.upload_dir.join(id)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::error!(file = id, "could not delete uploaded file: {e}"),
            }
        }
    }

    /// One cleanup pass: deletes what is too old, then what is over the
    /// size limits.
    pub fn cleanup(&self) -> rusqlite::Result<Deleted> {
        let now = now_millis();
        let limits = &self.limits;
        let mut deleted = Deleted::default();

        // Chat.
        {
            let _chat = self.chat.lock().unwrap();
            if limits.chat_keep_days > 0 {
                let cutoff = now.saturating_sub(limits.chat_keep_days * DAY_MILLIS);
                loop {
                    let batch = self.delete_messages(BATCH, Some(cutoff))?;
                    if batch.is_empty() {
                        break;
                    }
                    deleted.extend(batch);
                }
            }
            let max = limits.chat_max_bytes;
            if !deleted.is_empty() || self.chat_usage()? >= limits.start(max) {
                self.db.reclaim_space()?;
            }
            if self.chat_usage()? >= limits.start(max) {
                while self.chat_usage()? > limits.target(max) {
                    let batch = self.delete_messages(BATCH, None)?;
                    if batch.is_empty() {
                        break;
                    }
                    deleted.extend(batch);
                    self.db.reclaim_space()?;
                }
            }
        }

        // Uploads.
        if limits.uploads_keep_days > 0 {
            let cutoff = now.saturating_sub(limits.uploads_keep_days * DAY_MILLIS);
            loop {
                let (batch, _) = self.delete_files(BATCH, Some(cutoff), u64::MAX)?;
                if batch.is_empty() {
                    break;
                }
                deleted.extend(batch);
            }
        }
        let max = limits.uploads_max_bytes;
        let (reserved, needed) = {
            let mut space = self.uploads.lock().unwrap();
            (space.reserved, std::mem::take(&mut space.needed))
        };
        let mut used = self.db.live_upload_bytes()? + reserved;
        if used >= limits.start(max) || needed > 0 {
            // Down to the target, and far enough that the refused upload fits.
            let goal = limits.target(max).min(max.saturating_sub(needed));
            while used > goal {
                let (batch, freed) = self.delete_files(BATCH, None, used - goal)?;
                if batch.is_empty() {
                    break;
                }
                deleted.extend(batch);
                used = used.saturating_sub(freed);
            }
        }

        Ok(deleted)
    }

    /// Checks the upload folder against the database before the server
    /// starts: files the database doesn't list as live are deleted (e.g.
    /// left over from a crash during an upload or a cleanup), and live
    /// files that are missing from disk are marked deleted.
    pub fn check_upload_dir(&self) -> std::io::Result<()> {
        let db_err = |e: rusqlite::Error| std::io::Error::other(e);
        let files = self.db.all_files().map_err(db_err)?;
        let live: HashSet<&str> = files
            .iter()
            .filter(|(_, live)| *live)
            .map(|(id, _)| id.as_str())
            .collect();

        let mut on_disk = HashSet::new();
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.upload_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if live.contains(name.as_str()) {
                on_disk.insert(name);
            } else {
                std::fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        let missing: Vec<String> = live
            .iter()
            .filter(|id| !on_disk.contains(**id))
            .map(|id| id.to_string())
            .collect();
        if !missing.is_empty() {
            self.db
                .mark_files_deleted(&missing, now_millis())
                .map_err(db_err)?;
        }
        if removed > 0 || !missing.is_empty() {
            tracing::warn!(
                removed_unknown = removed,
                marked_missing = missing.len(),
                "upload folder did not match the database, fixed"
            );
        }
        Ok(())
    }
}

/// Runs the cleanup every minute, or right away when woken, and tells open
/// rooms what was deleted.
pub async fn run_cleanup(state: Arc<AppState>) {
    loop {
        let task_state = state.clone();
        match tokio::task::spawn_blocking(move || task_state.storage.cleanup()).await {
            Ok(Ok(deleted)) if !deleted.is_empty() => {
                tracing::info!(
                    messages = deleted.messages.len(),
                    files = deleted.remove_from_disk.len(),
                    "storage cleanup deleted old data"
                );
                state.rooms.announce_deleted(&deleted);
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::error!("storage cleanup failed: {e}"),
            Err(e) => tracing::error!("storage cleanup crashed: {e}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(CLEANUP_INTERVAL) => {}
            _ = state.storage.wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::file_info;

    const MIB: u64 = 1024 * 1024;

    fn setup(name: &str, limits: Limits) -> (Arc<Storage>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("discord2-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("uploads")).unwrap();
        let db = Arc::new(Db::open(&dir.join("data.db")).unwrap());
        (Arc::new(Storage::new(db, dir.join("uploads"), limits)), dir)
    }

    fn limits() -> Limits {
        Limits {
            chat_keep_days: 0,
            chat_max_bytes: 1024 * MIB,
            uploads_keep_days: 0,
            uploads_max_bytes: 1000,
            cleanup_start_percent: 80,
            cleanup_target_percent: 50,
        }
    }

    /// Stores a fake upload of `size` bytes: on disk and in the database.
    fn upload(storage: &Storage, dir: &PathBuf, n: u8, size: u64) -> FileInfo {
        let id = format!("{n:02x}").repeat(16);
        std::fs::write(dir.join("uploads").join(&id), vec![0u8; size as usize]).unwrap();
        let info = file_info(id, format!("f{n}"), size, "image/png".into(), false);
        storage
            .add_message("room", "x", "", &[info.clone()])
            .unwrap();
        info
    }

    #[test]
    fn uploads_never_exceed_the_limit() {
        let (storage, dir) = setup("uploads", limits());
        upload(&storage, &dir, 1, 300);
        upload(&storage, &dir, 2, 300);

        // 600 used: a 300 byte reservation fits, another 300 doesn't.
        let mut first = storage.reserve_upload(300).unwrap();
        assert!(storage.reserve_upload(300).is_err());
        // The upload turned out smaller: the rest is given back.
        first.shrink_to(100);
        assert!(storage.reserve_upload(200).is_ok());
        drop(first);
        assert!(storage.reserve_upload(300).is_ok());

        // 500 doesn't fit; the cleanup frees enough for it (and down to
        // the 50% target), deleting the oldest file first.
        assert!(storage.reserve_upload(500).is_err());
        let deleted = storage.cleanup().unwrap();
        assert_eq!(deleted.remove_from_disk, [format!("{:02x}", 1).repeat(16)]);
        assert_eq!(deleted.files.len(), 1, "the message stays");
        assert!(
            !dir.join("uploads")
                .join(&deleted.remove_from_disk[0])
                .exists()
        );
        assert!(storage.reserve_upload(500).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cleanup_starts_at_the_start_percent_and_stops_at_the_target() {
        let (storage, dir) = setup("percent", limits());
        for n in 0..7 {
            upload(&storage, &dir, n, 100);
        }
        // 700 of 1000: below 80%, nothing happens.
        assert!(storage.cleanup().unwrap().is_empty());
        upload(&storage, &dir, 7, 100);
        // 800: deletes the oldest down to 500.
        let deleted = storage.cleanup().unwrap();
        assert_eq!(deleted.remove_from_disk.len(), 3);
        assert_eq!(storage.db.live_upload_bytes().unwrap(), 500);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn chat_makes_room_instead_of_growing_past_the_limit() {
        let mut limits = limits();
        limits.chat_max_bytes = 8 * MIB;
        let (storage, dir) = setup("chat", limits.clone());
        let text = "x".repeat(2000);
        let mut deleted_any = false;
        for _ in 0..5000 {
            let (_, deleted) = storage.add_message("room", "x", &text, &[]).unwrap();
            deleted_any |= !deleted.is_empty();
            let usage = storage.chat_usage().unwrap();
            assert!(usage <= limits.chat_max_bytes, "{usage}");
            let wal = std::fs::metadata(dir.join("data.db-wal")).map_or(0, |m| m.len());
            let file = std::fs::metadata(dir.join("data.db")).unwrap().len();
            assert!(
                file + wal <= limits.chat_max_bytes,
                "on disk: {file} + {wal}"
            );
        }
        assert!(deleted_any, "5000 messages of 2 KB don't fit in 8 MiB");
        // The newest messages are kept.
        let page = storage.db.messages_before("room", None, 10).unwrap();
        assert!(page.more);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_messages_and_files_expire() {
        let mut limits = limits();
        limits.chat_keep_days = 2;
        limits.uploads_keep_days = 1;
        let (storage, dir) = setup("expire", limits);
        let now = now_millis();
        let day = DAY_MILLIS;
        storage
            .db
            .add_message("room", "x", "3 days old", &[], now - 3 * day)
            .unwrap();
        let file = file_info("ab".repeat(16), "f".into(), 10, "image/png".into(), false);
        storage
            .db
            .add_message("room", "x", "", &[file], now - day - 1000)
            .unwrap();
        storage
            .db
            .add_message("room", "x", "new", &[], now)
            .unwrap();

        let deleted = storage.cleanup().unwrap();
        assert_eq!(deleted.messages.len(), 1, "only the 3 day old message");
        assert_eq!(
            deleted.files.len(),
            1,
            "the 1 day old file, its message stays"
        );
        assert_eq!(
            storage
                .db
                .messages_before("room", None, 10)
                .unwrap()
                .messages
                .len(),
            2
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn upload_folder_is_checked_against_the_database() {
        let (storage, dir) = setup("check", limits());
        let kept = upload(&storage, &dir, 1, 10);
        let lost = upload(&storage, &dir, 2, 10);
        std::fs::remove_file(dir.join("uploads").join(&lost.id)).unwrap();
        std::fs::write(dir.join("uploads").join("leftover"), b"x").unwrap();

        storage.check_upload_dir().unwrap();
        assert!(dir.join("uploads").join(&kept.id).exists());
        assert!(!dir.join("uploads").join("leftover").exists());
        assert!(storage.db.file(&lost.id).unwrap().unwrap().deleted);
        assert!(!storage.db.file(&kept.id).unwrap().unwrap().deleted);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
