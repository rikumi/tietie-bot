use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::clients::ClientSet;
use crate::log_sink::LogLevel;

static UPDATE_RUNNING: AtomicBool = AtomicBool::new(false);

pub type RestartHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct UpdateOptions {
    pub repo_dir: PathBuf,
    pub pull_cmd: Vec<String>,
    pub build_cmd: Vec<String>,
    pub edit_throttle: Duration,
    pub restart_delay: Duration,
    pub restart_hook: Option<RestartHook>,
    pub enforce_singleton: bool,
}

impl UpdateOptions {
    pub fn production() -> Self {
        Self {
            repo_dir: resolve_repo_dir(),
            pull_cmd: vec![
                "git".to_string(),
                "pull".to_string(),
                "--ff-only".to_string(),
            ],
            build_cmd: vec![
                "cargo".to_string(),
                "build".to_string(),
                "--release".to_string(),
            ],
            edit_throttle: Duration::from_millis(2500),
            restart_delay: Duration::from_millis(500),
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

pub fn parse_cargo_progress_line(line: &str, compiled_count: &mut usize) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("Updating ") {
        return Some("正在更新依赖索引...".to_string());
    }
    if trimmed.starts_with("Downloading ") || trimmed.starts_with("Downloaded ") {
        return Some("正在下载依赖...".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("Compiling ") {
        *compiled_count += 1;
        let crate_name = rest.split_whitespace().next().unwrap_or("crate");
        return Some(format!(
            "正在编译：{crate_name}（第 {compiled_count} 个组件）"
        ));
    }
    if trimmed.starts_with("Finished ") {
        return Some("编译完成，正在准备重启...".to_string());
    }
    None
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

fn push_tail(tail: &mut VecDeque<String>, line: String) {
    if tail.len() >= 40 {
        tail.pop_front();
    }
    tail.push_back(line);
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    SkippedAlreadyRunning,
    PullFailed,
    BuildFailed,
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

pub async fn run_update_pipeline(
    clients: Arc<ClientSet>,
    title: String,
    changelog: Option<String>,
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

    let initial_progress = "正在拉取最新代码 (git pull)...";
    let sent_messages = clients
        .notify_all_update_receivers_with_progress(
            &title,
            changelog.as_deref(),
            Some(initial_progress),
        )
        .await;

    // Step 1: git pull
    if opts.pull_cmd.is_empty() {
        clients
            .emit_log(LogLevel::Error, "[Update] pull_cmd 为空，取消更新")
            .await;
        return UpdateOutcome::PullFailed;
    }
    let pull_res = Command::new(&opts.pull_cmd[0])
        .args(&opts.pull_cmd[1..])
        .current_dir(&opts.repo_dir)
        .env("PATH", build_augmented_path())
        .output()
        .await;

    match pull_res {
        Ok(out) if out.status.success() => {
            tracing::info!(
                "[Update] git pull succeeded in {}: {}",
                opts.repo_dir.display(),
                String::from_utf8_lossy(&out.stdout).trim()
            );
        }
        Ok(out) => {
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

    // Step 2: cargo build --release with streaming progress edits
    if opts.build_cmd.is_empty() {
        clients
            .emit_log(LogLevel::Error, "[Update] build_cmd 为空，取消更新")
            .await;
        return UpdateOutcome::BuildFailed;
    }

    let build_start_msg = "正在编译更新 (cargo build --release)...";
    clients
        .edit_update_messages(
            &sent_messages,
            &title,
            changelog.as_deref(),
            build_start_msg,
        )
        .await;
    let mut last_progress = build_start_msg.to_string();
    let mut last_edit_at = Instant::now();

    let mut build_command = Command::new(&opts.build_cmd[0]);
    build_command
        .args(&opts.build_cmd[1..])
        .current_dir(&opts.repo_dir)
        .env("PATH", build_augmented_path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        build_command.env("CARGO_BUILD_JOBS", "1");
    }
    if std::env::var_os("CARGO_PROFILE_RELEASE_LTO").is_none() {
        build_command.env("CARGO_PROFILE_RELEASE_LTO", "false");
    }
    if std::env::var_os("CARGO_PROFILE_RELEASE_CODEGEN_UNITS").is_none() {
        build_command.env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16");
    }

    let mut child = match build_command.spawn() {
        Ok(c) => c,
        Err(err) => {
            clients
                .emit_log(
                    LogLevel::Error,
                    format!(
                        "[Update] 启动编译命令失败（目录 {}）：{err:#}",
                        opts.repo_dir.display()
                    ),
                )
                .await;
            clients
                .edit_update_messages(
                    &sent_messages,
                    &title,
                    changelog.as_deref(),
                    "❌ 编译启动失败，已取消重启（详情请查看日志）",
                )
                .await;
            return UpdateOutcome::BuildFailed;
        }
    };

    let stdout_task = child.stdout.take().map(|stdout| {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut tail = VecDeque::new();
            while let Ok(Some(line)) = lines.next_line().await {
                push_tail(&mut tail, line);
            }
            tail
        })
    });

    let mut stderr_tail = VecDeque::new();
    let mut compiled_count = 0usize;
    if let Some(stderr) = child.stderr.take() {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(progress) = parse_cargo_progress_line(&line, &mut compiled_count) {
                if progress != last_progress && last_edit_at.elapsed() >= opts.edit_throttle {
                    clients
                        .edit_update_messages(
                            &sent_messages,
                            &title,
                            changelog.as_deref(),
                            &progress,
                        )
                        .await;
                    last_progress = progress;
                    last_edit_at = Instant::now();
                }
            }
            push_tail(&mut stderr_tail, line);
        }
    }

    let status = child.wait().await;
    let stdout_tail = match stdout_task {
        Some(h) => h.await.unwrap_or_default(),
        None => VecDeque::new(),
    };

    match status {
        Ok(st) if st.success() => {}
        Ok(st) => {
            let mut err_lines: Vec<String> = stderr_tail.into_iter().collect();
            if err_lines.is_empty() {
                err_lines = stdout_tail.into_iter().collect();
            }
            clients
                .emit_log(
                    LogLevel::Error,
                    format!(
                        "[Update] 编译失败（exit {:?}，目录 {}）：\n{}",
                        st.code(),
                        opts.repo_dir.display(),
                        err_lines.join("\n")
                    ),
                )
                .await;
            clients
                .edit_update_messages(
                    &sent_messages,
                    &title,
                    changelog.as_deref(),
                    "❌ 编译失败，已取消重启（详情请查看日志）",
                )
                .await;
            return UpdateOutcome::BuildFailed;
        }
        Err(err) => {
            clients
                .emit_log(
                    LogLevel::Error,
                    format!("[Update] 等待编译进程退出失败：{err:#}"),
                )
                .await;
            clients
                .edit_update_messages(
                    &sent_messages,
                    &title,
                    changelog.as_deref(),
                    "❌ 编译异常终止，已取消重启（详情请查看日志）",
                )
                .await;
            return UpdateOutcome::BuildFailed;
        }
    }

    // Step 3: Build succeeded -> edit final progress & restart process
    clients
        .edit_update_messages(
            &sent_messages,
            &title,
            changelog.as_deref(),
            "✅ 编译完成，正在重启服务...",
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
