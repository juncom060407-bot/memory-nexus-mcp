//! HTTP layer: `POST /mcp`, `GET /health` and optional Bearer authentication.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::mcp::{self, Outcome};
use crate::storage::SharedStore;

/// Maximum accepted HTTP request body size for `POST /mcp` (1 MiB).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub store: SharedStore,
    token_digest: Option<[u8; 32]>,
}

impl AppState {
    pub fn new(store: SharedStore, token: Option<&str>) -> Self {
        let token_digest = token
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| Sha256::digest(t.as_bytes()).into());
        Self {
            store,
            token_digest,
        }
    }

    pub fn auth_enabled(&self) -> bool {
        self.token_digest.is_some()
    }

    /// Constant-time check of the `Authorization: Bearer <token>` header (RFC 9110).
    fn authorized(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token_digest else {
            return true;
        };
        let Some(value) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        let Some((scheme, presented)) = value.trim().split_once(char::is_whitespace) else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("bearer") {
            return false;
        }
        let presented = presented.trim();
        if presented.is_empty() {
            return false;
        }
        let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        bool::from(digest.ct_eq(expected))
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/mcp", post(mcp_endpoint))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Arc::new(state))
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    let (memories, tasks) = state.store.counts().await;
    Json(json!({
        "status": "ok",
        "service": mcp::SERVER_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "auth_enabled": state.auth_enabled(),
        "memories": memories,
        "tasks": tasks,
    }))
    .into_response()
}

async fn mcp_endpoint(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32001, "message": "unauthorized" }
            })),
        )
            .into_response();
    }
    match mcp::handle(&state.store, &body).await {
        Outcome::Response(value) => Json(value).into_response(),
        Outcome::Accepted => StatusCode::ACCEPTED.into_response(),
    }
}
