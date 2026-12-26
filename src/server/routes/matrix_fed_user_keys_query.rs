use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{post, MethodRouter};
use ruma_common::OwnedUserId;
use ruma_federation_api::keys::get_keys::v1::Response as KeysQueryResponse;

use crate::server::routes::helpers::{ruma_response, verify_federation_json_request};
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
    let (_fed, _origin, val) =
        match verify_federation_json_request(&state, &headers, &Method::POST, &uri, &body).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };

    let mut device_keys = BTreeMap::new();
    if let Some(dk) = val.get("device_keys").and_then(|v| v.as_object()) {
        for user_id in dk.keys() {
            if let Ok(uid) = OwnedUserId::try_from(user_id.as_str()) {
                device_keys.insert(uid, BTreeMap::new());
            }
        }
    }
    ruma_response(KeysQueryResponse::new(device_keys))
}
