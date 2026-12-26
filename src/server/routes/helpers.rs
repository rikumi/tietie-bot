use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use ruma_common::api::{OutgoingResponse, OutgoingResponseExt};
use serde_json::{json, Value};

use crate::clients::matrix::federation::MatrixFederationServer;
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
            Ok(resp) if resp.status().is_success() => {
                let upstream_ct = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                    .filter(|s| !s.is_empty() && s != "application/octet-stream");
                match resp.bytes().await {
                    Ok(bytes) => {
                        let resolved_mime = if mime != "application/octet-stream" {
                            mime
                        } else if let Some(ct) = upstream_ct.as_deref() {
                            ct
                        } else if let Some(sniffed) = crate::utils::ffmpeg::sniff_media_mime(&bytes) {
                            sniffed
                        } else {
                            mime
                        };
                        return build_binary_response(resolved_mime, bytes, gzipped, false);
                    }
                    Err(_) if attempt == 0 => continue,
                    Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
                }
            }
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

pub fn matrix_error(status: StatusCode, errcode: &str, error: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "errcode": errcode,
            "error": error.into(),
        })),
    )
        .into_response()
}

pub fn ruma_response<R: OutgoingResponse>(resp: R) -> Response {
    match resp.try_into_http_response::<Vec<u8>>() {
        Ok(http_resp) => {
            let (parts, body) = http_resp.into_parts();
            Response::from_parts(parts, Body::from(body))
        }
        Err(err) => matrix_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "M_UNKNOWN",
            format!("Failed to serialize Matrix response: {err}"),
        ),
    }
}

pub fn parse_json_body(body: &Bytes) -> Result<Value, Response> {
    serde_json::from_slice(body).map_err(|err| {
        matrix_error(
            StatusCode::BAD_REQUEST,
            "M_NOT_JSON",
            format!("Invalid JSON body: {err}"),
        )
    })
}

pub fn federation_json_result(res: anyhow::Result<Value>) -> Response {
    match res {
        Ok(val) => Json(val).into_response(),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}

pub fn federation_opt_json_result(
    res: anyhow::Result<Option<Value>>,
    not_found_msg: &str,
) -> Response {
    match res {
        Ok(Some(val)) => Json(val).into_response(),
        Ok(None) => matrix_error(StatusCode::NOT_FOUND, "M_NOT_FOUND", not_found_msg),
        Err(err) => matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", err.to_string()),
    }
}

pub async fn verify_federation_json_request(
    state: &ServerState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    body: &Bytes,
) -> Result<(Arc<MatrixFederationServer>, String, Value), Response> {
    let val = parse_json_body(body)?;
    let (fed, origin) = verify_federation_request(state, headers, method, uri, Some(&val)).await?;
    Ok((fed, origin, val))
}

pub fn require_federation(state: &ServerState) -> Result<Arc<MatrixFederationServer>, Response> {
    state.matrix_federation.clone().ok_or_else(|| {
        matrix_error(
            StatusCode::NOT_FOUND,
            "M_UNRECOGNIZED",
            "Matrix federation server is not enabled",
        )
    })
}

pub async fn verify_federation_request(
    state: &ServerState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    body: Option<&Value>,
) -> Result<(Arc<MatrixFederationServer>, String), Response> {
    let fed = require_federation(state)?;
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(matrix_error(
            StatusCode::UNAUTHORIZED,
            "M_UNAUTHORIZED",
            "Missing Authorization X-Matrix header",
        ));
    };
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| uri.path());
    match fed
        .keys
        .verify_x_matrix_request(auth, method.as_str(), path_and_query, body)
        .await
    {
        Ok(origin) => Ok((fed, origin)),
        Err(err) => Err(matrix_error(
            StatusCode::UNAUTHORIZED,
            "M_UNAUTHORIZED",
            format!("X-Matrix verification failed: {err}"),
        )),
    }
}

pub async fn serve_federation_media_response(
    state: &ServerState,
    headers: &HeaderMap,
    uri: &Uri,
    media_id: &str,
) -> Response {
    let (fed, _origin) = match verify_federation_request(state, headers, &Method::GET, uri, None).await
    {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    match fed.serve_federation_media(media_id).await {
        Ok((boundary, body)) => {
            let mut resp_headers = HeaderMap::new();
            let ct = format!("multipart/mixed; boundary={boundary}");
            if let Ok(val) = HeaderValue::from_str(&ct) {
                resp_headers.insert(header::CONTENT_TYPE, val);
            }
            (StatusCode::OK, resp_headers, body).into_response()
        }
        Err(err) => matrix_error(StatusCode::NOT_FOUND, "M_NOT_FOUND", err.to_string()),
    }
}
