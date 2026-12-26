use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::discord::{
    can_member_view_discord_channel, convert_discord_message, emit_discord_guild_members,
    extract_discord_media_list, extract_discord_text_channels, is_discord_thread_channel,
    parse_discord_guild_member, parse_discord_retry_after, parse_discord_user_member,
    split_discord_content, truncate_discord_content, DISCORD_MAX_CONTENT_CHARS,
};
use super::{
    apply_outgoing_prefixes, merge_platform_extra, render_entities, BotCommandSpec,
    ChatMembershipAction, ClientEvent, GenericChatMember, GenericChatMemberEvent, GenericClient,
    GenericMessage, GenericMessageEntity, GenericMessageReaction, MessageToEdit, MessageToSend,
    ReactionStack,
};
use crate::db::Database;

const DISCORD_API_V10: &str = "https://discord.com/api/v10";
const DISCORD_GATEWAY_V10: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
// GUILDS (1<<0) | GUILD_MESSAGES (1<<9) | GUILD_MESSAGE_REACTIONS (1<<10) | MESSAGE_CONTENT (1<<15)
const BOT_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 10) | (1 << 15);

#[derive(Debug, Clone)]
pub struct DiscordBotApiError {
    pub status: u16,
    pub code: Option<i64>,
    pub message: String,
}

impl std::fmt::Display for DiscordBotApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DiscordBotAPIError (HTTP {}, code {:?}): {}",
            self.status, self.code, self.message
        )
    }
}

impl std::error::Error for DiscordBotApiError {}

#[derive(Clone)]
struct CachedWebhook {
    id: String,
    token: String,
}

pub struct DiscordBotClient {
    token: String,
    client_id: String,
    general_name: String,
    api_base: String,
    db: Database,
    http: reqwest::Client,
    self_user_id: Arc<Mutex<Option<String>>>,
    guild_names: Arc<Mutex<HashMap<String, String>>>,
    guilds: Arc<Mutex<HashMap<String, Value>>>,
    webhooks: Arc<Mutex<HashMap<String, CachedWebhook>>>,
    webhook_message_ids: Arc<Mutex<HashSet<String>>>,
    reactions: Arc<Mutex<ReactionStack>>,
    stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl DiscordBotClient {
    pub fn new(token: String, client_id: String, general_name: String, db: Database) -> Arc<Self> {
        Self::with_api_base(token, client_id, general_name, DISCORD_API_V10.to_string(), db)
    }

    pub fn with_api_base(
        token: String,
        client_id: String,
        general_name: String,
        api_base: String,
        db: Database,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client");
        Arc::new(Self {
            token,
            client_id,
            general_name,
            api_base: api_base.trim_end_matches('/').to_string(),
            db,
            http,
            self_user_id: Arc::new(Mutex::new(None)),
            guild_names: Arc::new(Mutex::new(HashMap::new())),
            guilds: Arc::new(Mutex::new(HashMap::new())),
            webhooks: Arc::new(Mutex::new(HashMap::new())),
            webhook_message_ids: Arc::new(Mutex::new(HashSet::new())),
            reactions: Arc::new(Mutex::new(ReactionStack::default())),
            stop_tx: Mutex::new(None),
        })
    }

    fn share_handle(&self) -> Arc<Self> {
        Arc::new(Self {
            token: self.token.clone(),
            client_id: self.client_id.clone(),
            general_name: self.general_name.clone(),
            api_base: self.api_base.clone(),
            db: self.db.clone(),
            http: self.http.clone(),
            self_user_id: Arc::clone(&self.self_user_id),
            guild_names: Arc::clone(&self.guild_names),
            guilds: Arc::clone(&self.guilds),
            webhooks: Arc::clone(&self.webhooks),
            webhook_message_ids: Arc::clone(&self.webhook_message_ids),
            reactions: Arc::clone(&self.reactions),
            stop_tx: Mutex::new(None),
        })
    }

    pub async fn should_ignore_incoming_event(&self, d: &Value) -> bool {
        let author_id = d
            .pointer("/author/id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !author_id.is_empty() && self.self_user_id.lock().await.as_deref() == Some(author_id) {
            return true;
        }
        if let Some(wh_id) = d.get("webhook_id").and_then(|v| v.as_str()) {
            if self.webhooks.lock().await.values().any(|w| w.id == wh_id) {
                return true;
            }
            if let Some(ch_id) = d.get("channel_id").and_then(|v| v.as_str()) {
                let has_cached = self.webhooks.lock().await.contains_key(ch_id);
                if !has_cached {
                    if let Some(wh) = self.get_webhook_for_channel(ch_id).await {
                        if wh.id == wh_id {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    async fn rest_json(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{}/{}", self.api_base, endpoint.trim_start_matches('/'));
        for attempt in 0..=3u8 {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Authorization", format!("Bot {}", self.token));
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
                    return Err(anyhow!(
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
            return Err(DiscordBotApiError {
                status,
                code: parsed.get("code").and_then(|v| v.as_i64()),
                message: parsed
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&text)
                    .to_string(),
            }
            .into());
        }
        unreachable!()
    }

    async fn get_webhook_for_channel(&self, channel_id: &str) -> Option<CachedWebhook> {
        if !self
            .db
            .is_discord_webhook_enabled(channel_id)
            .await
            .unwrap_or(true)
        {
            return None;
        }
        if let Some(wh) = self.webhooks.lock().await.get(channel_id).cloned() {
            return Some(wh);
        }
        if let Ok(Value::Array(list)) = self
            .rest_json(
                reqwest::Method::GET,
                &format!("channels/{channel_id}/webhooks"),
                None,
            )
            .await
        {
            for item in list {
                let app_id = item.get("application_id").and_then(|v| v.as_str());
                let id = item.get("id").and_then(|v| v.as_str());
                let tok = item.get("token").and_then(|v| v.as_str());
                if app_id == Some(self.client_id.as_str()) {
                    if let (Some(id), Some(tok)) = (id, tok) {
                        let wh = CachedWebhook {
                            id: id.to_string(),
                            token: tok.to_string(),
                        };
                        self.webhooks
                            .lock()
                            .await
                            .insert(channel_id.to_string(), wh.clone());
                        return Some(wh);
                    }
                }
            }
        }
        let created = self
            .rest_json(
                reqwest::Method::POST,
                &format!("channels/{channel_id}/webhooks"),
                Some(&json!({ "name": self.general_name })),
            )
            .await
            .ok()?;
        let wh = CachedWebhook {
            id: created.get("id")?.as_str()?.to_string(),
            token: created.get("token")?.as_str()?.to_string(),
        };
        self.webhooks
            .lock()
            .await
            .insert(channel_id.to_string(), wh.clone());
        Some(wh)
    }

    fn render_dfm(entities: &[GenericMessageEntity], text: &str) -> String {
        render_entities(
            entities,
            text,
            escape_discord_markdown,
            |e, is_open| {
                let tag = match e.entity_type.as_str() {
                    "bold" => "**",
                    "italic" => "_",
                    "strikethrough" => "~~",
                    "underline" => "__",
                    "mention" => "[@",
                    "link" => "[",
                    other => other,
                };
                if tag.starts_with('[') && !is_open {
                    format!("]({})", e.url.as_deref().unwrap_or(""))
                } else if is_open {
                    format!("\u{200D}{tag}")
                } else {
                    format!("{tag}\u{200D}")
                }
            },
            false,
        )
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
        let user_id = author
            .and_then(|a| a.get("id"))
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
            client_name: "discord-bot".to_string(),
            text,
            user_id: user_id.clone(),
            user_handle: Some(name.clone()),
            user_display_name: Some(name),
            user_link: if user_id.is_empty() {
                None
            } else {
                Some(format!("https://discord.com/channels/@me/{user_id}"))
            },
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

    /// A slash command invocation, as the text a user would have typed.
    fn transform_interaction(&self, d: &Value) -> GenericMessage {
        let user = d.get("member").and_then(|m| m.get("user")).or_else(|| d.get("user"));
        let user_id = user
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let name = user
            .and_then(|u| u.get("global_name").or_else(|| u.get("username")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut text = format!(
            "/{}",
            d.pointer("/data/name").and_then(|v| v.as_str()).unwrap_or("")
        );
        if let Some(options) = d.pointer("/data/options").and_then(|v| v.as_array()) {
            for opt in options {
                if let Some(value) = opt.get("value") {
                    let rendered = match value {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    text.push(' ');
                    text.push_str(&rendered);
                }
            }
        }
        GenericMessage {
            client_name: "discord-bot".to_string(),
            text,
            user_id: user_id.clone(),
            user_handle: Some(name.clone()),
            user_display_name: Some(name),
            user_link: if user_id.is_empty() {
                None
            } else {
                Some(format!("https://discord.com/channels/@me/{user_id}"))
            },
            chat_id: d
                .get("channel_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            message_id: d.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            is_service_message: Some(
                user.and_then(|u| u.get("bot"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            ),
            platform_message: Some(d.clone()),
            ..Default::default()
        }
    }
}

/// discord.js `isChatInputCommand()`: an application command (type 2) whose
/// data is a chat input (data.type 1), not a context-menu command.
pub fn is_chat_input_interaction(d: &Value) -> bool {
    d.get("type").and_then(|v| v.as_i64()) == Some(2)
        && d.pointer("/data/type").and_then(|v| v.as_i64()) == Some(1)
}

fn escape_discord_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '*' | '_' | '~' | '`' | '|' | '>') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[async_trait]
impl GenericClient for DiscordBotClient {
    fn name(&self) -> &'static str {
        "discord-bot"
    }

    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        if self.token.trim().is_empty() {
            return Ok(());
        }
        // Validate token upfront via /users/@me so invalid token fails fast without hanging
        let me = self
            .rest_json(reqwest::Method::GET, "users/@me", None)
            .await?;
        let self_id = me
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Discord Bot /users/@me returned no id"))?
            .to_string();
        *self.self_user_id.lock().await = Some(self_id.clone());

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.stop_tx.lock().await = Some(stop_tx);

        let token = self.token.clone();
        let runner = self.share_handle();

        tokio::spawn(async move {
            let mut backoff_ms = 2000u64;
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let Ok((ws_stream, _)) = tokio_tungstenite::connect_async(DISCORD_GATEWAY_V10).await
                else {
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms * 2).min(60_000);
                    continue;
                };
                backoff_ms = 2000;
                let (mut sink, mut stream) = ws_stream.split();
                let mut seq: Option<u64> = None;
                let mut hb_interval = tokio::time::interval(Duration::from_secs(41));
                hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => {
                            let _ = sink.close().await;
                            return;
                        }
                        _ = hb_interval.tick() => {
                            let hb = json!({ "op": 1, "d": seq });
                            if sink.send(WsMessage::Text(hb.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        frame = stream.next() => {
                            let Some(Ok(msg)) = frame else { break };
                            let WsMessage::Text(txt) = msg else { continue };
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
                                    let identify = json!({
                                        "op": 2,
                                        "d": {
                                            "token": token,
                                            "intents": BOT_INTENTS,
                                            "properties": { "os": "linux", "browser": "tietie-bot", "device": "tietie-bot" }
                                        }
                                    });
                                    let _ = sink.send(WsMessage::Text(identify.to_string().into())).await;
                                }
                                1 => {
                                    let _ = sink.send(WsMessage::Text(json!({ "op": 1, "d": seq }).to_string().into())).await;
                                }
                                7 | 9 => break,
                                0 => {
                                    let event_name = payload.get("t").and_then(|v| v.as_str()).unwrap_or("");
                                    let d = &payload["d"];
                                    match event_name {
                                        "GUILD_CREATE" | "GUILD_UPDATE" => {
                                            if let Some(id) = d.get("id").and_then(|v| v.as_str()) {
                                                if let Some(name) = d.get("name").and_then(|v| v.as_str()) {
                                                    runner.guild_names.lock().await.insert(id.to_string(), name.to_string());
                                                }
                                                runner.guilds.lock().await.insert(id.to_string(), d.clone());
                                            }
                                            if event_name == "GUILD_CREATE" {
                                                let self_uid = runner.self_user_id.lock().await.clone();
                                                emit_discord_guild_members(
                                                    "discord-bot",
                                                    d,
                                                    self_uid.as_deref(),
                                                    &tx,
                                                );
                                            }
                                        }
                                        "GUILD_MEMBER_ADD" | "GUILD_MEMBER_REMOVE" | "GUILD_MEMBER_UPDATE" => {
                                            if let Some(gid) = d.get("guild_id").and_then(|v| v.as_str()) {
                                                let self_uid = runner.self_user_id.lock().await.clone();
                                                let guild_opt = runner.guilds.lock().await.get(gid).cloned();
                                                if let Some(guild) = guild_opt {
                                                    for ch in extract_discord_text_channels(&guild) {
                                                        let Some(ch_id) = ch.get("id").and_then(|v| v.as_str()) else {
                                                            continue;
                                                        };
                                                        let action = match event_name {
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
                                                                "discord-bot",
                                                                ch_id,
                                                                d,
                                                                self_uid.as_deref(),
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
                                        "MESSAGE_CREATE" => {
                                            if runner.should_ignore_incoming_event(d).await {
                                                continue;
                                            }
                                            let content = d.get("content").and_then(|v| v.as_str()).unwrap_or("");
                                            let has_att = d.get("attachments").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty());
                                            if content.is_empty() && !has_att {
                                                continue;
                                            }
                                            let _ = tx.send(ClientEvent::Message(runner.transform_message(d)));
                                        }
                                        "MESSAGE_UPDATE" => {
                                            let author_id = d.pointer("/author/id").and_then(|v| v.as_str()).unwrap_or("");
                                            if author_id.is_empty() || runner.should_ignore_incoming_event(d).await {
                                                continue;
                                            }
                                            let _ = tx.send(ClientEvent::EditMessage(runner.transform_message(d)));
                                        }
                                        "INTERACTION_CREATE" => {
                                            if !is_chat_input_interaction(d) {
                                                continue;
                                            }
                                            let _ = tx.send(ClientEvent::Message(
                                                runner.transform_interaction(d),
                                            ));
                                        }
                                        "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" => {
                                            let user_id = d.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
                                            if runner.self_user_id.lock().await.as_deref() == Some(user_id) {
                                                continue;
                                            }
                                            if let (Some(ch), Some(mid), Some(emoji)) = (
                                                d.get("channel_id").and_then(|v| v.as_str()),
                                                d.get("message_id").and_then(|v| v.as_str()),
                                                d.pointer("/emoji/name").and_then(|v| v.as_str()),
                                            ) {
                                                let _ = tx.send(ClientEvent::Reaction(GenericMessageReaction {
                                                    client_name: "discord-bot".to_string(),
                                                    chat_id: ch.to_string(),
                                                    message_id: mid.to_string(),
                                                    user_id: Some(user_id.to_string()),
                                                    reaction: emoji.to_string(),
                                                    is_retracted: if event_name == "MESSAGE_REACTION_REMOVE" { Some(true) } else { None },
                                                    ..Default::default()
                                                }));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });

        tracing::info!("[DiscordBotClient] Started");
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        if let Some(tx) = self.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        Ok(())
    }

    async fn send_message(&self, mut message: MessageToSend) -> Result<GenericMessage> {
        let wants_spoof = message
            .bridged_message
            .as_ref()
            .and_then(|b| b.user_display_name.as_deref())
            .is_some_and(|s| !s.is_empty());
        let webhook = if wants_spoof {
            self.get_webhook_for_channel(&message.chat_id).await
        } else {
            None
        };

        let sender_prefix = if webhook.is_none() {
            message
                .bridged_message
                .as_ref()
                .and_then(|b| b.user_handle.as_deref().or(b.user_display_name.as_deref()))
                .filter(|s| !s.is_empty())
                .map(|handle| format!("{handle}: "))
        } else {
            None
        };
        let include_media_prefix = webhook.is_none() || message.media.is_none();
        apply_outgoing_prefixes(
            &mut message.text,
            &mut message.entities,
            &mut message.bridging_prefix,
            &mut message.media_bridging_prefix,
            sender_prefix.as_deref(),
            include_media_prefix,
        );

        let rendered = Self::render_dfm(message.entities.as_deref().unwrap_or(&[]), &message.text);
        let media_urls = message
            .all_media()
            .into_iter()
            .map(|m| m.url.as_str())
            .filter(|u| !u.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut content = format!("{rendered} {media_urls}").trim().to_string();
        if content.is_empty() {
            content = "[空消息]".to_string();
        }
        let chunks = split_discord_content(&content, DISCORD_MAX_CONTENT_CHARS);

        let used_webhook = webhook.is_some();
        let mut first_transformed: Option<GenericMessage> = None;
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let sent = if let Some(wh) = &webhook {
                let mut body = json!({ "content": chunk });
                if let Some(bm) = &message.bridged_message {
                    if let Some(name) = &bm.user_display_name {
                        body["username"] = json!(name);
                    }
                    if let Some(avatar) = &bm.user_avatar_url {
                        body["avatar_url"] = json!(avatar);
                    }
                }
                merge_platform_extra(&mut body, message.platform_message_extra.as_ref());
                self.rest_json(
                    reqwest::Method::POST,
                    &format!("webhooks/{}/{}?wait=true", wh.id, wh.token),
                    Some(&body),
                )
                .await?
            } else {
                let mut body = json!({ "content": chunk });
                if idx == 0 {
                    if let Some(replied) = &message.message_id_replied {
                        body["message_reference"] = json!({
                            "message_id": replied,
                            "fail_if_not_exists": false
                        });
                    }
                }
                merge_platform_extra(&mut body, message.platform_message_extra.as_ref());
                self.rest_json(
                    reqwest::Method::POST,
                    &format!("channels/{}/messages", message.chat_id),
                    Some(&body),
                )
                .await?
            };
            let transformed = self.transform_message(&sent);
            if used_webhook && !transformed.message_id.is_empty() {
                let mut ids = self.webhook_message_ids.lock().await;
                if ids.len() > 2000 {
                    ids.clear();
                }
                ids.insert(transformed.message_id.clone());
            }
            if first_transformed.is_none() {
                first_transformed = Some(transformed);
            }
        }
        Ok(first_transformed.unwrap_or_default())
    }

    async fn edit_message(&self, message: MessageToEdit) -> Result<()> {
        let is_webhook_msg = !message.is_service_message
            && self
                .webhook_message_ids
                .lock()
                .await
                .contains(&message.message_id);

        let build_content = |as_webhook: bool| -> String {
            let mut msg = message.clone();
            let sender_prefix = if !as_webhook {
                msg.bridged_message
                    .as_ref()
                    .and_then(|b| b.user_handle.as_deref().or(b.user_display_name.as_deref()))
                    .filter(|s| !s.is_empty())
                    .map(|handle| format!("{handle}: "))
            } else {
                None
            };
            let include_media_prefix = !as_webhook || msg.media.is_none();
            apply_outgoing_prefixes(
                &mut msg.text,
                &mut msg.entities,
                &mut msg.bridging_prefix,
                &mut msg.media_bridging_prefix,
                sender_prefix.as_deref(),
                include_media_prefix,
            );
            let rendered = Self::render_dfm(msg.entities.as_deref().unwrap_or(&[]), &msg.text);
            let media_urls = msg
                .media
                .iter()
                .chain(msg.extra_media.iter())
                .map(|m| m.url.as_str())
                .filter(|u| !u.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            truncate_discord_content(
                format!("{rendered} {media_urls}").trim(),
                DISCORD_MAX_CONTENT_CHARS,
            )
        };

        if is_webhook_msg {
            let content = build_content(true);
            if content.is_empty() {
                return Ok(());
            }
            if let Some(wh) = self.get_webhook_for_channel(&message.chat_id).await {
                let mut body = json!({ "content": content });
                merge_platform_extra(&mut body, message.platform_message_extra.as_ref());
                let _ = self
                    .rest_json(
                        reqwest::Method::PATCH,
                        &format!(
                            "webhooks/{}/{}/messages/{}",
                            wh.id, wh.token, message.message_id
                        ),
                        Some(&body),
                    )
                    .await;
                return Ok(());
            }
        }

        let content = build_content(false);
        if content.is_empty() {
            return Ok(());
        }
        let mut body = json!({ "content": content });
        merge_platform_extra(&mut body, message.platform_message_extra.as_ref());
        match self
            .rest_json(
                reqwest::Method::PATCH,
                &format!("channels/{}/messages/{}", message.chat_id, message.message_id),
                Some(&body),
            )
            .await
        {
            Ok(_) => Ok(()),
            // After a restart or cache eviction, webhook-authored messages are no longer in
            // `webhook_message_ids`, causing bot PATCH to return HTTP 403 code 50005.
            // Retry via the channel webhook endpoint when that happens.
            Err(err)
                if !message.is_service_message
                    && err
                        .downcast_ref::<DiscordBotApiError>()
                        .is_some_and(|e| e.status == 403 && e.code == Some(50005)) =>
            {
                if let Some(wh) = self.get_webhook_for_channel(&message.chat_id).await {
                    let wh_content = build_content(true);
                    if !wh_content.is_empty() {
                        let mut wh_body = json!({ "content": wh_content });
                        merge_platform_extra(&mut wh_body, message.platform_message_extra.as_ref());
                        self.rest_json(
                            reqwest::Method::PATCH,
                            &format!(
                                "webhooks/{}/{}/messages/{}",
                                wh.id, wh.token, message.message_id
                            ),
                            Some(&wh_body),
                        )
                        .await?;
                        let mut ids = self.webhook_message_ids.lock().await;
                        if ids.len() > 2000 {
                            ids.clear();
                        }
                        ids.insert(message.message_id.clone());
                        return Ok(());
                    }
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        let key = format!("{}|{}", reaction.chat_id, reaction.message_id);
        if reaction.is_retracted.unwrap_or(false) {
            let last = self.reactions.lock().await.remove(&key, &reaction.reaction);
            if let Some(emoji) = last {
                let enc = percent_encode_emoji(&emoji);
                let _ = self
                    .rest_json(
                        reqwest::Method::PUT,
                        &format!(
                            "channels/{}/messages/{}/reactions/{enc}/@me",
                            reaction.chat_id, reaction.message_id
                        ),
                        None,
                    )
                    .await;
            } else {
                let _ = self
                    .rest_json(
                        reqwest::Method::DELETE,
                        &format!(
                            "channels/{}/messages/{}/reactions",
                            reaction.chat_id, reaction.message_id
                        ),
                        None,
                    )
                    .await;
            }
        } else {
            self.reactions
                .lock()
                .await
                .push(&key, &reaction.reaction, Duration::from_secs(3600));
            let enc = percent_encode_emoji(&reaction.reaction);
            match self
                .rest_json(
                    reqwest::Method::PUT,
                    &format!(
                        "channels/{}/messages/{}/reactions/{enc}/@me",
                        reaction.chat_id, reaction.message_id
                    ),
                    None,
                )
                .await
            {
                Ok(_) => {}
                Err(err)
                    if err
                        .downcast_ref::<DiscordBotApiError>()
                        .is_some_and(|e| e.status == 400 && e.code == Some(10014)) =>
                {
                    let stripped = reaction.reaction.replace('\u{FE0F}', "");
                    if !stripped.is_empty() && stripped != reaction.reaction {
                        let enc2 = percent_encode_emoji(&stripped);
                        if let Err(err2) = self
                            .rest_json(
                                reqwest::Method::PUT,
                                &format!(
                                    "channels/{}/messages/{}/reactions/{enc2}/@me",
                                    reaction.chat_id, reaction.message_id
                                ),
                                None,
                            )
                            .await
                        {
                            if err2
                                .downcast_ref::<DiscordBotApiError>()
                                .is_some_and(|e| e.status == 400 && e.code == Some(10014))
                            {
                                tracing::debug!(
                                    "[DiscordBotClient] Ignoring unsupported emoji reaction {:?} in {}",
                                    reaction.reaction,
                                    reaction.chat_id
                                );
                                return Ok(());
                            }
                            return Err(err2);
                        }
                    } else {
                        tracing::debug!(
                            "[DiscordBotClient] Ignoring unsupported emoji reaction {:?} in {}",
                            reaction.reaction,
                            reaction.chat_id
                        );
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    async fn set_command_list(&self, _commands: &[BotCommandSpec]) -> Result<()> {
        if self.client_id.is_empty() {
            return Ok(());
        }
        let _ = self
            .rest_json(
                reqwest::Method::PUT,
                &format!("applications/{}/commands", self.client_id),
                Some(&json!([])),
            )
            .await;
        Ok(())
    }

    async fn get_chat_title(&self, chat_id: &str) -> Result<Option<String>> {
        let ch = self
            .rest_json(reqwest::Method::GET, &format!("channels/{chat_id}"), None)
            .await?;
        let name = ch.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() {
            return Ok(None);
        }
        if let Some(gid) = ch.get("guild_id").and_then(|v| v.as_str()) {
            let gname = match self.guild_names.lock().await.get(gid).cloned() {
                Some(n) => Some(n),
                None => self
                    .rest_json(reqwest::Method::GET, &format!("guilds/{gid}"), None)
                    .await
                    .ok()
                    .and_then(|g| g.get("name").and_then(|v| v.as_str()).map(ToOwned::to_owned)),
            };
            if let Some(g) = gname {
                return Ok(Some(format!("{g} / #{name}")));
            }
        }
        Ok(Some(format!("#{name}")))
    }

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let self_uid = self
            .self_user_id
            .lock()
            .await
            .clone()
            .or_else(|| (!self.client_id.trim().is_empty()).then(|| self.client_id.clone()));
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
                    parse_discord_user_member("discord-bot", chat_id, u, None, self_uid.as_deref())
                })
                .collect();
            return Ok(if parsed.is_empty() { None } else { Some(parsed) });
        }
        let Some(gid) = ch.get("guild_id").and_then(|v| v.as_str()) else {
            return Ok(None);
        };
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
        let Ok(Value::Array(list)) = self
            .rest_json(
                reqwest::Method::GET,
                &format!("guilds/{gid}/members?limit=1000"),
                None,
            )
            .await
        else {
            return Ok(None);
        };
        let parsed: Vec<GenericChatMember> = list
            .iter()
            .filter(|m| can_member_view_discord_channel(&guild, &perm_channel, m))
            .filter_map(|m| {
                parse_discord_guild_member("discord-bot", chat_id, m, self_uid.as_deref())
            })
            .collect();
        if parsed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(parsed))
        }
    }

    fn is_possibly_kicked_error(&self, error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<DiscordBotApiError>()
            .is_some_and(|e| matches!(e.code, Some(50001 | 10003)))
    }

    async fn verify_removed_from_chat(&self, chat_id: &str, _error: &anyhow::Error) -> bool {
        match self
            .rest_json(reqwest::Method::GET, &format!("channels/{chat_id}"), None)
            .await
        {
            Ok(_) => false,
            Err(err) => self.is_possibly_kicked_error(&err),
        }
    }
}

fn percent_encode_emoji(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        out.push_str(&format!("%{b:02X}"));
    }
    out
}

