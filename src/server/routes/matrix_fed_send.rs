use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{put, MethodRouter};

use crate::server::routes::helpers::{federation_json_result, verify_federation_json_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/send/{txn_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    put(handler)
}

async fn handler(
    State(state): State<ServerState>,
    Path(txn_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (fed, origin, val) =
        match verify_federation_json_request(&state, &headers, &Method::PUT, &uri, &body).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    federation_json_result(fed.handle_inbound_transaction(&origin, &txn_id, &val).await)
}
