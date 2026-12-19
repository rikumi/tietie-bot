use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, MethodRouter};
use axum::Json;
use serde_json::{json, Value};

use crate::server::routes::helpers::{matrix_error, verify_federation_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/user/keys/query";

pub fn method_router() -> MethodRouter<ServerState> {
    post(handler)
}

async fn handler(
    State(state): State<ServerState>,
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
    if let Err(resp) =
        verify_federation_request(&state, &headers, &Method::POST, &uri, Some(&val)).await
    {
        return resp;
    }

    let mut device_keys = serde_json::Map::new();
    if let Some(dk) = val.get("device_keys").and_then(|v| v.as_object()) {
        for user_id in dk.keys() {
            device_keys.insert(user_id.clone(), json!({}));
        }
    }
    Json(json!({
        "device_keys": Value::Object(device_keys),
        "master_keys": {},
        "self_signing_keys": {},
    }))
    .into_response()
}
