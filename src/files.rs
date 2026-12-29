//! File upload and download.
//!
//! Each upload is stored under a random id in the upload directory; its
//! details (name, size, type, upload time) are kept in the database. The
//! original file name is only kept as metadata, never used as a path.
//!
//! Uploaded files come from untrusted users and are served from our own
//! origin, so a malicious HTML or SVG file could run scripts as our site.
//! To prevent that, only a short list of media types is shown inline;
//! everything else is served as a download, and every file response carries
//! `nosniff` and a sandboxing Content-Security-Policy.

use std::{
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

use axum::{
    Extension, Json,
    body::Body,
    extract::{Multipart, Path, Query, Request, State, multipart::Field},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
    AppState,
    challenge::Purpose,
    is_valid_room_name,
    storage::{Reservation, StorageFull},
    throttle::ClientIp,
};

const MAX_FILE_NAME_CHARS: usize = 200;

/// Media types the browser may display inline, grouped by how the chat
/// renders them. Anything not listed is offered as a download.
const INLINE_TYPES: &[(&str, FileKind)] = &[
    ("image/png", FileKind::Image),
    ("image/jpeg", FileKind::Image),
    ("image/gif", FileKind::Image),
    ("image/webp", FileKind::Image),
    ("image/avif", FileKind::Image),
    ("video/mp4", FileKind::Video),
    ("video/webm", FileKind::Video),
    ("video/ogg", FileKind::Video),
    ("audio/mpeg", FileKind::Audio),
    ("audio/ogg", FileKind::Audio),
    ("audio/wav", FileKind::Audio),
    ("audio/webm", FileKind::Audio),
    ("audio/flac", FileKind::Audio),
    ("audio/mp4", FileKind::Audio),
];

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Image,
    Video,
    Audio,
    /// Shown as a download link.
    Other,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub kind: FileKind,
    pub url: String,
    /// Removed by the storage cleanup; the message that shared it stays.
    pub deleted: bool,
}

/// Builds a [`FileInfo`] from what is stored; `kind` and `url` are derived.
pub fn file_info(id: String, name: String, size: u64, mime: String, deleted: bool) -> FileInfo {
    FileInfo {
        url: format!("/files/{id}/{}", percent_encode(&name)),
        kind: kind_of(&mime),
        id,
        name,
        size,
        mime,
        deleted,
    }
}

/// `POST /api/rooms/{room}/files`: multipart upload with a `file` field.
/// The uploader proves who they are with the `X-Member-Token` header,
/// which they received when joining the room over the WebSocket.
pub async fn upload(
    State(state): State<Arc<AppState>>,
    Path(room): Path<String>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !is_valid_room_name(&room) {
        return (StatusCode::BAD_REQUEST, "invalid room name").into_response();
    }
    let token = headers
        .get("x-member-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(uploader) = state.rooms.member_by_token(&room, token) else {
        return (StatusCode::FORBIDDEN, "you are not connected to this room").into_response();
    };

    // The solved puzzle for this upload says how big the file may be.
    let mut allowed_bytes = state.max_upload_bytes;
    if let Some(challenges) = &state.challenges {
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let (Some(challenge), Some(nonce)) = (
            header("x-challenge"),
            header("x-nonce").and_then(|n| n.parse::<u64>().ok()),
        ) else {
            return (StatusCode::FORBIDDEN, "missing the answer to the challenge").into_response();
        };
        match challenges.check(challenge, nonce, ip).await {
            Ok(Purpose::Upload(bytes)) => allowed_bytes = allowed_bytes.min(bytes),
            Ok(_) => {
                return (StatusCode::FORBIDDEN, "wrong challenge").into_response();
            }
            Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
        }
    }

    // Reserve space before receiving anything, so uploads can never take
    // more than the storage limit, even several at once. The request size
    // is a little more than the file's (multipart headers).
    let max_bytes = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .unwrap_or(state.max_upload_bytes)
        .min(state.max_upload_bytes);
    let mut reservation = match state.storage.reserve_upload(max_bytes) {
        Ok(reservation) => reservation,
        Err(StorageFull) => {
            return (
                StatusCode::INSUFFICIENT_STORAGE,
                "the server's storage is full, try again shortly",
            )
                .into_response();
        }
    };

    let mut field = loop {
        match multipart.next_field().await {
            Ok(Some(field)) if field.name() == Some("file") => break field,
            Ok(Some(_)) => continue,
            Ok(None) => return (StatusCode::BAD_REQUEST, "missing 'file' field").into_response(),
            Err(e) => return (e.status(), e.body_text()).into_response(),
        }
    };

    let name = clean_file_name(field.file_name().unwrap_or(""));
    let id = uuid::Uuid::new_v4().simple().to_string();
    let data_path = state.upload_dir.join(&id);

    let size = match save_field(&mut field, &data_path, max_bytes.min(allowed_bytes)).await {
        Ok(size) if size > 0 => size,
        result => {
            let _ = tokio::fs::remove_file(&data_path).await;
            return match result {
                Ok(_) => (StatusCode::BAD_REQUEST, "the file is empty").into_response(),
                Err(response) => response,
            };
        }
    };

    let mime = mime_guess::from_path(&name)
        .first_or_octet_stream()
        .essence_str()
        .to_owned();
    let info = file_info(id, name, size, mime, false);
    reservation.shrink_to(size);

    // It waits for the uploader to send it with a message.
    let pending = PendingFile {
        info: info.clone(),
        path: data_path,
        _reservation: reservation,
        sent: false,
    };
    if let Err(reason) = state.rooms.add_pending(&room, token, pending) {
        return (StatusCode::CONFLICT, reason).into_response();
    }
    tracing::info!(room, member = uploader.id, %ip, file = info.id, size, name = %info.name, "uploaded");
    Json(info).into_response()
}

#[derive(Deserialize)]
pub struct ChallengeRequest {
    /// Size of the file to upload, in bytes.
    size: u64,
}

/// `POST /api/rooms/{room}/challenge`: the puzzle to solve before
/// uploading a file of `size` bytes, or null if none is needed.
pub async fn upload_challenge(
    State(state): State<Arc<AppState>>,
    Path(room): Path<String>,
    headers: HeaderMap,
    Json(request): Json<ChallengeRequest>,
) -> Response {
    let token = headers
        .get("x-member-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if state.rooms.member_by_token(&room, token).is_none() {
        return (StatusCode::FORBIDDEN, "you are not connected to this room").into_response();
    }
    if request.size > state.max_upload_bytes {
        return (StatusCode::PAYLOAD_TOO_LARGE, "file is too large").into_response();
    }
    let challenge = state
        .challenges
        .as_ref()
        .map(|c| c.issue(Purpose::Upload(request.size), request.size));
    Json(challenge).into_response()
}

/// `POST /api/rooms/{room}/files/{id}/challenge`: the puzzle to solve
/// before downloading a file, or null if none is needed. Only for members
/// of a room.
pub async fn download_challenge(
    State(state): State<Arc<AppState>>,
    Path((room, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let token = headers
        .get("x-member-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if state.rooms.member_by_token(&room, token).is_none() {
        return (StatusCode::FORBIDDEN, "you are not connected to this room").into_response();
    }
    let info = match find_file(&state, &id) {
        Ok(info) => info,
        Err(response) => return response,
    };
    let challenge = state.challenges.as_ref().map(|c| {
        let file = u128::from_str_radix(&info.id, 16).expect("file ids are hex");
        c.issue(Purpose::Download(file), info.size)
    });
    Json(challenge).into_response()
}

/// A live file's details, or the response saying why there is none.
fn find_file(state: &AppState, id: &str) -> Result<FileInfo, Response> {
    if !is_valid_file_id(id) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    match state.db.file(id) {
        Ok(Some(info)) if info.deleted => {
            Err((StatusCode::GONE, "this file was deleted").into_response())
        }
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err((StatusCode::NOT_FOUND, "no such file").into_response()),
        Err(e) => {
            tracing::error!(file = id, "failed to look up file: {e}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// The answer to a download challenge, in the file's address (so images
/// and videos can be shown with it): `?c=<challenge>&n=<nonce>`.
#[derive(Deserialize)]
pub struct DownloadProof {
    c: Option<String>,
    n: Option<u64>,
}

/// An uploaded file waiting to be sent with a message. It keeps its space
/// reserved, and is deleted from disk if it is never sent (e.g. its
/// uploader leaves first).
pub struct PendingFile {
    pub info: FileInfo,
    path: PathBuf,
    _reservation: Reservation,
    sent: bool,
}

impl PendingFile {
    /// The file is now part of a stored message: keep it on disk. Its
    /// space is counted by the database from now on.
    pub fn sent(mut self) {
        self.sent = true;
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if !self.sent {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Streams a multipart field to disk and returns its size.
async fn save_field(field: &mut Field<'_>, path: &FsPath, max_bytes: u64) -> Result<u64, Response> {
    let internal = |e: std::io::Error| {
        tracing::error!("failed to save upload: {e}");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    };
    let mut file = tokio::fs::File::create(path).await.map_err(internal)?;
    let mut size: u64 = 0;
    loop {
        let chunk = match field.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(e) => return Err((e.status(), e.body_text()).into_response()),
        };
        size += chunk.len() as u64;
        if size > max_bytes {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "file is too large").into_response());
        }
        file.write_all(&chunk).await.map_err(internal)?;
    }
    file.flush().await.map_err(internal)?;
    Ok(size)
}

/// `GET /files/{id}/{name}`: serves an uploaded file. The `name` part only
/// makes links readable; the stored name is what the browser is given.
pub async fn download(
    State(state): State<Arc<AppState>>,
    Path((id, _name)): Path<(String, String)>,
    Query(proof): Query<DownloadProof>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    request: Request,
) -> Response {
    let info = match find_file(&state, &id) {
        Ok(info) => info,
        Err(response) => return response,
    };
    if let Some(challenges) = &state.challenges {
        let (Some(challenge), Some(nonce)) = (&proof.c, proof.n) else {
            return (
                StatusCode::FORBIDDEN,
                "open this file from the chat (downloads need a solved challenge)",
            )
                .into_response();
        };
        let file = u128::from_str_radix(&info.id, 16).expect("file ids are hex");
        if let Err(reason) = challenges.check_download(challenge, nonce, file, ip).await {
            return (StatusCode::FORBIDDEN, reason).into_response();
        }
    }

    // ServeFile handles Range requests (seeking in videos) and caching headers.
    let Ok(response) = ServeFile::new(state.upload_dir.join(&id))
        .oneshot(request)
        .await;
    let mut response = response.map(Body::new);
    if !response.status().is_success() {
        return response;
    }

    let inline = info.kind != FileKind::Other;
    let headers = response.headers_mut();
    let content_type = if inline {
        info.mime.as_str()
    } else {
        "application/octet-stream"
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        content_disposition(inline, &info.name),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'; sandbox",
        ),
    );
    // Files never change once uploaded.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    response
}

fn kind_of(mime: &str) -> FileKind {
    INLINE_TYPES
        .iter()
        .find(|(m, _)| *m == mime)
        .map(|&(_, kind)| kind)
        .unwrap_or(FileKind::Other)
}

/// Ids are the 32 lowercase hex digits of a UUID.
fn is_valid_file_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Keeps only the last path component, drops control characters and limits
/// the length. Falls back to "file" if nothing usable is left.
fn clean_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_FILE_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "file".into()
    } else {
        cleaned.into()
    }
}

/// Percent-encodes everything except unreserved URL characters.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn content_disposition(inline: bool, name: &str) -> HeaderValue {
    let kind = if inline { "inline" } else { "attachment" };
    // Plain-ASCII fallback for old clients, plus the exact UTF-8 name.
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " .-_()[]".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let value = format!(
        "{kind}; filename=\"{ascii}\"; filename*=UTF-8''{}",
        percent_encode(name)
    );
    HeaderValue::from_str(&value).unwrap_or(HeaderValue::from_static("attachment"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(clean_file_name("photo.png"), "photo.png");
        assert_eq!(clean_file_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_file_name("C:\\Users\\me\\doc.txt"), "doc.txt");
        assert_eq!(clean_file_name("a\nb.txt"), "ab.txt");
        assert_eq!(clean_file_name(""), "file");
        assert_eq!(clean_file_name(".."), "file");
        assert_eq!(clean_file_name(&"x".repeat(300)).chars().count(), 200);
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of("image/png"), FileKind::Image);
        assert_eq!(kind_of("video/mp4"), FileKind::Video);
        assert_eq!(kind_of("image/svg+xml"), FileKind::Other); // can contain scripts
        assert_eq!(kind_of("text/html"), FileKind::Other);
    }

    #[test]
    fn ids() {
        assert!(is_valid_file_id("0123456789abcdef0123456789abcdef"));
        assert!(!is_valid_file_id("../../../../etc/passwd"));
        assert!(!is_valid_file_id("0123456789ABCDEF0123456789ABCDEF"));
    }

    #[test]
    fn encoding() {
        assert_eq!(percent_encode("a b/ц.png"), "a%20b%2F%D1%86.png");
    }
}
