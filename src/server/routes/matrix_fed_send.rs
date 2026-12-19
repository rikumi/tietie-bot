use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{put, MethodRouter};
use axum::Json;
use serde_json::Value;

use crate::server::routes::helpers::{matrix_error, verify_federation_request};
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
    let val: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return matrix_error(
                StatusCode::BAD_REQUEST,
                "M_NOT_JSON",
                format!("Invalid JSON body: {err}"),
            )
        }
    };
    let (fed, origin) =
        match verify_federation_request(&state, &headers, &Method::PUT, &uri, Some(&val)).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    match fed.handle_inbound_transaction(&origin, &txn_id, &val).await {
        Ok(res) => Json(res).into_response(),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}
