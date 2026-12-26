use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};

use super::{
    apply_outgoing_prefixes, mime_from_filename, preferred_ext_for_mime, prepend_bridging_prefix,
    sanitize_filename, BotCommandSpec, ChatMembershipAction, ClientEvent, GenericChatMember,
    GenericChatMemberEvent, GenericClient, GenericMedia, GenericMediaThumbnail, GenericMessage,
    GenericMessageEntity, GenericMessageReaction, MediaType, MessageToEdit, MessageToSend,
    ReactionStack,
};
use crate::db::Database;
use crate::utils::ffmpeg::{
    is_already_telegram_static_sticker_webp, is_animated_gif, is_animated_webp, probe_ffmpeg,
    sniff_media_mime, transcode_to_telegram_webm_sticker, transcode_to_telegram_webp_sticker,
    FfmpegInfo,
};

pub const TELEGRAM_EMOJI: &[&str] = &[
    "👍", "👎", "❤", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "🤬", "😢", "🎉", "🤩", "🤮", "💩",
    "🙏", "👌", "🕊", "🤡", "🥱", "🥴", "😍", "🐳", "❤‍🔥", "🌚", "🌭", "💯", "🤣", "⚡", "🍌", "🏆",
    "💔", "🤨", "😐", "🍓", "🍾", "💋", "🖕", "😈", "😴", "😭", "🤓", "👻", "👨‍💻", "👀", "🎃",
    "🙈", "😇", "😨", "🤝", "✍", "🤗", "🫡", "🎅", "🎄", "☃", "💅", "🤪", "🗿", "🆒", "💘", "🙉",
    "🦄", "😘", "💊", "🙊", "😎", "👾", "🤷‍♂", "🤷", "🤷‍♀", "😡",
];

#[derive(Debug, Clone)]
pub struct TelegramApiError {
    pub error_code: i64,
    pub description: String,
    pub retry_after: Option<u64>,
}

impl std::fmt::Display for TelegramApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TelegramError {}: {}", self.error_code, self.description)
    }
}

impl std::error::Error for TelegramApiError {}

pub fn to_telegram_reaction_emoji(emoji: &str) -> String {
    let stripped = emoji.replace('\u{FE0F}', "");
    for cand in [emoji, stripped.as_str()] {
        if TELEGRAM_EMOJI.contains(&cand) {
            return cand.to_string();
        }
    }
    "👀".to_string()
}

type PuppetChatCache = HashMap<(String, String, String), String>;
type PuppetMessageTokens = HashMap<(String, String), String>;
type PendingMediaGroups = HashMap<(String, String), PendingMediaGroup>;

struct PendingMediaGroup {
    base: GenericMessage,
    seq: u64,
}

/// Whitelist check for Telegram `Message` objects that contain actual user content
/// worth bridging. All service notifications (member joins/leaves, pinned messages,
/// title/photo changes, video chats, topic events, future service updates, etc.) are
/// excluded by default.
pub fn is_bridgable_telegram_message(msg: &Value) -> bool {
    let has_non_empty_str = |k: &str| {
        msg.get(k)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    };
    let has_photo = msg
        .get("photo")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty());
    let has_media_or_poll = [
        "poll",
        "sticker",
        "video",
        "animation",
        "document",
        "audio",
        "voice",
    ]
    .iter()
    .any(|k| msg.get(*k).is_some_and(|v| !v.is_null()));

    has_non_empty_str("text") || has_non_empty_str("caption") || has_photo || has_media_or_poll
}

pub fn parse_telegram_bot_id_from_token(token: &str) -> Option<i64> {
    let (id_part, secret_part) = token.trim().split_once(':')?;
    if id_part.is_empty() || secret_part.is_empty() {
        return None;
    }
    id_part.parse::<i64>().ok()
}

type PuppetChatDeniedCache = HashMap<(String, String, String), (String, std::time::Instant)>;

pub struct TelegramBotClient {
    token: String,
    api_root: String,
    server_root: String,
    db: Database,
    http: reqwest::Client,
    reactions: Arc<Mutex<ReactionStack>>,
    self_user_id: Arc<Mutex<Option<i64>>>,
    /// Verified puppet bot token per `(from_client, from_user_id, chat_id)`.
    puppet_chat_cache: Arc<Mutex<PuppetChatCache>>,
    /// Puppet bot tokens rejected with HTTP 401 Unauthorized, cached until the user sets a new token.
    invalid_puppet_tokens: Arc<Mutex<HashSet<String>>>,
    /// Temporary negative cache when a puppet bot cannot access a specific chat (400 chat not found / 403).
    puppet_chat_denied_cache: Arc<Mutex<PuppetChatDeniedCache>>,
    /// Puppet bot token that sent `(chat_id, message_id)` so edits/deletes use the same bot.
    puppet_message_tokens: Arc<Mutex<PuppetMessageTokens>>,
    /// Known Telegram numeric user IDs of configured puppet bots, used to ignore their echoed updates.
    puppet_bot_ids: Arc<Mutex<HashSet<i64>>>,
    /// Pending Telegram album messages grouped by `(chat_id, media_group_id)`.
    pending_media_groups: Arc<Mutex<PendingMediaGroups>>,
    ffmpeg_path: String,
    ffmpeg_info: Arc<Mutex<Option<Option<FfmpegInfo>>>>,
    stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl TelegramBotClient {
    pub fn new(token: String, server_root: String, db: Database) -> Arc<Self> {
        Self::with_api_root(token, "https://api.telegram.org".to_string(), server_root, db)
    }

    pub fn with_api_root(
        token: String,
        api_root: String,
        server_root: String,
        db: Database,
    ) -> Arc<Self> {
        Self::with_api_root_and_ffmpeg(token, api_root, server_root, db, "ffmpeg".to_string())
    }

    pub fn with_api_root_and_ffmpeg(
        token: String,
        api_root: String,
        server_root: String,
        db: Database,
        ffmpeg_path: String,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .build()
            .expect("reqwest client");
        Arc::new(Self {
            token,
            api_root: api_root.trim_end_matches('/').to_string(),
            server_root: server_root.trim_end_matches('/').to_string(),
            db,
            http,
            reactions: Arc::new(Mutex::new(ReactionStack::default())),
            self_user_id: Arc::new(Mutex::new(None)),
            puppet_chat_cache: Arc::new(Mutex::new(HashMap::new())),
            invalid_puppet_tokens: Arc::new(Mutex::new(HashSet::new())),
            puppet_chat_denied_cache: Arc::new(Mutex::new(HashMap::new())),
            puppet_message_tokens: Arc::new(Mutex::new(HashMap::new())),
            puppet_bot_ids: Arc::new(Mutex::new(HashSet::new())),
            pending_media_groups: Arc::new(Mutex::new(HashMap::new())),
            ffmpeg_path,
            ffmpeg_info: Arc::new(Mutex::new(None)),
            stop_tx: Mutex::new(None),
        })
    }

    fn share_handle(&self) -> Arc<Self> {
        Arc::new(Self {
            token: self.token.clone(),
            api_root: self.api_root.clone(),
            server_root: self.server_root.clone(),
            db: self.db.clone(),
            http: self.http.clone(),
            reactions: Arc::clone(&self.reactions),
            self_user_id: Arc::clone(&self.self_user_id),
            puppet_chat_cache: Arc::clone(&self.puppet_chat_cache),
            invalid_puppet_tokens: Arc::clone(&self.invalid_puppet_tokens),
            puppet_chat_denied_cache: Arc::clone(&self.puppet_chat_denied_cache),
            puppet_message_tokens: Arc::clone(&self.puppet_message_tokens),
            puppet_bot_ids: Arc::clone(&self.puppet_bot_ids),
            pending_media_groups: Arc::clone(&self.pending_media_groups),
            ffmpeg_path: self.ffmpeg_path.clone(),
            ffmpeg_info: Arc::clone(&self.ffmpeg_info),
            stop_tx: Mutex::new(None),
        })
    }

    async fn get_ffmpeg(&self) -> Option<FfmpegInfo> {
        let mut guard = self.ffmpeg_info.lock().await;
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
        let probed = probe_ffmpeg(&self.ffmpeg_path).await;
        *guard = Some(probed.clone());
        probed
    }

    fn endpoint_with_token(&self, token: &str, method: &str) -> String {
        format!("{}/bot{}/{}", self.api_root, token, method)
    }

    pub async fn call_api(&self, method: &str, payload: &Value) -> Result<Value> {
        self.call_api_with_token(&self.token, method, payload).await
    }

    async fn call_api_with_token(
        &self,
        token: &str,
        method: &str,
        payload: &Value,
    ) -> Result<Value> {
        for attempt in 0..=3u8 {
            let resp = self
                .http
                .post(self.endpoint_with_token(token, method))
                .json(payload)
                .send()
                .await
                .map_err(|err| {
                    anyhow!(
                        "Telegram HTTP request failed on {method}: {}",
                        crate::log_sink::redact_url_secrets(&err.to_string())
                    )
                })?;
            let body: Value = resp.json().await.map_err(|err| {
                anyhow!(
                    "Telegram invalid JSON response on {method}: {}",
                    crate::log_sink::redact_url_secrets(&err.to_string())
                )
            })?;
            if body.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                return Ok(body.get("result").cloned().unwrap_or(Value::Null));
            }
            let error_code = body.get("error_code").and_then(|v| v.as_i64()).unwrap_or(0);
            let description = body
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown Telegram error")
                .to_string();
            let retry_after = body.pointer("/parameters/retry_after").and_then(|v| v.as_u64());
            if error_code == 429 && attempt < 3 {
                if let Some(secs) = retry_after.filter(|&s| s <= 35) {
                    tokio::time::sleep(Duration::from_millis(secs.max(1) * 1000 + 500)).await;
                    continue;
                }
            }
            return Err(TelegramApiError {
                error_code,
                description,
                retry_after,
            }
            .into());
        }
        unreachable!()
    }

    pub async fn get_puppet_bot_info(&self, puppet_token: &str) -> Result<Value> {
        self.call_api_with_token(puppet_token, "getMe", &json!({}))
            .await
    }

    pub async fn refresh_puppet_bot_ids(&self) {
        if let Ok(tokens) = self.db.list_puppet_tokens("telegram").await {
            let mut ids = self.puppet_bot_ids.lock().await;
            ids.clear();
            for token in tokens {
                if let Some(id) = parse_telegram_bot_id_from_token(&token) {
                    ids.insert(id);
                }
            }
        }
    }

    pub async fn invalidate_puppet_cache(&self, from_client: &str, from_user_id: &str) {
        {
            let mut cache = self.puppet_chat_cache.lock().await;
            cache.retain(|(fc, uid, _), _| !(fc == from_client && uid == from_user_id));
        }
        {
            let mut denied = self.puppet_chat_denied_cache.lock().await;
            denied.retain(|(fc, uid, _), _| !(fc == from_client && uid == from_user_id));
        }
        self.refresh_puppet_bot_ids().await;
    }

    pub async fn should_ignore_incoming_user(&self, user: Option<&Value>) -> bool {
        let Some(u) = user else {
            return false;
        };
        let Some(uid) = u.get("id").and_then(|v| v.as_i64()) else {
            return false;
        };
        if *self.self_user_id.lock().await == Some(uid) {
            return true;
        }
        if self.puppet_bot_ids.lock().await.contains(&uid) {
            return true;
        }
        if u.get("is_bot").and_then(|v| v.as_bool()) == Some(true) {
            self.refresh_puppet_bot_ids().await;
            if self.puppet_bot_ids.lock().await.contains(&uid) {
                return true;
            }
        }
        false
    }

    pub async fn should_ignore_incoming_message(&self, msg: &Value) -> bool {
        if self.should_ignore_incoming_user(msg.get("from")).await {
            return true;
        }
        if let (Some(chat_id), Some(msg_id)) = (
            msg.pointer("/chat/id").and_then(|v| v.as_i64()),
            msg.get("message_id").and_then(|v| v.as_i64()),
        ) {
            if self
                .puppet_message_tokens
                .lock()
                .await
                .contains_key(&(chat_id.to_string(), msg_id.to_string()))
            {
                return true;
            }
        }
        false
    }

    async fn get_puppet_token_for_user(
        &self,
        from_client: &str,
        from_user_id: &str,
        chat_id: &str,
    ) -> Option<String> {
        if from_client.is_empty() || from_user_id.trim().is_empty() {
            return None;
        }
        let token = self
            .db
            .get_puppet(from_client, from_user_id, "telegram")
            .await
            .ok()
            .flatten()?;
        let token = token.trim().to_string();
        if token.is_empty() {
            return None;
        }
        if self.invalid_puppet_tokens.lock().await.contains(&token) {
            return None;
        }
        if let Some(bot_id) = parse_telegram_bot_id_from_token(&token) {
            self.puppet_bot_ids.lock().await.insert(bot_id);
        }
        let cache_key = (
            from_client.to_string(),
            from_user_id.to_string(),
            chat_id.to_string(),
        );
        if self
            .puppet_chat_cache
            .lock()
            .await
            .get(&cache_key)
            .is_some_and(|cached| cached == &token)
        {
            return Some(token);
        }
        {
            let denied = self.puppet_chat_denied_cache.lock().await;
            if let Some((denied_tok, until)) = denied.get(&cache_key) {
                if denied_tok == &token && std::time::Instant::now() < *until {
                    return None;
                }
            }
        }
        match self
            .call_api_with_token(&token, "getChat", &json!({ "chat_id": chat_id }))
            .await
        {
            Ok(_) => {
                let mut cache = self.puppet_chat_cache.lock().await;
                if cache.len() > 2000 {
                    cache.clear();
                }
                cache.insert(cache_key, token.clone());
                Some(token)
            }
            Err(err) => {
                if let Some(tg_err) = err.downcast_ref::<TelegramApiError>() {
                    if tg_err.error_code == 401 {
                        let mut bad = self.invalid_puppet_tokens.lock().await;
                        if bad.len() > 2000 {
                            bad.clear();
                        }
                        bad.insert(token);
                    } else if matches!(tg_err.error_code, 400 | 403) {
                        let mut denied = self.puppet_chat_denied_cache.lock().await;
                        if denied.len() > 2000 {
                            denied.clear();
                        }
                        denied.insert(
                            cache_key,
                            (token, std::time::Instant::now() + Duration::from_secs(600)),
                        );
                    }
                }
                tracing::warn!(
                    "[TelegramBotClient] Puppet bot for {from_client}:{from_user_id} cannot access chat {chat_id}, falling back to host bot: {err:#}"
                );
                None
            }
        }
    }

    async fn record_puppet_message_token(&self, chat_id: &str, message_id: &str, token: &str) {
        if message_id.is_empty() {
            return;
        }
        let mut map = self.puppet_message_tokens.lock().await;
        if map.len() > 2000 {
            map.clear();
        }
        map.insert((chat_id.to_string(), message_id.to_string()), token.to_string());
    }

    pub async fn get_file_download_url(&self, file_id: &str) -> Result<String> {
        let res = self.call_api("getFile", &json!({ "file_id": file_id })).await?;
        let file_path = res
            .get("file_path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Telegram getFile returned no file_path"))?;
        Ok(format!(
            "{}/file/bot{}/{}",
            self.api_root, self.token, file_path
        ))
    }

    pub async fn get_user_avatar_file_id(&self, user_id: i64) -> Result<Option<String>> {
        let res = self
            .call_api(
                "getUserProfilePhotos",
                &json!({ "user_id": user_id, "limit": 1 }),
            )
            .await?;
        let file_id = res
            .pointer("/photos/0/0/file_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        Ok(file_id)
    }

    pub async fn get_custom_emoji_sticker(&self, custom_emoji_id: &str) -> Result<Option<Value>> {
        let res = self
            .call_api(
                "getCustomEmojiStickers",
                &json!({ "custom_emoji_ids": [custom_emoji_id] }),
            )
            .await?;
        Ok(res.as_array().and_then(|arr| arr.first()).cloned())
    }

    pub async fn send_media_group(
        &self,
        chat_id: &str,
        media: &[Value],
        reply_to_message_id: Option<i64>,
    ) -> Result<Value> {
        let mut payload = json!({
            "chat_id": chat_id,
            "media": media,
        });
        if let Some(reply_id) = reply_to_message_id {
            payload["reply_parameters"] = json!({
                "chat_id": chat_id,
                "message_id": reply_id,
            });
        }
        self.call_api("sendMediaGroup", &payload).await
    }

    pub async fn get_chat_administrators(&self, chat_id: &str) -> Result<Vec<Value>> {
        let res = self
            .call_api("getChatAdministrators", &json!({ "chat_id": chat_id }))
            .await?;
        Ok(res.as_array().cloned().unwrap_or_default())
    }

    pub async fn get_chat_member(&self, chat_id: &str, user_id: i64) -> Result<Value> {
        self.call_api(
            "getChatMember",
            &json!({ "chat_id": chat_id, "user_id": user_id }),
        )
        .await
    }

    pub async fn set_chat_member_tag(
        &self,
        chat_id: &str,
        user_id: i64,
        tag: &str,
    ) -> Result<Value> {
        self.call_api(
            "setChatMemberTag",
            &json!({ "chat_id": chat_id, "user_id": user_id, "tag": tag }),
        )
        .await
    }

    pub async fn file_id_to_url(
        &self,
        file_id: &str,
        file_unique_id: Option<&str>,
        mime_type: &str,
        gzipped: bool,
    ) -> String {
        self.file_id_to_url_with_filename(file_id, file_unique_id, mime_type, None, gzipped)
            .await
    }

    pub async fn file_id_to_url_with_filename(
        &self,
        file_id: &str,
        file_unique_id: Option<&str>,
        mime_type: &str,
        filename: Option<&str>,
        gzipped: bool,
    ) -> String {
        let id = if let Some(uniq) = file_unique_id {
            if self.db.set_telegram_file_id(uniq, file_id).await.is_ok() {
                uniq.to_string()
            } else {
                file_id.to_string()
            }
        } else {
            file_id.to_string()
        };
        let filename_ext = filename
            .and_then(sanitize_filename)
            .and_then(|name| {
                let (_, ext) = name.rsplit_once('.')?;
                let ext = ext.to_ascii_lowercase();
                if !ext.is_empty()
                    && ext.len() <= 16
                    && ext
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    Some(ext)
                } else {
                    None
                }
            });
        let ext = filename_ext.unwrap_or_else(|| preferred_ext_for_mime(mime_type).to_string());
        format!(
            "{}/f/{}.{}{}",
            self.server_root,
            id,
            ext,
            if gzipped { ".gz" } else { "" }
        )
    }

    fn is_remote_url_fetch_error(err: &anyhow::Error) -> bool {
        if let Some(tg_err) = err.downcast_ref::<TelegramApiError>() {
            let lower = tg_err.description.to_ascii_lowercase();
            return tg_err.error_code == 400
                && (lower.contains("failed to get http url content")
                    || lower.contains("wrong file identifier/http url specified"));
        }
        false
    }

    fn is_reply_target_missing_error(err: &anyhow::Error) -> bool {
        if let Some(tg_err) = err.downcast_ref::<TelegramApiError>() {
            let lower = tg_err.description.to_ascii_lowercase();
            return tg_err.error_code == 400
                && (lower.contains("message to be replied not found")
                    || lower.contains("replied message not found")
                    || lower.contains("reply message not found"));
        }
        false
    }

    fn is_ignorable_reaction_error(err: &anyhow::Error) -> bool {
        if let Some(tg_err) = err.downcast_ref::<TelegramApiError>() {
            let lower = tg_err.description.to_ascii_lowercase();
            return tg_err.error_code == 400
                && (lower.contains("message to react not found")
                    || lower.contains("reaction_invalid"));
        }
        false
    }

    async fn prepare_telegram_sticker_upload(
        &self,
        media: &GenericMedia,
    ) -> Result<(Vec<u8>, &'static str, &'static str)> {
        let (raw_bytes, fetched_ct) = if let Some(raw) = media.raw_data.as_ref().filter(|b| !b.is_empty()) {
            (raw.clone(), None)
        } else if !media.url.is_empty() {
            let resp = self
                .http
                .get(&media.url)
                .send()
                .await
                .with_context(|| format!("failed to download sticker media from {}", media.url))?;
            if !resp.status().is_success() {
                return Err(anyhow!(
                    "failed to download sticker media: HTTP {}",
                    resp.status()
                ));
            }
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(';').next().unwrap_or("").trim().to_string())
                .filter(|s| !s.is_empty() && s != "application/octet-stream");
            let bytes = resp.bytes().await?.to_vec();
            (bytes, ct)
        } else {
            return Err(anyhow!("sticker media has neither raw_data nor url"));
        };

        if raw_bytes.is_empty() {
            return Err(anyhow!("sticker media payload is empty"));
        }

        let sniffed = sniff_media_mime(&raw_bytes);
        let declared = media.mime_type.trim();
        let effective_mime = sniffed
            .or(fetched_ct.as_deref())
            .or((!declared.is_empty() && declared != "application/octet-stream").then_some(declared))
            .unwrap_or("application/octet-stream");

        let animated_webp = effective_mime == "image/webp" && is_animated_webp(&raw_bytes);
        let animated_gif = effective_mime == "image/gif" && is_animated_gif(&raw_bytes);
        let is_video_sticker =
            effective_mime.starts_with("video/") || animated_webp || animated_gif;

        if is_video_sticker {
            let ffmpeg = self
                .get_ffmpeg()
                .await
                .ok_or_else(|| anyhow!("ffmpeg is not available for video sticker conversion"))?;
            match transcode_to_telegram_webm_sticker(&ffmpeg, &raw_bytes, Duration::from_secs(30))
                .await
            {
                Ok(webm) => return Ok((webm, "sticker.webm", "video/webm")),
                Err(err) if animated_webp => {
                    tracing::warn!(
                        "[TelegramBotClient] Animated WebP sticker to WebM failed, falling back to static WebP: {err:#}"
                    );
                    let webp = transcode_to_telegram_webp_sticker(
                        &ffmpeg,
                        &raw_bytes,
                        Duration::from_secs(20),
                    )
                    .await?;
                    return Ok((webp, "sticker.webp", "image/webp"));
                }
                Err(err) => return Err(err),
            }
        }

        if is_already_telegram_static_sticker_webp(&raw_bytes) {
            return Ok((raw_bytes, "sticker.webp", "image/webp"));
        }

        let ffmpeg = self
            .get_ffmpeg()
            .await
            .ok_or_else(|| anyhow!("ffmpeg is not available for image sticker conversion"))?;
        let webp =
            transcode_to_telegram_webp_sticker(&ffmpeg, &raw_bytes, Duration::from_secs(20))
                .await?;
        Ok((webp, "sticker.webp", "image/webp"))
    }

    async fn upload_media_multipart_with_token(
        &self,
        token: &str,
        upload: MultipartUpload<'_>,
    ) -> Result<Value> {
        let part = Part::bytes(upload.data).file_name(upload.filename);
        let part = match upload.mime_type {
            Some(mime) => part
                .mime_str(mime)
                .with_context(|| format!("invalid multipart mime type: {mime}"))?,
            None => part,
        };
        let mut form = Form::new()
            .text("chat_id", upload.chat_id.to_string())
            .text("disable_notification", "true")
            .part(upload.field_name.to_string(), part);
        if let Some(cap) = upload.caption.filter(|s| !s.is_empty()) {
            form = form.text("caption", cap.to_string());
        }
        if let Some(r) = upload.reply_to {
            form = form.text("reply_to_message_id", r.to_string());
        }
        let resp = self
            .http
            .post(self.endpoint_with_token(token, upload.method))
            .multipart(form)
            .send()
            .await
            .map_err(|err| {
                anyhow!(
                    "Telegram multipart upload failed on {}: {}",
                    upload.method,
                    crate::log_sink::redact_url_secrets(&err.to_string())
                )
            })?;
        let body: Value = resp.json().await?;
        if body.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(body.get("result").cloned().unwrap_or(Value::Null));
        }
        Err(TelegramApiError {
            error_code: body.get("error_code").and_then(|v| v.as_i64()).unwrap_or(0),
            description: body
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("multipart upload failed")
                .to_string(),
            retry_after: body.pointer("/parameters/retry_after").and_then(|v| v.as_u64()),
        }
        .into())
    }

    async fn send_message_with_token(
        &self,
        token: &str,
        is_puppet: bool,
        mut message: MessageToSend,
    ) -> Result<GenericMessage> {
        let sender_prefix = if is_puppet {
            None
        } else {
            message
                .bridged_message
                .as_ref()
                .and_then(|b| b.user_display_name.as_deref())
                .filter(|s| !s.is_empty())
                .map(|name| format!("{name}: "))
        };
        let include_media_prefix = !is_puppet || message.media.is_none();
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            include_media_prefix,
        );

        let reply_id = message
            .message_id_replied
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok());
        let tg_entities = to_telegram_entities(message.entities.as_deref());

        // If sending multiple photo/video items (2..=10), try Telegram's native sendMediaGroup first.
        if !message.extra_media.is_empty() {
            let all_media = message.all_media();
            let can_media_group = all_media.len() <= 10
                && all_media
                    .iter()
                    .all(|m| matches!(m.media_type, MediaType::Photo | MediaType::Video));
            if can_media_group {
                let mut items = Vec::with_capacity(all_media.len());
                for (idx, media) in all_media.iter().enumerate() {
                    let content = if is_puppet {
                        media.url.as_str()
                    } else {
                        media
                            .telegram_file_id
                            .as_deref()
                            .unwrap_or(media.url.as_str())
                    };
                    let mut item = json!({
                        "type": if media.media_type == MediaType::Video { "video" } else { "photo" },
                        "media": content,
                    });
                    if idx == 0 && (!is_puppet || !message.text.is_empty()) {
                        item["caption"] = json!(message.text);
                        if let Some(ents) = &tg_entities {
                            item["caption_entities"] = json!(ents);
                        }
                    }
                    items.push(item);
                }
                let mut mg_payload = json!({
                    "chat_id": message.chat_id,
                    "media": items,
                    "disable_notification": true,
                });
                if let Some(r) = reply_id {
                    mg_payload["reply_to_message_id"] = json!(r);
                }
                if let Ok(Value::Array(sent_list)) = self
                    .call_api_with_token(token, "sendMediaGroup", &mg_payload)
                    .await
                {
                    if let Some(first) = sent_list.first() {
                        let result = self.transform_message(first).await;
                        if is_puppet {
                            for item in &sent_list {
                                if let Some(mid) = item.get("message_id").and_then(|v| v.as_i64()) {
                                    self.record_puppet_message_token(
                                        &message.chat_id,
                                        &mid.to_string(),
                                        token,
                                    )
                                    .await;
                                }
                            }
                        }
                        return Ok(result);
                    }
                }
            }
        }

        let (method, field) = match message.media.as_ref() {
            Some(m) => match m.media_type {
                MediaType::Sticker => ("sendSticker", "sticker"),
                MediaType::Photo if m.size < 5_000_000 => ("sendPhoto", "photo"),
                MediaType::Photo | MediaType::File => ("sendDocument", "document"),
                MediaType::Video => ("sendVideo", "video"),
            },
            None => ("sendMessage", "text"),
        };

        let mut payload = json!({
            "chat_id": message.chat_id,
            "disable_notification": true,
        });
        if let Some(r) = reply_id {
            payload["reply_to_message_id"] = json!(r);
        }
        if let Some(media) = &message.media {
            // Telegram file_ids are bound to the bot that received them; never pass the host bot's
            // file_id to a different puppet bot to avoid cross-bot boundary errors.
            let content = if is_puppet {
                media.url.as_str()
            } else {
                media
                    .telegram_file_id
                    .as_deref()
                    .unwrap_or(media.url.as_str())
            };
            payload[field] = json!(content);
            if method != "sendSticker" && (!is_puppet || !message.text.is_empty()) {
                payload["caption"] = json!(message.text);
                if let Some(ents) = &tg_entities {
                    payload["caption_entities"] = json!(ents);
                }
            }
        } else {
            let text_out = if message.text.trim().is_empty() {
                "[空消息]".to_string()
            } else {
                message.text.clone()
            };
            payload["text"] = json!(text_out);
            if let Some(ents) = &tg_entities {
                payload["entities"] = json!(ents);
            }
        }
        crate::clients::merge_platform_extra(&mut payload, message.platform_message_extra.as_ref());

        let mut fell_back_to_text = false;
        let has_reusable_sticker_file_id = !is_puppet
            && message
                .media
                .as_ref()
                .is_some_and(|m| m.media_type == MediaType::Sticker && m.telegram_file_id.is_some());
        let converted_sticker_sent = if let Some(media) = message
            .media
            .as_ref()
            .filter(|m| m.media_type == MediaType::Sticker && !has_reusable_sticker_file_id)
        {
            match self.prepare_telegram_sticker_upload(media).await {
                Ok((data, filename, mime_type)) => match self
                    .upload_media_multipart_with_token(
                        token,
                        MultipartUpload {
                            method: "sendSticker",
                            field_name: "sticker",
                            chat_id: &message.chat_id,
                            data,
                            filename: filename.to_string(),
                            mime_type: Some(mime_type),
                            caption: None,
                            reply_to: reply_id,
                        },
                    )
                    .await
                {
                    Ok(v) => Some(v),
                    Err(err) => {
                        tracing::warn!(
                            "[TelegramBotClient] Converted sticker upload failed for {}: {err:#}",
                            media.url
                        );
                        None
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        "[TelegramBotClient] Failed to convert sticker media {}: {err:#}",
                        media.url
                    );
                    None
                }
            }
        } else {
            None
        };

        let sent = if let Some(v) = converted_sticker_sent {
            v
        } else {
            let call_res = match self.call_api_with_token(token, method, &payload).await {
                Err(err)
                    if payload.get("reply_to_message_id").is_some()
                        && Self::is_reply_target_missing_error(&err) =>
                {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.remove("reply_to_message_id");
                    }
                    self.call_api_with_token(token, method, &payload).await
                }
                other => other,
            };
            match call_res {
                Ok(v) => v,
                Err(err) if message.media.is_some() && Self::is_remote_url_fetch_error(&err) => {
                    let media = message.media.as_ref().unwrap();
                    let mut uploaded = None;
                    if let Some(raw) = media.raw_data.clone() {
                        let ext = mime_guess::get_mime_extensions_str(&media.mime_type)
                            .and_then(|e| e.first().copied())
                            .unwrap_or("bin");
                        let caption = if method == "sendSticker" {
                            None
                        } else {
                            Some(message.text.as_str())
                        };
                        if let Ok(v) = self
                            .upload_media_multipart_with_token(
                                token,
                                MultipartUpload {
                                    method,
                                    field_name: field,
                                    chat_id: &message.chat_id,
                                    data: raw,
                                    filename: format!("media.{ext}"),
                                    mime_type: (!media.mime_type.trim().is_empty())
                                        .then_some(media.mime_type.as_str()),
                                    caption,
                                    reply_to: reply_id,
                                },
                            )
                            .await
                        {
                            uploaded = Some(v);
                        }
                    }
                    match uploaded {
                        Some(v) => v,
                        None => {
                            fell_back_to_text = true;
                            let fallback_text = format!("{} {}", message.text, media.url)
                                .trim()
                                .to_string();
                            let mut fb = json!({
                                "chat_id": message.chat_id,
                                "text": fallback_text,
                                "disable_notification": true,
                            });
                            if let Some(r) = reply_id {
                                fb["reply_to_message_id"] = json!(r);
                            }
                            if let Some(ents) = &tg_entities {
                                fb["entities"] = json!(ents);
                            }
                            self.call_api_with_token(token, "sendMessage", &fb).await?
                        }
                    }
                }
                Err(err) => return Err(err),
            }
        };

        let mut result = self.transform_message(&sent).await;
        if message
            .media
            .as_ref()
            .is_some_and(|m| m.media_type == MediaType::Sticker)
            && !fell_back_to_text
        {
            if is_puppet && message.text.trim().is_empty() {
                // Sticker sent directly by the puppet already shows who sent it; skip extra text.
                result.media_message_id = Some(result.message_id.clone());
            } else {
                let mut text_payload = json!({
                    "chat_id": message.chat_id,
                    "text": message.text,
                    "disable_notification": true,
                });
                if let Some(r) = reply_id {
                    text_payload["reply_to_message_id"] = json!(r);
                }
                let second = self
                    .call_api_with_token(token, "sendMessage", &text_payload)
                    .await?;
                result.media_message_id = Some(result.message_id.clone());
                if let Some(second_id) = second.get("message_id").and_then(|v| v.as_i64()) {
                    result.message_id = second_id.to_string();
                }
            }
        }
        if is_puppet {
            self.record_puppet_message_token(&message.chat_id, &result.message_id, token)
                .await;
            if let Some(media_id) = result.media_message_id.as_deref() {
                self.record_puppet_message_token(&message.chat_id, media_id, token)
                    .await;
            }
        }
        // Fallback for any remaining extra_media when sendMediaGroup wasn't used
        for extra in &message.extra_media {
            let extra_sent = if extra.media_type == MediaType::Sticker
                && !(!is_puppet && extra.telegram_file_id.is_some())
            {
                match self.prepare_telegram_sticker_upload(extra).await {
                    Ok((data, filename, mime_type)) => self
                        .upload_media_multipart_with_token(
                            token,
                            MultipartUpload {
                                method: "sendSticker",
                                field_name: "sticker",
                                chat_id: &message.chat_id,
                                data,
                                filename: filename.to_string(),
                                mime_type: Some(mime_type),
                                caption: None,
                                reply_to: None,
                            },
                        )
                        .await
                        .ok(),
                    Err(_) => None,
                }
            } else {
                None
            };
            let extra_sent = match extra_sent {
                Some(v) => Ok(v),
                None => {
                    let (emethod, efield) = match extra.media_type {
                        MediaType::Sticker => ("sendSticker", "sticker"),
                        MediaType::Photo if extra.size < 5_000_000 => ("sendPhoto", "photo"),
                        MediaType::Photo | MediaType::File => ("sendDocument", "document"),
                        MediaType::Video => ("sendVideo", "video"),
                    };
                    let content = if is_puppet {
                        extra.url.as_str()
                    } else {
                        extra
                            .telegram_file_id
                            .as_deref()
                            .unwrap_or(extra.url.as_str())
                    };
                    let epayload = json!({
                        "chat_id": message.chat_id,
                        "disable_notification": true,
                        efield: content,
                    });
                    self.call_api_with_token(token, emethod, &epayload).await
                }
            };
            if let Ok(extra_sent) = extra_sent {
                if is_puppet {
                    if let Some(mid) = extra_sent.get("message_id").and_then(|v| v.as_i64()) {
                        self.record_puppet_message_token(
                            &message.chat_id,
                            &mid.to_string(),
                            token,
                        )
                        .await;
                    }
                }
            }
        }
        Ok(result)
    }

    pub async fn dispatch_incoming_message(
        &self,
        msg: &Value,
        tx: &mpsc::UnboundedSender<ClientEvent>,
        media_group_debounce: Duration,
    ) {
        if !is_bridgable_telegram_message(msg) {
            return;
        }
        let gm = self.transform_message(msg).await;
        let Some(group_id) = msg
            .get("media_group_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        else {
            let _ = tx.send(ClientEvent::Message(gm));
            return;
        };

        let key = (gm.chat_id.clone(), group_id);
        let expected_seq = {
            let mut groups = self.pending_media_groups.lock().await;
            if let Some(entry) = groups.get_mut(&key) {
                entry.seq += 1;
                if let Some(m) = gm.media {
                    if entry.base.media.is_none() {
                        entry.base.media = Some(m);
                    } else {
                        entry.base.extra_media.push(m);
                    }
                }
                if !gm.extra_media.is_empty() {
                    entry.base.extra_media.extend(gm.extra_media);
                }
                if entry.base.text.is_empty() && !gm.text.is_empty() {
                    entry.base.text = gm.text;
                    entry.base.entities = gm.entities;
                }
                if let Some(bp) = gm.bridging_prefix {
                    match entry.base.bridging_prefix.as_mut() {
                        None => entry.base.bridging_prefix = Some(bp),
                        Some(existing) if !existing.contains(&bp) => existing.push_str(&bp),
                        _ => {}
                    }
                }
                if entry.base.media_bridging_prefix.is_none() {
                    entry.base.media_bridging_prefix = gm.media_bridging_prefix;
                }
                if entry.base.message_id_replied.is_none() && gm.message_id_replied.is_some() {
                    entry.base.message_id_replied = gm.message_id_replied;
                    entry.base.message_replied = gm.message_replied;
                    entry.base.user_id_replied = gm.user_id_replied;
                    entry.base.user_name_replied = gm.user_name_replied;
                    entry.base.user_link_replied = gm.user_link_replied;
                }
                entry.seq
            } else {
                groups.insert(key.clone(), PendingMediaGroup { base: gm, seq: 1 });
                1
            }
        };

        let groups_arc = Arc::clone(&self.pending_media_groups);
        let tx_clone = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(media_group_debounce).await;
            let ready = {
                let mut groups = groups_arc.lock().await;
                if groups.get(&key).is_some_and(|e| e.seq == expected_seq) {
                    groups.remove(&key).map(|e| e.base)
                } else {
                    None
                }
            };
            if let Some(merged) = ready {
                let _ = tx_clone.send(ClientEvent::Message(merged));
            }
        });
    }

    pub async fn transform_message(&self, msg: &Value) -> GenericMessage {
        let text = msg
            .get("text")
            .and_then(|v| v.as_str())
            .or_else(|| msg.get("caption").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();

        let from = msg.get("from");
        let user_id = from
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string())
            .unwrap_or_default();
        let display_name = get_user_display_name(from);
        let handle = from
            .and_then(|u| u.get("username"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| display_name.clone());
        let user_link = get_user_link(from);
        let user_avatar_url = from
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_i64())
            .map(|id| format!("{}/tavatar/{id}", self.server_root));

        let chat_id = msg
            .pointer("/chat/id")
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string())
            .unwrap_or_default();
        let message_id = msg
            .get("message_id")
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string())
            .unwrap_or_default();
        let unix_date = msg.get("date").and_then(|v| v.as_i64());

        let reply = msg.get("reply_to_message");
        let message_replied = match reply {
            Some(r) => Some(Box::new(Box::pin(self.transform_message(r)).await)),
            None => None,
        };
        let message_id_replied = reply
            .and_then(|r| r.get("message_id"))
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string());
        let user_id_replied = reply
            .and_then(|r| r.pointer("/from/id"))
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string());
        let user_name_replied = reply.map(|r| get_user_display_name(r.get("from")));
        let user_link_replied = reply.and_then(|r| get_user_link(r.get("from")));

        let raw_entities = msg
            .get("entities")
            .or_else(|| msg.get("caption_entities"))
            .and_then(|v| v.as_array());
        let entities = raw_entities.map(|arr| {
            arr.iter()
                .filter_map(|e| transform_entity(e, &text, &self.server_root))
                .collect::<Vec<_>>()
        });

        let mut result = GenericMessage {
            client_name: "telegram".to_string(),
            text,
            user_id,
            user_handle: Some(handle),
            user_display_name: Some(display_name),
            user_link,
            user_avatar_url,
            chat_id,
            message_id,
            unix_date,
            entities,
            message_id_replied,
            message_replied,
            user_id_replied,
            user_name_replied,
            user_link_replied,
            platform_message: Some(msg.clone()),
            ..Default::default()
        };

        if let Some(arr) = raw_entities {
            if arr
                .iter()
                .any(|e| e.get("type").and_then(|v| v.as_str()) == Some("spoiler"))
            {
                let mut utf16: Vec<u16> = result.text.encode_utf16().collect();
                for e in arr {
                    if e.get("type").and_then(|v| v.as_str()) == Some("spoiler") {
                        if let (Some(offset), Some(length)) = (
                            e.get("offset").and_then(|v| v.as_u64()).map(|n| n as usize),
                            e.get("length").and_then(|v| v.as_u64()).map(|n| n as usize),
                        ) {
                            let end = (offset + length).min(utf16.len());
                            for unit in utf16.iter_mut().take(end).skip(offset) {
                                *unit = '\u{2588}' as u16;
                            }
                        }
                    }
                }
                result.text = String::from_utf16_lossy(&utf16);
            }
        }

        if let Some(poll) = msg.get("poll") {
            let anon = poll
                .get("is_anonymous")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let question = poll.get("question").and_then(|v| v.as_str()).unwrap_or("");
            let description = poll
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let options = poll
                .get("options")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|o| {
                            let otext = o.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            if anon {
                                format!("- {otext}")
                            } else {
                                let count = o
                                    .get("voter_count")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);
                                format!("- {otext} ({count} 人投票)")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let total = poll
                .get("total_voter_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let label = if anon { "匿名投票" } else { "投票" };
            result.text =
                format!("[{label}] {question}\n\n{description}\n\n{options}\n\n{total} 人已投票");
        }

        if raw_entities.is_some_and(|arr| {
            arr.iter()
                .any(|e| e.get("type").and_then(|v| v.as_str()) == Some("custom_emoji"))
        }) {
            prepend_bridging_prefix(
                &mut result.bridging_prefix,
                "[点击 emoji 查看对应自定义表情] ",
            );
        }

        if msg.get("forward_origin").is_some()
            || msg.get("forward_from").is_some()
            || msg.get("forward_from_chat").is_some()
            || msg.get("forward_sender_name").is_some()
        {
            prepend_bridging_prefix(
                &mut result.bridging_prefix,
                &format!("[转发自 {}] ", transform_forward_origin(msg)),
            );
        }

        let has_media_spoiler = msg
            .get("has_media_spoiler")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Attach photo/video/document/sticker if present
        let photo = msg
            .get("photo")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.last());
        let video = msg.get("video").or_else(|| msg.get("animation"));
        let sticker = msg.get("sticker");
        let document = msg
            .get("document")
            .or_else(|| msg.get("audio"))
            .or_else(|| msg.get("voice"));

        if let Some(st) = sticker {
            if let Some(fid) = st.get("file_id").and_then(|v| v.as_str()) {
                let uniq = st.get("file_unique_id").and_then(|v| v.as_str());
                let emoji = st.get("emoji").and_then(|v| v.as_str()).unwrap_or("🖼️");
                let is_animated = st
                    .get("is_animated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if is_animated {
                    let preview_url = if let Some(u) = uniq {
                        let _ = self.db.set_telegram_file_id(u, fid).await;
                        format!("{}/tgsuniq/{u}", self.server_root)
                    } else {
                        format!("{}/tgs/{fid}", self.server_root)
                    };
                    prepend_bridging_prefix(
                        &mut result.bridging_prefix,
                        &format!("[{emoji} TGS 贴纸] {preview_url} "),
                    );
                    result.sticker_preview = extract_thumbnail(st, self).await;
                } else {
                    let is_video = st.get("is_video").and_then(|v| v.as_bool()).unwrap_or(false);
                    let mime = if is_video { "video/webm" } else { "image/jpeg" };
                    let url = self.file_id_to_url(fid, uniq, mime, false).await;
                    prepend_bridging_prefix(
                        &mut result.media_bridging_prefix,
                        &format!("[{emoji} 贴纸] "),
                    );
                    result.media = Some(GenericMedia {
                        media_type: MediaType::Sticker,
                        url,
                        thumbnail: extract_thumbnail(st, self).await,
                        mime_type: mime.to_string(),
                        filename: None,
                        size: st.get("file_size").and_then(|v| v.as_u64()).unwrap_or(0),
                        width: st.get("width").and_then(|v| v.as_u64()).map(|w| w as u32),
                        height: st.get("height").and_then(|v| v.as_u64()).map(|h| h as u32),
                        telegram_file_id: Some(fid.to_string()),
                        is_animation: None,
                        raw_data: None,
                    });
                }
            }
        } else if let Some(v) = video {
            if let Some(fid) = v.get("file_id").and_then(|x| x.as_str()) {
                let uniq = v.get("file_unique_id").and_then(|x| x.as_str());
                let filename = v
                    .get("file_name")
                    .and_then(|x| x.as_str())
                    .and_then(sanitize_filename);
                let mime = resolve_telegram_mime(
                    v.get("mime_type").and_then(|x| x.as_str()),
                    filename.as_deref(),
                    "video/mp4",
                );
                let url = self
                    .file_id_to_url_with_filename(fid, uniq, &mime, filename.as_deref(), false)
                    .await;
                if has_media_spoiler {
                    prepend_bridging_prefix(
                        &mut result.bridging_prefix,
                        &format!("[带有内容警告的媒体] {url} "),
                    );
                } else {
                    prepend_bridging_prefix(&mut result.media_bridging_prefix, "[视频] ");
                    result.media = Some(GenericMedia {
                        media_type: MediaType::Video,
                        url,
                        thumbnail: extract_thumbnail(v, self).await,
                        mime_type: mime,
                        filename,
                        size: v.get("file_size").and_then(|x| x.as_u64()).unwrap_or(0),
                        width: v.get("width").and_then(|x| x.as_u64()).map(|w| w as u32),
                        height: v.get("height").and_then(|x| x.as_u64()).map(|h| h as u32),
                        telegram_file_id: None,
                        is_animation: if msg.get("animation").is_some() {
                            Some(true)
                        } else {
                            None
                        },
                        raw_data: None,
                    });
                }
            }
        } else if let Some(p) = photo {
            if let Some(fid) = p.get("file_id").and_then(|x| x.as_str()) {
                let uniq = p.get("file_unique_id").and_then(|x| x.as_str());
                let url = self.file_id_to_url(fid, uniq, "image/jpeg", false).await;
                if has_media_spoiler {
                    prepend_bridging_prefix(
                        &mut result.bridging_prefix,
                        &format!("[带有内容警告的媒体] {url} "),
                    );
                } else {
                    prepend_bridging_prefix(&mut result.media_bridging_prefix, "[图片] ");
                    result.media = Some(GenericMedia {
                        media_type: MediaType::Photo,
                        url,
                        thumbnail: None,
                        mime_type: "image/jpeg".to_string(),
                        filename: None,
                        size: p.get("file_size").and_then(|x| x.as_u64()).unwrap_or(0),
                        width: p.get("width").and_then(|x| x.as_u64()).map(|w| w as u32),
                        height: p.get("height").and_then(|x| x.as_u64()).map(|h| h as u32),
                        telegram_file_id: None,
                        is_animation: None,
                        raw_data: None,
                    });
                }
            }
        } else if let Some(d) = document {
            if let Some(fid) = d.get("file_id").and_then(|x| x.as_str()) {
                let uniq = d.get("file_unique_id").and_then(|x| x.as_str());
                let is_voice = msg.get("document").is_none()
                    && msg.get("audio").is_none()
                    && msg.get("voice").is_some();
                let is_audio = msg.get("document").is_none() && msg.get("audio").is_some();
                let default_mime = if is_voice {
                    "audio/ogg"
                } else if is_audio {
                    "audio/mpeg"
                } else {
                    "application/octet-stream"
                };
                let mut filename = d
                    .get("file_name")
                    .and_then(|x| x.as_str())
                    .and_then(sanitize_filename);
                let mime = resolve_telegram_mime(
                    d.get("mime_type").and_then(|x| x.as_str()),
                    filename.as_deref(),
                    default_mime,
                );
                if filename.is_none() {
                    if is_voice {
                        let ext = preferred_ext_for_mime(&mime);
                        filename = Some(format!("voice.{ext}"));
                    } else if is_audio {
                        let ext = preferred_ext_for_mime(&mime);
                        let title = d.get("title").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty());
                        let performer = d.get("performer").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty());
                        filename = match (performer, title) {
                            (Some(p), Some(t)) => sanitize_filename(&format!("{p} - {t}.{ext}")),
                            (None, Some(t)) => sanitize_filename(&format!("{t}.{ext}")),
                            _ => Some(format!("audio.{ext}")),
                        };
                    }
                }
                let url = self
                    .file_id_to_url_with_filename(fid, uniq, &mime, filename.as_deref(), false)
                    .await;
                prepend_bridging_prefix(&mut result.media_bridging_prefix, "[文件] ");
                result.media = Some(GenericMedia {
                    media_type: MediaType::File,
                    url,
                    thumbnail: extract_thumbnail(d, self).await,
                    mime_type: mime,
                    filename,
                    size: d.get("file_size").and_then(|x| x.as_u64()).unwrap_or(0),
                    width: None,
                    height: None,
                    telegram_file_id: None,
                    is_animation: None,
                    raw_data: None,
                });
            }
        }

        result
    }
}

fn resolve_telegram_mime(
    raw_mime: Option<&str>,
    filename: Option<&str>,
    default_mime: &str,
) -> String {
    if let Some(m) = raw_mime
        .map(|s| s.split(';').next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty() && *s != "application/octet-stream")
    {
        return m.to_string();
    }
    if let Some(inferred) = filename.and_then(mime_from_filename) {
        return inferred.to_string();
    }
    default_mime.to_string()
}

struct MultipartUpload<'a> {
    method: &'a str,
    field_name: &'a str,
    chat_id: &'a str,
    data: Vec<u8>,
    filename: String,
    mime_type: Option<&'a str>,
    caption: Option<&'a str>,
    reply_to: Option<i64>,
}

async fn extract_thumbnail(att: &Value, client: &TelegramBotClient) -> Option<GenericMediaThumbnail> {
    let thumb = att.get("thumbnail")?;
    let fid = thumb.get("file_id")?.as_str()?;
    let uniq = thumb.get("file_unique_id").and_then(|v| v.as_str());
    let url = client.file_id_to_url(fid, uniq, "image/jpeg", false).await;
    Some(GenericMediaThumbnail {
        url,
        width: thumb.get("width").and_then(|v| v.as_u64()).map(|w| w as u32),
        height: thumb
            .get("height")
            .and_then(|v| v.as_u64())
            .map(|h| h as u32),
        size: thumb.get("file_size").and_then(|v| v.as_u64()),
        mime_type: "image/jpeg".to_string(),
        raw_data: None,
    })
}

fn get_user_display_name(user: Option<&Value>) -> String {
    let Some(u) = user else {
        return String::new();
    };
    let first = u.get("first_name").and_then(|v| v.as_str()).unwrap_or("");
    let last = u.get("last_name").and_then(|v| v.as_str()).unwrap_or("");
    format!("{first} {last}").trim().to_string()
}

fn get_user_link(user: Option<&Value>) -> Option<String> {
    let u = user?;
    if let Some(username) = u.get("username").and_then(|v| v.as_str()) {
        return Some(format!("https://t.me/{username}"));
    }
    u.get("id")
        .and_then(|v| v.as_i64())
        .map(|id| format!("tg://user?id={id}"))
}

fn transform_forward_origin(msg: &Value) -> String {
    let origin = msg.get("forward_origin");
    let non_empty = |v: Option<&Value>| {
        v.and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    if let Some(s) = non_empty(origin.and_then(|o| o.get("sender_user_name")))
        .or_else(|| non_empty(origin.and_then(|o| o.pointer("/sender_chat/title"))))
        .or_else(|| non_empty(origin.and_then(|o| o.pointer("/chat/title"))))
        .or_else(|| non_empty(msg.get("forward_sender_name")))
        .or_else(|| non_empty(msg.pointer("/forward_from_chat/title")))
    {
        return s;
    }
    let user_candidate = origin
        .and_then(|o| {
            o.get("sender_user")
                .or_else(|| o.get("chat"))
                .or_else(|| o.get("sender_chat"))
        })
        .or_else(|| msg.get("forward_from"))
        .or_else(|| msg.get("forward_from_chat"));
    let name = get_user_display_name(user_candidate);
    if !name.is_empty() {
        return name;
    }
    "未知会话".to_string()
}

fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn transform_entity(
    e: &Value,
    text: &str,
    server_root: &str,
) -> Option<GenericMessageEntity> {
    let etype = e.get("type")?.as_str()?;
    let offset = e.get("offset")?.as_u64()? as usize;
    let length = e.get("length")?.as_u64()? as usize;
    match etype {
        "bold" | "italic" | "underline" | "strikethrough" | "blockquote" | "code" | "pre" => {
            Some(GenericMessageEntity {
                entity_type: etype.to_string(),
                offset,
                length,
                url: None,
                code_language: e
                    .get("language")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
            })
        }
        "expandable_blockquote" => Some(GenericMessageEntity {
            entity_type: "blockquote".to_string(),
            offset,
            length,
            url: None,
            code_language: None,
        }),
        "text_link" => Some(GenericMessageEntity {
            entity_type: "link".to_string(),
            offset,
            length,
            url: e.get("url").and_then(|v| v.as_str()).map(ToOwned::to_owned),
            code_language: None,
        }),
        "text_mention" => Some(GenericMessageEntity {
            entity_type: "mention".to_string(),
            offset,
            length,
            url: get_user_link(e.get("user")),
            code_language: None,
        }),
        "custom_emoji" => Some(GenericMessageEntity {
            entity_type: "link".to_string(),
            offset,
            length,
            url: e
                .get("custom_emoji_id")
                .and_then(|v| v.as_str())
                .map(|id| format!("{server_root}/tgmoji/{id}")),
            code_language: None,
        }),
        "spoiler" => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            Some(GenericMessageEntity {
                entity_type: "link".to_string(),
                offset,
                length,
                url: Some(format!(
                    "https://httpbin.org/base64/{}",
                    encode_uri_component(&encoded)
                )),
                code_language: None,
            })
        }
        "url" | "mention" => {
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let end = (offset + length).min(utf16.len());
            let sub = if offset < end {
                String::from_utf16_lossy(&utf16[offset..end])
            } else {
                String::new()
            };
            let url = if etype == "url" {
                sub
            } else {
                format!("https://t.me/{}", sub.trim_start_matches('@'))
            };
            Some(GenericMessageEntity {
                entity_type: if etype == "url" { "link" } else { "mention" }.to_string(),
                offset,
                length,
                url: Some(url),
                code_language: None,
            })
        }
        _ => None,
    }
}

fn to_telegram_entities(entities: Option<&[GenericMessageEntity]>) -> Option<Vec<Value>> {
    entities.map(|list| {
        list.iter()
            .map(|e| {
                let tg_type = match e.entity_type.as_str() {
                    "link" | "mention" => "text_link",
                    other => other,
                };
                let mut obj = json!({
                    "type": tg_type,
                    "offset": e.offset,
                    "length": e.length,
                });
                if let Some(url) = &e.url {
                    obj["url"] = json!(url);
                }
                if let Some(lang) = &e.code_language {
                    obj["language"] = json!(lang);
                }
                obj
            })
            .collect()
    })
}

#[async_trait]
impl GenericClient for TelegramBotClient {
    fn name(&self) -> &'static str {
        "telegram"
    }

    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        if self.token.trim().is_empty() {
            return Ok(());
        }
        let me = self.call_api("getMe", &json!({})).await?;
        if let Some(id) = me.get("id").and_then(|v| v.as_i64()) {
            *self.self_user_id.lock().await = Some(id);
        }
        self.refresh_puppet_bot_ids().await;

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.stop_tx.lock().await = Some(stop_tx);

        let poller_client = self.share_handle();

        tokio::spawn(async move {
            let mut offset: i64 = 0;
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let payload = json!({
                    "offset": offset,
                    "timeout": 25,
                    "allowed_updates": ["message", "edited_message", "chat_member", "poll", "message_reaction"]
                });
                let updates = tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = poller_client.call_api("getUpdates", &payload) => res,
                };
                match updates {
                    Ok(Value::Array(items)) => {
                        let now_sec = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        for u in items {
                            if let Some(uid) = u.get("update_id").and_then(|v| v.as_i64()) {
                                offset = uid + 1;
                            }
                            if let Some(msg) = u.get("message") {
                                let msg_date = msg.get("date").and_then(|v| v.as_i64()).unwrap_or(0);
                                if msg_date < now_sec - 10 {
                                    continue;
                                }
                                let self_id = *poller_client.self_user_id.lock().await;
                                let excluded_puppets =
                                    poller_client.puppet_bot_ids.lock().await.clone();
                                emit_telegram_message_member_changes_excluding(
                                    msg,
                                    &poller_client.server_root,
                                    self_id,
                                    &excluded_puppets,
                                    &tx,
                                );
                                if !is_bridgable_telegram_message(msg) {
                                    continue;
                                }
                                if poller_client.should_ignore_incoming_message(msg).await {
                                    continue;
                                }
                                poller_client
                                    .dispatch_incoming_message(
                                        msg,
                                        &tx,
                                        Duration::from_millis(600),
                                    )
                                    .await;
                            } else if let Some(edited) = u.get("edited_message") {
                                if !is_bridgable_telegram_message(edited)
                                    || poller_client.should_ignore_incoming_message(edited).await
                                {
                                    continue;
                                }
                                let gm = poller_client.transform_message(edited).await;
                                let _ = tx.send(ClientEvent::EditMessage(gm));
                            } else if let Some(react) = u.get("message_reaction") {
                                if poller_client
                                    .should_ignore_incoming_user(react.get("user"))
                                    .await
                                {
                                    continue;
                                }
                                emit_telegram_reactions(react, &poller_client.server_root, &tx);
                            } else if let Some(cm) = u.get("chat_member") {
                                if !poller_client
                                    .should_ignore_incoming_user(
                                        cm.pointer("/new_chat_member/user"),
                                    )
                                    .await
                                {
                                    let self_id = *poller_client.self_user_id.lock().await;
                                    emit_telegram_chat_member_membership_change(
                                        cm,
                                        &poller_client.server_root,
                                        self_id,
                                        &tx,
                                    );
                                }
                                emit_telegram_chat_member_tag_change(cm, &tx);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!("[TelegramBotClient] getUpdates error: {err:#}");
                        tokio::time::sleep(Duration::from_secs(3)).await;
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
        Ok(())
    }

    async fn send_message(&self, message: MessageToSend) -> Result<GenericMessage> {
        let puppet_token = if !message.is_service_message {
            if let Some(bm) = message
                .bridged_message
                .as_ref()
                .filter(|b| !b.is_service_message.unwrap_or(false))
            {
                self.get_puppet_token_for_user(&bm.client_name, &bm.user_id, &message.chat_id)
                    .await
            } else {
                None
            }
        } else {
            None
        };

        if let Some(token) = puppet_token {
            match self
                .send_message_with_token(&token, true, message.clone())
                .await
            {
                Ok(sent) => return Ok(sent),
                Err(err) => {
                    tracing::warn!(
                        "[TelegramBotClient] Puppet send failed in {}, falling back to host bot: {err:#}",
                        message.chat_id
                    );
                    if let Some(bm) = message.bridged_message.as_ref() {
                        self.puppet_chat_cache.lock().await.remove(&(
                            bm.client_name.clone(),
                            bm.user_id.clone(),
                            message.chat_id.clone(),
                        ));
                    }
                }
            }
        }

        self.send_message_with_token(&self.token, false, message)
            .await
    }

    async fn edit_message(&self, mut message: MessageToEdit) -> Result<()> {
        let puppet_token = if !message.is_service_message {
            self.puppet_message_tokens
                .lock()
                .await
                .get(&(message.chat_id.clone(), message.message_id.clone()))
                .cloned()
        } else {
            None
        };
        let is_puppet = puppet_token.is_some();
        let token = puppet_token.as_deref().unwrap_or(&self.token);

        let sender_prefix = if is_puppet {
            None
        } else {
            message
                .bridged_message
                .as_ref()
                .and_then(|b| b.user_display_name.as_deref())
                .filter(|s| !s.is_empty())
                .map(|name| format!("{name}: "))
        };
        let include_media_prefix = !is_puppet || message.media.is_none();
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            include_media_prefix,
        );
        let msg_id = message.message_id.parse::<i64>()?;
        let tg_entities = to_telegram_entities(message.entities.as_deref());
        if let Some(media) = message.media {
            if media.media_type == MediaType::Sticker {
                return Ok(());
            }
            let media_type = match media.media_type {
                MediaType::Photo => "photo",
                MediaType::Video => "video",
                MediaType::File | MediaType::Sticker => "document",
            };
            let mut media_obj = json!({
                "type": media_type,
                "media": media.url,
                "caption": message.text,
            });
            if let Some(ents) = tg_entities {
                media_obj["caption_entities"] = json!(ents);
            }
            self.call_api_with_token(
                token,
                "editMessageMedia",
                &json!({
                    "chat_id": message.chat_id,
                    "message_id": msg_id,
                    "media": media_obj
                }),
            )
            .await?;
        } else {
            let mut payload = json!({
                "chat_id": message.chat_id,
                "message_id": msg_id,
                "text": message.text,
            });
            if let Some(ents) = tg_entities {
                payload["entities"] = json!(ents);
            }
            if let Err(err) = self
                .call_api_with_token(token, "editMessageText", &payload)
                .await
            {
                if let Some(tg_err) = err.downcast_ref::<TelegramApiError>() {
                    if tg_err.error_code == 400
                        && tg_err
                            .description
                            .to_ascii_lowercase()
                            .contains("message is not modified")
                    {
                        return Ok(());
                    }
                }
                return Err(err);
            }
        }
        Ok(())
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> Result<()> {
        let msg_id = message_id.parse::<i64>()?;
        let puppet_token = self
            .puppet_message_tokens
            .lock()
            .await
            .remove(&(chat_id.to_string(), message_id.to_string()));
        let token = puppet_token.as_deref().unwrap_or(&self.token);
        self.call_api_with_token(
            token,
            "deleteMessage",
            &json!({ "chat_id": chat_id, "message_id": msg_id }),
        )
        .await?;
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        let msg_id = reaction.message_id.parse::<i64>()?;
        let puppet_token = if let Some(uid) = reaction.user_id.as_deref() {
            if reaction.client_name != "telegram" {
                self.get_puppet_token_for_user(&reaction.client_name, uid, &reaction.chat_id)
                    .await
            } else {
                None
            }
        } else {
            None
        };

        if let Some(token) = puppet_token {
            let pkey = format!(
                "puppet:{}:{}|{}|{}",
                reaction.client_name,
                reaction.user_id.as_deref().unwrap_or_default(),
                reaction.chat_id,
                reaction.message_id
            );
            let reactions_payload = if reaction.is_retracted.unwrap_or(false) {
                let last = self.reactions.lock().await.remove(&pkey, &reaction.reaction);
                match last {
                    Some(emoji) => {
                        json!([{ "type": "emoji", "emoji": to_telegram_reaction_emoji(&emoji) }])
                    }
                    None => json!([]),
                }
            } else {
                self.reactions
                    .lock()
                    .await
                    .push(&pkey, &reaction.reaction, Duration::from_secs(3600));
                json!([{ "type": "emoji", "emoji": to_telegram_reaction_emoji(&reaction.reaction) }])
            };
            match self
                .call_api_with_token(
                    &token,
                    "setMessageReaction",
                    &json!({
                        "chat_id": reaction.chat_id,
                        "message_id": msg_id,
                        "reaction": reactions_payload,
                    }),
                )
                .await
            {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if Self::is_ignorable_reaction_error(&err) {
                        return Ok(());
                    }
                    tracing::warn!(
                        "[TelegramBotClient] Puppet reaction failed in {}, falling back to host bot: {err:#}",
                        reaction.chat_id
                    );
                }
            }
        }

        let key = format!("{}|{}", reaction.chat_id, reaction.message_id);
        let reactions_payload = if reaction.is_retracted.unwrap_or(false) {
            let last = self.reactions.lock().await.remove(&key, &reaction.reaction);
            match last {
                Some(emoji) => json!([{ "type": "emoji", "emoji": to_telegram_reaction_emoji(&emoji) }]),
                None => json!([]),
            }
        } else {
            self.reactions
                .lock()
                .await
                .push(&key, &reaction.reaction, Duration::from_secs(3600));
            json!([{ "type": "emoji", "emoji": to_telegram_reaction_emoji(&reaction.reaction) }])
        };
        if let Err(err) = self
            .call_api(
                "setMessageReaction",
                &json!({
                    "chat_id": reaction.chat_id,
                    "message_id": msg_id,
                    "reaction": reactions_payload,
                }),
            )
            .await
        {
            if !Self::is_ignorable_reaction_error(&err) {
                return Err(err);
            }
        }
        Ok(())
    }

    async fn set_command_list(&self, commands: &[BotCommandSpec]) -> Result<()> {
        let list: Vec<Value> = commands
            .iter()
            .map(|c| json!({ "command": c.command, "description": c.description }))
            .collect();
        self.call_api("setMyCommands", &json!({ "commands": list }))
            .await?;
        Ok(())
    }

    async fn get_chat_title(&self, chat_id: &str) -> Result<Option<String>> {
        let chat = self.call_api("getChat", &json!({ "chat_id": chat_id })).await?;
        let title = chat
            .get("title")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| {
                let name = get_user_display_name(Some(&chat));
                if name.is_empty() { None } else { Some(name) }
            })
            .or_else(|| {
                chat.get("username")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
            });
        Ok(title.filter(|s| !s.trim().is_empty()))
    }

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let self_id = {
            let mut guard = self.self_user_id.lock().await;
            if guard.is_none() {
                if let Ok(me) = self.call_api("getMe", &json!({})).await {
                    if let Some(id) = me.get("id").and_then(|v| v.as_i64()) {
                        *guard = Some(id);
                    }
                }
            }
            *guard
        };
        self.refresh_puppet_bot_ids().await;
        let excluded_puppets = self.puppet_bot_ids.lock().await.clone();
        let Ok(admins) = self.get_chat_administrators(chat_id).await else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for item in admins {
            if let Some(user) = item.get("user") {
                if user
                    .get("id")
                    .and_then(|v| v.as_i64())
                    .is_some_and(|id| excluded_puppets.contains(&id))
                {
                    continue;
                }
                if let Some(member) =
                    telegram_member_from_user(chat_id, user, &self.server_root, self_id)
                {
                    out.push(member);
                }
            }
        }
        if out.is_empty() {
            Ok(None)
        } else {
            Ok(Some(out))
        }
    }

    fn is_possibly_kicked_error(&self, error: &anyhow::Error) -> bool {
        let Some(tg_err) = error.downcast_ref::<TelegramApiError>() else {
            return false;
        };
        let lower = tg_err.description.to_ascii_lowercase();
        if tg_err.error_code == 403 {
            return [
                "bot was kicked",
                "bot is not a member",
                "chat was deleted",
                "group chat was deactivated",
                "bot was blocked",
            ]
            .iter()
            .any(|p| lower.contains(p));
        }
        if tg_err.error_code == 400 {
            return lower.contains("chat not found")
                || lower.contains("group chat was upgraded to a supergroup");
        }
        false
    }

    async fn verify_removed_from_chat(&self, chat_id: &str, _error: &anyhow::Error) -> bool {
        let self_id = {
            let mut guard = self.self_user_id.lock().await;
            if let Some(id) = *guard {
                id
            } else {
                let Ok(me) = self.call_api("getMe", &json!({})).await else {
                    return false;
                };
                let Some(id) = me.get("id").and_then(|v| v.as_i64()) else {
                    return false;
                };
                *guard = Some(id);
                id
            }
        };
        match self
            .call_api(
                "getChatMember",
                &json!({ "chat_id": chat_id, "user_id": self_id }),
            )
            .await
        {
            Ok(member) => matches!(
                member.get("status").and_then(|v| v.as_str()),
                Some("left" | "kicked")
            ),
            Err(err) => self.is_possibly_kicked_error(&err),
        }
    }
}

fn emit_telegram_reactions(
    react: &Value,
    server_root: &str,
    tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let chat_id = react
        .pointer("/chat/id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
        .unwrap_or_default();
    let message_id = react
        .get("message_id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
        .unwrap_or_default();
    let user = react.get("user");
    let user_id = user
        .and_then(|u| u.get("id"))
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string());
    let display_name = get_user_display_name(user);
    let old_list = react
        .get("old_reaction")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let new_list = react
        .get("new_reaction")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for item in old_list.iter().filter(|r| !new_list.contains(r)) {
        let emoji = item
            .get("emoji")
            .and_then(|v| v.as_str())
            .unwrap_or("👀")
            .to_string();
        let _ = tx.send(ClientEvent::Reaction(GenericMessageReaction {
            client_name: "telegram".to_string(),
            chat_id: chat_id.clone(),
            message_id: message_id.clone(),
            user_id: user_id.clone(),
            reaction: emoji,
            is_retracted: Some(true),
            ..Default::default()
        }));
    }
    for item in new_list.iter().filter(|r| !old_list.contains(r)) {
        let is_custom = item.get("type").and_then(|v| v.as_str()) == Some("custom_emoji");
        let emoji = item
            .get("emoji")
            .and_then(|v| v.as_str())
            .unwrap_or("👀")
            .to_string();
        let custom_url = if is_custom {
            item.get("custom_emoji_id")
                .and_then(|v| v.as_str())
                .map(|id| format!("{server_root}/tgmoji/{id}"))
        } else {
            None
        };
        let _ = tx.send(ClientEvent::Reaction(GenericMessageReaction {
            client_name: "telegram".to_string(),
            chat_id: chat_id.clone(),
            message_id: message_id.clone(),
            user_id: user_id.clone(),
            user_display_name: Some(display_name.clone()),
            reaction: emoji,
            custom_reaction_url: custom_url,
            is_retracted: None,
        }));
    }
}

fn emit_telegram_chat_member_tag_change(
    cm: &Value,
    tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let Some(chat_id) = cm
        .pointer("/chat/id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
    else {
        return;
    };
    let old_tag = cm
        .pointer("/old_chat_member/tag")
        .or_else(|| cm.pointer("/old_chat_member/custom_title"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let new_tag = cm
        .pointer("/new_chat_member/tag")
        .or_else(|| cm.pointer("/new_chat_member/custom_title"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if old_tag == new_tag {
        return;
    }
    let actor = get_user_display_name(cm.get("from"));
    let target = get_user_display_name(cm.pointer("/new_chat_member/user"));
    let text = if new_tag.is_empty() {
        format!("{actor} 移除了 {target} 的头衔（原：{old_tag}）。")
    } else if old_tag.is_empty() {
        format!("{actor} 将 {target} 的头衔设置为「{new_tag}」。")
    } else {
        format!("{actor} 将 {target} 的头衔从「{old_tag}」更改为「{new_tag}」。")
    };
    let _ = tx.send(ClientEvent::BotMessage(MessageToSend {
        client_name: "telegram".to_string(),
        chat_id,
        text,
        ..Default::default()
    }));
}

fn telegram_member_from_user(
    chat_id: &str,
    user: &Value,
    server_root: &str,
    self_user_id: Option<i64>,
) -> Option<GenericChatMember> {
    let uid = user.get("id").and_then(|v| v.as_i64())?;
    if self_user_id == Some(uid) {
        return None;
    }
    let display = get_user_display_name(Some(user));
    let handle = user
        .get("username")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    Some(GenericChatMember {
        client_name: "telegram".to_string(),
        chat_id: chat_id.to_string(),
        user_id: uid.to_string(),
        user_handle: handle.clone(),
        user_display_name: if display.is_empty() {
            handle.or_else(|| Some(uid.to_string()))
        } else {
            Some(display)
        },
        user_avatar_url: Some(format!("{server_root}/tavatar/{uid}")),
    })
}

fn is_telegram_present_member(member_obj: Option<&Value>) -> bool {
    let Some(obj) = member_obj else {
        return false;
    };
    match obj.get("status").and_then(|v| v.as_str()).unwrap_or("") {
        "creator" | "administrator" | "member" => true,
        "restricted" => obj
            .get("is_member")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        _ => false,
    }
}

pub fn emit_telegram_chat_member_membership_change(
    cm: &Value,
    server_root: &str,
    self_user_id: Option<i64>,
    tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let Some(chat_id) = cm
        .pointer("/chat/id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
    else {
        return;
    };
    let was_in = is_telegram_present_member(cm.get("old_chat_member"));
    let is_in = is_telegram_present_member(cm.get("new_chat_member"));
    let action = match (was_in, is_in) {
        (false, true) => ChatMembershipAction::Join,
        (true, false) => ChatMembershipAction::Leave,
        _ => return,
    };
    let Some(user) = cm.pointer("/new_chat_member/user") else {
        return;
    };
    if let Some(member) = telegram_member_from_user(&chat_id, user, server_root, self_user_id) {
        let _ = tx.send(ClientEvent::MemberChanged(GenericChatMemberEvent {
            member,
            action,
        }));
    }
}

pub fn emit_telegram_message_member_changes(
    msg: &Value,
    server_root: &str,
    self_user_id: Option<i64>,
    tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    emit_telegram_message_member_changes_excluding(
        msg,
        server_root,
        self_user_id,
        &HashSet::new(),
        tx,
    );
}

fn emit_telegram_message_member_changes_excluding(
    msg: &Value,
    server_root: &str,
    self_user_id: Option<i64>,
    excluded_ids: &HashSet<i64>,
    tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let Some(chat_id) = msg
        .pointer("/chat/id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
    else {
        return;
    };
    if let Some(new_members) = msg.get("new_chat_members").and_then(|v| v.as_array()) {
        for user in new_members {
            if user
                .get("id")
                .and_then(|v| v.as_i64())
                .is_some_and(|id| excluded_ids.contains(&id))
            {
                continue;
            }
            if let Some(member) =
                telegram_member_from_user(&chat_id, user, server_root, self_user_id)
            {
                let _ = tx.send(ClientEvent::MemberChanged(GenericChatMemberEvent {
                    member,
                    action: ChatMembershipAction::Join,
                }));
            }
        }
    }
    if let Some(left_user) = msg.get("left_chat_member") {
        if left_user
            .get("id")
            .and_then(|v| v.as_i64())
            .is_none_or(|id| !excluded_ids.contains(&id))
        {
            if let Some(member) =
                telegram_member_from_user(&chat_id, left_user, server_root, self_user_id)
            {
                let _ = tx.send(ClientEvent::MemberChanged(GenericChatMemberEvent {
                    member,
                    action: ChatMembershipAction::Leave,
                }));
            }
        }
    }
}
