use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Json;
use serde_json::json;

use crate::server::routes::helpers::require_federation;
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/version";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>) -> Response {
    if let Err(resp) = require_federation(&state) {
        return resp;
    }
    Json(json!({
        "server": {
            "name": "tietie-bot-matrix-federation",
            "version": env!("CARGO_PKG_VERSION"),
        }
    }))
    .into_response()
}
