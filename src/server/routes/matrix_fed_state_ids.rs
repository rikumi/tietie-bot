use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{get, MethodRouter};

use crate::server::routes::helpers::{federation_opt_json_result, verify_federation_request};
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
    federation_opt_json_result(fed.get_state_ids_response(&room_id).await, "Room not found")
}
