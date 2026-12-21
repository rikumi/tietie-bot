use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use regex::Regex;

use crate::clients::mime_from_extension;
use crate::clients::telegram::TelegramApiError;
use crate::server::routes::helpers::proxy_upstream_bytes;
use crate::server::ServerState;

pub const ROUTE: &str = "/f/{file}";

pub fn method_router() -> MethodRouter<ServerState> {
    get(handler)
}

async fn handler(State(state): State<ServerState>, Path(file): Path<String>) -> Response {
    static FILE_RE: OnceLock<Regex> = OnceLock::new();
    let re = FILE_RE.get_or_init(|| Regex::new(r"^([^.]+)\.([\w-]+)(\.gz)?$").unwrap());
    let Some(cap) = re.captures(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(tg) = &state.telegram else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let id = &cap[1];
    let ext = &cap[2];
    let gz = cap.get(3).is_some();
    let mime = mime_from_extension(ext).unwrap_or("application/octet-stream");

    let file_id = if id.len() <= 20 {
        match state.db.get_telegram_file_id(id).await {
            Ok(Some(fid)) => fid,
            _ => return StatusCode::NOT_FOUND.into_response(),
        }
    } else {
        id.to_string()
    };

    let url = match tg.get_file_download_url(&file_id).await {
        Ok(u) => u,
        Err(err) => {
            if let Some(tg_err) = err.downcast_ref::<TelegramApiError>() {
                if tg_err.error_code == 400
                    && tg_err
                        .description
                        .to_ascii_lowercase()
                        .contains("file is too big")
                {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                }
            }
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    proxy_upstream_bytes(&state.http, &url, mime, gz).await
}
