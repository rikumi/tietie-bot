use axum::extract::State;
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, MethodRouter};

use crate::server::ServerState;

pub const ROUTE: &str = "/";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>) -> impl IntoResponse {
    let target = state
        .config
        .server
        .fallback_url
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("https://rkm.mx");
    Redirect::temporary(target)
}
