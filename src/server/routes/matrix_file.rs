use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};

use crate::server::routes::helpers::build_binary_response;
use crate::server::ServerState;

pub const ROUTE: &str = "/mxc/{server}/{id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(
    State(state): State<ServerState>,
    Path((server, id)): Path<(String, String)>,
) -> Response {
    let Some(matrix) = &state.matrix else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match matrix.download_media(&server, &id).await {
        Ok((content_type, bytes)) => build_binary_response(&content_type, bytes, false, true),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}
