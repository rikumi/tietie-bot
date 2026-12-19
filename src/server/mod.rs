use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use regex::Regex;
use serde_json::Value;

use crate::clients::matrix::MatrixUserBotClient;
use crate::clients::telegram::{TelegramApiError, TelegramBotClient};
use crate::clients::ClientSet;
use crate::config::AppConfig;
use crate::db::Database;
use crate::log_sink::{LogLevel, LogSink};

#[derive(Clone)]
pub struct ServerState {
    pub config: Arc<AppConfig>,
    pub db: Database,
    pub telegram: Option<Arc<TelegramBotClient>>,
    pub matrix: Option<Arc<MatrixUserBotClient>>,
    pub clients: Option<Arc<ClientSet>>,
    pub log_sink: Option<Arc<LogSink>>,
    pub xchat_cache_dir: PathBuf,
    pub http: reqwest::Client,
}

fn mask_identifier(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 6 {
        "***".to_string()
    } else {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 2..].iter().collect();
        format!("{head}…{tail}")
    }
}

pub fn sanitize_server_path(pathname: &str) -> String {
    static RE_FILE: OnceLock<Regex> = OnceLock::new();
    static RE_MXC: OnceLock<Regex> = OnceLock::new();
    static RE_ID: OnceLock<Regex> = OnceLock::new();

    let re_file = RE_FILE
        .get_or_init(|| Regex::new(r"^/(f|xmedia)/([^./]+)((?:\.[\w-]+)*)$").expect("valid regex"));
    if let Some(cap) = re_file.captures(pathname) {
        return format!(
            "/{}/{}{}",
            &cap[1],
            mask_identifier(&cap[2]),
            cap.get(3).map_or("", |m| m.as_str())
        );
    }

    let re_mxc =
        RE_MXC.get_or_init(|| Regex::new(r"^/mxc/([^/]+)/(.+)$").expect("valid regex"));
    if let Some(cap) = re_mxc.captures(pathname) {
        return format!("/mxc/{}/{}", &cap[1], mask_identifier(&cap[2]));
    }

    let re_id = RE_ID
        .get_or_init(|| Regex::new(r"^/(tgs|tgsuniq|s|tavatar|tgmoji)/(.+)$").expect("valid regex"));
    if let Some(cap) = re_id.captures(pathname) {
        return format!("/{}/{}", &cap[1], mask_identifier(&cap[2]));
    }

    pathname.to_string()
}

pub fn build_router(state: ServerState) -> Router {
    let log_state = state.clone();
    Router::new()
        .route("/", get(root_redirect))
        .route("/discord-invite", get(discord_invite))
        .route("/s/{id}", get(short_url_redirect))
        .route("/xmedia/{file}", get(xchat_media_handler))
        .route("/mxc/{server}/{id}", get(matrix_file_handler))
        .route("/github-webhook", post(github_webhook_handler))
        .route("/f/{file}", get(telegram_file_handler))
        .route("/tavatar/{uid}", get(telegram_avatar_handler))
        .route("/tgmoji/{id}", get(telegram_emoji_handler))
        .route("/tgs/{id}", get(tgs_handler))
        .route("/tgsuniq/{id}", get(tgs_uniq_handler))
        .layer(middleware::from_fn_with_state(log_state, log_allowed_request))
        .with_state(state)
}

async fn log_allowed_request(
    State(state): State<ServerState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let res = next.run(req).await;
    // Do not log 404 scanner hits; log sanitized allowed routes
    if res.status() != StatusCode::NOT_FOUND {
        let msg = format!(
            "[Server] Allowed request: {} {}",
            method,
            sanitize_server_path(&path)
        );
        if let Some(sink) = &state.log_sink {
            sink.log(LogLevel::Warn, msg).await;
        } else {
            tracing::warn!("{msg}");
        }
    }
    res
}

async fn root_redirect(State(state): State<ServerState>) -> impl IntoResponse {
    let target = state
        .config
        .server
        .fallback_url
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("https://rkm.mx");
    Redirect::temporary(target)
}

async fn discord_invite(State(state): State<ServerState>) -> Response {
    let Some(client_id) = state
        .config
        .discord_bot
        .as_ref()
        .map(|c| c.client_id.as_str())
        .filter(|s| !s.is_empty())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let url = format!(
        "https://discordapp.com/oauth2/authorize?client_id={client_id}&permissions=8533303838112832&scope=bot"
    );
    Redirect::temporary(&url).into_response()
}

async fn short_url_redirect(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.db.get_original_url(&id).await {
        Ok(Some(url)) => Redirect::temporary(&url).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn xchat_media_handler(
    State(state): State<ServerState>,
    Path(file): Path<String>,
) -> Response {
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN_RE.get_or_init(|| Regex::new(r"^([a-f0-9]{32})(?:\.[\w-]+)?$").unwrap());
    let Some(cap) = re.captures(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let token = &cap[1];
    let path = state.xchat_cache_dir.join(token);
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = sniff_mime(&bytes);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

async fn matrix_file_handler(
    State(state): State<ServerState>,
    Path((server, id)): Path<(String, String)>,
) -> Response {
    let Some(matrix) = &state.matrix else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match matrix.download_media(&server, &id).await {
        Ok((content_type, bytes)) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(&content_type)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            );
            if let Ok(len) = HeaderValue::from_str(&bytes.len().to_string()) {
                headers.insert(header::CONTENT_LENGTH, len);
            }
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            (StatusCode::OK, headers, bytes).into_response()
        }
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn current_git_branch() -> Option<String> {
    let output = tokio::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

async fn github_webhook_handler(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let event = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if event != "push" {
        return StatusCode::OK.into_response();
    }
    let ref_name = body.get("ref").and_then(|v| v.as_str()).unwrap_or("");
    let head_msg = body
        .pointer("/head_commit/message")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let changelog = body
        .get("commits")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    c.get("message")
                        .and_then(|m| m.as_str())
                        .and_then(|s| s.lines().next())
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();

    let expected_ref = current_git_branch()
        .await
        .map(|b| format!("refs/heads/{b}"));
    if expected_ref.as_deref() == Some(ref_name) && !head_msg.contains("skip ci") {
        if let Some(clients) = &state.clients {
            clients
                .notify_all_update_receivers(
                    "tietie-bot 正在接收更新：",
                    if changelog.is_empty() {
                        None
                    } else {
                        Some(changelog.as_str())
                    },
                )
                .await;
        }
    }
    StatusCode::OK.into_response()
}

fn sniff_mime(data: &[u8]) -> &'static str {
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

async fn telegram_file_handler(
    State(state): State<ServerState>,
    Path(file): Path<String>,
) -> Response {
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
    let mime = mime_guess::from_ext(ext).first_raw().unwrap_or("application/octet-stream");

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
                    && tg_err.description.to_ascii_lowercase().contains("file is too big")
                {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                }
            }
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    proxy_upstream_bytes(&state.http, &url, mime, gz).await
}

async fn telegram_avatar_handler(
    State(state): State<ServerState>,
    Path(uid): Path<String>,
) -> Response {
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

async fn telegram_emoji_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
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
        tg.file_id_to_url(fid, uniq, if is_video { "video/webm" } else { "image/jpeg" }, false)
            .await
    };
    Redirect::temporary(&url).into_response()
}

async fn tgs_handler(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    render_tgs_page(&state, &id, false).await
}

async fn tgs_uniq_handler(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    render_tgs_page(&state, &id, true).await
}

async fn render_tgs_page(state: &ServerState, id: &str, is_unique: bool) -> Response {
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

async fn proxy_upstream_bytes(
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
                Ok(bytes) => {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_str(mime)
                            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
                    );
                    if gzipped {
                        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                    }
                    return (StatusCode::OK, headers, bytes).into_response();
                }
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
