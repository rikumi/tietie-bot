use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::{
    apply_outgoing_prefixes, merge_platform_extra, ChatMembershipAction, ClientEvent,
    GenericChatMember, GenericChatMemberEvent, GenericClient, GenericMedia, GenericMessage,
    MediaType, MessageToEdit, MessageToSend,
};

const DISCORD_API_V9: &str = "https://discord.com/api/v9";
const DISCORD_GATEWAY_V9: &str = "wss://gateway.discord.gg/?encoding=json&v=9";
const DISCORD_EPOCH_MS: u128 = 1_420_070_400_000;
const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
const FALLBACK_BUILD_NUMBER: u64 = 697_750;
const GATEWAY_CAPABILITIES: u64 = 30_717;
const NON_RECOVERABLE_CODES: &[u16] = &[4004, 4010, 4011, 4012, 4013, 4014];
const SPAM_MODE_INTERVAL: Duration = Duration::from_secs(3);
const SPAM_MODE_COUNT: u32 = 10;
const DISCORD_MSG_FLAG_LOADING: u64 = 1 << 7;
pub(crate) const DISCORD_MAX_CONTENT_CHARS: usize = 2000;

pub(crate) fn split_discord_content(content: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || content.chars().count() <= max_chars {
        return vec![content.to_string()];
    }
    let mut parts = Vec::new();
    let mut rest = content;
    while !rest.is_empty() {
        if rest.chars().count() <= max_chars {
            parts.push(rest.to_string());
            break;
        }
        // Byte index after `max_chars` characters
        let max_byte = rest
            .char_indices()
            .nth(max_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(rest.len());
        let window = &rest[..max_byte];
        // Prefer breaking at a newline or space in the second half of the window
        let min_break = max_byte / 2;
        let split_at = window
            .rfind('\n')
            .filter(|&i| i >= min_break)
            .or_else(|| window.rfind(' ').filter(|&i| i >= min_break))
            .map(|i| i + 1)
            .unwrap_or(max_byte);
        let chunk = rest[..split_at].trim_end();
        if !chunk.is_empty() {
            parts.push(chunk.to_string());
        } else {
            parts.push(rest[..max_byte].to_string());
            rest = &rest[max_byte..];
            continue;
        }
        rest = rest[split_at..].trim_start_matches('\n');
    }
    if parts.is_empty() {
        parts.push(content.chars().take(max_chars).collect());
    }
    parts
}

pub(crate) fn truncate_discord_content(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = content.chars().take(keep).collect();
    out.push('…');
    out
}

pub(crate) fn parse_discord_retry_after(
    headers: &reqwest::header::HeaderMap,
    parsed_body: &Value,
) -> Option<Duration> {
    let secs = parsed_body
        .get("retry_after")
        .and_then(|v| v.as_f64())
        .or_else(|| {
            headers
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok())
        })?;
    if !secs.is_finite() || secs < 0.0 || secs > 30.0 {
        return None;
    }
    Some(Duration::from_millis((secs * 1000.0) as u64 + 250))
}

pub fn convert_discord_message(text: &str) -> String {
    static RTL_RE: OnceLock<Regex> = OnceLock::new();
    static EMOJI_RE: OnceLock<Regex> = OnceLock::new();

    let rtl_re = RTL_RE.get_or_init(|| {
        Regex::new(r"([\u{04c7}-\u{0591}\u{05D0}-\u{05EA}\u{05F0}-\u{05F4}\u{0600}-\u{06FF}\u{FE70}-\u{FEFF}])")
            .expect("valid regex")
    });
    let emoji_re = EMOJI_RE.get_or_init(|| {
        Regex::new(r"<a?:\w+:\d+>|:([A-Za-z0-9_+-]+):").expect("valid regex")
    });

    let step1 = rtl_re.replace_all(text, "$1\u{202C}");
    let step2 = step1.replace('\\', "");
    emoji_re
        .replace_all(&step2, |caps: &regex::Captures| {
            if let Some(name) = caps.get(1) {
                let mapped = match name.as_str() {
                    "arrow_left" => Some("⬅️"),
                    "arrow_right" => Some("➡️"),
                    "keyboard" => Some("⌨️"),
                    "person_walking" => Some("🚶"),
                    "medal" | "sports_medal" => Some("🏅"),
                    "skull" | "skeleton" => Some("💀"),
                    _ => None,
                };
                if let Some(emoji) = mapped {
                    return emoji.to_string();
                }
            }
            caps[0].to_string()
        })
        .into_owned()
}

fn extract_single_discord_media(att: &Value) -> Option<GenericMedia> {
    let filename = att
        .get("filename")
        .and_then(|v| v.as_str())
        .and_then(super::sanitize_filename);
    let content_type = att
        .get("content_type")
        .or_else(|| att.get("contentType"))
        .and_then(|v| v.as_str())
        .map(|s| s.split(';').next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty() && *s != "application/octet-stream")
        .or_else(|| filename.as_deref().and_then(super::mime_from_filename))
        .unwrap_or("application/octet-stream");
    let media_type = match content_type.split('/').next() {
        Some("image") => MediaType::Photo,
        Some("video") => MediaType::Video,
        _ => MediaType::File,
    };
    Some(GenericMedia {
        media_type,
        url: att.get("url")?.as_str()?.to_string(),
        thumbnail: None,
        mime_type: content_type.to_string(),
        filename,
        size: att.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        width: att.get("width").and_then(|v| v.as_u64()).map(|n| n as u32),
        height: att.get("height").and_then(|v| v.as_u64()).map(|n| n as u32),
        telegram_file_id: None,
        is_animation: None,
        raw_data: None,
    })
}

pub fn extract_discord_media(attachments: &[Value]) -> Option<GenericMedia> {
    if attachments.len() != 1 {
        return None;
    }
    extract_single_discord_media(&attachments[0])
}

pub fn extract_discord_media_list(attachments: &[Value]) -> Vec<GenericMedia> {
    attachments
        .iter()
        .filter_map(extract_single_discord_media)
        .collect()
}

fn generate_snowflake_nonce() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(DISCORD_EPOCH_MS);
    ((now_ms.saturating_sub(DISCORD_EPOCH_MS)) << 22).to_string()
}

fn build_super_properties(build_number: u64) -> Value {
    json!({
        "os": "Windows",
        "browser": "Chrome",
        "device": "",
        "system_locale": "zh-CN",
        "has_client_mods": false,
        "browser_user_agent": CHROME_UA,
        "browser_version": "159.0.0.0",
        "os_version": "10",
        "referrer": "",
        "referring_domain": "",
        "referrer_current": "",
        "referring_domain_current": "",
        "release_channel": "stable",
        "client_build_number": build_number,
        "client_event_source": null
    })
}

#[derive(Debug, Clone)]
pub struct DiscordUserApiError {
    pub status: u16,
    pub body: String,
    pub code: Option<i64>,
}

impl std::fmt::Display for DiscordUserApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Discord REST failed (HTTP {}): {}",
            self.status,
            self.body.chars().take(300).collect::<String>()
        )
    }
}

impl std::error::Error for DiscordUserApiError {}

pub struct DiscordUserBotClient {
    token: String,
    configured_username: String,
    api_base: String,
    http: reqwest::Client,
    self_user_id: Arc<Mutex<String>>,
    super_properties_b64: Arc<Mutex<String>>,
    guilds: Arc<Mutex<HashMap<String, Value>>>,
    spam_state: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    /// Gateway session id; Discord routes an interaction back to the gateway
    /// connection that created it, so the interaction POST sends this when set.
    session_id: Arc<Mutex<Option<String>>>,
    stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl DiscordUserBotClient {
    pub fn new(token: String, username: String) -> Arc<Self> {
        Self::with_api_base(token, username, DISCORD_API_V9.to_string())
    }

    pub fn with_api_base(token: String, username: String, api_base: String) -> Arc<Self> {
        let props = build_super_properties(FALLBACK_BUILD_NUMBER);
        let b64 = base64::engine::general_purpose::STANDARD.encode(props.to_string());
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client");
        Arc::new(Self {
            token,
            configured_username: username,
            api_base: api_base.trim_end_matches('/').to_string(),
            http,
            self_user_id: Arc::new(Mutex::new(String::new())),
            super_properties_b64: Arc::new(Mutex::new(b64)),
            guilds: Arc::new(Mutex::new(HashMap::new())),
            spam_state: Arc::new(Mutex::new(HashMap::new())),
            session_id: Arc::new(Mutex::new(None)),
            stop_tx: Mutex::new(None),
        })
    }

    fn share_handle(&self) -> Arc<Self> {
        Arc::new(Self {
            token: self.token.clone(),
            configured_username: self.configured_username.clone(),
            api_base: self.api_base.clone(),
            http: self.http.clone(),
            self_user_id: Arc::clone(&self.self_user_id),
            super_properties_b64: Arc::clone(&self.super_properties_b64),
            guilds: Arc::clone(&self.guilds),
            spam_state: Arc::clone(&self.spam_state),
            session_id: Arc::clone(&self.session_id),
            stop_tx: Mutex::new(None),
        })
    }

    async fn rest_json(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{}/{}", self.api_base, endpoint.trim_start_matches('/'));
        let sp = self.super_properties_b64.lock().await.clone();
        for attempt in 0..=3u8 {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("authorization", &self.token)
                .header("user-agent", CHROME_UA)
                .header("x-super-properties", sp.clone())
                .header("x-discord-locale", "zh-CN")
                .header("x-discord-timezone", "Asia/Shanghai")
                .header("origin", "https://discord.com")
                .header("referer", "https://discord.com/channels/@me");
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) => {
                    if attempt < 3 && (err.is_timeout() || err.is_connect()) {
                        tokio::time::sleep(Duration::from_secs(1u64 << attempt)).await;
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "{}",
                        crate::log_sink::redact_url_secrets(&err.to_string())
                    ));
                }
            };
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            if status == 204 {
                return Ok(Value::Null);
            }
            let text = resp.text().await.unwrap_or_default();
            let parsed: Value =
                serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
            if (200..300).contains(&status) {
                return Ok(parsed);
            }
            if status == 429 && attempt < 3 {
                if let Some(wait) = parse_discord_retry_after(&headers, &parsed) {
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }
            if matches!(status, 500 | 502 | 503 | 504) && attempt < 3 {
                tokio::time::sleep(Duration::from_secs(1u64 << attempt)).await;
                continue;
            }
            return Err(DiscordUserApiError {
                status,
                code: parsed.get("code").and_then(|v| v.as_i64()),
                body: text,
            }
            .into());
        }
        unreachable!()
    }

    pub fn transform_message(&self, msg: &Value) -> GenericMessage {
        let attachments = msg
            .get("attachments")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let author = msg.get("author");
        let name = author
            .and_then(|a| a.get("global_name").or_else(|| a.get("username")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let text = convert_discord_message(
            msg.get("content").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let mut media_list = extract_discord_media_list(&attachments);
        let first_media = if media_list.is_empty() {
            None
        } else {
            Some(media_list.remove(0))
        };
        let referenced = msg.get("referenced_message");
        GenericMessage {
            client_name: "discord".to_string(),
            text,
            user_id: author
                .and_then(|a| a.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            user_handle: Some(name.clone()),
            user_display_name: Some(name),
            chat_id: msg
                .get("channel_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            message_id: msg
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            media: first_media,
            extra_media: media_list,
            message_id_replied: referenced
                .and_then(|r| r.get("id"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned),
            message_replied: referenced.map(|r| Box::new(self.transform_message(r))),
            user_id_replied: referenced
                .and_then(|r| r.pointer("/author/id"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned),
            is_service_message: Some(
                author
                    .and_then(|a| a.get("bot"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            ),
            platform_message: Some(msg.clone()),
            ..Default::default()
        }
    }

    async fn is_self_author(&self, author: &Value) -> bool {
        let self_id = self.self_user_id.lock().await.clone();
        let aid = author.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let uname = author.get("username").and_then(|v| v.as_str()).unwrap_or("");
        (!self_id.is_empty() && aid == self_id)
            || (!self.configured_username.is_empty() && uname == self.configured_username)
    }

    async fn check_spam(&self, chat_id: &str) -> Option<bool> {
        let now = Instant::now();
        let mut map = self.spam_state.lock().await;
        let entry = map
            .entry(chat_id.to_string())
            .or_insert((0, now - SPAM_MODE_INTERVAL));
        if now.duration_since(entry.1) < SPAM_MODE_INTERVAL {
            entry.0 += 1;
            entry.1 = now;
            if entry.0 >= SPAM_MODE_COUNT {
                return Some(entry.0 == SPAM_MODE_COUNT);
            }
        } else {
            *entry = (0, now);
        }
        None
    }
}

#[async_trait]
impl GenericClient for DiscordUserBotClient {
    fn name(&self) -> &'static str {
        "discord"
    }

    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        if self.token.trim().is_empty() {
            return Ok(());
        }
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.stop_tx.lock().await = Some(stop_tx);

        let runner = self.share_handle();
        let token = self.token.clone();

        tokio::spawn(async move {
            let mut session_id: Option<String> = None;
            let mut resume_url: Option<String> = None;
            let mut seq: Option<u64> = None;
            let mut reconnect_attempts: u32 = 0;

            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let gw_url = match (&session_id, &resume_url) {
                    (Some(_), Some(u)) => format!("{}/?encoding=json&v=9", u.trim_end_matches('/')),
                    _ => DISCORD_GATEWAY_V9.to_string(),
                };
                let Ok(mut req) = gw_url.into_client_request() else {
                    break;
                };
                req.headers_mut()
                    .insert("User-Agent", CHROME_UA.parse().unwrap());
                req.headers_mut()
                    .insert("Origin", "https://discord.com".parse().unwrap());

                let Ok((ws_stream, _)) = tokio_tungstenite::connect_async(req).await else {
                    reconnect_attempts += 1;
                    let delay = (2000u64 * (1 << reconnect_attempts.min(5))).min(60_000);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    continue;
                };

                let (mut sink, mut stream) = ws_stream.split();
                let mut hb_interval = tokio::time::interval(Duration::from_secs(41));
                hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let attempt_resume = session_id.is_some() && seq.is_some();

                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => {
                            let _ = sink.close().await;
                            return;
                        }
                        _ = hb_interval.tick() => {
                            if sink.send(WsMessage::Text(json!({ "op": 1, "d": seq }).to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        frame = stream.next() => {
                            let Some(frame) = frame else { break };
                            match frame {
                                Ok(WsMessage::Close(Some(cf))) => {
                                    let code: u16 = cf.code.into();
                                    if NON_RECOVERABLE_CODES.contains(&code) {
                                        tracing::error!("[DiscordUserBotClient] Non-recoverable gateway close code {code}, stopping reconnects");
                                        return;
                                    }
                                    break;
                                }
                                Ok(WsMessage::Text(txt)) => {
                                    let Ok(payload) = serde_json::from_str::<Value>(&txt) else { continue };
                                    if let Some(s) = payload.get("s").and_then(|v| v.as_u64()) {
                                        seq = Some(s);
                                    }
                                    let op = payload.get("op").and_then(|v| v.as_u64()).unwrap_or(99);
                                    match op {
                                        10 => {
                                            if let Some(ms) = payload.pointer("/d/heartbeat_interval").and_then(|v| v.as_u64()) {
                                                hb_interval = tokio::time::interval(Duration::from_millis(ms));
                                            }
                                            let packet = if attempt_resume {
                                                json!({ "op": 6, "d": { "token": token, "session_id": session_id, "seq": seq } })
                                            } else {
                                                json!({
                                                    "op": 2,
                                                    "d": {
                                                        "token": token,
                                                        "capabilities": GATEWAY_CAPABILITIES,
                                                        "properties": build_super_properties(FALLBACK_BUILD_NUMBER),
                                                        "presence": { "status": "online", "since": 0, "activities": [], "afk": false },
                                                        "compress": false,
                                                        "client_state": { "guild_versions": {} }
                                                    }
                                                })
                                            };
                                            let _ = sink.send(WsMessage::Text(packet.to_string().into())).await;
                                        }
                                        1 => {
                                            let _ = sink.send(WsMessage::Text(json!({ "op": 1, "d": seq }).to_string().into())).await;
                                        }
                                        7 => break,
                                        9 => {
                                            if payload.get("d").and_then(|v| v.as_bool()) != Some(true) {
                                                session_id = None;
                                                *runner.session_id.lock().await = None;
                                                resume_url = None;
                                                seq = None;
                                            }
                                            break;
                                        }
                                        0 => {
                                            let t = payload.get("t").and_then(|v| v.as_str()).unwrap_or("");
                                            let d = &payload["d"];
                                            match t {
                                                "READY" => {
                                                    reconnect_attempts = 0;
                                                    if let Some(uid) = d.pointer("/user/id").and_then(|v| v.as_str()) {
                                                        *runner.self_user_id.lock().await = uid.to_string();
                                                    }
                                                    session_id = d.get("session_id").and_then(|v| v.as_str()).map(ToOwned::to_owned);
                                                    *runner.session_id.lock().await = session_id.clone();
                                                    resume_url = d.get("resume_gateway_url").and_then(|v| v.as_str()).map(ToOwned::to_owned);
                                                    let self_uid = runner.self_user_id.lock().await.clone();
                                                    let self_opt = if self_uid.is_empty() { None } else { Some(self_uid.as_str()) };
                                                    let mut gmap = runner.guilds.lock().await;
                                                    gmap.clear();
                                                    if let Some(guilds) = d.get("guilds").and_then(|v| v.as_array()) {
                                                        for g in guilds {
                                                            if let Some(id) = g.get("id").and_then(|v| v.as_str()) {
                                                                gmap.insert(id.to_string(), g.clone());
                                                            }
                                                            emit_discord_guild_members(
                                                                "discord",
                                                                g,
                                                                self_opt,
                                                                &tx,
                                                            );
                                                        }
                                                    }
                                                    tracing::info!("[DiscordUserBotClient] Connected ({} guilds)", gmap.len());
                                                }
                                                "RESUMED" => {
                                                    reconnect_attempts = 0;
                                                    tracing::info!("[DiscordUserBotClient] Session resumed");
                                                }
                                                "GUILD_CREATE" => {
                                                    if let Some(id) = d.get("id").and_then(|v| v.as_str()) {
                                                        runner.guilds.lock().await.insert(id.to_string(), d.clone());
                                                    }
                                                    let self_uid = runner.self_user_id.lock().await.clone();
                                                    let self_opt = if self_uid.is_empty() { None } else { Some(self_uid.as_str()) };
                                                    emit_discord_guild_members(
                                                        "discord",
                                                        d,
                                                        self_opt,
                                                        &tx,
                                                    );
                                                }
                                                "GUILD_UPDATE" => {
                                                    if let Some(id) = d.get("id").and_then(|v| v.as_str()) {
                                                        let mut guilds = runner.guilds.lock().await;
                                                        if let (Some(Value::Object(existing)), Some(updates)) =
                                                            (guilds.get_mut(id), d.as_object())
                                                        {
                                                            for (k, v) in updates {
                                                                existing.insert(k.clone(), v.clone());
                                                            }
                                                        } else {
                                                            guilds.insert(id.to_string(), d.clone());
                                                        }
                                                    }
                                                }
                                                "GUILD_DELETE" => {
                                                    if let Some(id) = d.get("id").and_then(|v| v.as_str()) {
                                                        runner.guilds.lock().await.remove(id);
                                                    }
                                                }
                                                "GUILD_MEMBER_ADD" | "GUILD_MEMBER_REMOVE" | "GUILD_MEMBER_UPDATE" => {
                                                    if let Some(gid) = d.get("guild_id").and_then(|v| v.as_str()) {
                                                        let self_uid = runner.self_user_id.lock().await.clone();
                                                        let self_opt = if self_uid.is_empty() { None } else { Some(self_uid.as_str()) };
                                                        let guild_opt = runner.guilds.lock().await.get(gid).cloned();
                                                        if let Some(guild) = guild_opt {
                                                            for ch in extract_discord_text_channels(&guild) {
                                                                let Some(ch_id) = ch.get("id").and_then(|v| v.as_str()) else {
                                                                    continue;
                                                                };
                                                                let action = match t {
                                                                    "GUILD_MEMBER_REMOVE" => Some(ChatMembershipAction::Leave),
                                                                    "GUILD_MEMBER_ADD" => {
                                                                        if can_member_view_discord_channel(&guild, ch, d) {
                                                                            Some(ChatMembershipAction::Join)
                                                                        } else {
                                                                            None
                                                                        }
                                                                    }
                                                                    "GUILD_MEMBER_UPDATE" => {
                                                                        if can_member_view_discord_channel(&guild, ch, d) {
                                                                            Some(ChatMembershipAction::Join)
                                                                        } else {
                                                                            Some(ChatMembershipAction::Leave)
                                                                        }
                                                                    }
                                                                    _ => None,
                                                                };
                                                                if let Some(action) = action {
                                                                    if let Some(member) = parse_discord_guild_member(
                                                                        "discord",
                                                                        ch_id,
                                                                        d,
                                                                        self_opt,
                                                                    ) {
                                                                        let _ = tx.send(ClientEvent::MemberChanged(
                                                                            GenericChatMemberEvent { member, action },
                                                                        ));
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                "CHANNEL_RECIPIENT_ADD" | "CHANNEL_RECIPIENT_REMOVE" => {
                                                    if let (Some(ch_id), Some(user)) = (
                                                        d.get("channel_id").and_then(|v| v.as_str()),
                                                        d.get("user"),
                                                    ) {
                                                        let action = if t == "CHANNEL_RECIPIENT_ADD" {
                                                            ChatMembershipAction::Join
                                                        } else {
                                                            ChatMembershipAction::Leave
                                                        };
                                                        let self_uid = runner.self_user_id.lock().await.clone();
                                                        let self_opt = if self_uid.is_empty() { None } else { Some(self_uid.as_str()) };
                                                        if let Some(member) = parse_discord_user_member(
                                                            "discord",
                                                            ch_id,
                                                            user,
                                                            None,
                                                            self_opt,
                                                        ) {
                                                            let _ = tx.send(ClientEvent::MemberChanged(
                                                                GenericChatMemberEvent { member, action },
                                                            ));
                                                        }
                                                    }
                                                }
                                                "MESSAGE_CREATE" => {
                                                    if let Some(author) = d.get("author") {
                                                        if runner.is_self_author(author).await {
                                                            continue;
                                                        }
                                                    }
                                                    let flags = d.get("flags").and_then(|v| v.as_u64()).unwrap_or(0);
                                                    let gm = runner.transform_message(d);
                                                    // Deferred slash-command placeholders arrive with LOADING flag and empty body;
                                                    // wait for the subsequent MESSAGE_UPDATE carrying the actual bot reply.
                                                    if (flags & DISCORD_MSG_FLAG_LOADING) != 0
                                                        && gm.text.trim().is_empty()
                                                        && gm.media.is_none()
                                                        && gm.extra_media.is_empty()
                                                    {
                                                        continue;
                                                    }
                                                    if let Some(first_hit) = runner.check_spam(&gm.chat_id).await {
                                                        if first_hit {
                                                            let _ = tx.send(ClientEvent::BotMessage(MessageToSend {
                                                                client_name: "discord".to_string(),
                                                                chat_id: gm.chat_id,
                                                                text: "收到消息过于频繁，已进入防水模式，接下来连续收到的消息将不被处理和转发".to_string(),
                                                                ..Default::default()
                                                            }));
                                                        }
                                                        continue;
                                                    }
                                                    let _ = tx.send(ClientEvent::Message(gm));
                                                }
                                                "MESSAGE_UPDATE" => {
                                                    if let Some(author) = d.get("author") {
                                                        if runner.is_self_author(author).await {
                                                            continue;
                                                        }
                                                        let gm = runner.transform_message(d);
                                                        let is_interaction_reply = d.get("interaction").is_some()
                                                            || d.get("interaction_metadata").is_some();
                                                        let _ = tx.send(if is_interaction_reply {
                                                            ClientEvent::Message(gm)
                                                        } else {
                                                            ClientEvent::EditMessage(gm)
                                                        });
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                Ok(_) => {}
                                Err(_) => break,
                            }
                        }
                    }
                }
                reconnect_attempts += 1;
                let delay = (2000u64 * (1 << reconnect_attempts.saturating_sub(1).min(5))).min(60_000);
                if reconnect_attempts == 1 && session_id.is_some() {
                    tracing::info!("[DiscordUserBotClient] Reconnecting in {delay}ms (resume=true)");
                } else {
                    tracing::warn!("[DiscordUserBotClient] Reconnecting in {delay}ms (attempt {reconnect_attempts})");
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        });
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        if let Some(tx) = self.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        Ok(())
    }

    async fn send_message(&self, mut message: MessageToSend) -> Result<GenericMessage> {
        let sender_prefix = message
            .bridged_message
            .as_ref()
            .and_then(|b| b.user_handle.as_deref().or(b.user_display_name.as_deref()))
            .filter(|s| !s.is_empty())
            .map(|handle| format!("{handle}: "));
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            true,
        );
        let media_urls = message
            .all_media()
            .into_iter()
            .map(|m| m.url.as_str())
            .filter(|u| !u.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut content = format!("{} {media_urls}", message.text).trim().to_string();
        if content.is_empty() {
            content = "[空消息]".to_string();
        }
        let chunks = split_discord_content(&content, DISCORD_MAX_CONTENT_CHARS);
        let mut first_sent: Option<Value> = None;
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut body = json!({
                "content": chunk,
                "nonce": generate_snowflake_nonce(),
                "tts": false,
                "flags": 0
            });
            if idx == 0 {
                if let Some(replied) = &message.message_id_replied {
                    body["message_reference"] = json!({
                        "channel_id": message.chat_id,
                        "message_id": replied,
                        "fail_if_not_exists": false
                    });
                }
            }
            merge_platform_extra(&mut body, message.platform_message_extra.as_ref());
            let sent = self
                .rest_json(
                    reqwest::Method::POST,
                    &format!("channels/{}/messages", message.chat_id),
                    Some(&body),
                )
                .await?;
            if first_sent.is_none() {
                first_sent = Some(sent);
            }
        }
        Ok(self.transform_message(first_sent.as_ref().unwrap_or(&Value::Null)))
    }

    async fn edit_message(&self, mut message: MessageToEdit) -> Result<()> {
        let sender_prefix = message
            .bridged_message
            .as_ref()
            .and_then(|b| b.user_handle.as_deref().or(b.user_display_name.as_deref()))
            .filter(|s| !s.is_empty())
            .map(|handle| format!("{handle}: "));
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            true,
        );
        let media_urls = message
            .media
            .iter()
            .chain(message.extra_media.iter())
            .map(|m| m.url.as_str())
            .filter(|u| !u.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let content = truncate_discord_content(
            format!("{} {media_urls}", message.text).trim(),
            DISCORD_MAX_CONTENT_CHARS,
        );
        if content.is_empty() {
            return Ok(());
        }
        let mut body = json!({ "content": content });
        merge_platform_extra(&mut body, message.platform_message_extra.as_ref());
        self.rest_json(
            reqwest::Method::PATCH,
            &format!("channels/{}/messages/{}", message.chat_id, message.message_id),
            Some(&body),
        )
        .await?;
        Ok(())
    }

    async fn get_chat_title(&self, chat_id: &str) -> Result<Option<String>> {
        {
            let guilds = self.guilds.lock().await;
            for g in guilds.values() {
                if let Some(channels) = g.get("channels").and_then(|v| v.as_array()) {
                    for c in channels {
                        if c.get("id").and_then(|v| v.as_str()) == Some(chat_id) {
                            if let Some(name) = c.get("name").and_then(|v| v.as_str()) {
                                return Ok(Some(match g.get("name").and_then(|v| v.as_str()) {
                                    Some(gn) => format!("{gn} / #{name}"),
                                    None => format!("#{name}"),
                                }));
                            }
                        }
                    }
                }
            }
        }
        if self.token.trim().is_empty() {
            return Ok(None);
        }
        let ch = self
            .rest_json(reqwest::Method::GET, &format!("channels/{chat_id}"), None)
            .await?;
        let Some(name) = ch.get("name").and_then(|v| v.as_str()) else {
            return Ok(None);
        };
        let gname = ch.get("guild_id").and_then(|v| v.as_str()).and_then(|gid| {
            self.guilds
                .try_lock()
                .ok()
                .and_then(|g| g.get(gid)?.get("name")?.as_str().map(ToOwned::to_owned))
        });
        Ok(Some(match gname {
            Some(g) => format!("{g} / #{name}"),
            None => format!("#{name}"),
        }))
    }

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let self_uid = self.self_user_id.lock().await.clone();
        let self_opt = if self_uid.is_empty() {
            None
        } else {
            Some(self_uid.as_str())
        };
        {
            let guilds = self.guilds.lock().await;
            for g in guilds.values() {
                let target_ch = g
                    .get("channels")
                    .and_then(|v| v.as_array())
                    .and_then(|chs| {
                        chs.iter()
                            .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(chat_id))
                    });
                if let Some(ch) = target_ch {
                    if let Some(members) = g.get("members").and_then(|v| v.as_array()) {
                        let parsed: Vec<GenericChatMember> = members
                            .iter()
                            .filter(|m| can_member_view_discord_channel(g, ch, m))
                            .filter_map(|m| {
                                parse_discord_guild_member("discord", chat_id, m, self_opt)
                            })
                            .collect();
                        if !parsed.is_empty() {
                            return Ok(Some(parsed));
                        }
                    }
                }
            }
        }
        if self.token.trim().is_empty() {
            return Ok(None);
        }
        let Ok(ch) = self
            .rest_json(reqwest::Method::GET, &format!("channels/{chat_id}"), None)
            .await
        else {
            return Ok(None);
        };
        if let Some(recipients) = ch.get("recipients").and_then(|v| v.as_array()) {
            let parsed: Vec<GenericChatMember> = recipients
                .iter()
                .filter_map(|u| {
                    parse_discord_user_member("discord", chat_id, u, None, self_opt)
                })
                .collect();
            return Ok(if parsed.is_empty() { None } else { Some(parsed) });
        }
        if let Some(gid) = ch.get("guild_id").and_then(|v| v.as_str()) {
            let perm_channel = if is_discord_thread_channel(&ch) {
                match ch.get("parent_id").and_then(|v| v.as_str()) {
                    Some(pid) => self
                        .rest_json(reqwest::Method::GET, &format!("channels/{pid}"), None)
                        .await
                        .unwrap_or_else(|_| ch.clone()),
                    None => ch.clone(),
                }
            } else {
                ch.clone()
            };
            let guild_val = match self
                .rest_json(reqwest::Method::GET, &format!("guilds/{gid}"), None)
                .await
            {
                Ok(g) => Some(g),
                Err(_) => self.guilds.lock().await.get(gid).cloned(),
            };
            let Some(guild) = guild_val else {
                return Ok(None);
            };
            if let Ok(Value::Array(list)) = self
                .rest_json(
                    reqwest::Method::GET,
                    &format!("guilds/{gid}/members?limit=1000"),
                    None,
                )
                .await
            {
                let parsed: Vec<GenericChatMember> = list
                    .iter()
                    .filter(|m| can_member_view_discord_channel(&guild, &perm_channel, m))
                    .filter_map(|m| parse_discord_guild_member("discord", chat_id, m, self_opt))
                    .collect();
                if !parsed.is_empty() {
                    return Ok(Some(parsed));
                }
            }
        }
        Ok(None)
    }

    fn is_possibly_kicked_error(&self, error: &anyhow::Error) -> bool {
        error.downcast_ref::<DiscordUserApiError>().is_some_and(|e| {
            (e.status == 403 && e.code == Some(50001)) || (e.status == 404 && e.code == Some(10003))
        })
    }

    async fn verify_removed_from_chat(&self, chat_id: &str, _error: &anyhow::Error) -> bool {
        if self.token.trim().is_empty() {
            return false;
        }
        match self
            .rest_json(reqwest::Method::GET, &format!("channels/{chat_id}"), None)
            .await
        {
            Ok(_) => false,
            Err(err) => self.is_possibly_kicked_error(&err),
        }
    }

    /// A bridged `/command` should reach the Discord bots of the channel, not
    /// just ours: resolve the command in the guild's application command index
    /// and invoke it the way a user would.
    async fn call_other_bot_command(&self, text: &str, chat_id: &str) -> Result<()> {
        if self.token.trim().is_empty() {
            return Ok(());
        }
        let mut guild_id = {
            let guilds = self.guilds.lock().await;
            guilds
                .iter()
                .find(|(_, g)| {
                    ["channels", "threads"].iter().any(|field| {
                        g.get(*field)
                            .and_then(|c| c.as_array())
                            .is_some_and(|cs| {
                                cs.iter()
                                    .any(|c| c.get("id").and_then(|v| v.as_str()) == Some(chat_id))
                            })
                    })
                })
                .map(|(id, _)| id.clone())
        };
        if guild_id.is_none() {
            if let Ok(ch) = self
                .rest_json(reqwest::Method::GET, &format!("channels/{chat_id}"), None)
                .await
            {
                guild_id = ch
                    .get("guild_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
            }
        }
        let Some(guild_id) = guild_id else {
            return Ok(());
        };
        let index = self
            .rest_json(
                reqwest::Method::GET,
                &format!("guilds/{guild_id}/application-command-index"),
                None,
            )
            .await?;
        let mut parts = text.trim_start_matches('/').split_whitespace();
        let Some(raw_cmd_name) = parts.next() else {
            return Ok(());
        };
        let command_name = raw_cmd_name.split('@').next().unwrap_or(raw_cmd_name);
        if command_name.is_empty() {
            return Ok(());
        }
        let args: Vec<&str> = parts.collect();
        let command = index
            .pointer("/application_commands")
            .and_then(|v| v.as_array())
            .and_then(|cmds| {
                cmds.iter().find(|c| {
                    let is_chat_input = c.get("type").and_then(|v| v.as_i64()).unwrap_or(1) == 1;
                    if !is_chat_input {
                        return false;
                    }
                    let name_matches = c
                        .get("name")
                        .and_then(|v| v.as_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(command_name));
                    let default_matches = c
                        .get("name_default")
                        .and_then(|v| v.as_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(command_name));
                    name_matches || default_matches
                })
            })
            .cloned();
        let Some(command) = command else {
            return Ok(());
        };
        let options = build_discord_interaction_options(&command, &args);
        let mut data = json!({
            "version": command.get("version"),
            "id": command.get("id"),
            "name": command
                .get("name_default")
                .or_else(|| command.get("name")),
            "type": command.get("type").and_then(|v| v.as_i64()).unwrap_or(1),
            "options": options,
            "application_command": command,
            "attachments": [],
        });
        // Guild-scoped application commands MUST carry `data.guild_id` in POST /interactions;
        // omitting it causes Discord to fail with HTTP 400 code 10005 (Unknown Integration).
        if let Some(cmd_guild_id) = command
            .get("guild_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("guild_id".to_string(), json!(cmd_guild_id));
            }
        }
        let body = json!({
            "type": 2,
            "application_id": command.get("application_id"),
            "guild_id": guild_id,
            "channel_id": chat_id,
            "session_id": self
                .session_id
                .lock()
                .await
                .clone()
                .unwrap_or_else(generate_snowflake_nonce),
            "data": data,
            "nonce": generate_snowflake_nonce(),
            "analytics_location": "slash_ui",
        });
        self.rest_json(reqwest::Method::POST, "interactions", Some(&body))
            .await?;
        Ok(())
    }
}

fn coerce_discord_option_value(opt_type: i64, raw: &str) -> Value {
    match opt_type {
        4 => raw
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        5 => match raw.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Value::Bool(true),
            "false" | "0" | "no" => Value::Bool(false),
            _ => Value::String(raw.to_string()),
        },
        10 => raw
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(raw.to_string())),
        _ => Value::String(raw.to_string()),
    }
}

fn map_discord_value_options(opts: &[Value], args: &[&str]) -> Vec<Value> {
    if opts.is_empty() || args.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, opt) in opts.iter().enumerate() {
        if idx >= args.len() {
            break;
        }
        let opt_type = opt.get("type").and_then(|v| v.as_i64()).unwrap_or(3);
        let opt_name = opt.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if opt_name.is_empty() {
            continue;
        }
        // For the last string option, join all remaining whitespace-separated tokens so
        // commands like `/msg player hello world` or `/execute say hi there` keep full text.
        let value = if idx + 1 == opts.len() && opt_type == 3 && args.len() > opts.len() {
            Value::String(args[idx..].join(" "))
        } else {
            coerce_discord_option_value(opt_type, args[idx])
        };
        out.push(json!({
            "type": opt_type,
            "name": opt_name,
            "value": value,
        }));
    }
    out
}

fn build_discord_interaction_options(command: &Value, args: &[&str]) -> Vec<Value> {
    let Some(opts) = command.get("options").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    if opts.is_empty() || args.is_empty() {
        return Vec::new();
    }
    // Support subcommands (type 1) if the first argument matches a subcommand option
    if let Some(sub) = opts.iter().find(|o| {
        o.get("type").and_then(|v| v.as_i64()) == Some(1)
            && o.get("name")
                .and_then(|v| v.as_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(args[0]))
    }) {
        let sub_name = sub.get("name").and_then(|v| v.as_str()).unwrap_or(args[0]);
        let sub_opts = sub
            .get("options")
            .and_then(|v| v.as_array())
            .map(|inner| map_discord_value_options(inner, &args[1..]))
            .unwrap_or_default();
        return vec![json!({
            "type": 1,
            "name": sub_name,
            "options": sub_opts,
        })];
    }
    map_discord_value_options(opts, args)
}

const DISCORD_PERM_ADMINISTRATOR: u64 = 1 << 3;
const DISCORD_PERM_VIEW_CHANNEL: u64 = 1 << 10;

pub(crate) fn is_discord_thread_channel(channel: &Value) -> bool {
    matches!(channel.get("type").and_then(|v| v.as_u64()), Some(10..=12))
}

fn parse_discord_perm_bits(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

/// Compute whether a guild member has `VIEW_CHANNEL` permission for a channel,
/// following Discord's permission hierarchy (owner -> base roles -> ADMINISTRATOR ->
/// `@everyone` overwrite -> role overwrites -> member overwrite).
pub fn can_member_view_discord_channel(guild: &Value, channel: &Value, member: &Value) -> bool {
    let Some(guild_id) = guild.get("id").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(user_id) = member.pointer("/user/id").and_then(|v| v.as_str()) else {
        return false;
    };
    if guild.get("owner_id").and_then(|v| v.as_str()) == Some(user_id) {
        return true;
    }

    // Build role_id -> permission bits map from guild.roles
    let mut role_perms: HashMap<&str, u64> = HashMap::new();
    let Some(roles) = guild.get("roles").and_then(|v| v.as_array()) else {
        return false;
    };
    for r in roles {
        if let Some(rid) = r.get("id").and_then(|v| v.as_str()) {
            role_perms.insert(rid, parse_discord_perm_bits(r.get("permissions")));
        }
    }

    let member_roles: Vec<&str> = member
        .get("roles")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut perms = *role_perms.get(guild_id).unwrap_or(&0);
    for rid in &member_roles {
        if let Some(bits) = role_perms.get(rid) {
            perms |= *bits;
        }
    }
    if (perms & DISCORD_PERM_ADMINISTRATOR) != 0 {
        return true;
    }

    // Resolve parent channel overwrites if this is a thread inside a cached guild
    let effective_channel = if is_discord_thread_channel(channel) {
        channel
            .get("parent_id")
            .and_then(|v| v.as_str())
            .and_then(|pid| {
                guild
                    .get("channels")
                    .and_then(|v| v.as_array())
                    .and_then(|chs| chs.iter().find(|c| c.get("id").and_then(|v| v.as_str()) == Some(pid)))
            })
            .unwrap_or(channel)
    } else {
        channel
    };

    if let Some(overwrites) = effective_channel
        .get("permission_overwrites")
        .and_then(|v| v.as_array())
    {
        // 1. @everyone overwrite (id == guild_id)
        if let Some(ow) = overwrites
            .iter()
            .find(|o| o.get("id").and_then(|v| v.as_str()) == Some(guild_id))
        {
            perms &= !parse_discord_perm_bits(ow.get("deny"));
            perms |= parse_discord_perm_bits(ow.get("allow"));
        }

        // 2. Role-specific overwrites
        let mut role_allow = 0u64;
        let mut role_deny = 0u64;
        for ow in overwrites {
            let Some(ow_id) = ow.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            if member_roles.contains(&ow_id) {
                role_allow |= parse_discord_perm_bits(ow.get("allow"));
                role_deny |= parse_discord_perm_bits(ow.get("deny"));
            }
        }
        perms &= !role_deny;
        perms |= role_allow;

        // 3. Member-specific overwrite (id == user_id)
        if let Some(ow) = overwrites
            .iter()
            .find(|o| o.get("id").and_then(|v| v.as_str()) == Some(user_id))
        {
            perms &= !parse_discord_perm_bits(ow.get("deny"));
            perms |= parse_discord_perm_bits(ow.get("allow"));
        }
    }

    (perms & DISCORD_PERM_VIEW_CHANNEL) != 0
}

pub(crate) fn extract_discord_text_channels(guild: &Value) -> Vec<&Value> {
    guild
        .get("channels")
        .and_then(|v| v.as_array())
        .map(|chs| {
            chs.iter()
                .filter(|c| {
                    matches!(
                        c.get("type").and_then(|v| v.as_u64()),
                        Some(0 | 5 | 10 | 11 | 12) | None
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn parse_discord_user_member(
    client_name: &str,
    chat_id: &str,
    user: &Value,
    nick: Option<&str>,
    self_user_id: Option<&str>,
) -> Option<GenericChatMember> {
    let uid = user.get("id").and_then(|v| v.as_str())?;
    if uid.is_empty() || self_user_id == Some(uid) {
        return None;
    }
    let username = user
        .get("username")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let global_name = user
        .get("global_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned);
    let display = nick
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .or(global_name)
        .or_else(|| username.clone())
        .unwrap_or_else(|| uid.to_string());
    let avatar_url = user.get("avatar").and_then(|v| v.as_str()).map(|hash| {
        let ext = if hash.starts_with("a_") { "gif" } else { "png" };
        format!("https://cdn.discordapp.com/avatars/{uid}/{hash}.{ext}")
    });
    Some(GenericChatMember {
        client_name: client_name.to_string(),
        chat_id: chat_id.to_string(),
        user_id: uid.to_string(),
        user_handle: username,
        user_display_name: Some(display),
        user_avatar_url: avatar_url,
    })
}

pub(crate) fn parse_discord_guild_member(
    client_name: &str,
    chat_id: &str,
    entry: &Value,
    self_user_id: Option<&str>,
) -> Option<GenericChatMember> {
    let user = entry.get("user")?;
    let nick = entry.get("nick").and_then(|v| v.as_str());
    parse_discord_user_member(client_name, chat_id, user, nick, self_user_id)
}

pub(crate) fn emit_discord_guild_members(
    client_name: &str,
    guild: &Value,
    self_user_id: Option<&str>,
    tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let Some(raw_members) = guild.get("members").and_then(|v| v.as_array()) else {
        return;
    };
    if raw_members.is_empty() {
        return;
    }
    for ch in extract_discord_text_channels(guild) {
        let Some(ch_id) = ch.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let parsed: Vec<GenericChatMember> = raw_members
            .iter()
            .filter(|m| can_member_view_discord_channel(guild, ch, m))
            .filter_map(|m| parse_discord_guild_member(client_name, ch_id, m, self_user_id))
            .collect();
        if !parsed.is_empty() {
            let _ = tx.send(ClientEvent::ChatMembers {
                client_name: client_name.to_string(),
                chat_id: ch_id.to_string(),
                members: parsed,
            });
        }
    }
}

