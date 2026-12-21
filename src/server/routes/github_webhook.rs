use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, MethodRouter};
use axum::Json;
use serde_json::Value;

use crate::server::ServerState;
use crate::utils::update::{
    infer_github_repo, resolve_update_branch, run_update_pipeline, UpdateOptions, UpdateTarget,
};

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
    let head_sha = body
        .get("after")
        .and_then(|v| v.as_str())
        .or_else(|| body.pointer("/head_commit/id").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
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
    let Some(branch) = resolve_update_branch(&opts.repo_dir).await else {
        return StatusCode::OK.into_response();
    };
    let expected_ref = format!("refs/heads/{branch}");
    if expected_ref != ref_name || head_msg.contains("skip ci") || head_sha.is_empty() {
        return StatusCode::OK.into_response();
    }

    let repo_full_name = body
        .pointer("/repository/full_name")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or(infer_github_repo(&opts.repo_dir).await)
        .unwrap_or_default();
    if repo_full_name.is_empty() {
        return StatusCode::OK.into_response();
    }

    if let Some(clients) = state.clients.clone() {
        let changelog_opt = if changelog.is_empty() {
            None
        } else {
            Some(changelog)
        };
        let target = UpdateTarget {
            repo_full_name,
            branch,
            head_sha,
        };
        tokio::spawn(async move {
            let _ = run_update_pipeline(
                clients,
                "tietie-bot 正在接收更新：".to_string(),
                changelog_opt,
                target,
                opts,
            )
            .await;
        });
    }
    StatusCode::OK.into_response()
}
