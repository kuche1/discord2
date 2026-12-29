mod challenge;
mod config;
mod db;
mod files;
mod quota;
mod room;
mod spam;
mod storage;
mod stun;
mod throttle;
mod turn;

use std::{path::PathBuf, process::ExitCode, sync::Arc};

use axum::{
    Router,
    extract::DefaultBodyLimit,
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer, trace::TraceLayer};

const STATIC_DIR: &str = "static";

/// State shared by every request handler.
pub struct AppState {
    pub db: Arc<db::Db>,
    pub storage: Arc<storage::Storage>,
    pub rooms: room::Rooms,
    /// Where uploaded files are stored.
    pub upload_dir: PathBuf,
    /// Largest file a user may upload, in bytes.
    pub max_upload_bytes: u64,
    /// STUN servers for screen sharing, passed on to browsers.
    pub stun_servers: Vec<String>,
    /// Port of the built-in STUN server, if it runs.
    pub stun_port: Option<u16>,
    /// Proof of work for joining and uploading, if required.
    pub challenges: Option<Arc<challenge::Challenges>>,
    /// The built-in TURN server, if it runs.
    pub turn: Option<Arc<turn::Turn>>,
}

const USAGE: &str = "\
Usage: discord2 <server_data>

  <server_data>  Folder for the server's data: config.toml, uploads, ...
                 Created if it does not exist.";

/// Reads the single required `<server_data>` argument.
fn parse_args() -> Result<PathBuf, String> {
    let mut args = std::env::args_os().skip(1);
    let (Some(first), None) = (args.next(), args.next()) else {
        return Err(USAGE.into());
    };
    if first == "-h" || first == "--help" {
        return Err(USAGE.into());
    }
    Ok(PathBuf::from(first))
}

#[tokio::main]
async fn main() -> ExitCode {
    let data_dir = match parse_args() {
        Ok(dir) => dir,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        eprintln!("error: could not create {}: {e}", data_dir.display());
        return ExitCode::FAILURE;
    }

    // Logging is configured by the config file, so config errors go to stderr.
    let loaded = match config::load(&data_dir) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let config = loaded.config;

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&config.log.level))
        .init();

    if loaded.created {
        tracing::info!("created {}", loaded.path.display());
    }
    if loaded.defaults_written {
        tracing::info!("wrote {}", loaded.defaults_path.display());
    }
    for line in &loaded.effective {
        tracing::info!("setting {line}");
    }

    let upload_dir = data_dir.join("uploads");
    if let Err(e) = tokio::fs::create_dir_all(&upload_dir).await {
        tracing::error!("could not create {}: {e}", upload_dir.display());
        return ExitCode::FAILURE;
    }

    let addr = config.server.bind;
    let db_path = data_dir.join("data.db");
    let db = match db::Db::open(&db_path) {
        Ok(db) => Arc::new(db),
        Err(e) => {
            tracing::error!("could not open the database {}: {e}", db_path.display());
            return ExitCode::FAILURE;
        }
    };

    const MIB: u64 = 1024 * 1024;
    let limits = storage::Limits {
        chat_keep_days: config.chat.keep_days,
        chat_max_bytes: config.chat.max_total_size_mb * MIB,
        uploads_keep_days: config.uploads.keep_days,
        uploads_max_bytes: config.uploads.max_total_size_mb * MIB,
        cleanup_start_percent: config.storage.cleanup_start_percent,
        cleanup_target_percent: config.storage.cleanup_target_percent,
    };
    let storage = Arc::new(storage::Storage::new(
        db.clone(),
        upload_dir.clone(),
        limits,
    ));
    if let Err(e) = storage.check_upload_dir() {
        tracing::error!("could not check {}: {e}", upload_dir.display());
        return ExitCode::FAILURE;
    }

    let network = &config.network;
    let rate = |kib_s: u64| (kib_s > 0).then_some(kib_s * 1024);
    let throttle = Arc::new(throttle::Throttle::new(
        throttle::Rates {
            upload: rate(network.server_upload_kib_s),
            download: rate(network.server_download_kib_s),
        },
        throttle::Rates {
            upload: rate(network.client_upload_kib_s),
            download: rate(network.client_download_kib_s),
        },
        config.server.trusted_proxies.clone(),
        // Checked when the config was loaded.
        axum::http::HeaderName::try_from(&config.server.client_ip_header)
            .expect("valid header name"),
    ));

    let challenges = config.challenge.enabled.then(|| {
        Arc::new(challenge::Challenges::new(challenge::Settings {
            memory_kib: config.challenge.memory_kib,
            max_quota: config.challenge.max_quota,
            decay_percent_per_hour: config.challenge.quota_decay_percent_per_hour,
            max_file_bytes: config.uploads.max_file_size_mb * MIB,
            costs: challenge::Costs {
                join: config.challenge.join_cost,
                message: config.challenge.message_cost,
                upload: config.challenge.upload_cost,
                upload_per_mb: config.challenge.upload_cost_per_mb,
                download: config.challenge.download_cost,
                download_per_mb: config.challenge.download_cost_per_mb,
                relay: config.challenge.relay_cost,
                relay_per_mb: config.challenge.relay_cost_per_mb,
            },
        }))
    });

    // STUN, and TURN on the same port.
    let mut turn = None;
    if config.stun.enabled {
        let stun_addr = config.stun.bind;
        let socket = match tokio::net::UdpSocket::bind(stun_addr).await {
            Ok(socket) => Arc::new(socket),
            Err(e) => {
                tracing::error!("could not start the STUN server on udp://{stun_addr}: {e}");
                return ExitCode::FAILURE;
            }
        };
        if config.turn.enabled {
            let settings = turn::Settings {
                public_ip: config.turn.public_ip,
                port_min: config.turn.relay_port_min,
                port_max: config.turn.relay_port_max,
                max_allocations_per_client: config.turn.max_allocations_per_client,
            };
            let server = Arc::new(turn::Turn::new(
                socket.clone(),
                throttle.clone(),
                challenges.clone(),
                settings,
            ));
            tokio::spawn(turn::run_cleanup(server.clone()));
            turn = Some(server);
            tracing::info!(
                "STUN and TURN server on udp://{stun_addr}, relays on UDP ports {}-{}",
                config.turn.relay_port_min,
                config.turn.relay_port_max
            );
        } else {
            tracing::info!("STUN server on udp://{stun_addr}");
        }
        tokio::spawn(stun::run(socket, throttle.clone(), turn.clone()));
    }

    let state = Arc::new(AppState {
        rooms: room::Rooms::new(
            storage.clone(),
            config.chat.max_message_chars,
            spam::RateLimiter::new(
                config.chat.rate_limit_messages,
                config.chat.rate_limit_seconds,
            ),
            challenges.clone(),
        ),
        storage,
        db,
        upload_dir,
        max_upload_bytes: config.uploads.max_file_size_mb * MIB,
        stun_servers: config.webrtc.stun_servers.clone(),
        stun_port: config.stun.enabled.then_some(config.stun.bind.port()),
        challenges: challenges.clone(),
        turn,
    });
    // Deletes old messages and files, now and then every minute.
    tokio::spawn(storage::run_cleanup(state.clone()));

    // The multipart body is a little larger than the file itself.
    let upload_body_limit = (state.max_upload_bytes + 64 * 1024) as usize;

    let default_room_url = format!("/r/{}", config.rooms.default);
    let app = Router::new()
        // The site itself opens the default room.
        .route(
            "/",
            get(move || async move { Redirect::to(&default_room_url) }),
        )
        // Any room is reachable by URL; it is created the moment someone opens it.
        .route("/r/{room}", get(room_page))
        // A bare /r/ has no room name; send the user back to the landing page.
        .route("/r/", get(|| async { Redirect::to("/") }))
        // Live connection for chat and presence.
        .route("/api/rooms/{room}/ws", get(room::ws_handler))
        // File upload (by a connected member) and download (by anyone with the link).
        .route(
            "/api/rooms/{room}/files",
            post(files::upload).layer(DefaultBodyLimit::max(upload_body_limit)),
        )
        // Paying for a download: gives a link that works for an hour.
        .route("/api/rooms/{room}/files/{id}/unlock", post(files::unlock))
        // Earning quota by solving puzzles (see challenge.rs).
        .route("/api/quota/challenge", post(quota::challenge))
        .route("/api/quota/deposit", post(quota::deposit))
        .route("/api/quota/balance", post(quota::balance))
        .route("/files/{id}/{name}", get(files::download))
        // CSS, JS and other assets.
        // Browsers check for a newer version on every load (a quick "not
        // modified" when there is none), so an update never leaves them
        // running old scripts against a new server.
        .nest_service(
            "/static",
            tower::ServiceBuilder::new()
                .layer(SetResponseHeaderLayer::overriding(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache"),
                ))
                .service(ServeDir::new(STATIC_DIR)),
        )
        .layer(axum::middleware::from_fn(throttle::identify_client))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!("could not listen on {addr}: {e}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!("listening on http://{addr}");

    let listener = throttle::ThrottledListener::new(listener, throttle);
    let app = app.into_make_service_with_connect_info::<throttle::ConnInfo>();
    if let Err(e) = axum::serve(listener, app).await {
        tracing::error!("server error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Serves the room page for a valid room name. The page reads the room
/// name from its own URL, so the HTML is the same for every room.
async fn room_page(Path(room): Path<String>) -> Response {
    if !is_valid_room_name(&room) {
        return (
            StatusCode::BAD_REQUEST,
            "Room names may only contain letters, digits, '-' and '_' (1-64 characters).",
        )
            .into_response();
    }
    match tokio::fs::read_to_string(format!("{STATIC_DIR}/room.html")).await {
        Ok(html) => axum::response::Html(html).into_response(),
        Err(e) => {
            tracing::error!("failed to read room.html: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub fn is_valid_room_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_names() {
        assert!(is_valid_room_name("general"));
        assert!(is_valid_room_name("my-room_42"));
        assert!(!is_valid_room_name(""));
        assert!(!is_valid_room_name("has space"));
        assert!(!is_valid_room_name("../etc"));
        assert!(!is_valid_room_name(&"a".repeat(65)));
    }
}
