use std::time::Duration;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};

use crate::server::ServerState;

pub fn build_binary_response(
    mime: &str,
    bytes: impl Into<Bytes>,
    gzipped: bool,
    include_length: bool,
) -> Response {
    let bytes: Bytes = bytes.into();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    if include_length {
        if let Ok(len) = HeaderValue::from_str(&bytes.len().to_string()) {
            headers.insert(header::CONTENT_LENGTH, len);
        }
    }
    if gzipped {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

pub fn sniff_mime(data: &[u8]) -> &'static str {
    if data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

pub async fn proxy_upstream_bytes(
    http: &reqwest::Client,
    url: &str,
    mime: &str,
    gzipped: bool,
) -> Response {
    for attempt in 0..2u8 {
        match http
            .get(url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => return build_binary_response(mime, bytes, gzipped, false),
                Err(_) if attempt == 0 => continue,
                Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
            },
            Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                return StatusCode::NOT_FOUND.into_response();
            }
            Ok(_) => return StatusCode::BAD_GATEWAY.into_response(),
            Err(_) if attempt == 0 => continue,
            Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
        }
    }
    StatusCode::BAD_GATEWAY.into_response()
}

pub async fn render_tgs_page(state: &ServerState, id: &str, is_unique: bool) -> Response {
    let Some(tg) = &state.telegram else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let file_id = if is_unique {
        match state.db.get_telegram_file_id(id).await {
            Ok(Some(fid)) => fid,
            _ => return StatusCode::NOT_FOUND.into_response(),
        }
    } else {
        id.to_string()
    };
    let url = tg
        .file_id_to_url(&file_id, None, "application/json", true)
        .await;
    Html(format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>贴贴 Bot TGS Player</title><script src="https://unpkg.com/@dotlottie/player-component@latest/dist/dotlottie-player.mjs" type="module"></script></head><body><dotlottie-player src="{url}" background="transparent" speed="1" style="width: 300px; height: 300px" direction="1" playMode="normal" loop controls autoplay></dotlottie-player></body></html>"#
    ))
    .into_response()
}
