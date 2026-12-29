mod room;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};

const STATIC_DIR: &str = "static";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "discord2=debug,tower_http=info".into()),
        )
        .init();

    let addr: SocketAddr = std::env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8080".into())
        .parse()
        .expect("BIND must be a valid socket address, e.g. 0.0.0.0:8080");

    let app = Router::new()
        // Landing page: create or join a room.
        .route_service("/", ServeFile::new(format!("{STATIC_DIR}/index.html")))
        // Any room is reachable by URL; it is created the moment someone opens it.
        .route("/r/{room}", get(room_page))
        // A bare /r/ has no room name; send the user back to the landing page.
        .route("/r/", get(|| async { Redirect::to("/") }))
        // Live connection for chat and presence.
        .route("/api/rooms/{room}/ws", get(room::ws_handler))
        // CSS, JS and other assets.
        .nest_service("/static", ServeDir::new(STATIC_DIR))
        .layer(TraceLayer::new_for_http())
        .with_state(Arc::new(room::AppState::default()));

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    tracing::info!("listening on http://{addr}");
    axum::serve(listener, app).await.unwrap();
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
