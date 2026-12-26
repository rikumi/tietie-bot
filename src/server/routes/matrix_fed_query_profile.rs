use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{get, MethodRouter};
use serde::Deserialize;

use crate::server::routes::helpers::{federation_opt_json_result, verify_federation_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/query/profile";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

#[derive(Deserialize)]
struct ProfileQuery {
    user_id: String,
    field: Option<String>,
}

async fn handler(
    State(state): State<ServerState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Query(query): Query<ProfileQuery>,
) -> Response {
    let (fed, _origin) =
        match verify_federation_request(&state, &headers, &Method::GET, &uri, None).await {
            Ok(ok) => ok,
            Err(resp) => return resp,
        };
    federation_opt_json_result(
        fed.get_profile_response(&query.user_id, query.field.as_deref())
            .await,
        "User not found",
    )
}
