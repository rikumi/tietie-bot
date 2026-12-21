use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::clients::ClientSet;
use crate::log_sink::LogLevel;

static UPDATE_RUNNING: AtomicBool = AtomicBool::new(false);

pub type RestartHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone)]
pub struct UpdateTarget {
    pub repo_full_name: String,
    pub branch: String,
    pub head_sha: String,
}

#[derive(Clone)]
pub struct UpdateOptions {
    pub repo_dir: PathBuf,
    pub target_binary: PathBuf,
    pub github_api_base: String,
    pub github_release_base: String,
    pub workflow_file: String,
    pub github_token: Option<String>,
    pub pull_cmd: Vec<String>,
    pub poll_interval: Duration,
    pub actions_timeout: Duration,
    pub edit_throttle: Duration,
    pub restart_delay: Duration,
    pub verify_elf_magic: bool,
    pub restart_hook: Option<RestartHook>,
    pub enforce_singleton: bool,
}

impl UpdateOptions {
    pub fn production() -> Self {
        let repo_dir = resolve_repo_dir();
        let target_binary = std::env::current_exe()
            .ok()
            .unwrap_or_else(|| repo_dir.join("target/release/tietie-bot"));
        let github_token = std::env::var("GITHUB_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let pull_cmd = if has_git_repo(&repo_dir) {
            vec![
                "git".to_string(),
                "pull".to_string(),
                "--ff-only".to_string(),
            ]
        } else {
            Vec::new()
        };
        Self {
            repo_dir,
            target_binary,
            github_api_base: "https://api.github.com".to_string(),
            github_release_base: "https://github.com".to_string(),
            workflow_file: "build.yml".to_string(),
            github_token,
            pull_cmd,
            poll_interval: Duration::from_secs(12),
            actions_timeout: Duration::from_secs(15 * 60),
            edit_throttle: Duration::from_millis(2500),
            restart_delay: Duration::from_millis(500),
            verify_elf_magic: cfg!(target_os = "linux"),
            restart_hook: None,
            enforce_singleton: true,
        }
    }
}

pub fn resolve_repo_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("TIETIE_REPO_DIR") {
        let p = PathBuf::from(dir.trim());
        if !dir.trim().is_empty() && p.exists() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1) {
            if anc.join("Cargo.toml").exists() && anc.join(".git").exists() {
                return anc.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn has_git_repo(repo_dir: &Path) -> bool {
    repo_dir.join(".git").exists()
}

pub async fn resolve_update_branch(repo_dir: &Path) -> Option<String> {
    if let Ok(branch) = std::env::var("TIETIE_UPDATE_BRANCH") {
        let trimmed = branch.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if has_git_repo(repo_dir) {
        current_git_branch(repo_dir).await
    } else {
        Some("main".to_string())
    }
}

pub async fn current_git_branch(repo_dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(repo_dir)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name)
    }
}

pub async fn infer_github_repo(repo_dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_dir)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    parse_github_repo_slug(&raw)
}

pub fn parse_github_repo_slug(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim().trim_end_matches(".git");
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))?;
    let mut parts = rest.split('/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let repo = parts.next().filter(|s| !s.is_empty())?;
    Some(format!("{owner}/{repo}"))
}

pub fn branch_slug(branch: &str) -> String {
    branch
        .chars()
        .map(|c| match c {
            '/' | '_' | ' ' => '-',
            other => other,
        })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect()
}

pub fn format_update_message(
    title: &str,
    changelog: Option<&str>,
    progress: Option<&str>,
) -> String {
    let mut text = match changelog.filter(|c| !c.trim().is_empty()) {
        Some(c) => format!("{title}\n\n{}", c.trim()),
        None => title.to_string(),
    };
    if let Some(p) = progress.filter(|s| !s.trim().is_empty()) {
        text.push_str("\n\n");
        text.push_str(p.trim());
    }
    text
}

fn friendly_step_name(step: &str) -> String {
    match step.trim() {
        "Checkout repository" => "检出代码".to_string(),
        "Setup Rust toolchain" => "准备 Rust 工具链".to_string(),
        "Restore Cargo cache" => "恢复 Cargo 缓存".to_string(),
        "Run clippy and tests" => "运行 Clippy 与测试".to_string(),
        "Build release binary" => "编译 Release 二进制".to_string(),
        "Publish CI release asset" => "发布构建产物".to_string(),
        other => other.to_string(),
    }
}

fn build_augmented_path() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let cargo_bin = format!("{home}/.cargo/bin");
    if current.split(':').any(|p| p == cargo_bin) {
        current
    } else if current.is_empty() {
        cargo_bin
    } else {
        format!("{cargo_bin}:{current}")
    }
}

#[derive(Debug, Deserialize)]
struct ReleaseMetadata {
    commit_sha: String,
    asset_name: String,
    binary_sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    SkippedAlreadyRunning,
    ActionsFailed,
    ArtifactFailed,
    PullFailed,
    InstallFailed,
    Succeeded,
}

struct SingletonGuard(bool);
impl Drop for SingletonGuard {
    fn drop(&mut self) {
        if self.0 {
            UPDATE_RUNNING.store(false, Ordering::SeqCst);
        }
    }
}

fn apply_github_headers(
    req: reqwest::RequestBuilder,
    token: Option<&str>,
    accept: &str,
) -> reqwest::RequestBuilder {
    let mut r = req
        .header("User-Agent", "tietie-bot-updater")
        .header("Accept", accept);
    if let Some(tok) = token {
        r = r.bearer_auth(tok);
    }
    r
}

async fn fetch_active_step_label(
    http: &reqwest::Client,
    opts: &UpdateOptions,
    repo: &str,
    run_id: u64,
) -> (Option<String>, Option<String>) {
    let url = format!(
        "{}/repos/{repo}/actions/runs/{run_id}/jobs",
        opts.github_api_base.trim_end_matches('/')
    );
    let Ok(resp) = apply_github_headers(
        http.get(&url),
        opts.github_token.as_deref(),
        "application/vnd.github+json",
    )
    .send()
    .await
    else {
        return (None, None);
    };
    if !resp.status().is_success() {
        return (None, None);
    }
    let Ok(body) = resp.json::<Value>().await else {
        return (None, None);
    };
    let Some(jobs) = body.get("jobs").and_then(|v| v.as_array()) else {
        return (None, None);
    };
    let mut active_step = None;
    let mut failed_step = None;
    for job in jobs {
        if let Some(steps) = job.get("steps").and_then(|v| v.as_array()) {
            for step in steps {
                let status = step.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let conclusion = step.get("conclusion").and_then(|v| v.as_str()).unwrap_or("");
                let name = step.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if status == "in_progress" && !name.is_empty() {
                    active_step = Some(name.to_string());
                }
                if matches!(conclusion, "failure" | "timed_out" | "cancelled") && !name.is_empty() {
                    failed_step = Some(name.to_string());
                }
            }
        }
    }
    (active_step, failed_step)
}

async fn wait_for_actions_run(
    http: &reqwest::Client,
    clients: &ClientSet,
    sent_messages: &[crate::clients::GenericMessage],
    title: &str,
    changelog: Option<&str>,
    target: &UpdateTarget,
    opts: &UpdateOptions,
) -> Result<(), String> {
    let deadline = Instant::now() + opts.actions_timeout;
    let runs_url = format!(
        "{}/repos/{}/actions/workflows/{}/runs?head_sha={}&per_page=5",
        opts.github_api_base.trim_end_matches('/'),
        target.repo_full_name,
        opts.workflow_file,
        target.head_sha
    );
    let release_meta_url = format!(
        "{}/{}/releases/download/ci-{}/metadata.json",
        opts.github_release_base.trim_end_matches('/'),
        target.repo_full_name,
        branch_slug(&target.branch)
    );
    let mut last_progress = String::from("⏳ 正在等待 GitHub Actions 启动构建...");
    let mut last_edit_at = Instant::now();
    let mut consecutive_api_errors = 0u32;
    let mut release_poll_mode = false;

    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "等待 GitHub Actions 构建超时（>{}s，commit {}）",
                opts.actions_timeout.as_secs(),
                target.head_sha.chars().take(7).collect::<String>()
            ));
        }

        if release_poll_mode {
            let progress = "🔨 GitHub Actions 构建中（等待产物发布）...".to_string();
            if progress != last_progress && last_edit_at.elapsed() >= opts.edit_throttle {
                clients
                    .edit_update_messages(sent_messages, title, changelog, &progress)
                    .await;
                last_progress = progress;
                last_edit_at = Instant::now();
            }
            let meta_resp = apply_github_headers(
                http.get(&release_meta_url)
                    .header("Cache-Control", "no-cache"),
                opts.github_token.as_deref(),
                "application/json",
            )
            .send()
            .await;
            if let Ok(r) = meta_resp {
                if r.status().is_success() {
                    if let Ok(meta) = r.json::<ReleaseMetadata>().await {
                        if meta.commit_sha.eq_ignore_ascii_case(&target.head_sha) {
                            return Ok(());
                        }
                    }
                }
            }
            tokio::time::sleep(opts.poll_interval).await;
            continue;
        }

        let resp = apply_github_headers(
            http.get(&runs_url),
            opts.github_token.as_deref(),
            "application/vnd.github+json",
        )
        .send()
        .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                consecutive_api_errors = 0;
                let low_quota = r
                    .headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some_and(|rem| rem <= 15);
                let body = r.json::<Value>().await.unwrap_or(Value::Null);
                let run = body
                    .get("workflow_runs")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first());

                if let Some(run) = run {
                    let run_id = run.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                    let status = run.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    let conclusion = run
                        .get("conclusion")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let html_url = run.get("html_url").and_then(|v| v.as_str()).unwrap_or("");

                    match status {
                        "completed" => {
                            if conclusion == "success" {
                                return Ok(());
                            }
                            let (_, failed_step) = if run_id > 0 {
                                fetch_active_step_label(
                                    http,
                                    opts,
                                    &target.repo_full_name,
                                    run_id,
                                )
                                .await
                            } else {
                                (None, None)
                            };
                            let step_info = failed_step
                                .map(|s| format!("，失败步骤：{s}"))
                                .unwrap_or_default();
                            return Err(format!(
                                "GitHub Actions 构建未成功（conclusion={conclusion}{step_info}）：{html_url}"
                            ));
                        }
                        "in_progress" => {
                            let step = if run_id > 0 && !low_quota {
                                fetch_active_step_label(
                                    http,
                                    opts,
                                    &target.repo_full_name,
                                    run_id,
                                )
                                .await
                                .0
                            } else {
                                None
                            };
                            let progress = match step {
                                Some(s) => format!(
                                    "🔨 GitHub Actions 构建中：{}...",
                                    friendly_step_name(&s)
                                ),
                                None => "🔨 GitHub Actions 构建中...".to_string(),
                            };
                            if progress != last_progress
                                && last_edit_at.elapsed() >= opts.edit_throttle
                            {
                                clients
                                    .edit_update_messages(sent_messages, title, changelog, &progress)
                                    .await;
                                last_progress = progress;
                                last_edit_at = Instant::now();
                            }
                        }
                        _ => {
                            let progress = "⏳ GitHub Actions 排队中...".to_string();
                            if progress != last_progress
                                && last_edit_at.elapsed() >= opts.edit_throttle
                            {
                                clients
                                    .edit_update_messages(sent_messages, title, changelog, &progress)
                                    .await;
                                last_progress = progress;
                                last_edit_at = Instant::now();
                            }
                        }
                    }
                }
                if low_quota {
                    tracing::info!(
                        "[Update] GitHub API quota low, switching to rate-limit-free release metadata polling"
                    );
                    release_poll_mode = true;
                }
            }
            Ok(r) => {
                let st = r.status();
                let txt = r.text().await.unwrap_or_default();
                let is_rate_limited = st == reqwest::StatusCode::FORBIDDEN
                    || st == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || txt.to_ascii_lowercase().contains("rate limit");
                if is_rate_limited {
                    tracing::info!(
                        "[Update] GitHub Actions API rate-limited (HTTP {st}), falling back to release metadata polling"
                    );
                    release_poll_mode = true;
                    continue;
                }
                consecutive_api_errors += 1;
                tracing::warn!(
                    "[Update] GitHub Actions API returned HTTP {st}: {}",
                    txt.chars().take(200).collect::<String>()
                );
                if consecutive_api_errors >= 5 {
                    return Err(format!(
                        "查询 GitHub Actions 状态连续失败（HTTP {st}）：{}",
                        txt.chars().take(200).collect::<String>()
                    ));
                }
            }
            Err(err) => {
                consecutive_api_errors += 1;
                tracing::warn!("[Update] GitHub Actions API request failed: {err}");
                if consecutive_api_errors >= 5 {
                    return Err(format!("查询 GitHub Actions 状态连续网络出错：{err}"));
                }
            }
        }

        tokio::time::sleep(opts.poll_interval).await;
    }
}

async fn download_and_verify_artifact(
    http: &reqwest::Client,
    target: &UpdateTarget,
    opts: &UpdateOptions,
    tmp_path: &Path,
) -> Result<()> {
    let tag = format!("ci-{}", branch_slug(&target.branch));
    let base = format!(
        "{}/{}/releases/download/{tag}",
        opts.github_release_base.trim_end_matches('/'),
        target.repo_full_name
    );

    let meta_url = format!("{base}/metadata.json");
    let mut metadata: Option<ReleaseMetadata> = None;
    let mut last_err = None;
    for attempt in 0..3u8 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        match apply_github_headers(
            http.get(&meta_url),
            opts.github_token.as_deref(),
            "application/octet-stream",
        )
        .send()
        .await
        {
            Ok(resp) if resp.status().is_success() => match resp.json::<ReleaseMetadata>().await {
                Ok(m) if m.commit_sha == target.head_sha => {
                    metadata = Some(m);
                    break;
                }
                Ok(m) => {
                    last_err = Some(anyhow!(
                        "metadata.json commit_sha 不匹配（期望 {}，实际 {}）",
                        target.head_sha,
                        m.commit_sha
                    ));
                }
                Err(e) => {
                    last_err = Some(anyhow!("解析 metadata.json 失败：{e}"));
                }
            },
            Ok(resp) => {
                last_err = Some(anyhow!(
                    "下载 metadata.json 失败（HTTP {}）：{meta_url}",
                    resp.status()
                ));
            }
            Err(e) => {
                last_err = Some(anyhow!("请求 metadata.json 出错：{e}"));
            }
        }
    }
    let meta = metadata.ok_or_else(|| {
        last_err.unwrap_or_else(|| anyhow!("无法获取匹配的 metadata.json"))
    })?;

    let asset_url = format!("{base}/{}", meta.asset_name);
    let resp = apply_github_headers(
        http.get(&asset_url),
        opts.github_token.as_deref(),
        "application/octet-stream",
    )
    .timeout(Duration::from_secs(180))
    .send()
    .await?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "下载构建产物失败（HTTP {}）：{asset_url}",
            resp.status()
        ));
    }
    let bytes = resp.bytes().await?;
    if bytes.is_empty() {
        return Err(anyhow!("下载的构建产物为空"));
    }

    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual_sha = hex::encode(hasher.finalize());
    if !actual_sha.eq_ignore_ascii_case(meta.binary_sha256.trim()) {
        return Err(anyhow!(
            "构建产物 SHA256 校验失败（期望 {}，实际 {actual_sha}）",
            meta.binary_sha256.trim()
        ));
    }

    if opts.verify_elf_magic && !bytes.starts_with(b"\x7fELF") {
        return Err(anyhow!("下载的构建产物不是有效的 Linux ELF 可执行文件"));
    }

    if let Some(parent) = tmp_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(tmp_path, &bytes).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(tmp_path, std::fs::Permissions::from_mode(0o755)).await?;
    }
    Ok(())
}

pub async fn run_update_pipeline(
    clients: Arc<ClientSet>,
    title: String,
    changelog: Option<String>,
    target: UpdateTarget,
    opts: UpdateOptions,
) -> UpdateOutcome {
    let _guard = if opts.enforce_singleton {
        if UPDATE_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            clients
                .emit_log(LogLevel::Warn, "[Update] 已有更新任务正在执行，忽略重复触发")
                .await;
            return UpdateOutcome::SkippedAlreadyRunning;
        }
        SingletonGuard(true)
    } else {
        SingletonGuard(false)
    };

    let sent_messages = clients
        .notify_all_update_receivers_with_progress(
            &title,
            changelog.as_deref(),
            Some("⏳ 正在等待 GitHub Actions 启动构建..."),
        )
        .await;

    let http = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            clients
                .emit_log(LogLevel::Error, format!("[Update] 创建 HTTP 客户端失败：{err:#}"))
                .await;
            return UpdateOutcome::ActionsFailed;
        }
    };

    // Step 1: Wait for GitHub Actions build & stream step progress
    if let Err(err_msg) = wait_for_actions_run(
        &http,
        &clients,
        &sent_messages,
        &title,
        changelog.as_deref(),
        &target,
        &opts,
    )
    .await
    {
        clients
            .emit_log(LogLevel::Error, format!("[Update] {err_msg}"))
            .await;
        clients
            .edit_update_messages(
                &sent_messages,
                &title,
                changelog.as_deref(),
                "❌ GitHub Actions 构建失败，已取消重启（详情请查看日志）",
            )
            .await;
        return UpdateOutcome::ActionsFailed;
    }

    // Step 2: Download & verify release artifact
    clients
        .edit_update_messages(
            &sent_messages,
            &title,
            changelog.as_deref(),
            "📦 Actions 构建成功，正在下载构建产物...",
        )
        .await;

    let tmp_path = opts.target_binary.with_extension("new");
    if let Err(err) = download_and_verify_artifact(&http, &target, &opts, &tmp_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        clients
            .emit_log(LogLevel::Error, format!("[Update] 拉取或校验产物失败：{err:#}"))
            .await;
        clients
            .edit_update_messages(
                &sent_messages,
                &title,
                changelog.as_deref(),
                "❌ 拉取或校验构建产物失败，已取消重启（详情请查看日志）",
            )
            .await;
        return UpdateOutcome::ArtifactFailed;
    }

    // Step 3: Optionally sync local git repo (git pull --ff-only) when running inside a git checkout
    if !opts.pull_cmd.is_empty() {
        clients
            .edit_update_messages(
                &sent_messages,
                &title,
                changelog.as_deref(),
                "🔄 产物已就绪，正在同步仓库并替换二进制...",
            )
            .await;

        let pull_res = Command::new(&opts.pull_cmd[0])
            .args(&opts.pull_cmd[1..])
            .current_dir(&opts.repo_dir)
            .env("PATH", build_augmented_path())
            .output()
            .await;
        match pull_res {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                clients
                    .emit_log(
                        LogLevel::Error,
                        format!(
                            "[Update] git pull 失败（exit {:?}，目录 {}）：\n{}\n{}",
                            out.status.code(),
                            opts.repo_dir.display(),
                            stdout.trim(),
                            stderr.trim()
                        ),
                    )
                    .await;
                clients
                    .edit_update_messages(
                        &sent_messages,
                        &title,
                        changelog.as_deref(),
                        "❌ 拉取代码失败，已取消重启（详情请查看日志）",
                    )
                    .await;
                return UpdateOutcome::PullFailed;
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                clients
                    .emit_log(
                        LogLevel::Error,
                        format!(
                            "[Update] 执行 git pull 出错（目录 {}）：{err:#}",
                            opts.repo_dir.display()
                        ),
                    )
                    .await;
                clients
                    .edit_update_messages(
                        &sent_messages,
                        &title,
                        changelog.as_deref(),
                        "❌ 拉取代码失败，已取消重启（详情请查看日志）",
                    )
                    .await;
                return UpdateOutcome::PullFailed;
            }
        }
    }

    // Step 4: Atomically replace binary
    if let Err(err) = tokio::fs::rename(&tmp_path, &opts.target_binary).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        clients
            .emit_log(
                LogLevel::Error,
                format!(
                    "[Update] 替换二进制 {} 失败：{err:#}",
                    opts.target_binary.display()
                ),
            )
            .await;
        clients
            .edit_update_messages(
                &sent_messages,
                &title,
                changelog.as_deref(),
                "❌ 替换二进制失败，已取消重启（详情请查看日志）",
            )
            .await;
        return UpdateOutcome::InstallFailed;
    }

    // Step 5: Notify & restart process
    clients
        .edit_update_messages(
            &sent_messages,
            &title,
            changelog.as_deref(),
            "✅ 产物已就绪，正在重启服务...",
        )
        .await;
    clients.flush_logs().await;
    if !opts.restart_delay.is_zero() {
        tokio::time::sleep(opts.restart_delay).await;
    }

    if let Some(hook) = opts.restart_hook {
        hook();
    } else {
        trigger_process_restart().await;
    }
    UpdateOutcome::Succeeded
}

async fn trigger_process_restart() {
    if let Ok(pm_id) = std::env::var("pm_id") {
        let pm_id = pm_id.trim().to_string();
        if !pm_id.is_empty() {
            tracing::info!("[Update] Triggering pm2 restart for pm_id={pm_id}");
            let res = Command::new("pm2")
                .args(["restart", &pm_id])
                .env("PATH", build_augmented_path())
                .spawn();
            if res.is_ok() {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
    tracing::info!("[Update] Exiting process with code 0 for supervisor restart");
    std::process::exit(0);
}
