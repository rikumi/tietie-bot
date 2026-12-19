pub mod routes;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use regex::Regex;

use crate::clients::matrix::MatrixUserBotClient;
use crate::clients::telegram::TelegramBotClient;
use crate::clients::ClientSet;
use crate::config::AppConfig;
use crate::db::Database;
use crate::log_sink::{LogLevel, LogSink};
use crate::clients::matrix::federation::MatrixFederationServer;
use crate::utils::update::UpdateOptions;

#[derive(Clone)]
pub struct ServerState {
    pub config: Arc<AppConfig>,
    pub db: Database,
    pub telegram: Option<Arc<TelegramBotClient>>,
    pub matrix: Option<Arc<MatrixUserBotClient>>,
    pub matrix_federation: Option<Arc<MatrixFederationServer>>,
    pub clients: Option<Arc<ClientSet>>,
    pub log_sink: Option<Arc<LogSink>>,
    pub xchat_cache_dir: PathBuf,
    pub http: reqwest::Client,
    pub update_options: Option<UpdateOptions>,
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

    static RE_FED_MEDIA: OnceLock<Regex> = OnceLock::new();
    let re_fed_media = RE_FED_MEDIA.get_or_init(|| {
        Regex::new(r"^/_matrix/federation/v1/media/(download|thumbnail)/(.+)$").expect("valid regex")
    });
    if let Some(cap) = re_fed_media.captures(pathname) {
        return format!(
            "/_matrix/federation/v1/media/{}/{}",
            &cap[1],
            mask_identifier(&cap[2])
        );
    }

    pathname.to_string()
}

pub fn build_router(state: ServerState) -> Router {
    let log_state = state.clone();
    routes::register_routes(Router::new())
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
        if path.starts_with("/_matrix/") || path.starts_with("/.well-known/matrix/") {
            tracing::info!("{msg}");
        } else if let Some(sink) = &state.log_sink {
            sink.log(LogLevel::Warn, msg).await;
        } else {
            tracing::warn!("{msg}");
        }
    }
    res
}
