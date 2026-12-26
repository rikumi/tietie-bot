use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{put, MethodRouter};
use axum::Json;

use crate::server::routes::helpers::{matrix_error, verify_federation_json_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v2/invite/{room_id}/{event_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    put(handler)
}

async fn handler(
    State(state): State<ServerState>,
    Path((room_id, event_id)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (fed, origin, val) =
        match verify_federation_json_request(&state, &headers, &Method::PUT, &uri, &body).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    match fed
        .handle_inbound_invite(&origin, &room_id, &event_id, &val)
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(err) => matrix_error(StatusCode::FORBIDDEN, "M_FORBIDDEN", err.to_string()),
    }
}
