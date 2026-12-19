use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};

use crate::server::routes::helpers::proxy_upstream_bytes;
use crate::server::ServerState;

pub const ROUTE: &str = "/tavatar/{uid}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(uid): Path<String>) -> Response {
    let Ok(user_id) = uid.parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(tg) = &state.telegram else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let file_id = match tg.get_user_avatar_file_id(user_id).await {
        Ok(Some(fid)) => fid,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let Ok(url) = tg.get_file_download_url(&file_id).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    proxy_upstream_bytes(&state.http, &url, "image/jpeg", false).await
}
