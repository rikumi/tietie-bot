use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use regex::Regex;

use crate::server::routes::helpers::{build_binary_response, sniff_mime};
use crate::server::ServerState;

pub const ROUTE: &str = "/xmedia/{file}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(file): Path<String>) -> Response {
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN_RE.get_or_init(|| Regex::new(r"^([a-f0-9]{32})(?:\.[\w-]+)?$").unwrap());
    let Some(cap) = re.captures(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let token = &cap[1];
    let path = state.xchat_cache_dir.join(token);
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = sniff_mime(&bytes);
    build_binary_response(mime, bytes, false, false)
}
