use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use rquickjs::function::Async;
use rquickjs::loader::{Loader, Resolver};
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Ctx, Function, Module};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use crate::clients::telegram::{TelegramBotClient, TELEGRAM_EMOJI};
use crate::clients::{
    BotCommandSpec, ClientSet, GenericMedia, GenericMessage, GenericMessageEntity, MessageToEdit,
    MessageToSend,
};
use crate::commands::CommandOutcome;
use crate::config::AppConfig;
use crate::db::Database;

/// Per-sync-slice CPU deadline to break JS infinite loops without cutting off long async I/O.
const JS_CPU_SLICE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default end-to-end wall timeout for slash/unknown_slash commands (supports long LLM/streaming calls).
const JS_SLASH_CALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Wall timeout for background hooks (`load`, `all_messages`, `message`).
const JS_HOOK_CALL_TIMEOUT: Duration = Duration::from_secs(60);
const JS_DEFAULT_FETCH_TIMEOUT_MS: u64 = 20_000;
const JS_MAX_FETCH_TIMEOUT_MS: u64 = 150_000;
const JS_MAX_SLEEP_MS: u64 = 150_000;
const MAX_OPEN_HTTP_STREAMS: usize = 32;
const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const JS_MEMORY_LIMIT_BYTES: usize = 128 * 1024 * 1024;
const JS_STACK_LIMIT_BYTES: usize = 2 * 1024 * 1024;
const JS_RUNNER_BOOTSTRAP: &str = include_str!("js_runner.js");

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsCommandMeta {
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    usage: Option<String>,
    #[serde(default)]
    has_slash: bool,
    #[serde(default)]
    has_all_messages: bool,
    #[serde(default)]
    has_message: bool,
    #[serde(default)]
    has_unknown_slash: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsMessageToSendDto {
    client_name: String,
    chat_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    media: Option<GenericMedia>,
    #[serde(default)]
    extra_media: Vec<GenericMedia>,
    #[serde(default)]
    message_id_replied: Option<String>,
    #[serde(default)]
    platform_message_extra: Option<Value>,
    #[serde(default)]
    bridged_message: Option<Box<GenericMessage>>,
    #[serde(default)]
    entities: Option<Vec<GenericMessageEntity>>,
    #[serde(default)]
    bridging_prefix: Option<String>,
    #[serde(default)]
    media_bridging_prefix: Option<String>,
    #[serde(default)]
    disable_bridging: bool,
    #[serde(default)]
    is_service_message: bool,
}

impl From<JsMessageToSendDto> for MessageToSend {
    fn from(d: JsMessageToSendDto) -> Self {
        MessageToSend {
            client_name: d.client_name,
            text: d.text,
            chat_id: d.chat_id,
            media: d.media,
            extra_media: d.extra_media,
            message_id_replied: d.message_id_replied,
            platform_message_extra: d.platform_message_extra,
            bridged_message: d.bridged_message,
            entities: d.entities,
            bridging_prefix: d.bridging_prefix,
            media_bridging_prefix: d.media_bridging_prefix,
            disable_bridging: d.disable_bridging,
            is_service_message: d.is_service_message,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsMessageToEditDto {
    client_name: String,
    chat_id: String,
    message_id: String,
    #[serde(default)]
    media_message_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    entities: Option<Vec<GenericMessageEntity>>,
    #[serde(default)]
    platform_message_extra: Option<Value>,
    #[serde(default)]
    is_service_message: bool,
}

impl From<JsMessageToEditDto> for MessageToEdit {
    fn from(d: JsMessageToEditDto) -> Self {
        MessageToEdit {
            client_name: d.client_name,
            chat_id: d.chat_id,
            message_id: d.message_id,
            media_message_id: d.media_message_id,
            text: d.text,
            entities: d.entities,
            platform_message_extra: d.platform_message_extra,
            is_service_message: d.is_service_message,
            ..Default::default()
        }
    }
}

struct ActiveHttpStream {
    response: Option<reqwest::Response>,
    utf8_tail: Vec<u8>,
    bytes_read: usize,
    chunk_timeout: Duration,
    last_active: Instant,
}

#[derive(Default)]
struct HttpStreamRegistry {
    next_id: AtomicU64,
    streams: AsyncMutex<HashMap<u64, Arc<AsyncMutex<ActiveHttpStream>>>>,
}

impl HttpStreamRegistry {
    async fn insert(&self, resp: reqwest::Response, chunk_timeout: Duration) -> Result<u64> {
        let mut map = self.streams.lock().await;
        // Opportunistically evict stale streams if table is filling up
        if map.len() >= MAX_OPEN_HTTP_STREAMS {
            let now = Instant::now();
            let stale_ttl = Duration::from_millis(JS_MAX_FETCH_TIMEOUT_MS);
            let mut to_remove = Vec::new();
            for (&id, entry) in map.iter() {
                if let Ok(guard) = entry.try_lock() {
                    if guard.response.is_none() || now.duration_since(guard.last_active) > stale_ttl
                    {
                        to_remove.push(id);
                    }
                }
            }
            for id in to_remove {
                map.remove(&id);
            }
        }
        if map.len() >= MAX_OPEN_HTTP_STREAMS {
            return Err(anyhow!(
                "too many concurrent HTTP streams open (max {MAX_OPEN_HTTP_STREAMS})"
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        map.insert(
            id,
            Arc::new(AsyncMutex::new(ActiveHttpStream {
                response: Some(resp),
                utf8_tail: Vec::new(),
                bytes_read: 0,
                chunk_timeout,
                last_active: Instant::now(),
            })),
        );
        Ok(id)
    }

    async fn get(&self, id: u64) -> Option<Arc<AsyncMutex<ActiveHttpStream>>> {
        self.streams.lock().await.get(&id).cloned()
    }

    async fn remove(&self, id: u64) {
        self.streams.lock().await.remove(&id);
    }
}

fn decode_utf8_streaming(tail: &mut Vec<u8>, incoming: &[u8], flush: bool) -> String {
    if !incoming.is_empty() {
        tail.extend_from_slice(incoming);
    }
    if tail.is_empty() {
        return String::new();
    }
    if flush {
        let out = String::from_utf8_lossy(tail).into_owned();
        tail.clear();
        return out;
    }
    let mut out = String::new();
    let mut offset = 0usize;
    while offset < tail.len() {
        match std::str::from_utf8(&tail[offset..]) {
            Ok(valid) => {
                out.push_str(valid);
                offset = tail.len();
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    out.push_str(
                        std::str::from_utf8(&tail[offset..offset + valid_len]).unwrap_or_default(),
                    );
                    offset += valid_len;
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        offset += bad_len;
                    }
                    None => {
                        // Incomplete multi-byte UTF-8 sequence at end of chunk; keep in tail.
                        break;
                    }
                }
            }
        }
    }
    if offset > 0 {
        tail.drain(..offset);
    }
    out
}

struct GuardedDrive<F> {
    inner: Pin<Box<F>>,
    deadline_ms: Arc<AtomicU64>,
    waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
    pending_wake: Arc<AtomicBool>,
}

impl<F: Future<Output = ()>> Future for GuardedDrive<F> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = Some(cx.waker().clone());
        }
        self.pending_wake.store(false, Ordering::SeqCst);
        self.deadline_ms.store(
            now_millis().saturating_add(JS_CPU_SLICE_TIMEOUT.as_millis() as u64),
            Ordering::Relaxed,
        );
        let res = self.inner.as_mut().poll(cx);
        self.deadline_ms.store(0, Ordering::Relaxed);
        if res.is_pending() && self.pending_wake.swap(false, Ordering::SeqCst) {
            cx.waker().wake_by_ref();
        }
        res
    }
}

struct HostContext {
    db: Database,
    clients: Arc<ClientSet>,
    telegram: Option<Arc<TelegramBotClient>>,
    http: reqwest::Client,
    streams: Arc<HttpStreamRegistry>,
}

struct WorkerRequest {
    call_id: u64,
    method: String,
    params_json: String,
    reply_tx: oneshot::Sender<Result<Value>>,
}

pub struct JsCommandRuntime {
    commands_dir: PathBuf,
    req_tx: mpsc::UnboundedSender<WorkerRequest>,
    next_call_id: AtomicU64,
    pending_calls: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    specs: Vec<BotCommandSpec>,
    slash_names: HashSet<String>,
    has_all_messages: bool,
    has_message: bool,
    has_unknown_slash: bool,
}

/// Resolve the JS commands directory from CLI args (`--commands-dir <dir>` / `--commands-dir=<dir>`),
/// then `TIETIE_COMMANDS_DIR` env var, defaulting to `$CWD/commands`.
pub fn resolve_commands_dir(cli_args: &[String], cwd: &Path) -> PathBuf {
    let mut i = 0;
    while i < cli_args.len() {
        let arg = &cli_args[i];
        if let Some(val) = arg.strip_prefix("--commands-dir=") {
            if !val.trim().is_empty() {
                return PathBuf::from(val.trim());
            }
        } else if arg == "--commands-dir" || arg == "-c" {
            if let Some(val) = cli_args.get(i + 1) {
                if !val.trim().is_empty() {
                    return PathBuf::from(val.trim());
                }
            }
        }
        i += 1;
    }
    if let Ok(env_dir) = std::env::var("TIETIE_COMMANDS_DIR") {
        if !env_dir.trim().is_empty() {
            return PathBuf::from(env_dir.trim());
        }
    }
    cwd.join("commands")
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Allowed read roots for JS module loading: `commands_dir` itself plus sibling `node_modules`
/// (in `commands_dir.parent()/node_modules` when it exists). Prevents arbitrary filesystem reads.
fn build_allowed_roots(commands_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(canon) = std::fs::canonicalize(commands_dir) {
        roots.push(canon);
    } else {
        roots.push(commands_dir.to_path_buf());
    }
    if let Some(parent) = commands_dir.parent() {
        let parent_nm = parent.join("node_modules");
        if parent_nm.is_dir() {
            if let Ok(canon) = std::fs::canonicalize(&parent_nm) {
                roots.push(canon);
            }
        }
    }
    roots
}

fn is_within_allowed_roots(path: &Path, allowed_roots: &[PathBuf]) -> bool {
    let Ok(canon) = std::fs::canonicalize(path) else {
        return false;
    };
    allowed_roots.iter().any(|root| canon.starts_with(root))
}

fn is_allowed_script_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("js" | "cjs" | "mjs" | "json")
    )
}

fn try_resolve_file(candidate: &Path, allowed_roots: &[PathBuf]) -> Option<PathBuf> {
    if candidate.is_file()
        && is_allowed_script_ext(candidate)
        && is_within_allowed_roots(candidate, allowed_roots)
    {
        return std::fs::canonicalize(candidate).ok();
    }
    for ext in ["js", "cjs", "mjs", "json"] {
        let mut os = candidate.as_os_str().to_os_string();
        os.push(".");
        os.push(ext);
        let p = PathBuf::from(os);
        if p.is_file() && is_within_allowed_roots(&p, allowed_roots) {
            return std::fs::canonicalize(&p).ok();
        }
    }
    None
}

fn extract_export_target(val: &Value, prefer_esm: bool) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            let order: &[&str] = if prefer_esm {
                &["import", "default", "require", "node", "browser"]
            } else {
                &["require", "default", "node", "import", "browser"]
            };
            for key in order {
                if let Some(v) = map.get(*key) {
                    if let Some(found) = extract_export_target(v, prefer_esm) {
                        return Some(found);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn try_resolve_directory(
    dir: &Path,
    allowed_roots: &[PathBuf],
    prefer_esm: bool,
) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    let pkg_path = dir.join("package.json");
    if pkg_path.is_file() && is_within_allowed_roots(&pkg_path, allowed_roots) {
        if let Ok(raw) = std::fs::read_to_string(&pkg_path) {
            if let Ok(pkg) = serde_json::from_str::<Value>(&raw) {
                if let Some(exports) = pkg.get("exports") {
                    let root_exp = exports.get(".").unwrap_or(exports);
                    if let Some(rel) = extract_export_target(root_exp, prefer_esm) {
                        let target = dir.join(rel.trim_start_matches("./"));
                        if let Some(found) = try_resolve_file(&target, allowed_roots) {
                            return Some(found);
                        }
                    }
                }
                let entry_fields: &[&str] = if prefer_esm {
                    &["module", "main"]
                } else {
                    &["main", "module"]
                };
                for field in entry_fields {
                    if let Some(rel) = pkg.get(*field).and_then(|v| v.as_str()) {
                        let target = dir.join(rel.trim_start_matches("./"));
                        if let Some(found) = try_resolve_file(&target, allowed_roots)
                            .or_else(|| try_resolve_index(&target, allowed_roots))
                        {
                            return Some(found);
                        }
                    }
                }
            }
        }
    }
    try_resolve_index(dir, allowed_roots)
}

fn try_resolve_index(dir: &Path, allowed_roots: &[PathBuf]) -> Option<PathBuf> {
    for name in ["index.js", "index.cjs", "index.mjs", "index.json"] {
        let p = dir.join(name);
        if p.is_file() && is_within_allowed_roots(&p, allowed_roots) {
            return std::fs::canonicalize(&p).ok();
        }
    }
    None
}

fn resolve_module_path(
    allowed_roots: &[PathBuf],
    commands_dir: &Path,
    from_dir: &Path,
    specifier: &str,
    prefer_esm: bool,
) -> Option<PathBuf> {
    let spec = specifier.trim();
    if spec.is_empty() {
        return None;
    }

    // 1. Relative or absolute path (restricted to allowed_roots)
    if spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/') {
        let candidate = if spec.starts_with('/') {
            PathBuf::from(spec)
        } else {
            from_dir.join(spec)
        };
        return try_resolve_file(&candidate, allowed_roots)
            .or_else(|| try_resolve_directory(&candidate, allowed_roots, prefer_esm));
    }

    // 2. Bare package specifier: walk up from `from_dir` and also check `commands_dir` + parent
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    let mut cur = Some(from_dir);
    while let Some(d) = cur {
        search_dirs.push(d.to_path_buf());
        if let Some(parent) = commands_dir.parent() {
            if d == parent {
                break;
            }
        }
        cur = d.parent();
        if search_dirs.len() > 16 {
            break;
        }
    }
    if !search_dirs.iter().any(|d| d == commands_dir) {
        search_dirs.push(commands_dir.to_path_buf());
    }
    if let Some(parent) = commands_dir.parent() {
        if !search_dirs.iter().any(|d| d == parent) {
            search_dirs.push(parent.to_path_buf());
        }
    }

    for base in search_dirs {
        let nm = base.join("node_modules");
        if !nm.is_dir() {
            continue;
        }
        let target = nm.join(spec);
        if let Some(found) = try_resolve_file(&target, allowed_roots)
            .or_else(|| try_resolve_directory(&target, allowed_roots, prefer_esm))
        {
            return Some(found);
        }
    }
    None
}

struct SafeEsmResolver {
    commands_dir: PathBuf,
    allowed_roots: Vec<PathBuf>,
}

impl Resolver for SafeEsmResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
    ) -> rquickjs::Result<String> {
        let base_dir = {
            let p = Path::new(base);
            if p.is_absolute() {
                p.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.commands_dir.clone())
            } else {
                self.commands_dir.clone()
            }
        };
        resolve_module_path(&self.allowed_roots, &self.commands_dir, &base_dir, name, true)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| rquickjs::Error::new_resolving(base, name))
    }
}

struct SafeEsmLoader {
    allowed_roots: Vec<PathBuf>,
}

impl Loader for SafeEsmLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
    ) -> rquickjs::Result<Module<'js, rquickjs::module::Declared>> {
        let path = Path::new(name);
        if !is_allowed_script_ext(path) || !is_within_allowed_roots(path, &self.allowed_roots) {
            return Err(rquickjs::Error::new_loading(name));
        }
        let content =
            std::fs::read_to_string(path).map_err(|_| rquickjs::Error::new_loading(name))?;
        let source = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            format!("export default {content};")
        } else {
            content
        };
        Module::declare(ctx.clone(), name, source)
    }
}

fn spawn_quickjs_worker(
    commands_dir: PathBuf,
    host_config_json: String,
    host_ctx: Arc<HostContext>,
    pending_calls: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    mut req_rx: mpsc::UnboundedReceiver<WorkerRequest>,
) -> oneshot::Receiver<Result<()>> {
    let (ready_tx, ready_rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("tietie-quickjs".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow!("failed to build QuickJS tokio rt: {err}")));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let allowed_roots = build_allowed_roots(&commands_dir);
                let deadline_ms = Arc::new(AtomicU64::new(0));

                let js_rt = match AsyncRuntime::new() {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("AsyncRuntime::new failed: {err}")));
                        return;
                    }
                };
                js_rt.set_memory_limit(JS_MEMORY_LIMIT_BYTES).await;
                js_rt.set_max_stack_size(JS_STACK_LIMIT_BYTES).await;
                {
                    let dl = Arc::clone(&deadline_ms);
                    js_rt
                        .set_interrupt_handler(Some(Box::new(move || {
                            let limit = dl.load(Ordering::Relaxed);
                            limit != 0 && now_millis() > limit
                        })))
                        .await;
                }
                js_rt
                    .set_loader(
                        SafeEsmResolver {
                            commands_dir: commands_dir.clone(),
                            allowed_roots: allowed_roots.clone(),
                        },
                        SafeEsmLoader {
                            allowed_roots: allowed_roots.clone(),
                        },
                    )
                    .await;

                let js_ctx = match AsyncContext::full(&js_rt).await {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("AsyncContext::full failed: {err}")));
                        return;
                    }
                };

                let init_res: Result<()> = js_ctx
                    .with(|ctx| {
                        let globals = ctx.globals();
                        globals.set("__host_config", host_config_json)?;

                        globals.set(
                            "__host_log",
                            Function::new(ctx.clone(), |level: String, msg: String| {
                                if level == "warn" || level == "error" {
                                    tracing::warn!("[JsCommands] {msg}");
                                } else {
                                    tracing::info!("[JsCommands] {msg}");
                                }
                            })?,
                        )?;

                        let list_dir = commands_dir.clone();
                        globals.set(
                            "__host_list_commands",
                            Function::new(ctx.clone(), move || -> String {
                                let mut files = Vec::new();
                                if let Ok(rd) = std::fs::read_dir(&list_dir) {
                                    for entry in rd.flatten() {
                                        let path = entry.path();
                                        let Some(name) =
                                            path.file_name().and_then(|n| n.to_str())
                                        else {
                                            continue;
                                        };
                                        if name.starts_with('_') || name.starts_with('.') {
                                            continue;
                                        }
                                        if !path.is_file() {
                                            continue;
                                        }
                                        let lower = name.to_ascii_lowercase();
                                        if lower.ends_with(".js")
                                            || lower.ends_with(".cjs")
                                            || lower.ends_with(".mjs")
                                        {
                                            files.push(name.to_string());
                                        }
                                    }
                                }
                                files.sort();
                                serde_json::to_string(&files).unwrap_or_else(|_| "[]".to_string())
                            })?,
                        )?;

                        let res_roots = allowed_roots.clone();
                        let res_cmd_dir = commands_dir.clone();
                        globals.set(
                            "__host_resolve_read",
                            Function::new(
                                ctx.clone(),
                                move |from_dir: String, specifier: String| -> Option<String> {
                                    let base = if from_dir.is_empty() {
                                        res_cmd_dir.clone()
                                    } else {
                                        PathBuf::from(from_dir)
                                    };
                                    let resolved = resolve_module_path(
                                        &res_roots,
                                        &res_cmd_dir,
                                        &base,
                                        &specifier,
                                        false,
                                    )?;
                                    let content = std::fs::read_to_string(&resolved).ok()?;
                                    let dir = resolved
                                        .parent()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    let is_json =
                                        resolved.extension().and_then(|e| e.to_str())
                                            == Some("json");
                                    serde_json::to_string(&json!({
                                        "path": resolved.to_string_lossy(),
                                        "dir": dir,
                                        "content": content,
                                        "isJson": is_json,
                                    }))
                                    .ok()
                                },
                            )?,
                        )?;

                        // Direct in-process SQLite host functions (zero multi-process contention)
                        let db_exec = host_ctx.db.clone();
                        globals.set(
                            "__host_db_exec",
                            Function::new(ctx.clone(), move |sql: String| -> rquickjs::Result<()> {
                                db_exec.exec_raw_sql(&sql).map_err(|e| {
                                    rquickjs::Error::new_from_js_message("string", "sql", e.to_string())
                                })
                            })?,
                        )?;

                        let db_query = host_ctx.db.clone();
                        globals.set(
                            "__host_db_query",
                            Function::new(
                                ctx.clone(),
                                move |sql: String, params_json: String| -> rquickjs::Result<String> {
                                    let params: Vec<Value> =
                                        serde_json::from_str(&params_json).unwrap_or_default();
                                    let rows = db_query.query_json_rows(&sql, &params).map_err(|e| {
                                        rquickjs::Error::new_from_js_message(
                                            "string",
                                            "sql",
                                            e.to_string(),
                                        )
                                    })?;
                                    Ok(serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string()))
                                },
                            )?,
                        )?;

                        let db_run = host_ctx.db.clone();
                        globals.set(
                            "__host_db_run",
                            Function::new(
                                ctx.clone(),
                                move |sql: String, params_json: String| -> rquickjs::Result<String> {
                                    let params: Vec<Value> =
                                        serde_json::from_str(&params_json).unwrap_or_default();
                                    let (changes, last_id) =
                                        db_run.run_raw_sql(&sql, &params).map_err(|e| {
                                            rquickjs::Error::new_from_js_message(
                                                "string",
                                                "sql",
                                                e.to_string(),
                                            )
                                        })?;
                                    Ok(json!({
                                        "changes": changes,
                                        "lastInsertRowid": last_id,
                                    })
                                    .to_string())
                                },
                            )?,
                        )?;

                        globals.set(
                            "__host_sha256_hex",
                            Function::new(ctx.clone(), |input: String| -> String {
                                let mut h = Sha256::new();
                                h.update(input.as_bytes());
                                hex::encode(h.finalize())
                            })?,
                        )?;

                        let finish_pending = Arc::clone(&pending_calls);
                        globals.set(
                            "__host_finish",
                            Function::new(
                                ctx.clone(),
                                move |call_id: f64, ok: bool, payload: String| {
                                    let id = call_id as u64;
                                    let tx = finish_pending.lock().ok().and_then(|mut m| m.remove(&id));
                                    if let Some(tx) = tx {
                                        if ok {
                                            let parsed = serde_json::from_str::<Value>(&payload)
                                                .context("invalid JSON returned by JS runner");
                                            let _ = tx.send(parsed);
                                        } else {
                                            let _ = tx.send(Err(anyhow!("JS command threw error: {payload}")));
                                        }
                                    }
                                },
                            )?,
                        )?;

                        globals.set(
                            "__host_sleep",
                            Function::new(
                                ctx.clone(),
                                Async(move |ms: f64| async move {
                                    let clamped = if ms.is_finite() && ms > 0.0 {
                                        (ms as u64).min(JS_MAX_SLEEP_MS)
                                    } else {
                                        0
                                    };
                                    if clamped > 0 {
                                        tokio::time::sleep(Duration::from_millis(clamped)).await;
                                    }
                                    Ok::<(), rquickjs::Error>(())
                                }),
                            )?,
                        )?;

                        let http_open = host_ctx.http.clone();
                        let streams_open = Arc::clone(&host_ctx.streams);
                        globals.set(
                            "__host_fetch_open",
                            Function::new(
                                ctx.clone(),
                                Async(move |url: String, init_json: String| {
                                    let http = http_open.clone();
                                    let streams = Arc::clone(&streams_open);
                                    async move {
                                        let init: Value = serde_json::from_str(&init_json)
                                            .unwrap_or_else(|_| json!({}));
                                        let method_str = init
                                            .get("method")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("GET")
                                            .to_ascii_uppercase();
                                        let method =
                                            reqwest::Method::from_bytes(method_str.as_bytes())
                                                .unwrap_or(reqwest::Method::GET);
                                        let timeout_ms = init
                                            .get("timeoutMs")
                                            .and_then(|v| v.as_u64())
                                            .map(|ms| ms.clamp(1_000, JS_MAX_FETCH_TIMEOUT_MS))
                                            .unwrap_or(JS_DEFAULT_FETCH_TIMEOUT_MS);
                                        let timeout = Duration::from_millis(timeout_ms);
                                        let mut req = http.request(method, &url);
                                        if let Some(headers) =
                                            init.get("headers").and_then(|v| v.as_object())
                                        {
                                            for (k, v) in headers {
                                                if let Some(vs) = v.as_str() {
                                                    req = req.header(k, vs);
                                                }
                                            }
                                        }
                                        if let Some(body) = init.get("body").and_then(|v| v.as_str())
                                        {
                                            req = req.body(body.to_string());
                                        }
                                        let resp = tokio::time::timeout(timeout, req.send())
                                            .await
                                            .map_err(|_| {
                                                rquickjs::Error::new_from_js_message(
                                                    "fetch",
                                                    "timeout",
                                                    format!("HTTP request timed out after {timeout_ms}ms"),
                                                )
                                            })?
                                            .map_err(|e| {
                                                rquickjs::Error::new_from_js_message(
                                                    "fetch",
                                                    "response",
                                                    e.to_string(),
                                                )
                                            })?;
                                        let status = resp.status().as_u16();
                                        let ok = resp.status().is_success();
                                        let mut headers_list: Vec<[String; 2]> = Vec::new();
                                        for (k, v) in resp.headers() {
                                            if let Ok(val) = v.to_str() {
                                                headers_list.push([
                                                    k.as_str().to_ascii_lowercase(),
                                                    val.to_string(),
                                                ]);
                                            }
                                        }
                                        let stream_id = streams
                                            .insert(resp, timeout)
                                            .await
                                            .map_err(|e| {
                                                rquickjs::Error::new_from_js_message(
                                                    "fetch",
                                                    "stream",
                                                    e.to_string(),
                                                )
                                            })?;
                                        Ok::<String, rquickjs::Error>(
                                            json!({
                                                "streamId": stream_id,
                                                "ok": ok,
                                                "status": status,
                                                "headers": headers_list,
                                            })
                                            .to_string(),
                                        )
                                    }
                                }),
                            )?,
                        )?;

                        let streams_read_all = Arc::clone(&host_ctx.streams);
                        globals.set(
                            "__host_fetch_read_all",
                            Function::new(
                                ctx.clone(),
                                Async(move |stream_id: f64| {
                                    let streams = Arc::clone(&streams_read_all);
                                    async move {
                                        let id = stream_id as u64;
                                        let Some(entry) = streams.get(id).await else {
                                            return Ok::<String, rquickjs::Error>(String::new());
                                        };
                                        let mut guard = entry.lock().await;
                                        let Some(mut resp) = guard.response.take() else {
                                            streams.remove(id).await;
                                            return Ok::<String, rquickjs::Error>(String::new());
                                        };
                                        let timeout = guard.chunk_timeout;
                                        let mut out = String::new();
                                        loop {
                                            let next =
                                                tokio::time::timeout(timeout, resp.chunk()).await;
                                            match next {
                                                Ok(Ok(Some(bytes))) => {
                                                    guard.last_active = Instant::now();
                                                    guard.bytes_read =
                                                        guard.bytes_read.saturating_add(bytes.len());
                                                    if guard.bytes_read > MAX_HTTP_RESPONSE_BYTES {
                                                        streams.remove(id).await;
                                                        return Err(
                                                            rquickjs::Error::new_from_js_message(
                                                                "fetch",
                                                                "limit",
                                                                "HTTP response exceeded 8MB limit",
                                                            ),
                                                        );
                                                    }
                                                    out.push_str(&decode_utf8_streaming(
                                                        &mut guard.utf8_tail,
                                                        &bytes,
                                                        false,
                                                    ));
                                                }
                                                Ok(Ok(None)) => {
                                                    out.push_str(&decode_utf8_streaming(
                                                        &mut guard.utf8_tail,
                                                        &[],
                                                        true,
                                                    ));
                                                    break;
                                                }
                                                Ok(Err(err)) => {
                                                    streams.remove(id).await;
                                                    return Err(
                                                        rquickjs::Error::new_from_js_message(
                                                            "fetch",
                                                            "body",
                                                            err.to_string(),
                                                        ),
                                                    );
                                                }
                                                Err(_) => {
                                                    streams.remove(id).await;
                                                    return Err(
                                                        rquickjs::Error::new_from_js_message(
                                                            "fetch",
                                                            "timeout",
                                                            "HTTP response body timed out",
                                                        ),
                                                    );
                                                }
                                            }
                                        }
                                        drop(guard);
                                        streams.remove(id).await;
                                        Ok::<String, rquickjs::Error>(out)
                                    }
                                }),
                            )?,
                        )?;

                        let streams_chunk = Arc::clone(&host_ctx.streams);
                        globals.set(
                            "__host_fetch_read_chunk",
                            Function::new(
                                ctx.clone(),
                                Async(move |stream_id: f64| {
                                    let streams = Arc::clone(&streams_chunk);
                                    async move {
                                        let id = stream_id as u64;
                                        let Some(entry) = streams.get(id).await else {
                                            return Ok::<String, rquickjs::Error>(
                                                json!({ "done": true, "value": "" }).to_string(),
                                            );
                                        };
                                        let mut guard = entry.lock().await;
                                        let timeout = guard.chunk_timeout;
                                        loop {
                                            let Some(resp) = guard.response.as_mut() else {
                                                let tail = decode_utf8_streaming(
                                                    &mut guard.utf8_tail,
                                                    &[],
                                                    true,
                                                );
                                                drop(guard);
                                                streams.remove(id).await;
                                                return Ok::<String, rquickjs::Error>(
                                                    json!({ "done": tail.is_empty(), "value": tail })
                                                        .to_string(),
                                                );
                                            };
                                            let next =
                                                tokio::time::timeout(timeout, resp.chunk()).await;
                                            match next {
                                                Ok(Ok(Some(bytes))) => {
                                                    guard.last_active = Instant::now();
                                                    guard.bytes_read =
                                                        guard.bytes_read.saturating_add(bytes.len());
                                                    if guard.bytes_read > MAX_HTTP_RESPONSE_BYTES {
                                                        guard.response = None;
                                                        drop(guard);
                                                        streams.remove(id).await;
                                                        return Err(
                                                            rquickjs::Error::new_from_js_message(
                                                                "fetch",
                                                                "limit",
                                                                "HTTP stream exceeded 8MB limit",
                                                            ),
                                                        );
                                                    }
                                                    let decoded = decode_utf8_streaming(
                                                        &mut guard.utf8_tail,
                                                        &bytes,
                                                        false,
                                                    );
                                                    if decoded.is_empty() {
                                                        // All bytes belonged to an incomplete UTF-8 sequence; read next chunk.
                                                        continue;
                                                    }
                                                    return Ok::<String, rquickjs::Error>(
                                                        json!({ "done": false, "value": decoded })
                                                            .to_string(),
                                                    );
                                                }
                                                Ok(Ok(None)) => {
                                                    guard.response = None;
                                                    let tail = decode_utf8_streaming(
                                                        &mut guard.utf8_tail,
                                                        &[],
                                                        true,
                                                    );
                                                    drop(guard);
                                                    streams.remove(id).await;
                                                    if !tail.is_empty() {
                                                        return Ok::<String, rquickjs::Error>(
                                                            json!({ "done": false, "value": tail })
                                                                .to_string(),
                                                        );
                                                    }
                                                    return Ok::<String, rquickjs::Error>(
                                                        json!({ "done": true, "value": "" })
                                                            .to_string(),
                                                    );
                                                }
                                                Ok(Err(err)) => {
                                                    guard.response = None;
                                                    drop(guard);
                                                    streams.remove(id).await;
                                                    return Err(
                                                        rquickjs::Error::new_from_js_message(
                                                            "fetch",
                                                            "stream",
                                                            err.to_string(),
                                                        ),
                                                    );
                                                }
                                                Err(_) => {
                                                    guard.response = None;
                                                    drop(guard);
                                                    streams.remove(id).await;
                                                    return Err(
                                                        rquickjs::Error::new_from_js_message(
                                                            "fetch",
                                                            "timeout",
                                                            "HTTP stream chunk timed out",
                                                        ),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }),
                            )?,
                        )?;

                        let streams_cancel = Arc::clone(&host_ctx.streams);
                        globals.set(
                            "__host_fetch_cancel",
                            Function::new(
                                ctx.clone(),
                                Async(move |stream_id: f64| {
                                    let streams = Arc::clone(&streams_cancel);
                                    async move {
                                        streams.remove(stream_id as u64).await;
                                        Ok::<(), rquickjs::Error>(())
                                    }
                                }),
                            )?,
                        )?;

                        let rpc_ctx = Arc::clone(&host_ctx);
                        globals.set(
                            "__host_rpc",
                            Function::new(
                                ctx.clone(),
                                Async(move |method: String, params_json: String| {
                                    let hc = Arc::clone(&rpc_ctx);
                                    async move {
                                        let params: Value =
                                            serde_json::from_str(&params_json).unwrap_or_else(|_| json!({}));
                                        match handle_host_rpc(&hc, &method, params).await {
                                            Ok(val) => Ok::<String, rquickjs::Error>(val.to_string()),
                                            Err(err) => Err(rquickjs::Error::new_from_js_message(
                                                "rpc",
                                                "result",
                                                format!("{err:#}"),
                                            )),
                                        }
                                    }
                                }),
                            )?,
                        )?;

                        ctx.eval::<(), _>(JS_RUNNER_BOOTSTRAP)
                            .catch(&ctx)
                            .map_err(|e| anyhow!("js_runner.js bootstrap failed: {e}"))?;
                        Ok(())
                    })
                    .await;

                if let Err(err) = init_res {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
                let _ = ready_tx.send(Ok(()));

                // Single background driver advances ALL pending JS microtasks & Rust Async futures
                // using one consistent task waker, never holding AsyncContext lock during I/O waits.
                let drive_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                    Arc::new(std::sync::Mutex::new(None));
                let drive_pending_wake = Arc::new(AtomicBool::new(false));
                let drive_handle = tokio::task::spawn_local(GuardedDrive {
                    inner: Box::pin(js_rt.drive()),
                    deadline_ms: Arc::clone(&deadline_ms),
                    waker: Arc::clone(&drive_waker),
                    pending_wake: Arc::clone(&drive_pending_wake),
                });
                tokio::task::yield_now().await;

                while let Some(req) = req_rx.recv().await {
                    let call_id = req.call_id;
                    if let Ok(mut map) = pending_calls.lock() {
                        map.insert(call_id, req.reply_tx);
                    }
                    let method_owned = req.method;
                    let params_owned = req.params_json;

                    deadline_ms.store(
                        now_millis().saturating_add(JS_CPU_SLICE_TIMEOUT.as_millis() as u64),
                        Ordering::Relaxed,
                    );
                    let start_res: Result<()> = js_ctx
                        .with(|ctx| {
                            let starter: Function = ctx
                                .globals()
                                .get("__tietie_start")
                                .catch(&ctx)
                                .map_err(|e| anyhow!("missing __tietie_start: {e}"))?;
                            starter
                                .call::<_, ()>((call_id as f64, method_owned, params_owned))
                                .catch(&ctx)
                                .map_err(|e| anyhow!("JS dispatch start failed: {e}"))?;
                            Ok(())
                        })
                        .await;
                    deadline_ms.store(0, Ordering::Relaxed);

                    if let Err(err) = start_res {
                        let tx = pending_calls.lock().ok().and_then(|mut m| m.remove(&call_id));
                        if let Some(tx) = tx {
                            let _ = tx.send(Err(err));
                        }
                        continue;
                    }

                    // Wake the single background driver so it runs the queued microtasks
                    // and polls any spawned host futures under its own persistent waker.
                    drive_pending_wake.store(true, Ordering::SeqCst);
                    if let Some(w) = drive_waker.lock().ok().and_then(|g| g.clone()) {
                        w.wake();
                    }
                }
                drive_handle.abort();
            });
        })
        .expect("spawn quickjs worker thread");
    ready_rx
}

impl JsCommandRuntime {
    pub async fn start(
        commands_dir: &Path,
        db: Database,
        config: Arc<AppConfig>,
        clients: Arc<ClientSet>,
        telegram: Option<Arc<TelegramBotClient>>,
    ) -> Result<Option<Arc<Self>>> {
        let abs_dir = absolutize_path(commands_dir);
        if !abs_dir.exists() || !abs_dir.is_dir() {
            tracing::info!(
                "[JsCommands] Commands directory {} does not exist; skipping JS command loading",
                abs_dir.display()
            );
            return Ok(None);
        }

        let abs_db = absolutize_path(db.path());
        let host_config_json = json!({
            "commandsDir": abs_dir.to_string_lossy(),
            "dbPath": abs_db.to_string_lossy(),
            "generalName": config.general_name,
            "serverRoot": config.server_root(),
            "botUsernames": config.bot_usernames(),
            "usernames": {
                "telegram": config.telegram.as_ref().map(|c| c.username.as_str()).unwrap_or(""),
                "discord": config.discord.as_ref().map(|c| c.username.as_str()).unwrap_or(""),
                "twitter": config.twitter.as_ref().map(|c| c.username.as_str()).unwrap_or(""),
            },
            "telegramEmoji": TELEGRAM_EMOJI,
            "extra": &config.extra,
        })
        .to_string();

        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("js host reqwest client");
        let host_ctx = Arc::new(HostContext {
            db,
            clients,
            telegram,
            http,
            streams: Arc::new(HttpStreamRegistry::default()),
        });

        let pending_calls: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let ready_rx = spawn_quickjs_worker(
            abs_dir.clone(),
            host_config_json,
            host_ctx,
            Arc::clone(&pending_calls),
            req_rx,
        );
        ready_rx
            .await
            .map_err(|_| anyhow!("QuickJS worker exited during initialization"))??;

        let mut rt = Self {
            commands_dir: abs_dir,
            req_tx,
            next_call_id: AtomicU64::new(1),
            pending_calls,
            specs: Vec::new(),
            slash_names: HashSet::new(),
            has_all_messages: false,
            has_message: false,
            has_unknown_slash: false,
        };

        let load_res = rt
            .call_runner("load", json!({}), JS_HOOK_CALL_TIMEOUT)
            .await?;
        let metas: Vec<JsCommandMeta> = load_res
            .get("commands")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        for meta in metas {
            if meta.has_slash {
                rt.slash_names.insert(meta.name.clone());
                for alias in &meta.aliases {
                    rt.slash_names.insert(alias.clone());
                }
            }
            if let Some(usage) = meta.usage.filter(|u| !u.trim().is_empty()) {
                rt.specs.push(BotCommandSpec {
                    command: meta.name.clone(),
                    description: usage,
                });
            }
            rt.has_all_messages |= meta.has_all_messages;
            rt.has_message |= meta.has_message;
            rt.has_unknown_slash |= meta.has_unknown_slash;
        }

        tracing::info!(
            "[JsCommands] Loaded {} slash command(s) via embedded QuickJS from {} (all_messages={}, message={}, unknown_slash={})",
            rt.slash_names.len(),
            rt.commands_dir.display(),
            rt.has_all_messages,
            rt.has_message,
            rt.has_unknown_slash
        );

        Ok(Some(Arc::new(rt)))
    }

    pub fn commands_dir(&self) -> &Path {
        &self.commands_dir
    }

    pub fn command_specs(&self) -> &[BotCommandSpec] {
        &self.specs
    }

    pub fn has_slash_command(&self, cmd: &str) -> bool {
        self.slash_names.contains(cmd)
    }

    async fn call_runner(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let call_id = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.req_tx
            .send(WorkerRequest {
                call_id,
                method: method.to_string(),
                params_json: params.to_string(),
                reply_tx,
            })
            .map_err(|_| anyhow!("QuickJS worker channel closed"))?;
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("QuickJS worker dropped response channel")),
            Err(_) => {
                if let Ok(mut map) = self.pending_calls.lock() {
                    map.remove(&call_id);
                }
                Err(anyhow!("QuickJS execution timed out on {method}"))
            }
        }
    }

    pub async fn dispatch_slash_command(
        &self,
        cmd: &str,
        message: &mut GenericMessage,
    ) -> CommandOutcome {
        if !self.slash_names.contains(cmd) {
            return CommandOutcome::NotFound;
        }
        let Ok(msg_val) = serde_json::to_value(&*message) else {
            return CommandOutcome::NotFound;
        };
        match self
            .call_runner(
                "slash",
                json!({ "cmd": cmd, "message": msg_val }),
                JS_SLASH_CALL_TIMEOUT,
            )
            .await
        {
            Ok(res) => {
                if res.get("found").and_then(|v| v.as_bool()) != Some(true) {
                    return CommandOutcome::NotFound;
                }
                if res.get("disableBridging").and_then(|v| v.as_bool()) == Some(true) {
                    message.disable_bridging = Some(true);
                }
                let reply = res
                    .get("reply")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                CommandOutcome::Handled(reply)
            }
            Err(err) => {
                tracing::warn!("[JsCommands] Slash command /{cmd} failed: {err:#}");
                CommandOutcome::Handled(None)
            }
        }
    }

    pub async fn dispatch_all_messages(&self, message: &GenericMessage) {
        if !self.has_all_messages {
            return;
        }
        let Ok(msg_val) = serde_json::to_value(message) else {
            return;
        };
        if let Err(err) = self
            .call_runner(
                "all_messages",
                json!({ "message": msg_val }),
                JS_HOOK_CALL_TIMEOUT,
            )
            .await
        {
            tracing::warn!("[JsCommands] all_messages hook failed: {err:#}");
        }
    }

    pub async fn dispatch_message(&self, message: &GenericMessage) {
        if !self.has_message {
            return;
        }
        let Ok(msg_val) = serde_json::to_value(message) else {
            return;
        };
        if let Err(err) = self
            .call_runner(
                "message",
                json!({ "message": msg_val }),
                JS_HOOK_CALL_TIMEOUT,
            )
            .await
        {
            tracing::warn!("[JsCommands] message hook failed: {err:#}");
        }
    }

    pub async fn dispatch_unknown_slash(&self, cmd: &str, message: &GenericMessage) -> bool {
        if !self.has_unknown_slash {
            return false;
        }
        let Ok(msg_val) = serde_json::to_value(message) else {
            return false;
        };
        match self
            .call_runner(
                "unknown_slash",
                json!({ "cmd": cmd, "message": msg_val }),
                JS_SLASH_CALL_TIMEOUT,
            )
            .await
        {
            Ok(res) => res.get("handled").and_then(|v| v.as_bool()).unwrap_or(false),
            Err(err) => {
                tracing::warn!("[JsCommands] unknown_slash hook failed on /{cmd}: {err:#}");
                false
            }
        }
    }
}

async fn handle_host_rpc(ctx: &HostContext, method: &str, params: Value) -> Result<Value> {
    match method {
        "send_bot_message" => {
            let msg_val = params
                .get("message")
                .cloned()
                .ok_or_else(|| anyhow!("missing message parameter"))?;
            let dto: JsMessageToSendDto = serde_json::from_value(msg_val)
                .context("invalid MessageToSend payload from JS command")?;
            let sent = ctx.clients.send_bot_message(dto.into()).await?;
            Ok(serde_json::to_value(sent)?)
        }
        "edit_bot_message" => {
            let targets_val = params
                .get("targets")
                .cloned()
                .ok_or_else(|| anyhow!("missing targets parameter"))?;
            let targets: Vec<GenericMessage> = serde_json::from_value(targets_val)
                .context("invalid targets payload from JS command")?;
            let text = params
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let entities: Option<Vec<GenericMessageEntity>> = params
                .get("entities")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .context("invalid entities payload from JS command")?;
            let platform_message_extra = params
                .get("platformMessageExtra")
                .filter(|v| !v.is_null())
                .cloned();
            let is_service_message = params
                .get("isServiceMessage")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            ctx.clients
                .edit_bot_messages(
                    &targets,
                    &text,
                    entities,
                    platform_message_extra,
                    is_service_message,
                )
                .await;
            Ok(json!({ "ok": true }))
        }
        "edit_message" => {
            let msg_val = params
                .get("message")
                .cloned()
                .ok_or_else(|| anyhow!("missing message parameter"))?;
            let dto: JsMessageToEditDto = serde_json::from_value(msg_val)
                .context("invalid MessageToEdit payload from JS command")?;
            if let Some(client) = ctx.clients.get_client(&dto.client_name).await {
                client.edit_message(dto.into()).await?;
            }
            Ok(json!({ "ok": true }))
        }
        "delete_message" => {
            let client_name = params
                .get("clientName")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing clientName"))?;
            let chat_id = params
                .get("chatId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing chatId"))?;
            let message_id = params
                .get("messageId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing messageId"))?;
            if let Some(client) = ctx.clients.get_client(client_name).await {
                client.delete_message(chat_id, message_id).await?;
            }
            Ok(json!({ "ok": true }))
        }
        "react_to_message" => {
            let msg: GenericMessage = serde_json::from_value(
                params
                    .get("message")
                    .cloned()
                    .ok_or_else(|| anyhow!("missing message"))?,
            )?;
            let emoji = params
                .get("emoji")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing emoji"))?;
            ctx.clients.react_to_message(&msg, emoji).await;
            Ok(json!({ "ok": true }))
        }
        "get_all_reactions_for_message" => {
            let msg: GenericMessage = serde_json::from_value(
                params
                    .get("message")
                    .cloned()
                    .ok_or_else(|| anyhow!("missing message"))?,
            )?;
            let reactions = ctx.clients.get_all_reactions_for_message(&msg).await;
            Ok(serde_json::to_value(reactions)?)
        }
        "get_bridged_chats" => {
            let client_name = params
                .get("clientName")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing clientName"))?;
            let chat_id = params
                .get("chatId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing chatId"))?;
            let peers = ctx.db.get_bridged_chats(client_name, chat_id).await?;
            let out: Vec<Value> = peers
                .into_iter()
                .map(|p| json!({ "clientName": p.client_name, "chatId": p.chat_id }))
                .collect();
            Ok(Value::Array(out))
        }
        "telegram_call_api" => {
            let Some(tg) = &ctx.telegram else {
                return Err(anyhow!("telegram client is not configured"));
            };
            let api_method = params
                .get("method")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing method"))?;
            let payload = params.get("payload").cloned().unwrap_or_else(|| json!({}));
            tg.call_api(api_method, &payload).await
        }
        "telegram_file_id_to_url" => {
            let Some(tg) = &ctx.telegram else {
                return Err(anyhow!("telegram client is not configured"));
            };
            let file_id = params
                .get("fileId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing fileId"))?;
            let file_unique_id = params.get("fileUniqueId").and_then(|v| v.as_str());
            let mime_type = params
                .get("mimeType")
                .and_then(|v| v.as_str())
                .unwrap_or("application/octet-stream");
            let gzipped = params
                .get("gzipped")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let url = tg
                .file_id_to_url(file_id, file_unique_id, mime_type, gzipped)
                .await;
            Ok(json!(url))
        }
        other => Err(anyhow!("unsupported host RPC method: {other}")),
    }
}
