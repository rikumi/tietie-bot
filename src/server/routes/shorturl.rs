use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, MethodRouter};

use crate::server::ServerState;

pub const ROUTE: &str = "/s/{id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.db.get_original_url(&id).await {
        Ok(Some(url)) => Redirect::temporary(&url).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
