pub mod discord;
pub mod discord_bot;
pub mod matrix;
pub mod telegram;
pub mod twitter;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Mutex, RwLock};

use crate::db::Database;
use crate::log_sink::{LogLevel, LogSink};

pub const CLIENT_NAMES: &[&str] = &["telegram", "discord", "discord-bot", "matrix", "twitter"];
const MESSAGE_GROUP_TTL: Duration = Duration::from_secs(60 * 60 * 10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaType {
    Sticker,
    Photo,
    Video,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenericMediaThumbnail {
    pub url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub size: Option<u64>,
    pub mime_type: String,
    #[serde(skip)]
    pub raw_data: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenericMedia {
    #[serde(rename = "type")]
    pub media_type: MediaType,
    pub url: String,
    pub thumbnail: Option<GenericMediaThumbnail>,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub telegram_file_id: Option<String>,
    pub is_animation: Option<bool>,
    #[serde(skip)]
    pub raw_data: Option<Vec<u8>>,
}

pub fn mime_from_extension(ext: &str) -> Option<&'static str> {
    let lower = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let known = match lower.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "heic" => Some("image/heic"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mkv" => Some("video/x-matroska"),
        "mov" => Some("video/quicktime"),
        "avi" => Some("video/x-msvideo"),
        "mp3" => Some("audio/mpeg"),
        "ogg" | "oga" | "opus" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        "wav" => Some("audio/wav"),
        "m4a" | "aac" => Some("audio/mp4"),
        "pdf" => Some("application/pdf"),
        "zip" => Some("application/zip"),
        "gz" | "tgz" => Some("application/gzip"),
        "tar" => Some("application/x-tar"),
        "7z" => Some("application/x-7z-compressed"),
        "rar" => Some("application/vnd.rar"),
        "zst" => Some("application/zstd"),
        "apk" => Some("application/vnd.android.package-archive"),
        "json" => Some("application/json"),
        "xml" => Some("application/xml"),
        "toml" => Some("application/toml"),
        "yaml" | "yml" => Some("application/yaml"),
        "md" | "markdown" => Some("text/markdown"),
        "txt" | "log" | "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "sh" | "c" | "h" | "cpp"
        | "go" | "java" | "kt" | "swift" | "ini" | "conf" | "cfg" => Some("text/plain"),
        "csv" => Some("text/csv"),
        "html" | "htm" => Some("text/html"),
        "css" => Some("text/css"),
        "doc" => Some("application/msword"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xls" => Some("application/vnd.ms-excel"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "ppt" => Some("application/vnd.ms-powerpoint"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "epub" => Some("application/epub+zip"),
        "tgs" => Some("application/x-tgsticker"),
        _ => None,
    };
    known.or_else(|| mime_guess::from_ext(&lower).first_raw())
}

pub fn mime_from_filename(filename: &str) -> Option<&'static str> {
    let base = sanitize_filename(filename)?;
    let (_, ext) = base.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 16 {
        return None;
    }
    mime_from_extension(ext)
}

pub fn preferred_ext_for_mime(mime: &str) -> &'static str {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/svg+xml" => "svg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/quicktime" => "mov",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "audio/wav" => "wav",
        "audio/mp4" => "m4a",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" => "gz",
        "application/x-7z-compressed" => "7z",
        "application/vnd.android.package-archive" => "apk",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "text/html" => "html",
        other => mime_guess::get_mime_extensions_str(other)
            .and_then(|exts| exts.first().copied())
            .unwrap_or("bin"),
    }
}

pub fn sanitize_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        None
    } else {
        Some(cleaned.to_string())
    }
}

impl GenericMedia {
    pub fn resolved_mime_type(&self) -> String {
        let declared = self
            .mime_type
            .split(';')
            .next()
            .unwrap_or(&self.mime_type)
            .trim();
        if !declared.is_empty() && declared != "application/octet-stream" {
            return declared.to_string();
        }
        if let Some(name) = self.filename.as_deref() {
            if let Some(inferred) = mime_from_filename(name) {
                return inferred.to_string();
            }
        }
        if let Some(raw) = self.raw_data.as_deref() {
            if let Some(sniffed) = crate::utils::ffmpeg::sniff_media_mime(raw) {
                return sniffed.to_string();
            }
        }
        if let Some(url_path) = self.url.split('?').next() {
            if let Some(inferred) = mime_from_filename(url_path) {
                if inferred != "application/octet-stream" {
                    return inferred.to_string();
                }
            }
        }
        if !declared.is_empty() {
            declared.to_string()
        } else {
            "application/octet-stream".to_string()
        }
    }

    pub fn resolved_filename(&self) -> String {
        if let Some(name) = self.filename.as_deref().and_then(sanitize_filename) {
            return name;
        }
        let mime = self.resolved_mime_type();
        let ext = preferred_ext_for_mime(&mime);
        let stem = match self.media_type {
            MediaType::Photo => "image",
            MediaType::Video => "video",
            MediaType::Sticker => "sticker",
            MediaType::File if mime.starts_with("audio/") => "audio",
            MediaType::File => "file",
        };
        format!("{stem}.{ext}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GenericMessageEntity {
    #[serde(rename = "type")]
    pub entity_type: String,
    pub offset: usize,
    pub length: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_language: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenericMessage {
    pub client_name: String,
    pub text: String,
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_avatar_url: Option<String>,
    pub chat_id: String,
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unix_date: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<GenericMedia>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_media: Vec<GenericMedia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entities: Option<Vec<GenericMessageEntity>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_replied: Option<Box<GenericMessage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridging_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_bridging_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sticker_preview: Option<GenericMediaThumbnail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_service_message: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id_replied: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id_replied: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_name_replied: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_link_replied: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_bridging: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_message: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridged_message: Option<Box<GenericMessage>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenericMessageReaction {
    pub client_name: String,
    pub chat_id: String,
    pub message_id: String,
    pub reaction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_retracted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_reaction_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_display_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MessageToSend {
    pub client_name: String,
    pub text: String,
    pub chat_id: String,
    pub media: Option<GenericMedia>,
    pub extra_media: Vec<GenericMedia>,
    pub message_id_replied: Option<String>,
    pub platform_message_extra: Option<serde_json::Value>,
    pub bridged_message: Option<Box<GenericMessage>>,
    pub entities: Option<Vec<GenericMessageEntity>>,
    pub bridging_prefix: Option<String>,
    pub media_bridging_prefix: Option<String>,
    pub disable_bridging: bool,
    pub is_service_message: bool,
}

impl MessageToSend {
    pub fn all_media(&self) -> Vec<&GenericMedia> {
        self.media.iter().chain(self.extra_media.iter()).collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct MessageToEdit {
    pub client_name: String,
    pub chat_id: String,
    pub message_id: String,
    pub media_message_id: Option<String>,
    pub text: String,
    pub media: Option<GenericMedia>,
    pub extra_media: Vec<GenericMedia>,
    pub entities: Option<Vec<GenericMessageEntity>>,
    pub bridging_prefix: Option<String>,
    pub media_bridging_prefix: Option<String>,
    pub bridged_message: Option<Box<GenericMessage>>,
    pub platform_message_extra: Option<serde_json::Value>,
    pub is_service_message: bool,
}

#[derive(Debug, Clone)]
pub struct BotCommandSpec {
    pub command: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenericChatMember {
    pub client_name: String,
    pub chat_id: String,
    pub user_id: String,
    pub user_handle: Option<String>,
    pub user_display_name: Option<String>,
    pub user_avatar_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatMembershipAction {
    Join,
    Leave,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenericChatMemberEvent {
    pub member: GenericChatMember,
    pub action: ChatMembershipAction,
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Message(GenericMessage),
    EditMessage(GenericMessage),
    Reaction(GenericMessageReaction),
    ChatMembers {
        client_name: String,
        chat_id: String,
        members: Vec<GenericChatMember>,
    },
    MemberChanged(GenericChatMemberEvent),
    BotMessage(MessageToSend),
    SentMessage(GenericMessage),
}

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub fn prepend_bridging_prefix(prefix_slot: &mut Option<String>, prefix: &str) {
    let existing = prefix_slot.take().unwrap_or_default();
    *prefix_slot = Some(format!("{prefix}{existing}"));
}

pub fn apply_bridging_prefix(
    text: &mut String,
    entities: &mut Option<Vec<GenericMessageEntity>>,
    prefix_slot: &mut Option<String>,
) {
    let Some(prefix) = prefix_slot.take() else {
        return;
    };
    if prefix.is_empty() {
        return;
    }
    let delta = utf16_len(&prefix);
    *text = format!("{prefix}{text}");
    if let Some(list) = entities.as_mut() {
        for e in list.iter_mut() {
            e.offset += delta;
        }
    }
}

/// Apply bridging prefixes right before sending/editing on a destination client.
///
/// Order of resulting text: `{sender_prefix}{bridging_prefix}{media_bridging_prefix}{text}`.
/// Puppeted senders (e.g. Matrix federation puppets, Discord webhook puppets) set
/// `include_media_prefix = false` when the media itself is delivered under the puppet's identity,
/// so redundant `[图片]` / `[视频]` / `[贴纸]` / `[文件]` placeholders are omitted while
/// non-media prefixes (such as `[转发]` or TGS links) are still preserved.
pub fn apply_outgoing_prefixes(
    text: &mut String,
    entities: &mut Option<Vec<GenericMessageEntity>>,
    bridging_prefix: &mut Option<String>,
    media_bridging_prefix: &mut Option<String>,
    sender_prefix: Option<&str>,
    include_media_prefix: bool,
) {
    if include_media_prefix {
        apply_bridging_prefix(text, entities, media_bridging_prefix);
    } else {
        *media_bridging_prefix = None;
    }
    if let Some(sender) = sender_prefix.filter(|s| !s.is_empty()) {
        prepend_bridging_prefix(bridging_prefix, sender);
    }
    apply_bridging_prefix(text, entities, bridging_prefix);
}

pub fn render_entities<FEscape, FTag>(
    entities: &[GenericMessageEntity],
    text: &str,
    escape_text: FEscape,
    format_tag: FTag,
    include_newlines: bool,
) -> String
where
    FEscape: Fn(&str) -> String,
    FTag: Fn(&GenericMessageEntity, bool) -> String,
{
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let mut list = entities.to_vec();
    if include_newlines {
        for (idx, &code) in utf16.iter().enumerate() {
            if code == b'\n' as u16 {
                list.push(GenericMessageEntity {
                    entity_type: "newline".to_string(),
                    offset: idx + 1,
                    length: 0,
                    url: None,
                    code_language: None,
                });
            }
        }
    }

    let mut tags: Vec<(usize, bool, String)> = Vec::new();
    for e in &list {
        if e.entity_type == "newline" {
            tags.push((e.offset, false, format_tag(e, true)));
        } else {
            tags.push((e.offset, false, format_tag(e, true)));
            tags.push((e.offset + e.length, true, format_tag(e, false)));
        }
    }
    tags.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut stack: Vec<String> = Vec::new();
    let mut last = utf16.len();
    for (pos, _, tag) in tags {
        let clamped = pos.min(last);
        let chunk = String::from_utf16_lossy(&utf16[clamped..last]);
        stack.push(escape_text(&chunk));
        stack.push(tag);
        last = clamped;
    }
    let head = String::from_utf16_lossy(&utf16[..last]);
    stack.push(escape_text(&head));
    stack.reverse();
    stack.concat()
}

#[derive(Default)]
pub struct ReactionStack {
    entries: HashMap<String, (Vec<String>, Instant)>,
}

impl ReactionStack {
    pub fn push(&mut self, key: &str, emoji: &str, ttl: Duration) {
        self.prune_expired();
        let entry = self
            .entries
            .entry(key.to_string())
            .or_insert_with(|| (Vec::new(), Instant::now() + ttl));
        entry.0.push(emoji.to_string());
        entry.1 = Instant::now() + ttl;
    }

    pub fn remove(&mut self, key: &str, emoji: &str) -> Option<String> {
        self.prune_expired();
        let last = if let Some((list, _)) = self.entries.get_mut(key) {
            list.retain(|e| e != emoji);
            list.last().cloned()
        } else {
            None
        };
        if last.is_none() {
            self.entries.remove(key);
        }
        last
    }

    fn prune_expired(&mut self) {
        let now = Instant::now();
        self.entries.retain(|_, (_, exp)| *exp > now);
    }
}

#[async_trait]
pub trait GenericClient: Send + Sync {
    fn name(&self) -> &'static str;
    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()>;
    async fn stop(&self) -> Result<()> {
        Ok(())
    }
    async fn send_message(&self, message: MessageToSend) -> Result<GenericMessage>;
    async fn edit_message(&self, _message: MessageToEdit) -> Result<()> {
        Ok(())
    }
    async fn delete_message(&self, _chat_id: &str, _message_id: &str) -> Result<()> {
        Ok(())
    }
    async fn apply_reaction(&self, _reaction: GenericMessageReaction) -> Result<()> {
        Ok(())
    }
    async fn set_command_list(&self, _commands: &[BotCommandSpec]) -> Result<()> {
        Ok(())
    }
    async fn get_chat_title(&self, _chat_id: &str) -> Result<Option<String>> {
        Ok(None)
    }
    async fn get_chat_members(&self, _chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        Ok(None)
    }
    async fn sync_chat_members(
        &self,
        _chat_id: &str,
        _source_client: &str,
        _members: &[GenericChatMember],
    ) -> Result<()> {
        Ok(())
    }
    async fn handle_bridged_member_event(
        &self,
        _chat_id: &str,
        _event: &GenericChatMemberEvent,
    ) -> Result<()> {
        Ok(())
    }
    fn is_possibly_kicked_error(&self, _error: &anyhow::Error) -> bool {
        false
    }
    async fn verify_removed_from_chat(&self, _chat_id: &str, _error: &anyhow::Error) -> bool {
        false
    }
    /// Run a bridged `/command` through this platform's own bot commands, for
    /// platforms whose bots can be addressed by another bot.
    async fn call_other_bot_command(&self, _text: &str, _chat_id: &str) -> Result<()> {
        Ok(())
    }
}

/// Merge caller-supplied platform fields (embeds, stickers, GraphQL
/// variables, ...) into a request body, so they survive the fields the
/// client built itself. A no-op when there is nothing to merge.
pub fn merge_platform_extra(body: &mut serde_json::Value, extra: Option<&serde_json::Value>) {
    let Some(serde_json::Value::Object(extra)) = extra else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    for (k, v) in extra {
        obj.insert(k.clone(), v.clone());
    }
}

/// Same shape as the TypeScript client's `/^\/\w+\b/`: a slash followed by an
/// ASCII word character, so `/中文` is not taken for a bot command.
pub fn is_bridged_command(text: &str) -> bool {
    text.strip_prefix('/')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

struct BridgedMessageGroup {
    messages: HashMap<(String, String), (String, Option<String>)>,
    reactions: Vec<GenericMessageReaction>,
    expires_at: Instant,
}

type MessageRef = (String, String, String);
type SharedMessageGroup = Arc<Mutex<BridgedMessageGroup>>;

pub struct ClientSet {
    db: Database,
    log_sink: Option<Arc<LogSink>>,
    clients: RwLock<HashMap<String, Arc<dyn GenericClient>>>,
    message_groups: Mutex<HashMap<MessageRef, SharedMessageGroup>>,
    handling_removed: Mutex<HashSet<(String, String)>>,
}

impl ClientSet {
    pub fn new(db: Database, log_sink: Option<Arc<LogSink>>) -> Arc<Self> {
        Arc::new(Self {
            db,
            log_sink,
            clients: RwLock::new(HashMap::new()),
            message_groups: Mutex::new(HashMap::new()),
            handling_removed: Mutex::new(HashSet::new()),
        })
    }

    pub async fn register_client(&self, client: Arc<dyn GenericClient>) {
        self.clients
            .write()
            .await
            .insert(client.name().to_string(), client);
    }

    pub async fn get_client(&self, name: &str) -> Option<Arc<dyn GenericClient>> {
        self.clients.read().await.get(name).cloned()
    }

    pub async fn start_all(&self, tx: mpsc::UnboundedSender<ClientEvent>) {
        let entries: Vec<(String, Arc<dyn GenericClient>)> = {
            let map = self.clients.read().await;
            map.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect()
        };
        for (name, client) in entries {
            if let Err(err) = client.start(tx.clone()).await {
                self.clients.write().await.remove(&name);
                self.emit_log(
                    LogLevel::Warn,
                    format!("[DefaultClientSet] Failed to initialize bot {name}: {err:#}"),
                )
                .await;
            }
        }
    }

    pub async fn set_command_list(&self, commands: &[BotCommandSpec]) {
        let clients: Vec<Arc<dyn GenericClient>> =
            self.clients.read().await.values().cloned().collect();
        for c in clients {
            let _ = c.set_command_list(commands).await;
        }
    }

    pub async fn get_chat_title(&self, client_name: &str, chat_id: &str) -> Option<String> {
        let client = self.get_client(client_name).await?;
        let fut = client.get_chat_title(chat_id);
        match tokio::time::timeout(Duration::from_secs(5), fut).await {
            Ok(Ok(Some(t))) if !t.trim().is_empty() => Some(t.trim().to_string()),
            _ => None,
        }
    }

    pub async fn send_bot_message(&self, message: MessageToSend) -> Result<Vec<GenericMessage>> {
        let Some(client) = self.get_client(&message.client_name).await else {
            return Ok(Vec::new());
        };
        let disable_bridging = message.disable_bridging;
        let sent = match client.send_message(message.clone()).await {
            Ok(msg) => msg,
            Err(err) => {
                self.handle_possible_removed_chat(
                    &message.client_name,
                    &message.chat_id,
                    Arc::clone(&client),
                    &err,
                )
                .await;
                return Err(err);
            }
        };
        let mut bridged_source = sent.clone();
        bridged_source.is_service_message = Some(true);
        bridged_source.disable_bridging = Some(disable_bridging);
        let mut out = vec![sent];
        out.extend(self.bridge_message(bridged_source).await);
        Ok(out)
    }

    pub async fn edit_bot_messages(
        &self,
        targets: &[GenericMessage],
        text: &str,
        entities: Option<Vec<GenericMessageEntity>>,
        platform_message_extra: Option<serde_json::Value>,
        is_service_message: bool,
    ) {
        for msg in targets {
            let Some(client) = self.get_client(&msg.client_name).await else {
                continue;
            };
            if let Err(err) = client
                .edit_message(MessageToEdit {
                    client_name: msg.client_name.clone(),
                    chat_id: msg.chat_id.clone(),
                    message_id: msg.message_id.clone(),
                    media_message_id: msg.media_message_id.clone(),
                    text: text.to_string(),
                    entities: entities.clone(),
                    platform_message_extra: platform_message_extra.clone(),
                    is_service_message,
                    ..Default::default()
                })
                .await
            {
                tracing::warn!(
                    "[DefaultClientSet] Failed to edit bot message in {}:{}: {err:#}",
                    msg.client_name,
                    msg.chat_id
                );
            }
        }
    }

    pub async fn bridge_message(&self, from_message: GenericMessage) -> Vec<GenericMessage> {
        if from_message.disable_bridging.unwrap_or(false) {
            return Vec::new();
        }

        let peers = match self
            .db
            .get_bridged_chats(&from_message.client_name, &from_message.chat_id)
            .await
        {
            Ok(p) => p,
            Err(err) => {
                self.emit_log(
                    LogLevel::Error,
                    format!("[DefaultClientSet] Failed to query bridge_v2: {err:#}"),
                )
                .await;
                return Vec::new();
            }
        };
        if peers.is_empty() {
            return Vec::new();
        }

        let mut results = Vec::new();
        let mut group_arc: Option<Arc<Mutex<BridgedMessageGroup>>> = None;

        for peer in peers {
            let Some(to_client) = self.get_client(&peer.client_name).await else {
                continue;
            };
            let to_reply = match from_message.message_id_replied.as_deref() {
                Some(replied_id) => {
                    self.convert_recent_message_id(
                        &from_message.client_name,
                        &from_message.chat_id,
                        replied_id,
                        &peer.client_name,
                        &peer.chat_id,
                    )
                    .await
                    .map(|(id, _)| id)
                }
                None => None,
            };

            let mut bridged_meta = from_message.clone();
            if bridged_meta.is_service_message.unwrap_or(false) {
                bridged_meta.user_handle = Some(String::new());
                bridged_meta.user_display_name = Some(String::new());
            }

            let to_send = MessageToSend {
                client_name: peer.client_name.clone(),
                chat_id: peer.chat_id.clone(),
                text: from_message.text.clone(),
                media: from_message.media.clone(),
                extra_media: from_message.extra_media.clone(),
                message_id_replied: to_reply,
                entities: from_message.entities.clone(),
                bridging_prefix: from_message.bridging_prefix.clone(),
                media_bridging_prefix: from_message.media_bridging_prefix.clone(),
                bridged_message: Some(Box::new(bridged_meta)),
                is_service_message: from_message.is_service_message.unwrap_or(false),
                ..Default::default()
            };

            let was_command = is_bridged_command(&from_message.text);
            match to_client.send_message(to_send).await {
                Ok(to_msg) => {
                    let group = match group_arc.as_ref() {
                        Some(g) => Arc::clone(g),
                        None => {
                            let g = self
                                .get_or_create_message_group(
                                    &from_message.client_name,
                                    &from_message.chat_id,
                                    &from_message.message_id,
                                    from_message.media_message_id.clone(),
                                )
                                .await;
                            group_arc = Some(Arc::clone(&g));
                            g
                        }
                    };
                    self.register_message_in_group(
                        &group,
                        &peer.client_name,
                        &peer.chat_id,
                        &to_msg.message_id,
                        to_msg.media_message_id.clone(),
                    )
                    .await;
                    if was_command {
                        if let Err(err) = to_client
                            .call_other_bot_command(&from_message.text, &peer.chat_id)
                            .await
                        {
                            self.emit_log(
                                LogLevel::Warn,
                                format!(
                                    "[DefaultClientSet] Failed to run command on {}:{}: {err:#}",
                                    peer.client_name, peer.chat_id
                                ),
                            )
                            .await;
                        }
                    }
                    results.push(to_msg);
                }
                Err(err) => {
                    self.emit_log(
                        LogLevel::Error,
                        format!(
                            "[DefaultClientSet] Failed to bridge message to {}:{}: {err:#}",
                            peer.client_name, peer.chat_id
                        ),
                    )
                    .await;
                    self.handle_possible_removed_chat(
                        &peer.client_name,
                        &peer.chat_id,
                        to_client,
                        &err,
                    )
                    .await;
                }
            }
        }
        results
    }

    pub async fn bridge_edited_message(&self, from_message: GenericMessage) {
        let Ok(peers) = self
            .db
            .get_bridged_chats(&from_message.client_name, &from_message.chat_id)
            .await
        else {
            return;
        };
        for peer in peers {
            let Some(to_client) = self.get_client(&peer.client_name).await else {
                continue;
            };
            let Some((to_id, to_media_id)) = self
                .convert_recent_message_id(
                    &from_message.client_name,
                    &from_message.chat_id,
                    &from_message.message_id,
                    &peer.client_name,
                    &peer.chat_id,
                )
                .await
            else {
                continue;
            };
            let mut bridged_meta = from_message.clone();
            if bridged_meta.is_service_message.unwrap_or(false) {
                bridged_meta.user_handle = None;
                bridged_meta.user_display_name = None;
            }
            let edit = MessageToEdit {
                client_name: peer.client_name.clone(),
                chat_id: peer.chat_id.clone(),
                message_id: to_id,
                media_message_id: to_media_id,
                text: from_message.text.clone(),
                media: from_message.media.clone(),
                extra_media: from_message.extra_media.clone(),
                entities: from_message.entities.clone(),
                bridging_prefix: from_message.bridging_prefix.clone(),
                media_bridging_prefix: from_message.media_bridging_prefix.clone(),
                bridged_message: Some(Box::new(bridged_meta)),
                platform_message_extra: None,
                is_service_message: from_message.is_service_message.unwrap_or(false),
            };
            if let Err(err) = to_client.edit_message(edit).await {
                self.emit_log(
                    LogLevel::Error,
                    format!(
                        "[DefaultClientSet] Failed to bridge edit to {}:{}: {err:#}",
                        peer.client_name, peer.chat_id
                    ),
                )
                .await;
                self.handle_possible_removed_chat(
                    &peer.client_name,
                    &peer.chat_id,
                    to_client,
                    &err,
                )
                .await;
            }
        }
    }

    pub async fn bridge_reaction(&self, from_reaction: GenericMessageReaction) {
        let group = {
            let map = self.message_groups.lock().await;
            map.get(&(
                from_reaction.client_name.clone(),
                from_reaction.chat_id.clone(),
                from_reaction.message_id.clone(),
            ))
            .cloned()
        };
        if let Some(ref g) = group {
            let mut guard = g.lock().await;
            let key = (
                from_reaction.client_name.clone(),
                from_reaction.chat_id.clone(),
                from_reaction.user_id.clone(),
                from_reaction.reaction.clone(),
            );
            guard.reactions.retain(|r| {
                (
                    r.client_name.clone(),
                    r.chat_id.clone(),
                    r.user_id.clone(),
                    r.reaction.clone(),
                ) != key
            });
            if !from_reaction.is_retracted.unwrap_or(false) {
                guard.reactions.push(from_reaction.clone());
            }
        }

        let Ok(peers) = self
            .db
            .get_bridged_chats(&from_reaction.client_name, &from_reaction.chat_id)
            .await
        else {
            return;
        };
        for peer in peers {
            let Some(to_client) = self.get_client(&peer.client_name).await else {
                continue;
            };
            let to_message_id = match group.as_ref() {
                Some(g) => g
                    .lock()
                    .await
                    .messages
                    .get(&(peer.client_name.clone(), peer.chat_id.clone()))
                    .map(|(id, _)| id.clone()),
                None => None,
            };
            let Some(to_message_id) = to_message_id else {
                continue;
            };
            let mut target_reaction = from_reaction.clone();
            target_reaction.chat_id = peer.chat_id.clone();
            target_reaction.message_id = to_message_id;
            if let Err(err) = to_client.apply_reaction(target_reaction).await {
                self.emit_log(
                    LogLevel::Error,
                    format!(
                        "[DefaultClientSet] Failed to bridge reaction to {}:{}: {err:#}",
                        peer.client_name, peer.chat_id
                    ),
                )
                .await;
                self.handle_possible_removed_chat(
                    &peer.client_name,
                    &peer.chat_id,
                    to_client,
                    &err,
                )
                .await;
            }
        }
    }

    pub async fn react_to_message(&self, message: &GenericMessage, emoji: &str) {
        if let Some(client) = self.get_client(&message.client_name).await {
            let _ = client
                .apply_reaction(GenericMessageReaction {
                    client_name: message.client_name.clone(),
                    chat_id: message.chat_id.clone(),
                    message_id: message.message_id.clone(),
                    reaction: emoji.to_string(),
                    ..Default::default()
                })
                .await;
        }
        let Ok(peers) = self
            .db
            .get_bridged_chats(&message.client_name, &message.chat_id)
            .await
        else {
            return;
        };
        for peer in peers {
            let Some(to_client) = self.get_client(&peer.client_name).await else {
                continue;
            };
            let Some((target_id, _)) = self
                .convert_recent_message_id(
                    &message.client_name,
                    &message.chat_id,
                    &message.message_id,
                    &peer.client_name,
                    &peer.chat_id,
                )
                .await
            else {
                continue;
            };
            if let Err(err) = to_client
                .apply_reaction(GenericMessageReaction {
                    client_name: peer.client_name.clone(),
                    chat_id: peer.chat_id.clone(),
                    message_id: target_id,
                    reaction: emoji.to_string(),
                    ..Default::default()
                })
                .await
            {
                self.handle_possible_removed_chat(
                    &peer.client_name,
                    &peer.chat_id,
                    to_client,
                    &err,
                )
                .await;
            }
        }
    }

    pub async fn get_all_reactions_for_message(
        &self,
        message: &GenericMessage,
    ) -> Vec<GenericMessageReaction> {
        let group = {
            let map = self.message_groups.lock().await;
            map.get(&(
                message.client_name.clone(),
                message.chat_id.clone(),
                message.message_id.clone(),
            ))
            .cloned()
        };
        match group {
            Some(g) => g.lock().await.reactions.clone(),
            None => Vec::new(),
        }
    }

    pub async fn convert_recent_message_id(
        &self,
        from_client: &str,
        from_chat: &str,
        from_msg: &str,
        to_client: &str,
        to_chat: &str,
    ) -> Option<(String, Option<String>)> {
        let group = {
            let map = self.message_groups.lock().await;
            map.get(&(
                from_client.to_string(),
                from_chat.to_string(),
                from_msg.to_string(),
            ))
            .cloned()
        }?;
        let guard = group.lock().await;
        if guard.expires_at < Instant::now() {
            return None;
        }
        guard
            .messages
            .get(&(to_client.to_string(), to_chat.to_string()))
            .cloned()
    }

    async fn get_or_create_message_group(
        &self,
        client_name: &str,
        chat_id: &str,
        message_id: &str,
        media_message_id: Option<String>,
    ) -> Arc<Mutex<BridgedMessageGroup>> {
        let key = (
            client_name.to_string(),
            chat_id.to_string(),
            message_id.to_string(),
        );
        let existing = {
            let map = self.message_groups.lock().await;
            map.get(&key).cloned()
        };
        let group = existing.unwrap_or_else(|| {
            Arc::new(Mutex::new(BridgedMessageGroup {
                messages: HashMap::new(),
                reactions: Vec::new(),
                expires_at: Instant::now() + MESSAGE_GROUP_TTL,
            }))
        });
        self.register_message_in_group(&group, client_name, chat_id, message_id, media_message_id)
            .await;
        group
    }

    async fn register_message_in_group(
        &self,
        group: &Arc<Mutex<BridgedMessageGroup>>,
        client_name: &str,
        chat_id: &str,
        message_id: &str,
        media_message_id: Option<String>,
    ) {
        {
            let mut guard = group.lock().await;
            guard.messages.insert(
                (client_name.to_string(), chat_id.to_string()),
                (message_id.to_string(), media_message_id.clone()),
            );
            guard.expires_at = Instant::now() + MESSAGE_GROUP_TTL;
        }
        let mut map = self.message_groups.lock().await;
        let now = Instant::now();
        if map.len() > 2000 {
            let mut expired_keys = Vec::new();
            for (k, g) in map.iter() {
                if let Ok(guard) = g.try_lock() {
                    if guard.expires_at < now {
                        expired_keys.push(k.clone());
                    }
                }
            }
            for k in expired_keys {
                map.remove(&k);
            }
        }
        map.insert(
            (
                client_name.to_string(),
                chat_id.to_string(),
                message_id.to_string(),
            ),
            Arc::clone(group),
        );
        if let Some(media_id) = media_message_id {
            if media_id != message_id {
                map.insert(
                    (client_name.to_string(), chat_id.to_string(), media_id),
                    Arc::clone(group),
                );
            }
        }
    }

    async fn handle_possible_removed_chat(
        &self,
        client_name: &str,
        chat_id: &str,
        client: Arc<dyn GenericClient>,
        error: &anyhow::Error,
    ) {
        if !client.is_possibly_kicked_error(error) {
            return;
        }
        let key = (client_name.to_string(), chat_id.to_string());
        {
            let mut active = self.handling_removed.lock().await;
            if active.contains(&key) {
                return;
            }
            active.insert(key.clone());
        }

        let confirmed = client.verify_removed_from_chat(chat_id, error).await;
        if !confirmed {
            self.emit_log(
                LogLevel::Warn,
                format!(
                    "[BridgeV2] 收到疑似被移出报错但经核验仍在会话或状态不确定，保留桥接: {client_name}:{chat_id}"
                ),
            )
            .await;
            self.handling_removed.lock().await.remove(&key);
            return;
        }

        let peers = self
            .db
            .get_bridged_chats(client_name, chat_id)
            .await
            .unwrap_or_default();
        let title = self.get_chat_title(client_name, chat_id).await;
        let remove_res = self.db.remove_bridge(client_name, chat_id).await;
        self.handling_removed.lock().await.remove(&key);

        let Ok(remove_res) = remove_res else {
            return;
        };
        if !remove_res.removed {
            return;
        }

        let label = match title {
            Some(t) => format!("{client_name}: {chat_id}「{t}」"),
            None => format!("{client_name}: {chat_id}"),
        };
        self.emit_log(
            LogLevel::Warn,
            format!(
                "[BridgeV2] 已确认机器人不在会话 {label} 中，已自动将其从桥接组移除{}",
                if remove_res.dissolved {
                    "（原桥接组已自动解散）"
                } else {
                    ""
                }
            ),
        )
        .await;

        let mut notice =
            format!("检测到机器人已不在会话 {label} 中，已自动将该会话移出当前桥接组。");
        if remove_res.dissolved {
            notice.push_str("\n原桥接组剩余会话不足 2 个，已自动解散。");
        }

        for peer in peers {
            if let Some(peer_client) = self.get_client(&peer.client_name).await {
                if let Err(err) = peer_client
                    .send_message(MessageToSend {
                        client_name: peer.client_name.clone(),
                        chat_id: peer.chat_id.clone(),
                        text: notice.clone(),
                        disable_bridging: true,
                        ..Default::default()
                    })
                    .await
                {
                    self.emit_log(
                        LogLevel::Warn,
                        format!(
                            "[BridgeV2] 通知同组会话 {}:{} 失败: {err:#}",
                            peer.client_name, peer.chat_id
                        ),
                    )
                    .await;
                }
            }
        }
    }

    pub async fn notify_all_update_receivers(&self, title: &str, content: Option<&str>) {
        let _ = self
            .notify_all_update_receivers_with_progress(title, content, None)
            .await;
    }

    pub async fn notify_all_update_receivers_with_progress(
        &self,
        title: &str,
        content: Option<&str>,
        progress: Option<&str>,
    ) -> Vec<GenericMessage> {
        let Ok(receivers) = self.db.get_update_receivers().await else {
            return Vec::new();
        };
        let text = crate::utils::update::format_update_message(title, content, progress);
        let entities = vec![GenericMessageEntity {
            entity_type: "bold".to_string(),
            offset: 0,
            length: utf16_len(title),
            url: None,
            code_language: None,
        }];
        let mut all_sent = Vec::new();
        for r in receivers {
            if let Ok(sent) = self
                .send_bot_message(MessageToSend {
                    client_name: r.client_name,
                    chat_id: r.chat_id,
                    text: text.clone(),
                    entities: Some(entities.clone()),
                    ..Default::default()
                })
                .await
            {
                all_sent.extend(sent);
            }
        }
        all_sent
    }

    pub async fn edit_update_messages(
        &self,
        sent: &[GenericMessage],
        title: &str,
        content: Option<&str>,
        progress: &str,
    ) {
        let text = crate::utils::update::format_update_message(title, content, Some(progress));
        let entities = vec![GenericMessageEntity {
            entity_type: "bold".to_string(),
            offset: 0,
            length: utf16_len(title),
            url: None,
            code_language: None,
        }];
        for msg in sent {
            let Some(client) = self.get_client(&msg.client_name).await else {
                continue;
            };
            if let Err(err) = client
                .edit_message(MessageToEdit {
                    client_name: msg.client_name.clone(),
                    chat_id: msg.chat_id.clone(),
                    message_id: msg.message_id.clone(),
                    media_message_id: msg.media_message_id.clone(),
                    text: text.clone(),
                    entities: Some(entities.clone()),
                    is_service_message: true,
                    ..Default::default()
                })
                .await
            {
                tracing::warn!(
                    "[Update] Failed to edit progress message in {}:{}: {err:#}",
                    msg.client_name,
                    msg.chat_id
                );
            }
        }
    }

    pub async fn get_chat_members(
        &self,
        client_name: &str,
        chat_id: &str,
    ) -> Option<Vec<GenericChatMember>> {
        let client = self.get_client(client_name).await?;
        match client.get_chat_members(chat_id).await {
            Ok(res) => res,
            Err(err) => {
                tracing::debug!(
                    "[ClientSet] get_chat_members failed for {client_name}:{chat_id}: {err:#}"
                );
                None
            }
        }
    }

    pub async fn handle_chat_members(
        &self,
        client_name: &str,
        chat_id: &str,
        members: Vec<GenericChatMember>,
    ) {
        let Ok(peers) = self.db.get_bridged_chats(client_name, chat_id).await else {
            return;
        };
        for peer in peers {
            if peer.client_name == client_name && peer.chat_id == chat_id {
                continue;
            }
            let Some(target) = self.get_client(&peer.client_name).await else {
                continue;
            };
            if let Err(err) = target
                .sync_chat_members(&peer.chat_id, client_name, &members)
                .await
            {
                tracing::warn!(
                    "[ClientSet] sync_chat_members failed for {}:{} <- {}:{}: {err:#}",
                    peer.client_name,
                    peer.chat_id,
                    client_name,
                    chat_id
                );
            }
        }
    }

    pub async fn handle_member_changed(&self, event: GenericChatMemberEvent) {
        let Ok(peers) = self
            .db
            .get_bridged_chats(&event.member.client_name, &event.member.chat_id)
            .await
        else {
            return;
        };
        for peer in peers {
            if peer.client_name == event.member.client_name && peer.chat_id == event.member.chat_id
            {
                continue;
            }
            let Some(target) = self.get_client(&peer.client_name).await else {
                continue;
            };
            if let Err(err) = target
                .handle_bridged_member_event(&peer.chat_id, &event)
                .await
            {
                tracing::warn!(
                    "[ClientSet] handle_bridged_member_event failed for {}:{}: {err:#}",
                    peer.client_name,
                    peer.chat_id
                );
            }
        }
    }

    pub async fn sync_bridged_members_for_chat(&self, client_name: &str, chat_id: &str) {
        if let Some(members) = self.get_chat_members(client_name, chat_id).await {
            self.handle_chat_members(client_name, chat_id, members)
                .await;
        }
    }

    pub async fn sync_all_bridged_members(&self) {
        let Ok(chats) = self.db.list_all_bridged_chats().await else {
            return;
        };
        for chat in chats {
            self.sync_bridged_members_for_chat(&chat.client_name, &chat.chat_id)
                .await;
        }
    }

    pub async fn flush_logs(&self) {
        if let Some(sink) = &self.log_sink {
            sink.flush().await;
        }
    }

    pub async fn emit_log(&self, level: LogLevel, message: impl AsRef<str>) {
        if let Some(sink) = &self.log_sink {
            sink.log(level, message).await;
        } else {
            match level {
                LogLevel::Info => tracing::info!("{}", message.as_ref()),
                LogLevel::Warn => tracing::warn!("{}", message.as_ref()),
                LogLevel::Error => tracing::error!("{}", message.as_ref()),
            }
        }
    }
}
