//! HTTP layer: `POST /mcp`, `GET /health` and optional Bearer authentication.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{header, uri::Authority, HeaderMap, StatusCode};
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
    allowed_origins: Vec<String>,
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
            allowed_origins: Vec::new(),
        }
    }

    pub fn with_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.allowed_origins = origins;
        self
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        let Some(address) = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
        else {
            return false;
        };
        let Ok(authority) = address.parse::<Authority>() else {
            return false;
        };
        let host = authority.host();
        if address.contains('@') || (address != host && authority.port_u16().is_none()) {
            return false;
        }
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
            || self.allowed_origins.iter().any(|allowed| allowed == origin)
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

// These headers are single-valued. Reject duplicates and non-ASCII values.
fn valid_header(
    headers: &HeaderMap,
    name: &str,
    required: bool,
    check: impl FnOnce(&str) -> bool,
) -> bool {
    let mut values = headers.get_all(name).iter();
    match values.next() {
        None => !required,
        Some(value) => values.next().is_none() && value.to_str().is_ok_and(check),
    }
}

async fn mcp_endpoint(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let headers = request.headers();
    if !state.authorized(headers) {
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
    if !valid_header(headers, "origin", false, |s| state.origin_allowed(s)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_header(headers, "mcp-protocol-version", false, |s| {
        s == mcp::PROTOCOL_VERSION
    }) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if !valid_header(headers, "content-type", true, |s| {
        s.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("application/json")
    }) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let body = match Bytes::from_request(request, &state).await {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    match mcp::handle(&state.store, &body).await {
        Outcome::Response(value) => Json(value).into_response(),
        Outcome::Accepted => StatusCode::ACCEPTED.into_response(),
    }
}
