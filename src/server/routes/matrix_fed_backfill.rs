use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Json;

use crate::clients::matrix::federation::signing::pct_decode;
use crate::server::routes::helpers::{matrix_error, verify_federation_request};
use crate::server::ServerState;

pub const ROUTE: &str = "/_matrix/federation/v1/backfill/{room_id}";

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
    let mut v_ids = Vec::new();
    let mut limit = 20usize;
    if let Some(q) = uri.query() {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let decoded = pct_decode(v);
            match k {
                "v" => v_ids.push(decoded),
                "limit" => {
                    if let Ok(n) = decoded.parse::<usize>() {
                        limit = n;
                    }
                }
                _ => {}
            }
        }
    }
    match fed.get_backfill_response(&room_id, &v_ids, limit).await {
        Ok(res) => Json(res).into_response(),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}
