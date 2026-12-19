use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, MethodRouter};

use crate::server::routes::helpers::render_tgs_page;
use crate::server::ServerState;

pub const ROUTE: &str = "/tgsuniq/{id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    render_tgs_page(&state, &id, true).await
}
