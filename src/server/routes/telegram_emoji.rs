use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, MethodRouter};

use crate::server::ServerState;

pub const ROUTE: &str = "/tgmoji/{id}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    let Some(tg) = &state.telegram else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(Some(sticker)) = tg.get_custom_emoji_sticker(&id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(fid) = sticker.get("file_id").and_then(|v| v.as_str()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let uniq = sticker.get("file_unique_id").and_then(|v| v.as_str());
    let is_animated = sticker
        .get("is_animated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let url = if is_animated {
        if let Some(u) = uniq {
            let _ = state.db.set_telegram_file_id(u, fid).await;
            format!("{}/tgsuniq/{u}", state.config.server_root())
        } else {
            format!("{}/tgs/{fid}", state.config.server_root())
        }
    } else {
        let is_video = sticker
            .get("is_video")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        tg.file_id_to_url(
            fid,
            uniq,
            if is_video { "video/webm" } else { "image/jpeg" },
            false,
        )
        .await
    };
    Redirect::temporary(&url).into_response()
}
