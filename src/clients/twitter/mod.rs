pub mod crypto;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use base64::Engine as _;
use p256::SecretKey;
use regex::Regex;
use scraper::{Html, Selector};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Mutex};
use uuid::Uuid;

use crate::clients::{
    apply_outgoing_prefixes, ChatMembershipAction, ClientEvent, GenericChatMember,
    GenericChatMemberEvent, GenericClient, GenericMedia, GenericMessage, GenericMessageReaction,
    MediaType, MessageToEdit, MessageToSend,
};
use crate::config::TwitterConfig;
use crate::db::bridge::canonicalize_bridge_chat_id;
use crate::db::Database;
use crate::log_sink::{LogLevel, LogSink};
use crate::utils::ffmpeg::{probe_ffmpeg, transcode_to_gif, FfmpegInfo, GifProfile};
use crypto::{
    build_franking_data, decode_edit_contents, decode_plaintext_message_contents,
    decode_reaction_contents, decode_xchat_encoded_event, decrypt_secret_stream,
    decrypt_with_secretbox, derive_attachment_key, derive_message_key, encode_edit_contents,
    encode_message_create_event, encode_plaintext_message_contents, encode_reaction_contents,
    encode_unencrypted_message_create_event, encrypt_secret_stream, encrypt_with_secretbox,
    extract_url_entities, import_p256_secret_key, is_private_ip, is_private_or_local_host,
    parse_raw_key_bytes, probe_image_size, prune_xchat_media,
    sign_and_encode_message_event_signature, sniff_media_mime, store_xchat_media,
    unwrap_conversation_key, DecodedXChatEvent, XChatEditContents, XChatMediaAttachment,
    XChatOutgoingAttachment, XChatOutgoingUrlImage, XChatReactionContents, XChatReplyTarget,
    XCHAT_MEDIA_TYPE_GIF, XCHAT_MEDIA_TYPE_IMAGE,
};

pub fn normalize_xchat_conversation_id(chat_id: &str) -> String {
    canonicalize_bridge_chat_id("twitter", chat_id)
}

const TWITTER_BEARER: &str = "AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const XCHAT_GRAPHQL_BASE: &str = "https://api.x.com/graphql";
const QUERY_GET_INITIAL_PAGE: &str = "YAfk8zGqRyZoqxfpotxgLA";
const QUERY_SEND_MESSAGE: &str = "TWRPP7gnKwV_R8-tE-Dd3Q";
const QUERY_INIT_UPLOAD: &str = "6M543IPabOfZm7-yyIczdw";
const QUERY_FINALIZE_UPLOAD: &str = "3O4jPQ2hwW9LbqCc-wFmqA";
const XCHAT_TON_BASE: &str = "https://ton.x.com/i/ton/data";
const XCHAT_DOWNLOAD_BASE: &str = "https://ton.x.com/i/ton/data/xchat_media";
const UPLOAD_PART_BYTES: usize = 512 * 1024;
const UPLOADABLE_MIMES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];
const TWITTER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
const DEFAULT_POLL_MS: u64 = 5500;
const MAX_BACKOFF_MS: u64 = 60_000;
const AUTH_ERROR_BACKOFF_MS: u64 = 5 * 60 * 1000;
const MAX_GIF_BYTES: usize = 15 * 1024 * 1024;
const DEFAULT_GIF_TARGET_BYTES: usize = 1_572_864;
const LINK_PREVIEW_MAX_HTML_BYTES: usize = 512 * 1024;
const LINK_PREVIEW_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Message ids kept for reply quotes, edits, reactions and reply previews.
/// Every processed message would otherwise stay in memory for the life of
/// the process.
const MAX_TRACKED_MESSAGES: usize = 5000;
/// Cached media is served by URL to the other platforms, so it has to outlive
/// the moment it was bridged; after that the cache is only disk.
const DEFAULT_MEDIA_CACHE_TTL_HOURS: u64 = 72;
const MEDIA_CACHE_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const MAX_PENDING_EVENTS: usize = 256;
const MAX_EVENT_RETRIES: u32 = 12;

const ANIMATION_GIF_PROFILES: &[GifProfile] = &[
    GifProfile { max_width: 480, fps: 20.0, transparent: false, dither: true },
    GifProfile { max_width: 320, fps: 12.5, transparent: false, dither: true },
    GifProfile { max_width: 240, fps: 10.0, transparent: false, dither: true },
];
const STICKER_GIF_PROFILES: &[GifProfile] = &[
    GifProfile { max_width: 384, fps: 20.0, transparent: true, dither: false },
    GifProfile { max_width: 320, fps: 12.5, transparent: true, dither: false },
    GifProfile { max_width: 256, fps: 12.5, transparent: true, dither: false },
];

#[derive(Debug, Clone)]
struct XChatUser {
    screen_name: Option<String>,
    name: Option<String>,
    avatar_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ConversationState {
    is_group: bool,
    is_unencrypted: bool,
    name: Option<String>,
    conversation_token: Option<String>,
    participant_ids: Vec<String>,
    latest_key_version: Option<String>,
    keys: HashMap<String, [u8; 32]>,
}

struct SendEncryptedParams<'a> {
    chat_id: &'a str,
    message_id: &'a str,
    plaintext: &'a [u8],
    key_version: &'a str,
    c_key: &'a [u8; 32],
    with_franking: bool,
    should_notify: bool,
    /// Caller-supplied GraphQL variables, e.g. fields other platforms need.
    extra_variables: Option<&'a serde_json::Value>,
}

#[derive(Debug, Clone)]
struct EditContext {
    sender_id: String,
    bridging_prefix: Option<String>,
    media_bridging_prefix: Option<String>,
    media: Option<GenericMedia>,
    link_suffix: String,
}

#[derive(Debug)]
struct XChatHttpError {
    status: u16,
    message: String,
    retry_after_ms: Option<u64>,
}

impl std::fmt::Display for XChatHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for XChatHttpError {}

/// What became of a polled event: handled for good, or not yet openable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventOutcome {
    Handled,
    Retry,
}

/// A message event whose contents or conversation key had not arrived yet.
#[derive(Debug, Clone)]
struct PendingEvent {
    conv_id: String,
    event: DecodedXChatEvent,
    attempts: u32,
}

struct InnerState {
    ct0: String,
    self_user_id: String,
    self_screen_name: String,
    self_display_name: String,
    public_key_version: String,
    identity_key: Option<SecretKey>,
    signing_key: Option<SecretKey>,
    max_sequence_id: Option<String>,
    message_pull_version: i64,
    initialized: bool,
    consecutive_errors: u32,
    last_error_key: String,
    ffmpeg: Option<FfmpegInfo>,
    users: HashMap<String, XChatUser>,
    conversations: HashMap<String, ConversationState>,
    processed_events: HashSet<String>,
    processed_order: VecDeque<String>,
    seq_by_msg: HashMap<String, String>,
    msg_by_seq: HashMap<String, String>,
    quote_by_msg: HashMap<String, (String, String)>,
    edit_ctx_by_msg: HashMap<String, EditContext>,
    /// Message ids in the order they were first tracked, oldest first, so the
    /// per-message maps above can drop the oldest together.
    tracked_message_ids: VecDeque<String>,
    tracked_message_set: HashSet<String>,
    outgoing_reactions: HashMap<String, HashSet<String>>,
    pending_events: VecDeque<PendingEvent>,
    /// Events dropped because `pending_events` was full, reported once per page.
    pending_overflow_dropped: u32,
}

pub struct TwitterGroupClient {
    cfg: TwitterConfig,
    general_name: String,
    server_root: String,
    cache_dir: PathBuf,
    graphql_base: String,
    ton_base: String,
    download_base: String,
    http: reqwest::Client,
    media_http: reqwest::Client,
    inner: Arc<Mutex<InnerState>>,
    stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    /// Shared with the background poller, so the sink can be attached at any time.
    log_sink: Arc<OnceLock<Arc<LogSink>>>,
    /// Optional bridge database so bridged 1:1 DMs are handled even when `groupOnly` defaults to true.
    db: Arc<OnceLock<Database>>,
}

impl TwitterGroupClient {
    pub fn new(
        cfg: TwitterConfig,
        general_name: String,
        server_root: String,
        cache_dir: PathBuf,
    ) -> Arc<Self> {
        Self::with_endpoints(
            cfg,
            general_name,
            server_root,
            cache_dir,
            XCHAT_GRAPHQL_BASE.to_string(),
            XCHAT_TON_BASE.to_string(),
            XCHAT_DOWNLOAD_BASE.to_string(),
        )
    }

    pub fn with_endpoints(
        cfg: TwitterConfig,
        general_name: String,
        server_root: String,
        cache_dir: PathBuf,
        graphql_base: String,
        ton_base: String,
        download_base: String,
    ) -> Arc<Self> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        let mut media_builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45));
        if let Some(proxy_url) = cfg.proxy.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(proxy) = reqwest::Proxy::all(proxy_url) {
                builder = builder.proxy(proxy.clone());
                media_builder = media_builder.proxy(proxy);
            }
        }
        let http = builder.build().expect("reqwest client");
        let media_http = media_builder.build().expect("media reqwest client");
        let inner = InnerState {
            ct0: cfg.ct0.trim().to_string(),
            self_user_id: String::new(),
            self_screen_name: cfg.username.trim_start_matches('@').to_string(),
            self_display_name: String::new(),
            public_key_version: cfg.public_key_version.trim().to_string(),
            identity_key: None,
            signing_key: None,
            max_sequence_id: None,
            message_pull_version: 1_788_882_958,
            initialized: false,
            consecutive_errors: 0,
            last_error_key: String::new(),
            ffmpeg: None,
            users: HashMap::new(),
            conversations: HashMap::new(),
            processed_events: HashSet::new(),
            processed_order: VecDeque::new(),
            seq_by_msg: HashMap::new(),
            msg_by_seq: HashMap::new(),
            quote_by_msg: HashMap::new(),
            edit_ctx_by_msg: HashMap::new(),
            tracked_message_ids: VecDeque::new(),
            tracked_message_set: HashSet::new(),
            outgoing_reactions: HashMap::new(),
            pending_events: VecDeque::new(),
            pending_overflow_dropped: 0,
        };
        Arc::new(Self {
            cfg,
            general_name,
            server_root: server_root.trim_end_matches('/').to_string(),
            cache_dir,
            graphql_base: graphql_base.trim_end_matches('/').to_string(),
            ton_base: ton_base.trim_end_matches('/').to_string(),
            download_base: download_base.trim_end_matches('/').to_string(),
            http,
            media_http,
            inner: Arc::new(Mutex::new(inner)),
            stop_tx: Mutex::new(None),
            log_sink: Arc::new(OnceLock::new()),
            db: Arc::new(OnceLock::new()),
        })
    }

    /// Forward warnings and errors of this client to the Telegram log chat.
    /// Takes effect for the background poller too, whenever it is called.
    pub fn attach_log_sink(&self, sink: Arc<LogSink>) {
        let _ = self.log_sink.set(sink);
    }

    /// Attach the bridge database so bridged 1:1 DMs are accepted during polling.
    pub fn attach_database(&self, db: Database) {
        let _ = self.db.set(db);
    }

    async fn prune_media_cache(&self) {
        let ttl_hours = self
            .cfg
            .media_cache_ttl_hours
            .unwrap_or(DEFAULT_MEDIA_CACHE_TTL_HOURS);
        if ttl_hours == 0 {
            return;
        }
        let removed = prune_xchat_media(&self.cache_dir, Duration::from_secs(ttl_hours * 60 * 60)).await;
        if removed > 0 {
            tracing::info!(
                "[TwitterGroupClient] Pruned {removed} cached media file(s) older than {ttl_hours}h"
            );
        }
    }

    async fn log(&self, level: LogLevel, message: impl AsRef<str>) {
        let raw = message.as_ref();
        match self.log_sink.get() {
            Some(sink) => sink.log(level, raw).await,
            None => match level {
                LogLevel::Info => tracing::info!("{raw}"),
                LogLevel::Warn => tracing::warn!("{raw}"),
                LogLevel::Error => tracing::error!("{raw}"),
            },
        }
    }

    async fn xchat_request_json(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<String>,
    ) -> Result<Value> {
        for csrf_attempt in 0..2u8 {
            let ct0 = self.inner.lock().await.ct0.clone();
            let mut req = self
                .http
                .request(method.clone(), url)
                .header("authorization", format!("Bearer {TWITTER_BEARER}"))
                .header("cookie", format!("auth_token={}; ct0={ct0}", self.cfg.auth_token.trim()))
                .header("x-csrf-token", &ct0)
                .header("x-twitter-auth-type", "OAuth2Session")
                .header("x-twitter-active-user", "yes")
                .header("accept", "application/json")
                .header("apollo-require-preflight", "true")
                .header("origin", "https://x.com")
                .header("referer", "https://x.com/")
                .header("user-agent", TWITTER_UA);
            if let Some(ref b) = body {
                req = req
                    .header("content-type", "application/json")
                    .body(b.clone());
            }
            let resp = req.send().await?;
            let mut ct0_updated = false;
            for hv in resp.headers().get_all(reqwest::header::SET_COOKIE) {
                if let Ok(s) = hv.to_str() {
                    if let Some(new_ct0) = extract_ct0_cookie(s) {
                        let mut guard = self.inner.lock().await;
                        if new_ct0 != guard.ct0 {
                            guard.ct0 = new_ct0;
                            ct0_updated = true;
                        }
                    }
                }
            }
            let status = resp.status().as_u16();
            if status == 403 && ct0_updated && csrf_attempt == 0 {
                continue;
            }
            let rate_reset = resp
                .headers()
                .get("x-rate-limit-reset")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let label = url.split('?').next().unwrap_or(url);
            let text = resp.text().await.unwrap_or_default();
            if status == 429 {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let retry_ms = rate_reset
                    .map(|r| (r * 1000).saturating_sub(now_ms).max(5000) + 1500)
                    .unwrap_or(60_000);
                let detail = summarize_error_body(&text);
                return Err(XChatHttpError {
                    status: 429,
                    message: format!(
                        "XChat API rate limited (429) on {label}{}",
                        if detail.is_empty() { String::new() } else { format!(": {detail}") }
                    ),
                    retry_after_ms: Some(retry_ms),
                }
                .into());
            }
            if !(200..300).contains(&status) {
                let detail = summarize_error_body(&text);
                return Err(XChatHttpError {
                    status,
                    message: format!(
                        "XChat API request failed (HTTP {status}) on {label}{}",
                        if detail.is_empty() { String::new() } else { format!(": {detail}") }
                    ),
                    retry_after_ms: None,
                }
                .into());
            }
            let val: Value = serde_json::from_str(&text)?;
            return Ok(val);
        }
        unreachable!()
    }

    async fn fetch_initial_page(&self, max_local_seq: Option<&str>) -> Result<Value> {
        let pull_ver = self.inner.lock().await.message_pull_version;
        let mut vars = json!({
            "query_settings": {
                "conversation_event_limit": 50,
                "inbox_conversation_event_limit": 10,
                "inbox_conversation_limit": 20,
                "user_event_limit": 100
            },
            "message_pull_version": pull_ver,
            "include_all_group_member_user_objects": true,
            "include_participants_results_for_inbox_preview": true,
        });
        if let Some(seq) = max_local_seq {
            vars["max_local_sequence_id"] = json!(seq);
        }
        let features = json!({ "android_profile_dark_images_fetch_enabled": false });
        let url = format!(
            "{}/{}/GetInitialXChatPageQuery?variables={}&features={}",
            self.graphql_base,
            QUERY_GET_INITIAL_PAGE,
            encode_query_component(&vars.to_string()),
            encode_query_component(&features.to_string()),
        );
        let data = self
            .xchat_request_json(reqwest::Method::GET, &url, None)
            .await?;
        let page = data
            .pointer("/data/get_initial_chat_page")
            .cloned()
            .ok_or_else(|| anyhow!("GetInitialXChatPageQuery returned empty get_initial_chat_page"))?;
        Ok(page)
    }

    pub async fn initialize_session(&self, tx: Option<&mpsc::UnboundedSender<ClientEvent>>) -> Result<()> {
        let page = self.fetch_initial_page(None).await?;
        self.process_inbox_page(&page, false, tx).await;
        self.inner.lock().await.initialized = true;
        Ok(())
    }

    pub async fn poll_once(&self, tx: &mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        let (initialized, max_seq) = {
            let guard = self.inner.lock().await;
            (guard.initialized, guard.max_sequence_id.clone())
        };
        if !initialized {
            self.initialize_session(Some(tx)).await?;
            tracing::info!("[TwitterGroupClient] Recovered XChat session");
            return Ok(());
        }
        let page = self.fetch_initial_page(max_seq.as_deref()).await?;
        self.process_inbox_page(&page, true, Some(tx)).await;
        Ok(())
    }

    async fn process_inbox_page(
        &self,
        page: &Value,
        emit_events: bool,
        tx: Option<&mpsc::UnboundedSender<ClientEvent>>,
    ) {
        {
            let mut guard = self.inner.lock().await;
            if let Some(seq) = page.get("max_user_sequence_id").and_then(|v| v.as_str()) {
                advance_seq(&mut guard.max_sequence_id, seq);
            }
            if let Some(v) = page.get("message_pull_version").and_then(|v| v.as_i64()) {
                guard.message_pull_version = v;
            }
        }

        let items: &[Value] = page
            .get("items")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut pending_member_snapshots: Vec<(String, Vec<GenericChatMember>)> = Vec::new();
        let mut pending_member_events: Vec<GenericChatMemberEvent> = Vec::new();
        {
            let mut guard = self.inner.lock().await;
            let mut prev_members_by_conv: HashMap<String, Vec<String>> = HashMap::new();
            let mut updated_convs: Vec<String> = Vec::new();
            for item in items {
                let Some(d) = item.get("conversation_detail") else {
                    continue;
                };
                let Some(conv_id) = d.get("conversation_id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let is_group = d.get("__typename").and_then(|v| v.as_str())
                    == Some("XChatGroupConversationDetail")
                    || conv_id.starts_with('g');
                let mut members = Vec::new();
                for list_key in ["participants_results", "group_members_results"] {
                    if let Some(list) = d.get(list_key).and_then(|v| v.as_array()) {
                        cache_users(&mut guard.users, list);
                        for u in list {
                            if let Some(id) = u.get("rest_id").and_then(|v| v.as_str()) {
                                if !members.iter().any(|m| m == id) {
                                    members.push(id.to_string());
                                }
                            }
                        }
                    }
                }
                let conv = guard
                    .conversations
                    .entry(conv_id.to_string())
                    .or_insert_with(|| ConversationState {
                        is_group,
                        ..Default::default()
                    });
                if is_group {
                    conv.is_group = true;
                }
                if let Some(name) = d
                    .pointer("/group_metadata/group_invite_details/group_name")
                    .and_then(|v| v.as_str())
                {
                    conv.name = Some(name.to_string());
                }
                if !members.is_empty() {
                    prev_members_by_conv
                        .entry(conv_id.to_string())
                        .or_insert_with(|| conv.participant_ids.clone());
                    conv.participant_ids = members;
                    if !updated_convs.iter().any(|c| c == conv_id) {
                        updated_convs.push(conv_id.to_string());
                    }
                }
            }
            if guard.self_user_id.is_empty() {
                infer_self_user_id(&mut guard);
            }
            let self_uid = guard.self_user_id.clone();
            for conv_id in updated_convs {
                let Some(conv) = guard.conversations.get(&conv_id) else {
                    continue;
                };
                let prev = prev_members_by_conv
                    .get(&conv_id)
                    .cloned()
                    .unwrap_or_default();
                let current_ids = conv.participant_ids.clone();
                if prev.is_empty() {
                    let list: Vec<GenericChatMember> = current_ids
                        .iter()
                        .filter(|id| *id != &self_uid)
                        .map(|id| xchat_member_from_cache(&conv_id, id, guard.users.get(id)))
                        .collect();
                    if !list.is_empty() {
                        pending_member_snapshots.push((conv_id, list));
                    }
                } else if emit_events {
                    let prev_set: HashSet<&str> = prev.iter().map(String::as_str).collect();
                    let cur_set: HashSet<&str> = current_ids.iter().map(String::as_str).collect();
                    for id in &current_ids {
                        if id != &self_uid && !prev_set.contains(id.as_str()) {
                            pending_member_events.push(GenericChatMemberEvent {
                                member: xchat_member_from_cache(&conv_id, id, guard.users.get(id)),
                                action: ChatMembershipAction::Join,
                            });
                        }
                    }
                    for id in &prev {
                        if id != &self_uid && !cur_set.contains(id.as_str()) {
                            pending_member_events.push(GenericChatMemberEvent {
                                member: xchat_member_from_cache(&conv_id, id, guard.users.get(id)),
                                action: ChatMembershipAction::Leave,
                            });
                        }
                    }
                }
            }
        }
        if let Some(sender) = tx {
            for (conv_id, members) in pending_member_snapshots {
                let _ = sender.send(ClientEvent::ChatMembers {
                    client_name: "twitter".to_string(),
                    chat_id: conv_id,
                    members,
                });
            }
            for ev in pending_member_events {
                let _ = sender.send(ClientEvent::MemberChanged(ev));
            }
        }

        // Key changes first: a message in this page may already be encrypted
        // under the key version they carry.
        for item in items {
            let Some(conv_id) = item
                .pointer("/conversation_detail/conversation_id")
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if let Some(kcs) = item
                .get("latest_conversation_key_change_events")
                .and_then(|v| v.as_array())
            {
                for raw in kcs {
                    if let Some(mut ev) = raw.as_str().and_then(decode_xchat_encoded_event) {
                        ev.encrypted_contents = None;
                        self.dispatch_decoded_event(conv_id, ev, false, tx).await;
                    }
                }
            }
        }

        self.retry_pending_events(tx).await;

        if let Some(arr) = page.get("encoded_message_events").and_then(|v| v.as_array()) {
            let mut events: Vec<DecodedXChatEvent> = arr
                .iter()
                .filter_map(|v| v.as_str().and_then(decode_xchat_encoded_event))
                .collect();
            events.sort_by_key(|e| (e.sequence_id.parse::<u128>().unwrap_or(0), e.timestamp_ms));
            for ev in events {
                let conv_id = ev.conversation_id.clone();
                self.dispatch_and_track(&conv_id, ev, emit_events, tx).await;
            }
        }

        for item in items {
            let Some(conv_id) = item
                .pointer("/conversation_detail/conversation_id")
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if let Some(msgs) = item.get("latest_message_events").and_then(|v| v.as_array()) {
                let mut events: Vec<DecodedXChatEvent> = msgs
                    .iter()
                    .filter_map(|v| v.as_str().and_then(decode_xchat_encoded_event))
                    .collect();
                events.sort_by_key(|e| e.timestamp_ms);
                for ev in events {
                    self.dispatch_and_track(conv_id, ev, emit_events, tx).await;
                }
            }
        }

        self.report_pending_overflow().await;
    }

    /// Dispatch an event of a polled page, keeping it for a later pass when it
    /// cannot be handled yet.
    async fn dispatch_and_track(
        &self,
        conv_id: &str,
        ev: DecodedXChatEvent,
        emit_events: bool,
        tx: Option<&mpsc::UnboundedSender<ClientEvent>>,
    ) {
        if self.dispatch_decoded_event(conv_id, ev.clone(), emit_events, tx).await
            == EventOutcome::Retry
        {
            self.remember_pending_event(conv_id, ev).await;
        }
    }

    /// Keep an event that could not be opened for a later pass. An event that
    /// does not fit is counted, not settled: a page that carries it again can
    /// still queue it once the queue drains.
    async fn remember_pending_event(&self, conv_id: &str, ev: DecodedXChatEvent) {
        let key = event_key(&ev);
        let mut guard = self.inner.lock().await;
        if guard
            .pending_events
            .iter()
            .any(|p| event_key(&p.event) == key)
        {
            return;
        }
        if guard.pending_events.len() >= MAX_PENDING_EVENTS {
            guard.pending_overflow_dropped += 1;
            return;
        }
        guard.pending_events.push_back(PendingEvent {
            conv_id: conv_id.to_string(),
            event: ev,
            attempts: 0,
        });
    }

    /// Report the events this page could not queue, once per page.
    async fn report_pending_overflow(&self) {
        let dropped = {
            let mut guard = self.inner.lock().await;
            std::mem::take(&mut guard.pending_overflow_dropped)
        };
        if dropped > 0 {
            self.log(
                LogLevel::Error,
                format!(
                    "[TwitterGroupClient] Dropped {dropped} XChat event(s) this page: {MAX_PENDING_EVENTS} events are already waiting for a conversation key"
                ),
            )
            .await;
        }
    }

    /// Retry events that could not be opened earlier; the key they need may
    /// have arrived since. The queue lives in memory and the poll cursor has
    /// already moved past these events, so a restart loses them.
    async fn retry_pending_events(&self, tx: Option<&mpsc::UnboundedSender<ClientEvent>>) {
        if tx.is_none() {
            return;
        }
        let pending = {
            let mut guard = self.inner.lock().await;
            std::mem::take(&mut guard.pending_events)
        };
        for mut entry in pending {
            let outcome = self
                .dispatch_decoded_event(&entry.conv_id, entry.event.clone(), true, tx)
                .await;
            if outcome != EventOutcome::Retry {
                continue;
            }
            entry.attempts += 1;
            if entry.attempts >= MAX_EVENT_RETRIES {
                // Settle the event, or every page that carries it again would
                // start the retries over and repeat this error.
                mark_event_processed(&mut *self.inner.lock().await, &entry.event);
                self.log(
                    LogLevel::Error,
                    format!(
                        "[TwitterGroupClient] Dropping XChat event {} in {} after {MAX_EVENT_RETRIES} retries: no conversation key or undecryptable contents",
                        event_key(&entry.event), entry.conv_id
                    ),
                )
                .await;
                continue;
            }
            // The queue was taken whole above and nothing else fills it while
            // this loop runs, so every entry still fits.
            self.inner.lock().await.pending_events.push_back(entry);
        }
    }

    async fn dispatch_decoded_event(
        &self,
        conv_id: &str,
        ev: DecodedXChatEvent,
        emit_events: bool,
        tx: Option<&mpsc::UnboundedSender<ClientEvent>>,
    ) -> EventOutcome {
        if conv_id.is_empty() {
            return EventOutcome::Handled;
        }
        let maybe_encrypted = {
            let mut guard = self.inner.lock().await;
            if !ev.sequence_id.is_empty() {
                advance_seq(&mut guard.max_sequence_id, &ev.sequence_id);
                if !ev.message_id.is_empty() && ev.message_id != ev.sequence_id {
                    track_message(&mut guard, &ev.message_id);
                    guard
                        .seq_by_msg
                        .insert(ev.message_id.clone(), ev.sequence_id.clone());
                    guard
                        .msg_by_seq
                        .insert(ev.sequence_id.clone(), ev.message_id.clone());
                }
            }
            if guard.public_key_version.is_empty() && ev.sender_id == guard.self_user_id {
                if let Some(v) = &ev.signature_public_key_version {
                    guard.public_key_version = v.clone();
                }
            }
            let self_uid = guard.self_user_id.clone();
            let id_key = guard.identity_key.clone();
            let conv = guard
                .conversations
                .entry(conv_id.to_string())
                .or_insert_with(|| ConversationState {
                    is_group: conv_id.starts_with('g'),
                    ..Default::default()
                });
            if let Some(tok) = &ev.conversation_token {
                conv.conversation_token = Some(tok.clone());
            }
            if let Some((ref ver, ref entries)) = ev.key_change {
                if !conv.keys.contains_key(ver) {
                    if let (Some((_, ek_b64, _)), Some(sk)) = (
                        entries.iter().find(|(uid, _, _)| uid == &self_uid),
                        id_key.as_ref(),
                    ) {
                        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(ek_b64) {
                            if let Some(unwrapped) = unwrap_conversation_key(&raw, sk) {
                                if let Ok(k32) = <[u8; 32]>::try_from(unwrapped.as_slice()) {
                                    conv.keys.insert(ver.clone(), k32);
                                    conv.latest_key_version = Some(ver.clone());
                                }
                            }
                        }
                    }
                } else {
                    conv.latest_key_version = Some(ver.clone());
                }
            }

            let is_plaintext_event = ev.is_message_create
                && ev.encrypted_contents.is_some()
                && ev.conversation_key_version.is_none()
                && ev.contents_encryption_version == 0;
            if is_plaintext_event && conv.keys.is_empty() {
                conv.is_unencrypted = true;
            }

            let dedupe_key = if !ev.sequence_id.is_empty() {
                ev.sequence_id.clone()
            } else {
                ev.message_id.clone()
            };
            if dedupe_key.is_empty()
                || guard.processed_events.contains(&dedupe_key)
                || guard.processed_events.contains(&ev.message_id)
            {
                return EventOutcome::Handled;
            }

            if !emit_events || ev.sender_id == guard.self_user_id {
                mark_event_processed(&mut guard, &ev);
                return EventOutcome::Handled;
            }
            let (mut should_handle, is_group, c_key) = {
                let conv = guard.conversations.get(conv_id).unwrap();
                let should_handle = if let Some(ids) = &self.cfg.conversation_ids {
                    if !ids.is_empty() {
                        let norm = normalize_xchat_conversation_id(conv_id);
                        ids.iter()
                            .any(|i| normalize_xchat_conversation_id(i) == norm)
                    } else {
                        !self.cfg.group_only.unwrap_or(true) || conv.is_group
                    }
                } else {
                    !self.cfg.group_only.unwrap_or(true) || conv.is_group
                };
                let c_key = ev
                    .conversation_key_version
                    .as_deref()
                    .and_then(|v| conv.keys.get(v).copied())
                    .or_else(|| {
                        conv.latest_key_version
                            .as_deref()
                            .and_then(|v| conv.keys.get(v).copied())
                    })
                    .or_else(|| conv.keys.values().next().copied());
                (should_handle, conv.is_group, c_key)
            };
            let explicit_ids = self
                .cfg
                .conversation_ids
                .as_ref()
                .is_some_and(|ids| !ids.is_empty());
            if !should_handle && !explicit_ids && !is_group {
                if let Some(db) = self.db.get() {
                    if db
                        .get_bridged_chats("twitter", conv_id)
                        .await
                        .is_ok_and(|peers| !peers.is_empty())
                    {
                        should_handle = true;
                    }
                }
            }
            if !should_handle {
                mark_event_processed(&mut guard, &ev);
                return EventOutcome::Handled;
            }
            match (ev.encrypted_contents.clone(), c_key) {
                (Some(raw), _) if is_plaintext_event => Some((raw, None)),
                (Some(enc), Some(ck)) => Some((enc, Some(ck))),
                // Key changes and other event kinds carry no message contents.
                (None, _) if !ev.is_message_create => {
                    mark_event_processed(&mut guard, &ev);
                    return EventOutcome::Handled;
                }
                // A message whose contents or conversation key has not arrived yet:
                // keep it for a later pass instead of dropping it for good.
                _ => return EventOutcome::Retry,
            }
        };

        let Some((payload_bytes, maybe_c_key)) = maybe_encrypted else {
            return EventOutcome::Retry;
        };
        let (decrypted, media_keys) = match maybe_c_key {
                Some(c_key) => {
                    let msg_key = derive_message_key(&c_key, &ev.sender_id, &ev.message_id);
                    let declares_msg_key = ev.contents_encryption_version >= 1;
                    let (pt, uses_msg_key) = if declares_msg_key {
                        match decrypt_with_secretbox(&payload_bytes, &msg_key) {
                            Some(pt) => (pt, true),
                            None => match decrypt_with_secretbox(&payload_bytes, &c_key) {
                                Some(pt) => (pt, false),
                                None => return EventOutcome::Retry,
                            },
                        }
                    } else {
                        match decrypt_with_secretbox(&payload_bytes, &c_key) {
                            Some(pt) => (pt, false),
                            None => match decrypt_with_secretbox(&payload_bytes, &msg_key) {
                                Some(pt) => (pt, true),
                                None => return EventOutcome::Retry,
                            },
                        }
                    };
                    (pt, Some((c_key, uses_msg_key.then_some(msg_key))))
                }
                None => (payload_bytes, None),
            };

        // The contents are open, so the event is settled: whatever happens next
        // (edit, reaction, message) must not be delivered a second time.
        mark_event_processed(&mut *self.inner.lock().await, &ev);

        let Some(tx) = tx else {
            return EventOutcome::Handled;
        };

        if let Some(edit) = decode_edit_contents(&decrypted) {
            self.handle_incoming_edit(conv_id, &ev, edit, tx).await;
            return EventOutcome::Handled;
        }
        if let Some(react) = decode_reaction_contents(&decrypted) {
            let guard = self.inner.lock().await;
            if let Some(target_mid) = guard.msg_by_seq.get(&react.target_sequence_id) {
                let u = guard.users.get(&ev.sender_id);
                let _ = tx.send(ClientEvent::Reaction(GenericMessageReaction {
                    client_name: "twitter".to_string(),
                    chat_id: conv_id.to_string(),
                    message_id: target_mid.clone(),
                    reaction: react.emoji,
                    is_retracted: if react.is_removal { Some(true) } else { None },
                    user_id: Some(ev.sender_id.clone()),
                    user_display_name: Some(
                        u.and_then(|x| x.name.clone().or_else(|| x.screen_name.clone()))
                            .unwrap_or_else(|| ev.sender_id.clone()),
                    ),
                    ..Default::default()
                }));
            }
            return EventOutcome::Handled;
        }

        let Ok(contents) = decode_plaintext_message_contents(&decrypted) else {
            self.log(
                LogLevel::Warn,
                format!(
                    "[TwitterGroupClient] Dropping XChat message {} in {}: contents are not a message",
                    ev.message_id, conv_id
                ),
            )
            .await;
            return EventOutcome::Handled;
        };
        let mut trimmed_text = match &contents.forwarded_text {
            Some(ft) => format!("{}\n\n{}", ft.trim(), contents.text.trim())
                .trim()
                .to_string(),
            None => contents.text.trim().to_string(),
        };
        for link in &contents.links {
            if !trimmed_text.contains(link) {
                if trimmed_text.is_empty() {
                    trimmed_text = link.clone();
                } else {
                    trimmed_text = format!("{trimmed_text}\n{link}");
                }
            }
        }

        let mut media_list = Vec::new();
        let mut notes = Vec::new();
        let mut media_errors: Vec<String> = Vec::new();
        for att in &contents.media_attachments {
            if att.media_type.unwrap_or(XCHAT_MEDIA_TYPE_IMAGE) != XCHAT_MEDIA_TYPE_IMAGE {
                notes.push("[不支持的附件]".to_string());
                continue;
            }
            match self
                .fetch_incoming_media(
                    conv_id,
                    &ev.message_id,
                    att,
                    media_keys.as_ref().map(|(ck, _)| ck),
                    media_keys.as_ref().and_then(|(_, mk)| mk.as_ref()),
                )
                .await
            {
                Ok(m) => media_list.push(m),
                Err(err) => {
                    media_errors.push(format!("{err:#}"));
                    notes.push("[图片获取失败]".to_string());
                }
            }
        }
        if !media_errors.is_empty() {
            self.log(
                LogLevel::Warn,
                format!(
                    "[TwitterGroupClient] {} attachment(s) of XChat message {} in {} could not be fetched: {}",
                    media_errors.len(),
                    ev.message_id,
                    conv_id,
                    media_errors.join("; ")
                ),
            )
            .await;
        }
        if trimmed_text.is_empty() && media_list.is_empty() && notes.is_empty() {
            return EventOutcome::Handled;
        }

        let (
            sender_handle,
            sender_display,
            sender_link,
            sender_avatar,
            reply_mid,
            reply_uid,
            reply_name,
            reply_link,
        ) = {
            let mut guard = self.inner.lock().await;
            let u = guard.users.get(&ev.sender_id);
            let handle = u
                .and_then(|x| x.screen_name.clone())
                .unwrap_or_else(|| ev.sender_id.clone());
            let display = u
                .and_then(|x| x.name.clone().or_else(|| x.screen_name.clone()))
                .unwrap_or_else(|| ev.sender_id.clone());
            let link = u
                .and_then(|x| x.screen_name.as_ref())
                .map(|s| format!("https://x.com/{s}"));
            let avatar = u.and_then(|x| x.avatar_url.clone());

            let reply_mid = contents.reply_message_id.clone().or_else(|| {
                contents
                    .reply_sequence_id
                    .as_deref()
                    .and_then(|seq| guard.msg_by_seq.get(seq).cloned())
            });
            let reply_uid = contents.reply_sender_id.clone().or_else(|| {
                reply_mid
                    .as_deref()
                    .and_then(|m| guard.quote_by_msg.get(m).map(|(uid, _)| uid.clone()))
            });
            let reply_name = reply_uid.as_deref().and_then(|uid| {
                guard
                    .users
                    .get(uid)
                    .and_then(|x| x.name.clone().or_else(|| x.screen_name.clone()))
            });
            let reply_link = reply_uid.as_deref().and_then(|uid| {
                guard
                    .users
                    .get(uid)
                    .and_then(|x| x.screen_name.as_ref())
                    .map(|s| format!("https://x.com/{s}"))
            });
            track_message(&mut guard, &ev.message_id);
            guard
                .quote_by_msg
                .insert(ev.message_id.clone(), (ev.sender_id.clone(), trimmed_text.clone()));
            (handle, display, link, avatar, reply_mid, reply_uid, reply_name, reply_link)
        };

        let first_media = media_list.first().cloned();
        let extra_media: Vec<GenericMedia> = media_list.into_iter().skip(1).collect();
        let mut prefix_parts = Vec::new();
        if contents.forwarded_text.is_some() {
            prefix_parts.push("[转发]".to_string());
        }
        prefix_parts.extend(notes);
        let first_prefix = if prefix_parts.is_empty() {
            None
        } else {
            Some(format!("{} ", prefix_parts.join(" ")))
        };
        let first_media_prefix = first_media.as_ref().map(|m| {
            if m.media_type == MediaType::Photo {
                "[图片] ".to_string()
            } else {
                "[文件] ".to_string()
            }
        });

        let gm = GenericMessage {
            client_name: "twitter".to_string(),
            text: trimmed_text,
            user_id: ev.sender_id.clone(),
            user_handle: Some(sender_handle),
            user_display_name: Some(sender_display),
            user_link: sender_link,
            user_avatar_url: sender_avatar,
            chat_id: conv_id.to_string(),
            message_id: ev.message_id.clone(),
            unix_date: Some(ev.timestamp_ms / 1000),
            media: first_media.clone(),
            extra_media,
            bridging_prefix: first_prefix.clone(),
            media_bridging_prefix: first_media_prefix.clone(),
            message_id_replied: reply_mid,
            user_id_replied: reply_uid,
            user_name_replied: reply_name,
            user_link_replied: reply_link,
            ..Default::default()
        };
        {
            let mut guard = self.inner.lock().await;
            track_message(&mut guard, &ev.message_id);
            guard.edit_ctx_by_msg.insert(
                ev.message_id.clone(),
                EditContext {
                    sender_id: ev.sender_id,
                    bridging_prefix: first_prefix,
                    media_bridging_prefix: first_media_prefix,
                    media: first_media.map(|m| GenericMedia {
                        raw_data: None,
                        ..m
                    }),
                    link_suffix: String::new(),
                },
            );
        }
        let _ = tx.send(ClientEvent::Message(gm));
        EventOutcome::Handled
    }

    async fn handle_incoming_edit(
        &self,
        conv_id: &str,
        ev: &DecodedXChatEvent,
        edit: XChatEditContents,
        tx: &mpsc::UnboundedSender<ClientEvent>,
    ) {
        let (target_mid, ctx, handle, display) = {
            let guard = self.inner.lock().await;
            let target_mid = edit.target_message_id.clone().or_else(|| {
                edit.target_sequence_id
                    .as_deref()
                    .and_then(|s| guard.msg_by_seq.get(s).cloned())
            });
            let Some(mid) = target_mid else {
                return;
            };
            let Some(ctx) = guard.edit_ctx_by_msg.get(&mid).cloned() else {
                return;
            };
            if ctx.sender_id != ev.sender_id {
                return;
            }
            let u = guard.users.get(&ev.sender_id);
            let handle = u
                .and_then(|x| x.screen_name.clone())
                .unwrap_or_else(|| ev.sender_id.clone());
            let display = u
                .and_then(|x| x.name.clone().or_else(|| x.screen_name.clone()))
                .unwrap_or_else(|| ev.sender_id.clone());
            (mid, ctx, handle, display)
        };
        let gm = GenericMessage {
            client_name: "twitter".to_string(),
            text: edit.updated_text.trim().to_string(),
            user_id: ev.sender_id.clone(),
            user_handle: Some(handle),
            user_display_name: Some(display),
            chat_id: conv_id.to_string(),
            message_id: target_mid,
            media: ctx.media,
            bridging_prefix: ctx.bridging_prefix,
            media_bridging_prefix: ctx.media_bridging_prefix,
            unix_date: Some(ev.timestamp_ms / 1000),
            ..Default::default()
        };
        let _ = tx.send(ClientEvent::EditMessage(gm));
    }

    async fn fetch_incoming_media(
        &self,
        conv_id: &str,
        message_id: &str,
        att: &XChatMediaAttachment,
        c_key: Option<&[u8; 32]>,
        message_key: Option<&[u8; 32]>,
    ) -> Result<GenericMedia> {
        let max_bytes = self.cfg.max_media_bytes.unwrap_or(20 * 1024 * 1024);
        let ct0 = self.inner.lock().await.ct0.clone();
        let url = format!(
            "{}/{}/{}",
            self.download_base,
            encode_ton_path(conv_id),
            encode_ton_path(&att.media_hash_key)
        );
        let resp = self
            .http
            .get(&url)
            .header("authorization", format!("Bearer {TWITTER_BEARER}"))
            .header("cookie", format!("auth_token={}; ct0={ct0}", self.cfg.auth_token.trim()))
            .header("x-csrf-token", &ct0)
            .header("user-agent", TWITTER_UA)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("media download failed HTTP {}", resp.status()));
        }
        let downloaded = resp.bytes().await?;
        if downloaded.len() > max_bytes + 1024 * 512 {
            return Err(anyhow!("media exceeds limit"));
        }

        let att_id = att
            .own_attachment_id
            .clone()
            .unwrap_or_else(|| {
                if att.key_index > 0 {
                    format!("{message_id}#{}", att.key_index)
                } else {
                    message_id.to_string()
                }
            });
        let plaintext = if let Some(ck) = c_key {
            message_key
                .and_then(|mk| decrypt_secret_stream(&downloaded, &derive_attachment_key(mk, &att_id)))
                .or_else(|| decrypt_secret_stream(&downloaded, ck))
                .ok_or_else(|| anyhow!("media decryption failed"))?
        } else {
            downloaded.to_vec()
        };

        if let Some(expected_sha) = &att.plaintext_sha256 {
            let mut h = Sha256::new();
            h.update(&plaintext);
            if h.finalize().as_slice() != expected_sha.as_slice() {
                return Err(anyhow!("plaintext sha256 mismatch"));
            }
        }
        let mime_type = sniff_media_mime(&plaintext, att.filename.as_deref());
        let token = store_xchat_media(&self.cache_dir, &plaintext).await?;
        let ext = mime_guess::get_mime_extensions_str(&mime_type)
            .and_then(|e| e.first().copied())
            .unwrap_or("bin");
        Ok(GenericMedia {
            media_type: if mime_type.starts_with("image/") {
                MediaType::Photo
            } else {
                MediaType::File
            },
            url: format!("{}/xmedia/{token}.{ext}", self.server_root),
            thumbnail: None,
            mime_type,
            filename: att.filename.clone(),
            size: plaintext.len() as u64,
            width: att.width,
            height: att.height,
            telegram_file_id: None,
            is_animation: None,
            raw_data: Some(plaintext),
        })
    }

    async fn upload_xchat_media(
        &self,
        conversation_id: &str,
        message_id: &str,
        encrypted: &[u8],
    ) -> Result<String> {
        let init_body = json!({
            "operationName": "InitializeXChatMediaUploadMutation",
            "variables": {
                "conversation_id": conversation_id,
                "message_id": message_id,
                "total_bytes": encrypted.len().to_string(),
            },
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": QUERY_INIT_UPLOAD } }
        });
        let init_res = self
            .xchat_request_json(
                reqwest::Method::POST,
                &format!("{}/{}/InitializeXChatMediaUploadMutation", self.graphql_base, QUERY_INIT_UPLOAD),
                Some(init_body.to_string()),
            )
            .await?;
        if let Some(errs) = init_res.get("errors").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
            return Err(anyhow!("InitializeXChatMediaUploadMutation errors: {errs:?}"));
        }
        let init = init_res
            .pointer("/data/xchat_initialize_media_upload")
            .ok_or_else(|| anyhow!("upload init returned empty"))?;
        if let Some(err_val) = init.get("upload_error").filter(|v| !v.is_null()) {
            return Err(anyhow!("upload refused: {err_val}"));
        }
        let resume_url = init
            .get("resume_upload_url")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with('/'))
            .ok_or_else(|| anyhow!("missing resume_upload_url"))?;
        let media_hash_key = init
            .get("media_hash_key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing media_hash_key"))?
            .to_string();
        let resume_id = init
            .get("resume_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing resume_id"))?;

        let ct0 = self.inner.lock().await.ct0.clone();
        let mut num_parts = 0usize;
        for chunk in encrypted.chunks(UPLOAD_PART_BYTES) {
            let part_url = format!("{}{}&partNumber={num_parts}", self.ton_base, resume_url);
            let resp = self
                .http
                .post(&part_url)
                .header("authorization", format!("Bearer {TWITTER_BEARER}"))
                .header("cookie", format!("auth_token={}; ct0={ct0}", self.cfg.auth_token.trim()))
                .header("x-csrf-token", &ct0)
                .header("accept", "*/*")
                .header("origin", "https://x.com")
                .header("referer", "https://x.com/")
                .header("content-type", "application/octet-stream")
                .header("user-agent", TWITTER_UA)
                .body(chunk.to_vec())
                .send()
                .await?;
            let status = resp.status();
            if status.as_u16() > 204 {
                let err_body = resp.text().await.unwrap_or_default();
                return Err(anyhow!(
                    "upload part {num_parts} failed HTTP {status}: {}",
                    err_body.chars().take(200).collect::<String>()
                ));
            }
            num_parts += 1;
        }

        let fin_body = json!({
            "operationName": "FinalizeXChatMediaUploadMutation",
            "variables": {
                "conversation_id": conversation_id,
                "message_id": message_id,
                "media_hash_key": media_hash_key,
                "resume_id": resume_id,
                "num_parts": num_parts.to_string(),
                "ttl_msec": Value::Null,
            },
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": QUERY_FINALIZE_UPLOAD } }
        });
        let fin_res = self
            .xchat_request_json(
                reqwest::Method::POST,
                &format!("{}/{}/FinalizeXChatMediaUploadMutation", self.graphql_base, QUERY_FINALIZE_UPLOAD),
                Some(fin_body.to_string()),
            )
            .await?;
        if let Some(errs) = fin_res.get("errors").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
            return Err(anyhow!("FinalizeXChatMediaUploadMutation errors: {errs:?}"));
        }
        if let Some(err_val) = fin_res
            .pointer("/data/xchat_finalize_media_upload/upload_error")
            .filter(|v| !v.is_null())
        {
            return Err(anyhow!("upload not finalized: {err_val}"));
        }
        Ok(media_hash_key)
    }

    async fn build_link_attachment(
        &self,
        raw_url: &str,
        conv_id: &str,
        message_id: &str,
        msg_key: &[u8; 32],
    ) -> XChatOutgoingAttachment {
        static POST_RE: OnceLock<Regex> = OnceLock::new();
        let post_re = POST_RE.get_or_init(|| {
            Regex::new(r"(?i)^https?://(?:www\.|mobile\.)?(?:x\.com|twitter\.com)/(?:i/web|[A-Za-z0-9_]+)/status/(\d+)")
                .unwrap()
        });
        if let Some(cap) = post_re.captures(raw_url) {
            return XChatOutgoingAttachment::Post {
                rest_id: Some(cap[1].to_string()),
                post_url: Some(raw_url.to_string()),
                attachment_id: Some(message_id.to_string()),
            };
        }
        let (title, banner_url, favicon_url) = self.fetch_link_metadata(raw_url).await;
        let banner_image = match banner_url {
            Some(ref u) => self.upload_preview_image(u, conv_id, message_id, msg_key).await,
            None => None,
        };
        let favicon_image = match favicon_url {
            Some(ref u) if banner_url.as_deref() != Some(u.as_str()) => {
                self.upload_preview_image(u, conv_id, message_id, msg_key).await
            }
            _ => None,
        };
        XChatOutgoingAttachment::Url {
            url: raw_url.to_string(),
            display_title: title,
            banner_image,
            favicon_image,
            attachment_id: Some(message_id.to_string()),
        }
    }

    async fn safe_fetch_external(
        &self,
        raw_url: &str,
        accept: &str,
        max_bytes: usize,
        truncate: bool,
    ) -> Option<(String, String, Vec<u8>)> {
        let mut current = raw_url.to_string();
        for _ in 0..4 {
            let parsed = url::Url::parse(&current).ok()?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return None;
            }
            let host = parsed.host_str()?;
            if is_private_or_local_host(host) {
                return None;
            }
            if let Ok(addrs) = tokio::net::lookup_host((host, parsed.port_or_known_default().unwrap_or(80))).await {
                let list: Vec<_> = addrs.collect();
                if list.is_empty() || list.iter().any(|a| is_private_ip(a.ip())) {
                    return None;
                }
            } else {
                return None;
            }
            let resp = self
                .http
                .get(&current)
                .header("accept", accept)
                .header("user-agent", TWITTER_UA)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .ok()?;
            if resp.status().is_redirection() {
                let loc = resp.headers().get(reqwest::header::LOCATION)?.to_str().ok()?;
                current = parsed.join(loc).ok()?.to_string();
                continue;
            }
            if !resp.status().is_success() {
                return None;
            }
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let bytes = resp.bytes().await.ok()?;
            if bytes.len() > max_bytes {
                if truncate {
                    return Some((current, ct, bytes[..max_bytes].to_vec()));
                }
                return None;
            }
            return Some((current, ct, bytes.to_vec()));
        }
        None
    }

    async fn fetch_link_metadata(&self, url: &str) -> (Option<String>, Option<String>, Option<String>) {
        let Some((final_url, ct, bytes)) = self
            .safe_fetch_external(
                url,
                "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1",
                LINK_PREVIEW_MAX_HTML_BYTES,
                true,
            )
            .await
        else {
            return (None, None, None);
        };
        if !ct.to_ascii_lowercase().contains("html") {
            return (None, None, None);
        }
        let html = String::from_utf8_lossy(&bytes);
        let doc = Html::parse_document(&html);
        let base = url::Url::parse(&final_url).ok();
        let resolve = |raw: Option<String>| -> Option<String> {
            let r = raw?;
            base.as_ref().and_then(|b| b.join(r.trim()).ok()).map(|u| u.to_string())
        };
        let meta = |sel: &str| -> Option<String> {
            let selector = Selector::parse(sel).ok()?;
            doc.select(&selector)
                .next()?
                .value()
                .attr("content")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let title = meta(r#"meta[property="og:title"]"#)
            .or_else(|| meta(r#"meta[name="twitter:title"]"#))
            .or_else(|| {
                let s = Selector::parse("title").ok()?;
                let t: String = doc.select(&s).next()?.text().collect();
                let clean = t.split_whitespace().collect::<Vec<_>>().join(" ");
                if clean.is_empty() { None } else { Some(clean) }
            })
            .map(|t| t.chars().take(200).collect::<String>());
        let banner = resolve(
            meta(r#"meta[property="og:image"]"#)
                .or_else(|| meta(r#"meta[property="og:image:secure_url"]"#))
                .or_else(|| meta(r#"meta[name="twitter:image"]"#)),
        );
        let favicon = resolve(
            Selector::parse("link[rel][href]")
                .ok()
                .and_then(|s| {
                    doc.select(&s).find_map(|el| {
                        let rel = el.value().attr("rel")?.to_ascii_lowercase();
                        if rel.split_whitespace().any(|tok| tok == "icon" || tok.contains("apple-touch-icon")) {
                            el.value().attr("href").map(ToOwned::to_owned)
                        } else {
                            None
                        }
                    })
                }),
        );
        (title, banner, favicon)
    }

    async fn upload_preview_image(
        &self,
        image_url: &str,
        conv_id: &str,
        message_id: &str,
        msg_key: &[u8; 32],
    ) -> Option<XChatOutgoingUrlImage> {
        let (_, _, bytes) = self
            .safe_fetch_external(image_url, "image/*,*/*;q=0.1", LINK_PREVIEW_MAX_IMAGE_BYTES, false)
            .await?;
        let mime = sniff_media_mime(&bytes, None);
        if !UPLOADABLE_MIMES.contains(&mime.as_str()) {
            return None;
        }
        let dims = probe_image_size(&bytes);
        let encrypted = encrypt_secret_stream(&bytes, &derive_attachment_key(msg_key, message_id));
        let hash_key = self.upload_xchat_media(conv_id, message_id, &encrypted).await.ok()?;
        let ext = mime_guess::get_mime_extensions_str(&mime)
            .and_then(|e| e.first().copied())
            .unwrap_or("bin");
        Some(XChatOutgoingUrlImage {
            media_hash_key: hash_key,
            filesize_bytes: encrypted.len() as i64,
            filename: format!("preview.{ext}"),
            width: dims.map(|(w, _)| w as i64),
            height: dims.map(|(_, h)| h as i64),
        })
    }

    async fn send_encrypted_contents(
        &self,
        params: SendEncryptedParams<'_>,
    ) -> Result<Option<DecodedXChatEvent>> {
        let SendEncryptedParams {
            chat_id,
            message_id,
            plaintext,
            key_version,
            c_key,
            with_franking,
            should_notify,
            extra_variables,
        } = params;
        let (self_uid, pub_key_ver, signing_key, conv_token) = {
            let guard = self.inner.lock().await;
            let sk = guard
                .signing_key
                .clone()
                .ok_or_else(|| anyhow!("TwitterGroupClient requires signingPrivateKey"))?;
            if guard.public_key_version.is_empty() || guard.self_user_id.is_empty() {
                return Err(anyhow!("TwitterGroupClient selfUserId/publicKeyVersion not resolved"));
            }
            let tok = guard
                .conversations
                .get(chat_id)
                .and_then(|c| c.conversation_token.clone());
            (
                guard.self_user_id.clone(),
                guard.public_key_version.clone(),
                sk,
                tok,
            )
        };
        let msg_key = derive_message_key(c_key, &self_uid, message_id);
        let encrypted = encrypt_with_secretbox(plaintext, &msg_key)?;
        let franking = if with_franking {
            Some(build_franking_data(plaintext, c_key, message_id, chat_id)?)
        } else {
            None
        };
        let encoded_event = encode_message_create_event(
            &encrypted,
            key_version,
            franking.as_ref().map(|(t, n)| (t.as_slice(), n.as_slice())),
            should_notify,
        );
        let encoded_sig = sign_and_encode_message_event_signature(
            message_id,
            &self_uid,
            chat_id,
            key_version,
            &encrypted,
            &pub_key_ver,
            &signing_key,
        );
        let mut vars = json!({
            "conversation_id": chat_id,
            "message_id": message_id,
            "encoded_message_create_event": encoded_event,
            "encoded_message_event_signature": encoded_sig,
        });
        if let Some(tok) = conv_token {
            vars["conversation_token"] = json!(tok);
        }
        if let Some(Value::Object(extra)) = extra_variables {
            if let Some(obj) = vars.as_object_mut() {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        let body = json!({ "variables": vars.to_string() }).to_string();
        let res = self
            .xchat_request_json(
                reqwest::Method::POST,
                &format!("{}/{}/SendMessageCreateMutation", self.graphql_base, QUERY_SEND_MESSAGE),
                Some(body),
            )
            .await?;
        let decoded = res
            .pointer("/data/xchat_send_create_message_event/encoded_message_event")
            .and_then(|v| v.as_str())
            .and_then(decode_xchat_encoded_event);
        {
            let mut guard = self.inner.lock().await;
            let returned_id = decoded
                .as_ref()
                .map(|d| d.message_id.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| message_id.to_string());
            if let Some(seq) = decoded
                .as_ref()
                .map(|d| d.sequence_id.as_str())
                .filter(|s| !s.is_empty())
            {
                mark_processed(&mut guard, seq);
                track_message(&mut guard, &returned_id);
                guard.seq_by_msg.insert(returned_id.clone(), seq.to_string());
                guard.msg_by_seq.insert(seq.to_string(), returned_id.clone());
            }
            mark_processed(&mut guard, &returned_id);
        }
        Ok(decoded)
    }

    async fn send_unencrypted_contents(
        &self,
        chat_id: &str,
        message_id: &str,
        plaintext: &[u8],
        should_notify: bool,
        extra_variables: Option<&serde_json::Value>,
    ) -> Result<Option<DecodedXChatEvent>> {
        let conv_token = {
            let guard = self.inner.lock().await;
            guard
                .conversations
                .get(chat_id)
                .and_then(|c| c.conversation_token.clone())
        };
        let encoded_event = encode_unencrypted_message_create_event(plaintext, should_notify);
        let mut vars = json!({
            "conversation_id": chat_id,
            "message_id": message_id,
            "encoded_message_create_event": encoded_event,
        });
        if let Some(tok) = conv_token {
            vars["conversation_token"] = json!(tok);
        }
        if let Some(Value::Object(extra)) = extra_variables {
            if let Some(obj) = vars.as_object_mut() {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        let body = json!({ "variables": vars.to_string() }).to_string();
        let res = self
            .xchat_request_json(
                reqwest::Method::POST,
                &format!("{}/{}/SendMessageCreateMutation", self.graphql_base, QUERY_SEND_MESSAGE),
                Some(body),
            )
            .await?;
        let decoded = res
            .pointer("/data/xchat_send_create_message_event/encoded_message_event")
            .and_then(|v| v.as_str())
            .and_then(decode_xchat_encoded_event);
        {
            let mut guard = self.inner.lock().await;
            let returned_id = decoded
                .as_ref()
                .map(|d| d.message_id.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| message_id.to_string());
            if let Some(seq) = decoded
                .as_ref()
                .map(|d| d.sequence_id.as_str())
                .filter(|s| !s.is_empty())
            {
                mark_processed(&mut guard, seq);
                guard.seq_by_msg.insert(returned_id.clone(), seq.to_string());
                guard.msg_by_seq.insert(seq.to_string(), returned_id.clone());
            }
            mark_processed(&mut guard, &returned_id);
        }
        Ok(decoded)
    }
}

#[async_trait]
impl GenericClient for TwitterGroupClient {
    fn name(&self) -> &'static str {
        "twitter"
    }

    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        if self.cfg.auth_token.trim().is_empty() || self.cfg.ct0.trim().is_empty() {
            return Ok(());
        }
        {
            let mut guard = self.inner.lock().await;
            if !self.cfg.identity_private_key.trim().is_empty() {
                guard.identity_key = Some(import_p256_secret_key(&self.cfg.identity_private_key)?);
            }
            if !self.cfg.signing_private_key.trim().is_empty() {
                guard.signing_key = Some(import_p256_secret_key(&self.cfg.signing_private_key)?);
            }
            for (conv_id, entry) in &self.cfg.conversation_keys {
                let norm_id = normalize_xchat_conversation_id(conv_id);
                if let Ok(raw) = parse_raw_key_bytes(&entry.key) {
                    if let Ok(k32) = <[u8; 32]>::try_from(raw.as_slice()) {
                        let conv = guard
                            .conversations
                            .entry(norm_id.clone())
                            .or_insert_with(|| ConversationState {
                                is_group: norm_id.starts_with('g'),
                                ..Default::default()
                            });
                        conv.keys.insert(entry.version.clone(), k32);
                        conv.latest_key_version = Some(entry.version.clone());
                    }
                }
            }
        }

        let ffmpeg = probe_ffmpeg(self.cfg.ffmpeg_path.as_deref().unwrap_or("ffmpeg")).await;
        self.inner.lock().await.ffmpeg = ffmpeg;

        let base_poll_ms = self.cfg.poll_interval_ms.unwrap_or(DEFAULT_POLL_MS);
        let initial_delay = match self.initialize_session(Some(&tx)).await {
            Ok(()) => {
                let groups = self.inner.lock().await.conversations.values().filter(|c| c.is_group).count();
                tracing::info!("[TwitterGroupClient] Started XChat client ({groups} group(s))");
                base_poll_ms
            }
            Err(err) => {
                let delay = compute_backoff(&err, 1, base_poll_ms);
                tracing::warn!(
                    "[TwitterGroupClient] Initial session setup failed (will retry in {delay}ms): {err:#}"
                );
                delay
            }
        };

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.stop_tx.lock().await = Some(stop_tx);

        // Background poller sharing the same inner state
        let poller = Arc::new(TwitterGroupClient {
            cfg: self.cfg.clone(),
            general_name: self.general_name.clone(),
            server_root: self.server_root.clone(),
            cache_dir: self.cache_dir.clone(),
            graphql_base: self.graphql_base.clone(),
            ton_base: self.ton_base.clone(),
            download_base: self.download_base.clone(),
            http: self.http.clone(),
            media_http: self.media_http.clone(),
            inner: Arc::clone(&self.inner),
            stop_tx: Mutex::new(None),
            log_sink: Arc::clone(&self.log_sink),
            db: Arc::clone(&self.db),
        });

        let prune_ctx = Arc::clone(&poller);
        let mut prune_stop = stop_rx.clone();
        tokio::spawn(async move {
            // Prune once at startup, like the TypeScript client did, so media
            // that expired while the bot was down does not linger for an hour.
            prune_ctx.prune_media_cache().await;
            loop {
                tokio::select! {
                    _ = prune_stop.changed() => break,
                    _ = tokio::time::sleep(MEDIA_CACHE_PRUNE_INTERVAL) => {}
                }
                if *prune_stop.borrow() {
                    break;
                }
                prune_ctx.prune_media_cache().await;
            }
        });

        tokio::spawn(async move {
            let mut next_delay = initial_delay;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(next_delay)) => {}
                }
                if *stop_rx.borrow() {
                    break;
                }
                match poller.poll_once(&tx).await {
                    Ok(()) => {
                        let mut guard = poller.inner.lock().await;
                        if guard.consecutive_errors > 0 {
                            tracing::info!(
                                "[TwitterGroupClient] Poll recovered after {} error(s)",
                                guard.consecutive_errors
                            );
                        }
                        guard.consecutive_errors = 0;
                        guard.last_error_key.clear();
                        next_delay = base_poll_ms;
                    }
                    Err(err) => {
                        let mut guard = poller.inner.lock().await;
                        guard.consecutive_errors += 1;
                        let count = guard.consecutive_errors;
                        next_delay = compute_backoff(&err, count, base_poll_ms);
                        let key = format!("{err}");
                        let is_new = key != guard.last_error_key;
                        guard.last_error_key = key;
                        if is_new || count == 1 || count == 3 || count.is_multiple_of(10) {
                            tracing::warn!(
                                "[TwitterGroupClient] Poll error #{count} (retry in {next_delay}ms): {err:#}"
                            );
                        } else {
                            tracing::info!(
                                "[TwitterGroupClient] Poll error #{count} (retry in {next_delay}ms): {err:#}"
                            );
                        }
                    }
                }
            }
        });
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        if let Some(tx) = self.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        self.inner.lock().await.initialized = false;
        Ok(())
    }

    async fn send_message(&self, mut message: MessageToSend) -> Result<GenericMessage> {
        let sender_prefix = message
            .bridged_message
            .as_ref()
            .and_then(|b| b.user_display_name.as_deref())
            .filter(|s| !s.is_empty())
            .map(|name| format!("{name}: "));
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            true,
        );

        let api_chat_id = normalize_xchat_conversation_id(&message.chat_id);
        let (key_pair, self_uid, self_screen, self_display, reply_target, ffmpeg) = {
            let guard = self.inner.lock().await;
            let conv = guard.conversations.get(&api_chat_id);
            let key_pair = conv.and_then(|c| {
                c.latest_key_version
                    .as_ref()
                    .and_then(|v| c.keys.get(v).map(|k| (v.clone(), *k)))
                    .or_else(|| c.keys.iter().next().map(|(v, k)| (v.clone(), *k)))
            });
            let can_send_unencrypted = key_pair.is_none()
                && guard.initialized
                && (conv.is_some_and(|c| c.keys.is_empty())
                    || (!api_chat_id.starts_with('g') && api_chat_id.contains(':')));
            if key_pair.is_none() && !can_send_unencrypted {
                return Err(anyhow!(if guard.initialized {
                    format!("No decrypted conversation key (cKey) available for XChat conversation {}", message.chat_id)
                } else {
                    format!("TwitterGroupClient session is not initialized yet (waiting for recovery) for XChat conversation {}", message.chat_id)
                }));
            }
            let reply_target = message.message_id_replied.as_deref().and_then(|mid| {
                let clean = mid.split('#').next().unwrap_or(mid);
                let seq = guard.seq_by_msg.get(clean)?.clone();
                let quote = guard.quote_by_msg.get(clean);
                let sender_name = quote.and_then(|(uid, _)| {
                    if uid == &guard.self_user_id {
                        Some(guard.self_display_name.clone())
                    } else {
                        guard
                            .users
                            .get(uid)
                            .and_then(|u| u.name.clone().or_else(|| u.screen_name.clone()))
                    }
                });
                Some(XChatReplyTarget {
                    message_id: clean.to_string(),
                    sequence_id: seq,
                    sender_id: quote.map(|(uid, _)| uid.clone()),
                    sender_display_name: sender_name,
                    text: quote.map(|(_, t)| t.chars().take(500).collect()),
                })
            });
            (
                key_pair,
                guard.self_user_id.clone(),
                guard.self_screen_name.clone(),
                guard.self_display_name.clone(),
                reply_target,
                guard.ffmpeg.clone(),
            )
        };

        let message_id = Uuid::new_v4().to_string();
        let mut attachments = Vec::new();
        let mut fallback_links = Vec::new();

        if let Some((_, c_key)) = &key_pair {
            let msg_key = derive_message_key(c_key, &self_uid, &message_id);
            for media in message.all_media() {
                let mut attached_original = false;
                let max_bytes = self.cfg.max_media_bytes.unwrap_or(20 * 1024 * 1024);
                let try_upload = async |raw_bytes: Vec<u8>, gif_profiles: Option<&[GifProfile]>| -> Result<XChatOutgoingAttachment> {
                    let mut plaintext = raw_bytes;
                    if let Some(profiles) = gif_profiles {
                        if sniff_media_mime(&plaintext, None) != "image/gif" {
                            let ff = ffmpeg.as_ref().ok_or_else(|| anyhow!("ffmpeg unavailable"))?;
                            let target = self
                                .cfg
                                .gif_target_bytes
                                .unwrap_or(DEFAULT_GIF_TARGET_BYTES)
                                .min(MAX_GIF_BYTES)
                                .min(max_bytes);
                            let mut smallest: Option<Vec<u8>> = None;
                            let mut last_err: Option<anyhow::Error> = None;
                            for &p in profiles {
                                match transcode_to_gif(ff, &plaintext, p, Duration::from_secs(60)).await {
                                    Ok(gif) => {
                                        if gif.len() <= target {
                                            smallest = Some(gif);
                                            break;
                                        }
                                        if smallest.as_ref().is_none_or(|s| gif.len() < s.len()) {
                                            smallest = Some(gif);
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            "[TwitterGroupClient] ffmpeg GIF transcode failed (max_width={}, fps={}): {err:#}",
                                            p.max_width,
                                            p.fps
                                        );
                                        last_err = Some(err);
                                    }
                                }
                            }
                            plaintext = smallest.ok_or_else(|| {
                                last_err.unwrap_or_else(|| anyhow!("gif conversion failed"))
                            })?;
                        }
                    }
                    let mime = sniff_media_mime(&plaintext, None);
                    if !UPLOADABLE_MIMES.contains(&mime.as_str()) {
                        return Err(anyhow!("unsupported image mime {mime}"));
                    }
                    let (w, h) = probe_image_size(&plaintext).ok_or_else(|| anyhow!("invalid image dims"))?;
                    let encrypted = encrypt_secret_stream(&plaintext, &derive_attachment_key(&msg_key, &message_id));
                    let media_hash_key = self.upload_xchat_media(&api_chat_id, &message_id, &encrypted).await?;
                    let mut sha = Sha256::new();
                    sha.update(&plaintext);
                    let ext = mime_guess::get_mime_extensions_str(&mime).and_then(|e| e.first().copied()).unwrap_or("bin");
                    Ok(XChatOutgoingAttachment::Media {
                        media_hash_key,
                        attachment_id: message_id.clone(),
                        media_type: if mime == "image/gif" { XCHAT_MEDIA_TYPE_GIF } else { XCHAT_MEDIA_TYPE_IMAGE },
                        width: w as i64,
                        height: h as i64,
                        filesize_bytes: encrypted.len() as i64,
                        filename: format!("image.{ext}"),
                        plaintext_sha256: sha.finalize().to_vec(),
                    })
                };

                let mut candidates: Vec<(Option<Vec<u8>>, String, Option<&[GifProfile]>, bool)> =
                    Vec::new();
                match media.media_type {
                    MediaType::Photo => {
                        candidates.push((media.raw_data.clone(), media.url.clone(), None, true));
                    }
                    MediaType::Sticker => {
                        let is_video = media.mime_type.starts_with("video/");
                        if !is_video {
                            candidates.push((media.raw_data.clone(), media.url.clone(), None, true));
                        } else if ffmpeg.is_some() {
                            candidates.push((
                                media.raw_data.clone(),
                                media.url.clone(),
                                Some(STICKER_GIF_PROFILES),
                                true,
                            ));
                        }
                        if let Some(thumb) = &media.thumbnail {
                            candidates.push((thumb.raw_data.clone(), thumb.url.clone(), None, false));
                        }
                    }
                    MediaType::Video
                        if media.is_animation == Some(true)
                            && (ffmpeg.is_some() || media.mime_type == "image/gif") =>
                    {
                        candidates.push((
                            media.raw_data.clone(),
                            media.url.clone(),
                            Some(ANIMATION_GIF_PROFILES),
                            true,
                        ));
                    }
                    _ => {}
                }

                for (raw_opt, url, gif_profiles, is_original) in candidates {
                    let fetched = match raw_opt {
                        Some(b) => Ok(b),
                        None => match self.media_http.get(&url).send().await {
                            Ok(r) if r.status().is_success() => r
                                .bytes()
                                .await
                                .map(|b| b.to_vec())
                                .map_err(anyhow::Error::from),
                            Ok(r) => Err(anyhow!("HTTP {} fetching media", r.status())),
                            Err(e) => Err(anyhow!("request error fetching media: {e}")),
                        },
                    };
                    match fetched {
                        Ok(bytes) => match try_upload(bytes, gif_profiles).await {
                            Ok(att) => {
                                attachments.push(att);
                                attached_original = is_original;
                                break;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "[TwitterGroupClient] Upload of outgoing {} failed: {err:#}",
                                    if is_original { "media" } else { "thumbnail" }
                                );
                            }
                        },
                        Err(err) => {
                            tracing::warn!(
                                "[TwitterGroupClient] Fetch of outgoing {} failed: {err:#}",
                                if is_original { "media" } else { "thumbnail" }
                            );
                        }
                    }
                }
                if !attached_original && !media.url.is_empty() {
                    fallback_links.push(media.url.clone());
                }
            }
        } else {
            for media in message.all_media() {
                if !media.url.is_empty() {
                    fallback_links.push(media.url.clone());
                }
            }
        }

        let media_link = fallback_links.join(" ");
        let text = format!("{} {media_link}", message.text).trim().to_string();
        if text.is_empty() && attachments.is_empty() {
            return Err(anyhow!("Cannot send empty Twitter XChat message"));
        }

        let url_entities = extract_url_entities(&text);
        if let Some((_, c_key)) = &key_pair {
            let msg_key = derive_message_key(c_key, &self_uid, &message_id);
            if attachments.is_empty() && !url_entities.is_empty() {
                if let Some(preview_url) = url_entities
                    .iter()
                    .find(|e| media_link.is_empty() || e.url != media_link)
                    .map(|e| e.url.clone())
                {
                    let link_att = self
                        .build_link_attachment(&preview_url, &api_chat_id, &message_id, &msg_key)
                        .await;
                    attachments.push(link_att);
                }
            }
        }

        let plaintext = encode_plaintext_message_contents(
            &text,
            &attachments,
            reply_target.as_ref(),
            &url_entities,
        );
        let decoded = match key_pair {
            Some((key_ver, c_key)) => {
                self.send_encrypted_contents(SendEncryptedParams {
                    chat_id: &api_chat_id,
                    message_id: &message_id,
                    plaintext: &plaintext,
                    key_version: &key_ver,
                    c_key: &c_key,
                    with_franking: attachments.is_empty(),
                    should_notify: true,
                    extra_variables: message.platform_message_extra.as_ref(),
                })
                .await?
            }
            None => {
                self.send_unencrypted_contents(
                    &api_chat_id,
                    &message_id,
                    &plaintext,
                    true,
                    message.platform_message_extra.as_ref(),
                )
                .await?
            }
        };
        let returned_id = decoded
            .as_ref()
            .map(|d| d.message_id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| message_id.clone());

        {
            let mut guard = self.inner.lock().await;
            track_message(&mut guard, &returned_id);
            guard
                .quote_by_msg
                .insert(returned_id.clone(), (self_uid.clone(), text.clone()));
            guard.edit_ctx_by_msg.insert(
                returned_id.clone(),
                EditContext {
                    sender_id: self_uid.clone(),
                    bridging_prefix: None,
                    media_bridging_prefix: None,
                    media: None,
                    link_suffix: media_link,
                },
            );
        }

        Ok(GenericMessage {
            client_name: "twitter".to_string(),
            text,
            chat_id: message.chat_id,
            message_id: returned_id,
            user_id: self_uid.clone(),
            user_handle: Some(if self_screen.is_empty() { self_uid } else { self_screen.clone() }),
            user_display_name: Some(if !self_display.is_empty() {
                self_display
            } else if !self_screen.is_empty() {
                self_screen
            } else {
                self.general_name.clone()
            }),
            unix_date: decoded.map(|d| d.timestamp_ms / 1000),
            ..Default::default()
        })
    }

    async fn edit_message(&self, mut message: MessageToEdit) -> Result<()> {
        let api_chat_id = normalize_xchat_conversation_id(&message.chat_id);
        let (target_seq, ctx, key_pair) = {
            let guard = self.inner.lock().await;
            let Some(seq) = guard.seq_by_msg.get(&message.message_id).cloned() else {
                return Ok(());
            };
            let Some(ctx) = guard.edit_ctx_by_msg.get(&message.message_id).cloned() else {
                return Ok(());
            };
            if ctx.sender_id != guard.self_user_id {
                return Ok(());
            }
            let conv = guard.conversations.get(&api_chat_id);
            let key_pair = conv.and_then(|c| {
                c.latest_key_version
                    .as_ref()
                    .and_then(|v| c.keys.get(v).map(|k| (v.clone(), *k)))
                    .or_else(|| c.keys.iter().next().map(|(v, k)| (v.clone(), *k)))
            });
            let can_unencrypted = key_pair.is_none()
                && guard.initialized
                && (conv.is_some_and(|c| c.keys.is_empty())
                    || (!api_chat_id.starts_with('g') && api_chat_id.contains(':')));
            if key_pair.is_none() && !can_unencrypted {
                return Ok(());
            }
            (seq, ctx, key_pair)
        };
        if message.bridging_prefix.is_none() {
            if let Some(bp) = message
                .bridged_message
                .as_ref()
                .and_then(|bm| bm.bridging_prefix.clone())
            {
                message.bridging_prefix = Some(bp);
            }
        }
        if message.media_bridging_prefix.is_none() {
            if let Some(mp) = message
                .bridged_message
                .as_ref()
                .and_then(|bm| bm.media_bridging_prefix.clone())
            {
                message.media_bridging_prefix = Some(mp);
            }
        }
        let sender_prefix = message
            .bridged_message
            .as_ref()
            .and_then(|bm| bm.user_display_name.as_deref())
            .filter(|s| !s.is_empty())
            .map(|name| format!("{name}: "));
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            true,
        );
        let updated_text = format!("{} {}", message.text, ctx.link_suffix)
            .trim()
            .to_string();
        if updated_text.is_empty() {
            return Ok(());
        }
        let plaintext = encode_edit_contents(&XChatEditContents {
            target_sequence_id: Some(target_seq),
            target_message_id: Some(message.message_id),
            updated_text,
        });
        let edit_msg_id = Uuid::new_v4().to_string();
        match key_pair {
            Some((key_ver, c_key)) => {
                self.send_encrypted_contents(SendEncryptedParams {
                    chat_id: &api_chat_id,
                    message_id: &edit_msg_id,
                    plaintext: &plaintext,
                    key_version: &key_ver,
                    c_key: &c_key,
                    with_franking: false,
                    should_notify: false,
                    extra_variables: None,
                })
                .await?;
            }
            None => {
                self.send_unencrypted_contents(&api_chat_id, &edit_msg_id, &plaintext, false, None)
                    .await?;
            }
        }
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        let api_chat_id = normalize_xchat_conversation_id(&reaction.chat_id);
        let is_removal = reaction.is_retracted.unwrap_or(false);
        let user = reaction.user_id.unwrap_or_default();
        let (target_seq, users_key, key_pair, should_notify) = {
            let mut guard = self.inner.lock().await;
            let clean_mid = reaction.message_id.split('#').next().unwrap_or("");
            let Some(seq) = guard.seq_by_msg.get(clean_mid).cloned() else {
                return Ok(());
            };
            let conv = guard.conversations.get(&api_chat_id);
            let is_group = conv.map(|c| c.is_group).unwrap_or_else(|| api_chat_id.starts_with('g'));
            let key_pair = conv.and_then(|c| {
                c.latest_key_version
                    .as_ref()
                    .and_then(|v| c.keys.get(v).map(|k| (v.clone(), *k)))
                    .or_else(|| c.keys.iter().next().map(|(v, k)| (v.clone(), *k)))
            });
            let can_unencrypted = key_pair.is_none()
                && guard.initialized
                && (conv.is_some_and(|c| c.keys.is_empty())
                    || (!api_chat_id.starts_with('g') && api_chat_id.contains(':')));
            if key_pair.is_none() && !can_unencrypted {
                return Ok(());
            }
            let users_key = format!("{seq}|{}", reaction.reaction);
            let held = guard
                .outgoing_reactions
                .get(&users_key)
                .is_some_and(|set| set.contains(&user));
            // X already shows the requested state for this user.
            if held == !is_removal {
                return Ok(());
            }
            // Another bridged user holds the reaction, so X already shows the
            // state this change asks for: only the local ledger moves.
            let others_hold = guard
                .outgoing_reactions
                .get(&users_key)
                .is_some_and(|set| set.len() > usize::from(held));
            if others_hold {
                let mut emptied = false;
                if is_removal {
                    if let Some(set) = guard.outgoing_reactions.get_mut(&users_key) {
                        set.remove(&user);
                        emptied = set.is_empty();
                    }
                    if emptied {
                        guard.outgoing_reactions.remove(&users_key);
                    }
                } else {
                    guard
                        .outgoing_reactions
                        .entry(users_key.clone())
                        .or_default()
                        .insert(user.clone());
                }
                return Ok(());
            }
            // Apply the ledger change before sending, as the TypeScript
            // client did: a concurrent reaction from the same user must see
            // this change, otherwise an add/remove pair arriving together
            // both read the old ledger and the removal is taken for a no-op.
            // The change is undone if X rejects the send.
            if is_removal {
                let mut emptied = false;
                if let Some(set) = guard.outgoing_reactions.get_mut(&users_key) {
                    set.remove(&user);
                    emptied = set.is_empty();
                }
                if emptied {
                    guard.outgoing_reactions.remove(&users_key);
                }
            } else {
                guard
                    .outgoing_reactions
                    .entry(users_key.clone())
                    .or_default()
                    .insert(user.clone());
            }
            (seq, users_key, key_pair, !is_removal && !is_group)
        };

        let plaintext = encode_reaction_contents(&XChatReactionContents {
            target_sequence_id: target_seq,
            emoji: reaction.reaction,
            is_removal,
        });
        let react_msg_id = Uuid::new_v4().to_string();
        let sent = match key_pair {
            Some((key_ver, c_key)) => {
                self.send_encrypted_contents(SendEncryptedParams {
                    chat_id: &api_chat_id,
                    message_id: &react_msg_id,
                    plaintext: &plaintext,
                    key_version: &key_ver,
                    c_key: &c_key,
                    with_franking: false,
                    should_notify,
                    extra_variables: None,
                })
                .await
            }
            None => {
                self.send_unencrypted_contents(&api_chat_id, &react_msg_id, &plaintext, should_notify, None)
                    .await
            }
        };
        if sent.is_err() {
            // Undo the ledger change so a later reaction from the same user
            // is sent again instead of being taken for already applied.
            let mut guard = self.inner.lock().await;
            if is_removal {
                guard
                    .outgoing_reactions
                    .entry(users_key)
                    .or_default()
                    .insert(user);
            } else if let Some(set) = guard.outgoing_reactions.get_mut(&users_key) {
                set.remove(&user);
                if set.is_empty() {
                    guard.outgoing_reactions.remove(&users_key);
                }
            }
        }
        sent?;
        Ok(())
    }

    async fn get_chat_title(&self, chat_id: &str) -> Result<Option<String>> {
        let api_chat_id = normalize_xchat_conversation_id(chat_id);
        let guard = self.inner.lock().await;
        let Some(conv) = guard.conversations.get(&api_chat_id) else {
            return Ok(None);
        };
        if let Some(name) = conv.name.as_deref().filter(|s| !s.trim().is_empty()) {
            return Ok(Some(name.trim().to_string()));
        }
        let other = conv
            .participant_ids
            .iter()
            .find(|id| *id != &guard.self_user_id)
            .and_then(|id| guard.users.get(id))
            .and_then(|u| u.name.clone().or_else(|| u.screen_name.clone()));
        Ok(other)
    }

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let api_chat_id = normalize_xchat_conversation_id(chat_id);
        let guard = self.inner.lock().await;
        let Some(conv) = guard.conversations.get(&api_chat_id) else {
            return Ok(None);
        };
        let list: Vec<GenericChatMember> = conv
            .participant_ids
            .iter()
            .filter(|id| *id != &guard.self_user_id)
            .map(|id| xchat_member_from_cache(&api_chat_id, id, guard.users.get(id)))
            .collect();
        if list.is_empty() {
            Ok(None)
        } else {
            Ok(Some(list))
        }
    }
}

fn xchat_member_from_cache(
    chat_id: &str,
    user_id: &str,
    user: Option<&XChatUser>,
) -> GenericChatMember {
    let handle = user.and_then(|u| u.screen_name.clone());
    let display = user
        .and_then(|u| u.name.clone())
        .or_else(|| handle.clone())
        .unwrap_or_else(|| user_id.to_string());
    GenericChatMember {
        client_name: "twitter".to_string(),
        chat_id: chat_id.to_string(),
        user_id: user_id.to_string(),
        user_handle: handle,
        user_display_name: Some(display),
        user_avatar_url: user.and_then(|u| u.avatar_url.clone()),
    }
}

fn extract_ct0_cookie(header: &str) -> Option<String> {
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix("ct0=") {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn summarize_error_body(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(errors) = val.get("errors").and_then(|v| v.as_array()) {
            let summary = errors
                .iter()
                .filter_map(|e| {
                    let code = e.get("code").and_then(|v| v.as_i64()).map(|c| format!("code={c}"));
                    let msg = e.get("message").and_then(|v| v.as_str()).map(ToOwned::to_owned);
                    let parts: Vec<String> = [code, msg].into_iter().flatten().collect();
                    if parts.is_empty() { None } else { Some(parts.join(": ")) }
                })
                .collect::<Vec<_>>()
                .join("; ");
            if !summary.is_empty() {
                return summary.chars().take(200).collect();
            }
        }
    }
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

fn compute_backoff(err: &anyhow::Error, count: u32, base_ms: u64) -> u64 {
    if let Some(xe) = err.downcast_ref::<XChatHttpError>() {
        if let Some(ra) = xe.retry_after_ms {
            return ra.min(16 * 60 * 1000);
        }
        let cap = if xe.status == 401 || xe.status == 403 {
            AUTH_ERROR_BACKOFF_MS
        } else {
            MAX_BACKOFF_MS
        };
        return (base_ms.saturating_mul(1u64 << count.min(6))).min(cap);
    }
    (base_ms.saturating_mul(1u64 << count.min(6))).min(MAX_BACKOFF_MS)
}

fn advance_seq(slot: &mut Option<String>, candidate: &str) {
    let Ok(cand_num) = candidate.parse::<u128>() else {
        return;
    };
    let cur_num = slot
        .as_deref()
        .and_then(|s| s.parse::<u128>().ok())
        .unwrap_or(0);
    if cand_num > cur_num {
        *slot = Some(candidate.to_string());
    }
}

fn event_key(ev: &DecodedXChatEvent) -> String {
    if ev.sequence_id.is_empty() {
        ev.message_id.clone()
    } else {
        ev.sequence_id.clone()
    }
}

fn mark_event_processed(guard: &mut InnerState, ev: &DecodedXChatEvent) {
    let key = event_key(ev);
    if key.is_empty() {
        return;
    }
    mark_processed(guard, &key);
    if !ev.message_id.is_empty() {
        mark_processed(guard, &ev.message_id);
    }
}

/// Record a message id in the per-message maps and drop the oldest entries
/// once the bound is reached, so the maps stay proportional to recent traffic.
fn track_message(guard: &mut InnerState, message_id: &str) {
    if message_id.is_empty() || !guard.tracked_message_set.insert(message_id.to_string()) {
        return;
    }
    guard.tracked_message_ids.push_back(message_id.to_string());
    while guard.tracked_message_ids.len() > MAX_TRACKED_MESSAGES {
        let Some(old) = guard.tracked_message_ids.pop_front() else {
            break;
        };
        guard.tracked_message_set.remove(&old);
        guard.quote_by_msg.remove(&old);
        guard.edit_ctx_by_msg.remove(&old);
        if let Some(seq) = guard.seq_by_msg.remove(&old) {
            guard.msg_by_seq.remove(&seq);
            // Reaction ledger keys are `{sequence id}|{emoji}`; drop the ones
            // for this message so the map stays bounded with the rest.
            let prefix = format!("{seq}|");
            guard
                .outgoing_reactions
                .retain(|key, _| !key.starts_with(&prefix));
        }
    }
}

fn mark_processed(guard: &mut InnerState, id: &str) {
    if guard.processed_events.insert(id.to_string()) {
        guard.processed_order.push_back(id.to_string());
        if guard.processed_order.len() > 5000 {
            if let Some(old) = guard.processed_order.pop_front() {
                guard.processed_events.remove(&old);
            }
        }
    }
}

fn cache_users(map: &mut HashMap<String, XChatUser>, results: &[Value]) {
    for item in results {
        let Some(uid) = item
            .get("rest_id")
            .or_else(|| item.pointer("/result/rest_id"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let core = item.pointer("/result/core");
        let avatar = item
            .pointer("/result/avatar/image_url")
            .and_then(|v| v.as_str())
            .map(|s| s.replace("_normal.", "_400x400."));
        let prev = map.get(uid);
        let user = XChatUser {
            screen_name: core
                .and_then(|c| c.get("screen_name"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .or_else(|| prev.and_then(|p| p.screen_name.clone())),
            name: core
                .and_then(|c| c.get("name"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .or_else(|| prev.and_then(|p| p.name.clone())),
            avatar_url: avatar.or_else(|| prev.and_then(|p| p.avatar_url.clone())),
        };
        map.insert(uid.to_string(), user);
    }
}

fn infer_self_user_id(guard: &mut InnerState) {
    let target = guard.self_screen_name.to_ascii_lowercase();
    if !target.is_empty() {
        for (uid, u) in &guard.users {
            if u.screen_name
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase() == target)
            {
                guard.self_user_id = uid.clone();
                guard.self_display_name = u
                    .name
                    .clone()
                    .or_else(|| u.screen_name.clone())
                    .unwrap_or_default();
                return;
            }
        }
    }
    let convs: Vec<&ConversationState> = guard
        .conversations
        .values()
        .filter(|c| !c.participant_ids.is_empty())
        .collect();
    if convs.is_empty() {
        return;
    }
    let mut cands: HashSet<String> = convs[0].participant_ids.iter().cloned().collect();
    for c in &convs[1..] {
        let members: HashSet<&str> = c.participant_ids.iter().map(String::as_str).collect();
        cands.retain(|id| members.contains(id.as_str()));
    }
    if cands.len() == 1 {
        let id = cands.into_iter().next().unwrap();
        guard.self_user_id = id.clone();
        if let Some(u) = guard.users.get(&id) {
            if let Some(sn) = &u.screen_name {
                guard.self_screen_name = sn.clone();
            }
            guard.self_display_name = u
                .name
                .clone()
                .or_else(|| u.screen_name.clone())
                .unwrap_or_default();
        }
    }
}

fn encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_ton_path(s: &str) -> String {
    encode_query_component(s).replace("%3A", ":")
}
