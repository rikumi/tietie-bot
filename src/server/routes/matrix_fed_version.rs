use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, MethodRouter};
use ruma_federation_api::discovery::get_server_version::v1::{
    Response as VersionResponse, Server as ServerInfo,
};

use crate::server::routes::helpers::{require_federation, ruma_response};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/version";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>) -> Response {
    if let Err(resp) = require_federation(&state) {
        return resp;
    }
    let mut server = ServerInfo::new();
    server.name = Some("tietie-bot-matrix-federation".to_string());
    server.version = Some(env!("CARGO_PKG_VERSION").to_string());
    let mut resp = VersionResponse::new();
    resp.server = Some(server);
    ruma_response(resp)
}
