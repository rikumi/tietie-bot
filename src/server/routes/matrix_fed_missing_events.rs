use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, MethodRouter};
use axum::Json;
use serde_json::Value;

use crate::server::routes::helpers::{matrix_error, verify_federation_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/get_missing_events/{room_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    post(handler)
}

async fn handler(
    State(state): State<ServerState>,
    Path(room_id): Path<String>,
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
    let (fed, _origin) =
        match verify_federation_request(&state, &headers, &Method::POST, &uri, Some(&val)).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    let earliest: Vec<String> = val
        .get("earliest_events")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let latest: Vec<String> = val
        .get("latest_events")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let limit = val.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    match fed
        .get_missing_events_response(&room_id, &earliest, &latest, limit)
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}
