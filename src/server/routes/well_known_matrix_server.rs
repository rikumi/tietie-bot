use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Json;

use crate::server::routes::helpers::require_federation;
use crate::server::ServerState;

pub const ROUTE: &str = "/.well-known/matrix/server";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>) -> Response {
    let fed = match require_federation(&state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    Json(fed.well_known_server_json()).into_response()
}
