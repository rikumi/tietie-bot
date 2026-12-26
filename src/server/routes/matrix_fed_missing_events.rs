use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{post, MethodRouter};
use serde::Deserialize;

use crate::server::routes::helpers::{federation_json_result, verify_federation_json_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/get_missing_events/{room_id}";

pub fn method_router() -> MethodRouter<ServerState> {
    post(handler)
}

#[derive(Deserialize, Default)]
struct MissingEventsBody {
    #[serde(default)]
    earliest_events: Vec<String>,
    #[serde(default)]
    latest_events: Vec<String>,
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    10
}

async fn handler(
    State(state): State<ServerState>,
    Path(room_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (fed, _origin, val) =
        match verify_federation_json_request(&state, &headers, &Method::POST, &uri, &body).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    let req: MissingEventsBody = serde_json::from_value(val).unwrap_or_default();
    federation_json_result(
        fed.get_missing_events_response(
            &room_id,
            &req.earliest_events,
            &req.latest_events,
            req.limit,
        )
        .await,
    )
}
