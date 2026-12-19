use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Json;

use crate::server::routes::helpers::{matrix_error, require_federation};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/key/v2/server/{key_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(_key_id): Path<String>) -> Response {
    let fed = match require_federation(&state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    match fed.keys.build_server_keys_response() {
        Ok(doc) => Json(doc).into_response(),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}
