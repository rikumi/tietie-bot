use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, MethodRouter};

use crate::server::routes::helpers::{federation_json_result, require_federation};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/key/v2/server";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>) -> Response {
    let fed = match require_federation(&state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    federation_json_result(fed.keys.build_server_keys_response())
}
