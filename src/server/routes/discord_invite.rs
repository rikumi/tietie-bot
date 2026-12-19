use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, MethodRouter};

use crate::server::ServerState;

pub const ROUTE: &str = "/discord-invite";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>) -> Response {
    let Some(client_id) = state
        .config
        .discord_bot
        .as_ref()
        .map(|c| c.client_id.as_str())
        .filter(|s| !s.is_empty())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let url = format!(
        "https://discordapp.com/oauth2/authorize?client_id={client_id}&permissions=8533303838112832&scope=bot"
    );
    Redirect::temporary(&url).into_response()
}
