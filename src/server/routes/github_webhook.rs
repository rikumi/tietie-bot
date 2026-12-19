use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, MethodRouter};
use axum::Json;
use serde_json::Value;

use crate::server::ServerState;
use crate::utils::update::{current_git_branch, run_update_pipeline, UpdateOptions};

pub const ROUTE: &str = "/github-webhook";

pub fn method_router() -> MethodRouter<ServerState> {
    post(handler)
}

async fn handler(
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

    let opts = state
        .update_options
        .clone()
        .unwrap_or_else(UpdateOptions::production);
    let expected_ref = current_git_branch(&opts.repo_dir)
        .await
        .map(|b| format!("refs/heads/{b}"));
    if expected_ref.as_deref() == Some(ref_name) && !head_msg.contains("skip ci") {
        if let Some(clients) = state.clients.clone() {
            let changelog_opt = if changelog.is_empty() {
                None
            } else {
                Some(changelog)
            };
            tokio::spawn(async move {
                let _ = run_update_pipeline(
                    clients,
                    "tietie-bot 正在接收更新：".to_string(),
                    changelog_opt,
                    opts,
                )
                .await;
            });
        }
    }
    StatusCode::OK.into_response()
}
