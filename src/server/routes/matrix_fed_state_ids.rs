use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Json;

use crate::server::routes::helpers::{matrix_error, verify_federation_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/state_ids/{room_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(
    State(state): State<ServerState>,
    Path(room_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let (fed, _origin) =
        match verify_federation_request(&state, &headers, &Method::GET, &uri, None).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    match fed.get_state_ids_response(&room_id).await {
        Ok(Some(res)) => Json(res).into_response(),
        Ok(None) => matrix_error(StatusCode::NOT_FOUND, "M_NOT_FOUND", "Room not found"),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}
