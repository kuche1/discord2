//! HTTP endpoints for earning quota (see `challenge.rs`): a puzzle to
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
    pub quota: u64,
}

/// `POST /api/quota/challenge`: a puzzle to solve for quota, or null if
/// quota isn't used.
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

/// `POST /api/quota/deposit`: adds a solved puzzle's quota to a pool.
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
        Ok(quota) => Json(Balance { quota }).into_response(),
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
    Json(Balance {
        quota: challenges.quota(&pool.pool),
    })
    .into_response()
}
