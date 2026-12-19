use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use scraper::Html;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use uuid::Uuid;

use super::{
    apply_bridging_prefix, prepend_bridging_prefix, render_entities, ClientEvent, GenericClient,
    GenericMedia, GenericMessage, GenericMessageEntity, GenericMessageReaction, MediaType,
    MessageToEdit, MessageToSend,
};

#[derive(Debug, Clone)]
pub struct MatrixApiError {
    pub status_code: u16,
    pub errcode: String,
    pub error: String,
    pub retry_after_ms: Option<u64>,
}

impl std::fmt::Display for MatrixApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "MatrixError (HTTP {}): {}: {}",
            self.status_code, self.errcode, self.error
        )
    }
}

impl std::error::Error for MatrixApiError {}

pub struct MatrixUserBotClient {
    base_url: String,
    access_token: String,
    server_root: String,
    storage_path: PathBuf,
    http: reqwest::Client,
    self_user_id: Arc<Mutex<Option<String>>>,
    cached_media: Arc<Mutex<HashMap<String, String>>>,
    recent_received_reactions: Arc<Mutex<HashMap<String, GenericMessageReaction>>>,
    recent_sent_reactions: Arc<Mutex<HashMap<String, String>>>,
    outgoing_reaction_users: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl MatrixUserBotClient {
    pub fn new(
        server: String,
        access_token: String,
        server_root: String,
        storage_path: PathBuf,
    ) -> Arc<Self> {
        let base_url = if server.starts_with("http://") || server.starts_with("https://") {
            server.trim_end_matches('/').to_string()
        } else {
            format!("https://{}", server.trim_end_matches('/'))
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client");
        Arc::new(Self {
            base_url,
            access_token,
            server_root: server_root.trim_end_matches('/').to_string(),
            storage_path,
            http,
            self_user_id: Arc::new(Mutex::new(None)),
            cached_media: Arc::new(Mutex::new(HashMap::new())),
            recent_received_reactions: Arc::new(Mutex::new(HashMap::new())),
            recent_sent_reactions: Arc::new(Mutex::new(HashMap::new())),
            outgoing_reaction_users: Arc::new(Mutex::new(HashMap::new())),
            stop_tx: Mutex::new(None),
        })
    }

    fn share_handle(&self) -> Arc<Self> {
        Arc::new(Self {
            base_url: self.base_url.clone(),
            access_token: self.access_token.clone(),
            server_root: self.server_root.clone(),
            storage_path: self.storage_path.clone(),
            http: self.http.clone(),
            self_user_id: Arc::clone(&self.self_user_id),
            cached_media: Arc::clone(&self.cached_media),
            recent_received_reactions: Arc::clone(&self.recent_received_reactions),
            recent_sent_reactions: Arc::clone(&self.recent_sent_reactions),
            outgoing_reaction_users: Arc::clone(&self.outgoing_reaction_users),
            stop_tx: Mutex::new(None),
        })
    }

    pub fn mxc_to_url(&self, mxc: &str) -> String {
        format!("{}/mxc/{}", self.server_root, mxc.trim_start_matches("mxc://"))
    }

    async fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{}{path}", self.base_url);
        let mut req = self
            .http
            .request(method, &url)
            .bearer_auth(&self.access_token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
        if (200..300).contains(&status) {
            return Ok(parsed);
        }
        Err(MatrixApiError {
            status_code: status,
            errcode: parsed
                .get("errcode")
                .and_then(|v| v.as_str())
                .unwrap_or("M_UNKNOWN")
                .to_string(),
            error: parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or(&text)
                .to_string(),
            retry_after_ms: parsed.get("retry_after_ms").and_then(|v| v.as_u64()),
        }
        .into())
    }

    async fn send_event_with_retry(
        &self,
        room_id: &str,
        event_type: &str,
        content: &Value,
    ) -> Result<String> {
        let enc_room = percent_encode_segment(room_id);
        let enc_type = percent_encode_segment(event_type);
        let txn_id = Uuid::new_v4().to_string();
        let path = format!("/_matrix/client/v3/rooms/{enc_room}/send/{enc_type}/{txn_id}");
        for attempt in 0..=2u8 {
            match self
                .request_json(reqwest::Method::PUT, &path, Some(content))
                .await
            {
                Ok(v) => {
                    return v
                        .get("event_id")
                        .and_then(|x| x.as_str())
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| anyhow!("Matrix sendEvent returned no event_id"));
                }
                Err(err) => {
                    if let Some(me) = err.downcast_ref::<MatrixApiError>() {
                        if (me.status_code == 429 || me.errcode == "M_LIMIT_EXCEEDED")
                            && attempt < 2
                        {
                            let wait = me.retry_after_ms.unwrap_or(1500).clamp(200, 10_000);
                            tokio::time::sleep(Duration::from_millis(wait + 100)).await;
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }
        unreachable!()
    }

    async fn redact_event_with_retry(&self, room_id: &str, event_id: &str) -> Result<()> {
        let enc_room = percent_encode_segment(room_id);
        let enc_ev = percent_encode_segment(event_id);
        let txn_id = Uuid::new_v4().to_string();
        let path = format!("/_matrix/client/v3/rooms/{enc_room}/redact/{enc_ev}/{txn_id}");
        for attempt in 0..=2u8 {
            match self
                .request_json(reqwest::Method::PUT, &path, Some(&json!({})))
                .await
            {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if let Some(me) = err.downcast_ref::<MatrixApiError>() {
                        if (me.status_code == 429 || me.errcode == "M_LIMIT_EXCEEDED")
                            && attempt < 2
                        {
                            let wait = me.retry_after_ms.unwrap_or(1500).clamp(200, 10_000);
                            tokio::time::sleep(Duration::from_millis(wait + 100)).await;
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    async fn upload_url_to_mxc(&self, url: &str) -> Result<String> {
        if let Some(existing) = self.cached_media.lock().await.get(url).cloned() {
            return Ok(existing);
        }
        let resp = self.http.get(url).send().await?;
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = resp.bytes().await?;
        let upload_url = format!("{}/_matrix/media/v3/upload", self.base_url);
        let res = self
            .http
            .post(&upload_url)
            .bearer_auth(&self.access_token)
            .header(reqwest::header::CONTENT_TYPE, &content_type)
            .body(bytes)
            .send()
            .await?;
        let body: Value = res.json().await?;
        let mxc = body
            .get("content_uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Matrix upload returned no content_uri"))?
            .to_string();
        self.cached_media
            .lock()
            .await
            .insert(url.to_string(), mxc.clone());
        Ok(mxc)
    }

    pub async fn download_media(
        &self,
        server_domain: &str,
        media_id: &str,
    ) -> Result<(String, bytes::Bytes)> {
        let url = format!(
            "{}/_matrix/client/v1/media/download/{}/{}",
            self.base_url,
            percent_encode_segment(server_domain),
            percent_encode_segment(media_id)
        );
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.access_token)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("Matrix media download failed: HTTP {}", resp.status()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = resp.bytes().await?;
        Ok((content_type, bytes))
    }

    async fn get_user_profile(&self, user_id: &str) -> (Option<String>, Option<String>) {
        let path = format!("/_matrix/client/v3/profile/{}", percent_encode_segment(user_id));
        match self.request_json(reqwest::Method::GET, &path, None).await {
            Ok(v) => (
                v.get("displayname")
                    .and_then(|x| x.as_str())
                    .map(ToOwned::to_owned),
                v.get("avatar_url")
                    .and_then(|x| x.as_str())
                    .map(|u| self.mxc_to_url(u)),
            ),
            Err(_) => (None, None),
        }
    }

    async fn load_sync_token(&self) -> Option<String> {
        let text = tokio::fs::read_to_string(&self.storage_path).await.ok()?;
        let val: Value = serde_json::from_str(&text).ok()?;
        val.get("syncToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    async fn save_sync_token(&self, token: &str) {
        let mut val: Value = tokio::fs::read_to_string(&self.storage_path)
            .await
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        val["syncToken"] = json!(token);
        if let Ok(s) = serde_json::to_string(&val) {
            let _ = tokio::fs::write(&self.storage_path, s).await;
        }
    }

    async fn transform_event(&self, room_id: &str, ev: &Value) -> Option<GenericMessage> {
        let content = ev.get("content")?;
        if content.get("mx.rkm.tietie-bot.message").is_some() {
            return None;
        }
        let sender = ev.get("sender")?.as_str()?;
        if self
            .self_user_id
            .lock()
            .await
            .as_deref()
            .is_some_and(|me| me == sender)
        {
            return None;
        }
        let edited = content.get("m.new_content");
        let target_content = edited.unwrap_or(content);
        let text = extract_matrix_body(target_content);
        let (display_name, avatar_url) = self.get_user_profile(sender).await;
        let handle = sender
            .trim_start_matches('@')
            .split(':')
            .next()
            .unwrap_or(sender)
            .to_string();

        let mime_type = target_content
            .pointer("/info/mimetype")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let media = match (
            mime_type,
            target_content.get("url").and_then(|v| v.as_str()),
        ) {
            (Some(mt), Some(mxc)) => {
                let media_type = if mt.starts_with("image/") {
                    MediaType::Photo
                } else if mt.starts_with("video/") {
                    MediaType::Video
                } else {
                    MediaType::File
                };
                Some(GenericMedia {
                    media_type,
                    url: self.mxc_to_url(mxc),
                    thumbnail: None,
                    mime_type: mt,
                    size: target_content
                        .pointer("/info/size")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    width: target_content
                        .pointer("/info/w")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32),
                    height: target_content
                        .pointer("/info/h")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32),
                    telegram_file_id: None,
                    is_animation: None,
                    raw_data: None,
                })
            }
            _ => None,
        };

        let event_id = if edited.is_some() {
            content
                .pointer("/m.relates_to/event_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
        } else {
            ev.get("event_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
        }
        .to_string();

        let replied_id = content
            .pointer("/m.relates_to/m.in_reply_to/event_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        Some(GenericMessage {
            client_name: "matrix".to_string(),
            text,
            user_id: sender.to_string(),
            user_handle: Some(handle.clone()),
            user_display_name: Some(display_name.unwrap_or(handle)),
            user_link: Some(format!("https://matrix.to/#/{sender}")),
            user_avatar_url: avatar_url,
            chat_id: room_id.to_string(),
            message_id: event_id,
            media,
            message_id_replied: replied_id,
            unix_date: ev
                .get("origin_server_ts")
                .and_then(|v| v.as_i64())
                .map(|ms| ms / 1000),
            platform_message: Some(ev.clone()),
            ..Default::default()
        })
    }
}

fn extract_matrix_body(content: &Value) -> String {
    if let Some(formatted) = content.get("formatted_body").and_then(|v| v.as_str()) {
        let after_reply = formatted
            .rsplit("</mx-reply>")
            .next()
            .unwrap_or(formatted);
        let doc = Html::parse_fragment(after_reply);
        let txt: String = doc.root_element().text().collect();
        if !txt.trim().is_empty() {
            return txt;
        }
    }
    content
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#039;")
}

fn render_entities_to_html(entities: &[GenericMessageEntity], text: &str) -> String {
    render_entities(
        entities,
        text,
        escape_html,
        |e, is_open| {
            let tag = match e.entity_type.as_str() {
                "bold" => "strong",
                "italic" => "em",
                "strikethrough" => "del",
                "underline" => "u",
                "mention" | "link" => "a",
                "newline" => "br",
                other => other,
            };
            if is_open {
                match &e.url {
                    Some(url) => format!("<{tag} href=\"{}\">", url.replace('"', "&quot;")),
                    None => format!("<{tag}>"),
                }
            } else {
                format!("</{tag}>")
            }
        },
        true,
    )
}

fn percent_encode_segment(s: &str) -> String {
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

#[async_trait]
impl GenericClient for MatrixUserBotClient {
    fn name(&self) -> &'static str {
        "matrix"
    }

    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        if self.access_token.trim().is_empty() {
            return Ok(());
        }
        let whoami = self
            .request_json(reqwest::Method::GET, "/_matrix/client/v3/account/whoami", None)
            .await?;
        let user_id = whoami
            .get("user_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Matrix whoami returned no user_id"))?
            .to_string();
        *self.self_user_id.lock().await = Some(user_id.clone());
        tracing::info!("[MatrixUserBotClient] Connected as {user_id}");

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.stop_tx.lock().await = Some(stop_tx);

        let poller = self.share_handle();

        tokio::spawn(async move {
            let mut since = poller.load_sync_token().await;
            let mut initial = since.is_none();
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let path = match &since {
                    Some(tok) => format!(
                        "/_matrix/client/v3/sync?timeout=30000&since={}",
                        percent_encode_segment(tok)
                    ),
                    None => "/_matrix/client/v3/sync?timeout=0".to_string(),
                };
                let sync_res = tokio::select! {
                    _ = stop_rx.changed() => break,
                    r = poller.request_json(reqwest::Method::GET, &path, None) => r,
                };
                match sync_res {
                    Ok(body) => {
                        if let Some(next_batch) = body.get("next_batch").and_then(|v| v.as_str()) {
                            since = Some(next_batch.to_string());
                            poller.save_sync_token(next_batch).await;
                        }
                        // Auto-join invited rooms
                        if let Some(invites) =
                            body.pointer("/rooms/invite").and_then(|v| v.as_object())
                        {
                            for room_id in invites.keys() {
                                let join_path = format!(
                                    "/_matrix/client/v3/join/{}",
                                    percent_encode_segment(room_id)
                                );
                                let _ = poller
                                    .request_json(reqwest::Method::POST, &join_path, Some(&json!({})))
                                    .await;
                            }
                        }
                        if initial {
                            initial = false;
                            continue;
                        }
                        if let Some(joined) =
                            body.pointer("/rooms/join").and_then(|v| v.as_object())
                        {
                            for (room_id, room_data) in joined {
                                let Some(events) = room_data
                                    .pointer("/timeline/events")
                                    .and_then(|v| v.as_array())
                                else {
                                    continue;
                                };
                                for ev in events {
                                    let ev_type =
                                        ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                    match ev_type {
                                        "m.room.message" | "m.sticker" => {
                                            if let Some(gm) =
                                                poller.transform_event(room_id, ev).await
                                            {
                                                let is_edit = ev
                                                    .pointer("/content/m.new_content")
                                                    .is_some();
                                                let _ = tx.send(if is_edit {
                                                    ClientEvent::EditMessage(gm)
                                                } else {
                                                    ClientEvent::Message(gm)
                                                });
                                            }
                                        }
                                        "m.reaction" => {
                                            let sender = ev
                                                .get("sender")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            if poller
                                                .self_user_id
                                                .lock()
                                                .await
                                                .as_deref()
                                                .is_some_and(|me| me == sender)
                                            {
                                                continue;
                                            }
                                            let target_ev = ev
                                                .pointer("/content/m.relates_to/event_id")
                                                .and_then(|v| v.as_str());
                                            let emoji = ev
                                                .pointer("/content/m.relates_to/key")
                                                .and_then(|v| v.as_str());
                                            if let (Some(target_ev), Some(emoji)) =
                                                (target_ev, emoji)
                                            {
                                                let (disp, _) =
                                                    poller.get_user_profile(sender).await;
                                                let react = GenericMessageReaction {
                                                    client_name: "matrix".to_string(),
                                                    chat_id: room_id.clone(),
                                                    message_id: target_ev.to_string(),
                                                    user_id: Some(sender.to_string()),
                                                    user_display_name: Some(
                                                        disp.unwrap_or_else(|| sender.to_string()),
                                                    ),
                                                    reaction: emoji.to_string(),
                                                    ..Default::default()
                                                };
                                                if let Some(ev_id) =
                                                    ev.get("event_id").and_then(|v| v.as_str())
                                                {
                                                    poller
                                                        .recent_received_reactions
                                                        .lock()
                                                        .await
                                                        .insert(ev_id.to_string(), react.clone());
                                                }
                                                let _ = tx.send(ClientEvent::Reaction(react));
                                            }
                                        }
                                        "m.room.redaction" => {
                                            if let Some(redacts) = ev
                                                .get("redacts")
                                                .or_else(|| ev.pointer("/content/redacts"))
                                                .and_then(|v| v.as_str())
                                            {
                                                if let Some(mut react) = poller
                                                    .recent_received_reactions
                                                    .lock()
                                                    .await
                                                    .remove(redacts)
                                                {
                                                    react.is_retracted = Some(true);
                                                    let _ = tx.send(ClientEvent::Reaction(react));
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!("[MatrixUserBotClient] Sync error: {err:#}");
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

    async fn send_message(&self, mut message: MessageToSend) -> Result<GenericMessage> {
        if let Some(name) = message
            .bridged_message
            .as_ref()
            .and_then(|b| b.user_display_name.as_deref())
            .filter(|s| !s.is_empty())
        {
            prepend_bridging_prefix(&mut message.bridging_prefix, &format!("{name}: "));
            apply_bridging_prefix(
                &mut message.text,
                &mut message.entities,
                &mut message.bridging_prefix,
            );
        }

        let mut media_message_id = None;
        if let Some(media) = &message.media {
            let matrix_type = match media.media_type {
                MediaType::Sticker if !media.mime_type.starts_with("image/") => "video",
                MediaType::Sticker => "sticker",
                MediaType::Photo => "image",
                MediaType::Video => "video",
                MediaType::File => "file",
            };
            if let Ok(mxc_uri) = self.upload_url_to_mxc(&media.url).await {
                let ev_type = if matrix_type == "sticker" {
                    "m.sticker"
                } else {
                    "m.room.message"
                };
                let content = json!({
                    "body": "",
                    "msgtype": format!("m.{matrix_type}"),
                    "url": mxc_uri,
                    "info": {
                        "w": media.width,
                        "h": media.height,
                        "mimetype": media.mime_type,
                        "size": media.size,
                    },
                    "mx.rkm.tietie-bot.message": true,
                });
                media_message_id = Some(
                    self.send_event_with_retry(&message.chat_id, ev_type, &content)
                        .await?,
                );
            }
        }

        let mut text_content = json!({
            "body": message.text,
            "msgtype": "m.text",
            "mx.rkm.tietie-bot.message": true,
        });
        if let Some(ents) = &message.entities {
            text_content["format"] = json!("org.matrix.custom.html");
            text_content["formatted_body"] = json!(render_entities_to_html(ents, &message.text));
        }
        if let Some(replied) = &message.message_id_replied {
            text_content["m.relates_to"] = json!({ "m.in_reply_to": { "event_id": replied } });
        }
        let message_id = self
            .send_event_with_retry(&message.chat_id, "m.room.message", &text_content)
            .await?;

        let self_id = self
            .self_user_id
            .lock()
            .await
            .clone()
            .unwrap_or_default();
        Ok(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: message.chat_id,
            message_id,
            media_message_id,
            text: message.text,
            user_id: self_id.clone(),
            user_handle: Some(self_id.clone()),
            user_display_name: Some(self_id),
            ..Default::default()
        })
    }

    async fn edit_message(&self, mut message: MessageToEdit) -> Result<()> {
        if let Some(name) = message
            .bridged_message
            .as_ref()
            .and_then(|b| b.user_display_name.as_deref())
            .filter(|s| !s.is_empty())
        {
            prepend_bridging_prefix(&mut message.bridging_prefix, &format!("{name}: "));
            apply_bridging_prefix(
                &mut message.text,
                &mut message.entities,
                &mut message.bridging_prefix,
            );
        }
        let mut new_content = json!({
            "body": message.text,
            "msgtype": "m.text",
        });
        if let Some(ents) = &message.entities {
            new_content["format"] = json!("org.matrix.custom.html");
            new_content["formatted_body"] = json!(render_entities_to_html(ents, &message.text));
        }
        let content = json!({
            "body": format!("* {}", message.text),
            "msgtype": "m.text",
            "m.new_content": new_content,
            "m.relates_to": { "rel_type": "m.replace", "event_id": message.message_id },
            "mx.rkm.tietie-bot.message": true,
        });
        self.send_event_with_retry(&message.chat_id, "m.room.message", &content)
            .await?;
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        let key = format!("{}|{}", reaction.message_id, reaction.reaction);
        let user = reaction.user_id.unwrap_or_default();

        if reaction.is_retracted.unwrap_or(false) {
            let should_redact = {
                let mut users_map = self.outgoing_reaction_users.lock().await;
                if let Some(set) = users_map.get_mut(&key) {
                    set.remove(&user);
                    if !set.is_empty() {
                        false
                    } else {
                        users_map.remove(&key);
                        true
                    }
                } else {
                    true
                }
            };
            if !should_redact {
                return Ok(());
            }
            let event_id = self.recent_sent_reactions.lock().await.remove(&key);
            if let Some(ev_id) = event_id {
                self.redact_event_with_retry(&reaction.chat_id, &ev_id)
                    .await?;
            }
            return Ok(());
        }

        let already_sent = {
            let mut users_map = self.outgoing_reaction_users.lock().await;
            let sent_map = self.recent_sent_reactions.lock().await;
            let set = users_map.entry(key.clone()).or_default();
            let had = !set.is_empty() || sent_map.contains_key(&key);
            set.insert(user.clone());
            had
        };
        if already_sent {
            return Ok(());
        }

        let content = json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": reaction.message_id,
                "key": reaction.reaction,
            }
        });
        match self
            .send_event_with_retry(&reaction.chat_id, "m.reaction", &content)
            .await
        {
            Ok(ev_id) => {
                self.recent_sent_reactions.lock().await.insert(key, ev_id);
                Ok(())
            }
            Err(err) => {
                if let Some(me) = err.downcast_ref::<MatrixApiError>() {
                    if me.errcode == "M_DUPLICATE_ANNOTATION" {
                        return Ok(());
                    }
                }
                let mut users_map = self.outgoing_reaction_users.lock().await;
                if let Some(set) = users_map.get_mut(&key) {
                    set.remove(&user);
                    if set.is_empty() {
                        users_map.remove(&key);
                    }
                }
                Err(err)
            }
        }
    }

    async fn get_chat_title(&self, chat_id: &str) -> Result<Option<String>> {
        let enc_room = percent_encode_segment(chat_id);
        if let Ok(v) = self
            .request_json(
                reqwest::Method::GET,
                &format!("/_matrix/client/v3/rooms/{enc_room}/state/m.room.name/"),
                None,
            )
            .await
        {
            if let Some(name) = v.get("name").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
                return Ok(Some(name.trim().to_string()));
            }
        }
        if let Ok(v) = self
            .request_json(
                reqwest::Method::GET,
                &format!("/_matrix/client/v3/rooms/{enc_room}/state/m.room.canonical_alias/"),
                None,
            )
            .await
        {
            if let Some(alias) = v.get("alias").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
                return Ok(Some(alias.trim().to_string()));
            }
        }
        Ok(None)
    }

    fn is_possibly_kicked_error(&self, error: &anyhow::Error) -> bool {
        let Some(me) = error.downcast_ref::<MatrixApiError>() else {
            return false;
        };
        if me.errcode == "M_NOT_FOUND" {
            return true;
        }
        let lower = me.error.to_ascii_lowercase();
        me.errcode == "M_FORBIDDEN"
            && ["not in room", "not a member", "kicked", "banned"]
                .iter()
                .any(|p| lower.contains(p))
    }

    async fn verify_removed_from_chat(&self, chat_id: &str, _error: &anyhow::Error) -> bool {
        let Ok(v) = self
            .request_json(reqwest::Method::GET, "/_matrix/client/v3/joined_rooms", None)
            .await
        else {
            return false;
        };
        v.get("joined_rooms")
            .and_then(|r| r.as_array())
            .is_some_and(|rooms| !rooms.iter().any(|r| r.as_str() == Some(chat_id)))
    }
}
