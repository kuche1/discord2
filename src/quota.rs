//! HTTP endpoints for earning quota (see `challenge.rs`): a puzzle to
//! solve, depositing its answer, and a pool's balance.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::{
    AppState,
    challenge::{BUSY, is_valid_pool_id},
    throttle::ClientIp,
};

/// `POST /api/quota/challenge`: a puzzle to solve for quota, or null if
/// quota isn't used.
pub async fn challenge(
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
) -> Response {
    let Some(challenges) = &state.challenges else {
        return Json(()).into_response();
    };
    match challenges.issue(ip) {
        Ok(challenge) => Json(challenge).into_response(),
        Err(reason) => (StatusCode::TOO_MANY_REQUESTS, reason).into_response(),
    }
}

#[derive(Deserialize)]
pub struct Deposit {
    pool: String,
    challenge: String,
    /// A string, as JavaScript numbers can't hold every u64.
    nonce: String,
    /// The cost of what the browser saves up for, when that is more than
    /// the maximum (see `challenge.rs`).
    #[serde(default)]
    saving_for: u64,
}

/// `POST /api/quota/deposit`: adds a solved puzzle's quota to a pool;
/// returns what the pool holds.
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
        .deposit(
            &deposit.pool,
            &deposit.challenge,
            nonce,
            deposit.saving_for,
            ip,
        )
        .await
    {
        Ok(balance) => Json(balance).into_response(),
        // Turned away unchecked: the browser sends it again shortly.
        Err(BUSY) => (StatusCode::SERVICE_UNAVAILABLE, BUSY).into_response(),
        Err(reason) => (StatusCode::FORBIDDEN, reason).into_response(),
    }
}

#[derive(Deserialize)]
pub struct PoolId {
    pool: String,
}

/// `POST /api/quota/balance`: a pool's quota (not in the address, so
/// the pool id stays out of logs).
pub async fn balance(State(state): State<Arc<AppState>>, Json(pool): Json<PoolId>) -> Response {
    let Some(challenges) = &state.challenges else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_valid_pool_id(&pool.pool) {
        return (StatusCode::BAD_REQUEST, "invalid pool").into_response();
    }
    Json(challenges.balance(&pool.pool)).into_response()
}
