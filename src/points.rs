//! HTTP endpoints for earning points (see `challenge.rs`): a puzzle to
//! solve, depositing its answer, and a pool's balance.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::{AppState, challenge::is_valid_pool_id, throttle::ClientIp};

#[derive(Serialize)]
pub struct Balance {
    pub points: u64,
}

/// `POST /api/points/challenge`: a puzzle to solve for points, or null if
/// points aren't used.
pub async fn challenge(State(state): State<Arc<AppState>>) -> Response {
    Json(state.challenges.as_ref().map(|c| c.issue())).into_response()
}

#[derive(Deserialize)]
pub struct Deposit {
    pool: String,
    challenge: String,
    /// A string, as JavaScript numbers can't hold every u64.
    nonce: String,
}

/// `POST /api/points/deposit`: adds a solved puzzle's points to a pool.
pub async fn deposit(
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Json(deposit): Json<Deposit>,
) -> Response {
    let Some(challenges) = &state.challenges else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(nonce) = deposit.nonce.parse::<u64>() else {
        return (StatusCode::BAD_REQUEST, "invalid nonce").into_response();
    };
    match challenges
        .deposit(&deposit.pool, &deposit.challenge, nonce, ip)
        .await
    {
        Ok(points) => Json(Balance { points }).into_response(),
        Err(reason) => (StatusCode::FORBIDDEN, reason).into_response(),
    }
}

#[derive(Deserialize)]
pub struct PoolId {
    pool: String,
}

/// `POST /api/points/balance`: a pool's points (not in the address, so
/// the pool id stays out of logs).
pub async fn balance(State(state): State<Arc<AppState>>, Json(pool): Json<PoolId>) -> Response {
    let Some(challenges) = &state.challenges else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_valid_pool_id(&pool.pool) {
        return (StatusCode::BAD_REQUEST, "invalid pool").into_response();
    }
    Json(Balance {
        points: challenges.points(&pool.pool),
    })
    .into_response()
}
