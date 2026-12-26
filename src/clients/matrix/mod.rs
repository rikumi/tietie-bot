use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::{RequestConfig, SyncSettings, SyncToken};
use matrix_sdk::ruma::api::client::{
    authenticated_media, media,
    membership::{invite_user, join_room_by_id_or_alias, joined_members, joined_rooms},
    message::send_message_event,
    profile::get_profile,
    redact::redact_event,
    room::get_room_event,
    state::{get_state_event_for_key, get_state_events},
};
use matrix_sdk::ruma::api::error::{ErrorBody, ErrorKind, RetryAfter, StandardErrorBody};
use matrix_sdk::ruma::api::MatrixVersion;
use matrix_sdk::ruma::events::{MessageLikeEventType, StateEventType};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    OwnedEventId, OwnedRoomId, OwnedServerName, OwnedTransactionId, OwnedUserId,
};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client as SdkClient, HttpError, SessionMeta, SessionTokens};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};
use uuid::Uuid;

mod events;
pub mod federation;
mod puppet_sync;

pub(crate) use events::{
    build_matrix_edit_event_content, build_matrix_media_event_content,
    build_matrix_reaction_event_content, build_matrix_redaction_event_content,
    build_matrix_text_event_content, extract_matrix_body, extract_sticker_emoji,
    format_outgoing_text,
};
use federation::{InviteCallback, MatrixFederationServer, PuppetProfileInput};
use puppet_sync::PuppetSyncQueueState;

use super::{
    ChatMembershipAction, ClientEvent, GenericChatMember, GenericChatMemberEvent, GenericClient,
    GenericMedia, GenericMessage, GenericMessageReaction, MediaType, MessageToEdit, MessageToSend,
};
use crate::db::Database;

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

fn sdk_http_error(err: HttpError) -> anyhow::Error {
    let Some(api_err) = err.as_client_api_error() else {
        return anyhow!("{err}");
    };
    let status_code = api_err.status_code.as_u16();
    let (errcode, error, retry_after_ms) = match &api_err.body {
        ErrorBody::Standard(StandardErrorBody { kind, message, .. }) => {
            let retry_ms = match kind {
                ErrorKind::LimitExceeded(data) => data.retry_after.as_ref().and_then(|r| match r {
                    RetryAfter::Delay(d) => Some(d.as_millis() as u64),
                    RetryAfter::DateTime(ts) => ts
                        .duration_since(SystemTime::now())
                        .ok()
                        .map(|d| d.as_millis() as u64),
                }),
                _ => None,
            };
            (kind.errcode().to_string(), message.clone(), retry_ms)
        }
        ErrorBody::Json(raw) => ("M_UNKNOWN".to_string(), raw.to_string(), None),
        ErrorBody::NotJson { .. } => ("M_UNKNOWN".to_string(), api_err.to_string(), None),
    };
    MatrixApiError {
        status_code,
        errcode,
        error,
        retry_after_ms,
    }
    .into()
}

fn is_matrix_invalid_token_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<MatrixApiError>()
        .is_some_and(|e| e.status_code == 401 || e.errcode == "M_UNKNOWN_TOKEN")
}

fn is_duplicate_annotation(err: &anyhow::Error) -> bool {
    err.downcast_ref::<MatrixApiError>()
        .is_some_and(|e| e.errcode == "M_DUPLICATE_ANNOTATION")
}

async fn build_sdk_client(
    base_url: &str,
    access_token: &str,
    user_id: Option<&str>,
) -> Result<SdkClient> {
    let client = SdkClient::builder()
        .homeserver_url(base_url)
        .server_versions([MatrixVersion::V1_11])
        .request_config(
            RequestConfig::new()
                .retry_limit(3)
                .timeout(Duration::from_secs(60)),
        )
        .build()
        .await
        .map_err(|e| anyhow!("failed to build matrix-sdk client for {base_url}: {e}"))?;
    let uid = user_id
        .and_then(|s| OwnedUserId::try_from(s).ok())
        .unwrap_or_else(|| OwnedUserId::try_from("@tietie:localhost").expect("valid fallback mxid"));
    client
        .matrix_auth()
        .restore_session(
            MatrixSession {
                meta: SessionMeta {
                    user_id: uid,
                    device_id: "TIETIEBOT".into(),
                },
                tokens: SessionTokens {
                    access_token: access_token.to_string(),
                    refresh_token: None,
                },
            },
            RoomLoadSettings::default(),
        )
        .await
        .map_err(|e| anyhow!("failed to restore matrix-sdk session: {e}"))?;
    Ok(client)
}

/// Parse a `puppet_v2` Matrix token (`<access_token>@<home_server>` or bare `<access_token>`).
/// Returns `(normalized_base_url, access_token)`.
pub fn parse_matrix_puppet_token(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (token, server) = match trimmed.rsplit_once('@') {
        Some((tok, hs)) if !tok.trim().is_empty() && !hs.trim().is_empty() => {
            (tok.trim(), hs.trim())
        }
        _ => (trimmed, "matrix.org"),
    };
    let base_url = if server.starts_with("http://") || server.starts_with("https://") {
        server.trim_end_matches('/').to_string()
    } else {
        format!("https://{}", server.trim_end_matches('/'))
    };
    Some((base_url, token.to_string()))
}

pub async fn verify_matrix_puppet_token(
    _http: &reqwest::Client,
    base_url: &str,
    access_token: &str,
) -> Result<String> {
    let sdk = build_sdk_client(base_url, access_token, None).await?;
    Ok(sdk.whoami().await.map_err(sdk_http_error)?.user_id.to_string())
}

#[derive(Clone)]
struct CustomMatrixPuppet {
    base_url: String,
    sdk: SdkClient,
    user_id: String,
    raw_token: String,
}

enum PuppetTarget {
    Custom {
        puppet: CustomMatrixPuppet,
        source_client: String,
        source_user_id: String,
    },
    Federation {
        fed: Arc<MatrixFederationServer>,
        input: PuppetProfileInput,
        via: Option<String>,
    },
}

struct MatrixClientInner {
    base_url: String,
    access_token: String,
    server_root: String,
    storage_path: PathBuf,
    http: reqwest::Client,
    sdk: Mutex<Option<SdkClient>>,
    db: Mutex<Option<Database>>,
    self_user_id: Mutex<Option<String>>,
    cached_media: Mutex<HashMap<String, String>>,
    recent_received_reactions: Mutex<HashMap<String, GenericMessageReaction>>,
    recent_sent_reactions: Mutex<HashMap<String, String>>,
    outgoing_reaction_users: Mutex<HashMap<String, HashSet<String>>>,
    puppet_sent_reactions: Mutex<HashMap<String, (String, String)>>,
    custom_puppet_cache: Mutex<HashMap<(String, String, String), CustomMatrixPuppet>>,
    invalid_custom_puppet_tokens: Mutex<HashMap<(String, String), String>>,
    custom_puppet_message_creds: Mutex<HashMap<(String, String), CustomMatrixPuppet>>,
    custom_puppet_sent_reactions: Mutex<HashMap<String, (CustomMatrixPuppet, String)>>,
    federation: Mutex<Option<Arc<MatrixFederationServer>>>,
    puppet_sync: Mutex<PuppetSyncQueueState>,
    puppet_sync_wake: Notify,
    puppet_sync_drained: Notify,
    stop_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

#[derive(Clone)]
pub struct MatrixUserBotClient(Arc<MatrixClientInner>);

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
        Arc::new(Self(Arc::new(MatrixClientInner {
            base_url,
            access_token,
            server_root: server_root.trim_end_matches('/').to_string(),
            storage_path,
            http,
            sdk: Mutex::new(None),
            db: Mutex::new(None),
            self_user_id: Mutex::new(None),
            cached_media: Mutex::new(HashMap::new()),
            recent_received_reactions: Mutex::new(HashMap::new()),
            recent_sent_reactions: Mutex::new(HashMap::new()),
            outgoing_reaction_users: Mutex::new(HashMap::new()),
            puppet_sent_reactions: Mutex::new(HashMap::new()),
            custom_puppet_cache: Mutex::new(HashMap::new()),
            invalid_custom_puppet_tokens: Mutex::new(HashMap::new()),
            custom_puppet_message_creds: Mutex::new(HashMap::new()),
            custom_puppet_sent_reactions: Mutex::new(HashMap::new()),
            federation: Mutex::new(None),
            puppet_sync: Mutex::new(PuppetSyncQueueState::default()),
            puppet_sync_wake: Notify::new(),
            puppet_sync_drained: Notify::new(),
            stop_tx: Mutex::new(None),
        })))
    }

    async fn sdk(&self) -> Result<SdkClient> {
        let mut guard = self.0.sdk.lock().await;
        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }
        let uid = self.0.self_user_id.lock().await.clone();
        let client = build_sdk_client(&self.0.base_url, &self.0.access_token, uid.as_deref()).await?;
        *guard = Some(client.clone());
        Ok(client)
    }

    pub async fn set_database(&self, db: Database) {
        *self.0.db.lock().await = Some(db);
    }

    pub async fn set_federation(&self, fed: Arc<MatrixFederationServer>) {
        *self.0.federation.lock().await = Some(fed);
    }

    async fn get_federation(&self) -> Option<Arc<MatrixFederationServer>> {
        self.0.federation.lock().await.clone()
    }

    pub fn mxc_to_url(&self, mxc: &str) -> String {
        format!(
            "{}/mxc/{}",
            self.0.server_root,
            mxc.trim_start_matches("mxc://")
        )
    }

    async fn is_self_or_local_puppet(&self, mxid: &str) -> bool {
        self.0
            .self_user_id
            .lock()
            .await
            .as_deref()
            .is_some_and(|me| me == mxid)
            || self
                .get_federation()
                .await
                .is_some_and(|fed| fed.is_local_user(mxid))
    }

    async fn has_custom_puppet(&self, from_client: &str, from_user_id: &str) -> bool {
        let Some(db) = self.0.db.lock().await.clone() else {
            return false;
        };
        db.get_puppet(from_client, from_user_id, "matrix")
            .await
            .ok()
            .flatten()
            .is_some_and(|t| !t.trim().is_empty())
    }

    async fn get_custom_puppet_for_user(
        &self,
        from_client: &str,
        from_user_id: &str,
        room_id: &str,
    ) -> Option<CustomMatrixPuppet> {
        if from_client.is_empty() || from_user_id.trim().is_empty() {
            return None;
        }
        let db = self.0.db.lock().await.clone()?;
        let raw_token = db
            .get_puppet(from_client, from_user_id, "matrix")
            .await
            .ok()
            .flatten()?;
        let (base_url, access_token) = parse_matrix_puppet_token(&raw_token)?;

        let user_key = (from_client.to_string(), from_user_id.to_string());
        if self
            .0
            .invalid_custom_puppet_tokens
            .lock()
            .await
            .get(&user_key)
            .is_some_and(|bad| bad == &raw_token)
        {
            return None;
        }

        let cache_key = (
            from_client.to_string(),
            from_user_id.to_string(),
            room_id.to_string(),
        );
        if let Some(cached) = self.0.custom_puppet_cache.lock().await.get(&cache_key).cloned() {
            if cached.raw_token == raw_token {
                return Some(cached);
            }
        }

        let probe_sdk = build_sdk_client(&base_url, &access_token, None).await.ok()?;
        let user_id = match probe_sdk.whoami().await.map_err(sdk_http_error) {
            Ok(resp) => resp.user_id.to_string(),
            Err(err) => {
                if is_matrix_invalid_token_error(&err) {
                    self.mark_custom_puppet_token_invalid(from_client, from_user_id, &raw_token)
                        .await;
                    tracing::warn!(
                        "[MatrixUserBotClient] Custom puppet token invalid for {from_client}:{from_user_id} (cached until token changes): {err:#}"
                    );
                } else {
                    tracing::warn!(
                        "[MatrixUserBotClient] Custom puppet whoami failed for {from_client}:{from_user_id}: {err:#}"
                    );
                }
                return None;
            }
        };

        let sdk = build_sdk_client(&base_url, &access_token, Some(&user_id))
            .await
            .unwrap_or(probe_sdk);
        let parsed_room = OwnedRoomId::try_from(room_id).ok()?;
        let member_req = get_state_event_for_key::v3::Request::new(
            parsed_room.clone(),
            StateEventType::RoomMember,
            user_id.clone(),
        );
        let in_room = match sdk.send(member_req).await {
            Ok(resp) => serde_json::from_str::<Value>(resp.event_or_content.get())
                .ok()
                .and_then(|v| v.get("membership").and_then(|m| m.as_str()).map(|s| s == "join"))
                .unwrap_or(false),
            Err(_) => sdk
                .send(get_state_events::v3::Request::new(parsed_room))
                .await
                .is_ok(),
        };
        if !in_room {
            tracing::warn!(
                "[MatrixUserBotClient] Custom puppet {user_id} ({from_client}:{from_user_id}) is not joined to room {room_id}, falling back"
            );
            return None;
        }

        let puppet = CustomMatrixPuppet {
            base_url,
            sdk,
            user_id,
            raw_token,
        };
        bounded_insert(&self.0.custom_puppet_cache, cache_key, puppet.clone()).await;
        Some(puppet)
    }

    async fn mark_custom_puppet_token_invalid(
        &self,
        from_client: &str,
        from_user_id: &str,
        raw_token: &str,
    ) {
        bounded_insert(
            &self.0.invalid_custom_puppet_tokens,
            (from_client.to_string(), from_user_id.to_string()),
            raw_token.to_string(),
        )
        .await;
        self.0
            .custom_puppet_cache
            .lock()
            .await
            .retain(|(fc, uid, _), _| !(fc == from_client && uid == from_user_id));
    }

    async fn send_invite_req(
        &self,
        room_id: &str,
        user_id: &str,
        cfg: Option<RequestConfig>,
    ) -> Result<()> {
        let sdk = self.sdk().await?;
        let rid = OwnedRoomId::try_from(room_id)
            .map_err(|e| anyhow!("invalid Matrix room_id {room_id}: {e}"))?;
        let uid = OwnedUserId::try_from(user_id)
            .map_err(|e| anyhow!("invalid Matrix user_id {user_id}: {e}"))?;
        let req = invite_user::v3::Request::new(rid, invite_user::v3::InviteUserId::new(uid).into());
        let res = match cfg {
            Some(c) => sdk.send(req).with_request_config(c).await,
            None => sdk.send(req).await,
        };
        match res.map_err(sdk_http_error) {
            Ok(_) => Ok(()),
            Err(err)
                if err.downcast_ref::<MatrixApiError>().is_some_and(|me| {
                    me.errcode == "M_FORBIDDEN"
                        && me.error.to_ascii_lowercase().contains("already in the room")
                }) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn invite_user_once(&self, room_id: &str, user_id: &str) -> Result<()> {
        self.send_invite_req(
            room_id,
            user_id,
            Some(RequestConfig::new().disable_retry().timeout(Duration::from_secs(20))),
        )
        .await
    }

    pub async fn invite_user(&self, room_id: &str, user_id: &str) -> Result<()> {
        self.send_invite_req(room_id, user_id, None).await
    }

    fn make_invite_callback(&self, nonblocking: bool) -> InviteCallback<'static> {
        let client = self.clone();
        Box::new(move |room_id, user_id| {
            Box::pin(async move {
                if nonblocking {
                    client.invite_user_once(&room_id, &user_id).await
                } else {
                    client.invite_user(&room_id, &user_id).await
                }
            })
        })
    }

    async fn via_server_name(&self) -> Option<String> {
        if let Some(me) = self.0.self_user_id.lock().await.as_deref() {
            if let Some((_, domain)) = me.rsplit_once(':').filter(|(_, d)| !d.is_empty()) {
                return Some(domain.to_string());
            }
        }
        let host = self
            .0
            .base_url
            .strip_prefix("https://")
            .and_then(|s| s.split('/').next())
            .unwrap_or("");
        (!host.is_empty()
            && !host.starts_with("127.0.0.1")
            && !host.starts_with("localhost")
            && !host.starts_with("[::1]"))
        .then(|| host.to_string())
    }

    async fn send_raw_event_with_sdk(
        sdk: &SdkClient,
        room_id: &str,
        event_type: &str,
        content: &Value,
    ) -> Result<String> {
        let rid = OwnedRoomId::try_from(room_id)
            .map_err(|e| anyhow!("invalid Matrix room_id {room_id}: {e}"))?;
        let req = send_message_event::v3::Request::new_raw(
            rid,
            OwnedTransactionId::from(Uuid::new_v4().to_string()),
            MessageLikeEventType::from(event_type),
            Raw::new(content)?.cast_unchecked(),
        );
        Ok(sdk.send(req).await.map_err(sdk_http_error)?.event_id.to_string())
    }

    async fn redact_event_with_sdk(sdk: &SdkClient, room_id: &str, event_id: &str) -> Result<()> {
        let rid = OwnedRoomId::try_from(room_id)
            .map_err(|e| anyhow!("invalid Matrix room_id {room_id}: {e}"))?;
        let eid = OwnedEventId::try_from(event_id)
            .map_err(|e| anyhow!("invalid Matrix event_id {event_id}: {e}"))?;
        let txn_id = OwnedTransactionId::from(Uuid::new_v4().to_string());
        sdk.send(redact_event::v3::Request::new(rid, eid, txn_id))
            .await
            .map_err(sdk_http_error)?;
        Ok(())
    }

    async fn upload_media_to_mxc(&self, media: &GenericMedia) -> Result<(String, String, u64)> {
        let sdk = self.sdk().await?;
        let filename = media.resolved_filename();
        let preferred_mime = media.resolved_mime_type();
        self.upload_url_to_mxc_with_sdk(
            &sdk,
            &self.0.base_url,
            &media.url,
            Some(&preferred_mime),
            Some(&filename),
        )
        .await
    }

    async fn upload_url_to_mxc_with_sdk(
        &self,
        sdk: &SdkClient,
        cache_scope: &str,
        url: &str,
        preferred_mime: Option<&str>,
        filename: Option<&str>,
    ) -> Result<(String, String, u64)> {
        let clean_name = filename.and_then(crate::clients::sanitize_filename);
        let preferred_clean = preferred_mime
            .map(|s| s.split(';').next().unwrap_or(s).trim())
            .filter(|s| !s.is_empty() && *s != "application/octet-stream");
        let cache_key = format!(
            "{cache_scope}|{url}|{}|{}",
            preferred_clean.unwrap_or(""),
            clean_name.as_deref().unwrap_or("")
        );
        if let Some(existing) = self.0.cached_media.lock().await.get(&cache_key).cloned() {
            let mime = preferred_clean
                .or_else(|| {
                    clean_name
                        .as_deref()
                        .and_then(crate::clients::mime_from_filename)
                })
                .unwrap_or("application/octet-stream")
                .to_string();
            return Ok((existing, mime, 0));
        }

        let resp = self.0.http.get(url).send().await?;
        let resp_ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty() && s != "application/octet-stream");
        let bytes = resp.bytes().await?;
        let byte_len = bytes.len() as u64;
        let content_type = resp_ct
            .or_else(|| preferred_clean.map(ToOwned::to_owned))
            .or_else(|| crate::utils::ffmpeg::sniff_media_mime(&bytes).map(ToOwned::to_owned))
            .or_else(|| {
                clean_name
                    .as_deref()
                    .and_then(crate::clients::mime_from_filename)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let mut req = media::create_content::v3::Request::new(bytes.to_vec());
        req.content_type = Some(content_type.clone());
        req.filename = clean_name;
        let mxc = sdk
            .send(req)
            .await
            .map_err(sdk_http_error)?
            .content_uri
            .to_string();
        self.0
            .cached_media
            .lock()
            .await
            .insert(cache_key, mxc.clone());
        Ok((mxc, content_type, byte_len))
    }

    pub async fn download_media(
        &self,
        server_domain: &str,
        media_id: &str,
    ) -> Result<(String, bytes::Bytes)> {
        let sdk = self.sdk().await?;
        let server = OwnedServerName::try_from(server_domain)
            .map_err(|e| anyhow!("invalid Matrix media server {server_domain}: {e}"))?;
        let resp = sdk
            .send(authenticated_media::get_content::v1::Request::new(
                media_id.to_string(),
                server,
            ))
            .await
            .map_err(sdk_http_error)?;
        Ok((
            resp.content_type
                .unwrap_or_else(|| "application/octet-stream".to_string()),
            bytes::Bytes::from(resp.file),
        ))
    }

    async fn get_user_profile(&self, user_id: &str) -> (Option<String>, Option<String>) {
        let (Ok(sdk), Ok(uid)) = (self.sdk().await, OwnedUserId::try_from(user_id)) else {
            return (None, None);
        };
        match sdk.send(get_profile::v3::Request::new(uid)).await {
            Ok(resp) => (
                resp.get("displayname")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
                resp.get("avatar_url")
                    .and_then(|v| v.as_str())
                    .map(|u| self.mxc_to_url(u)),
            ),
            Err(_) => (None, None),
        }
    }

    async fn load_sync_token(&self) -> Option<String> {
        let text = tokio::fs::read_to_string(&self.0.storage_path).await.ok()?;
        serde_json::from_str::<Value>(&text)
            .ok()?
            .get("syncToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    async fn save_sync_token(&self, token: &str) {
        let mut val: Value = tokio::fs::read_to_string(&self.0.storage_path)
            .await
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        val["syncToken"] = json!(token);
        if let Ok(s) = serde_json::to_string(&val) {
            let _ = tokio::fs::write(&self.0.storage_path, s).await;
        }
    }

    pub async fn transform_event(&self, room_id: &str, ev: &Value) -> Option<GenericMessage> {
        let content = ev.get("content")?;
        if content.get("mx.rkm.tietie-bot.message").is_some() {
            return None;
        }
        let sender = ev.get("sender")?.as_str()?;
        if self.is_self_or_local_puppet(sender).await {
            return None;
        }
        self.build_message(room_id, ev, true).await
    }

    async fn build_message(
        &self,
        room_id: &str,
        ev: &Value,
        resolve_reply: bool,
    ) -> Option<GenericMessage> {
        let content = ev.get("content")?;
        let sender = ev.get("sender")?.as_str()?;
        let edited = content.get("m.new_content");
        let target_content = edited.unwrap_or(content);
        let is_sticker = ev.get("type").and_then(|v| v.as_str()) == Some("m.sticker")
            || target_content.get("msgtype").and_then(|v| v.as_str()) == Some("m.sticker");
        let raw_text = extract_matrix_body(target_content);
        let (display_name, avatar_url) = self.get_user_profile(sender).await;
        let handle = mxid_localpart(sender);

        let declared_mime = target_content
            .pointer("/info/mimetype")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mxc_url = target_content.get("url").and_then(|v| v.as_str());
        let width = target_content
            .pointer("/info/w")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let height = target_content
            .pointer("/info/h")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let declared_size = target_content
            .pointer("/info/size")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        let (text, media_bridging_prefix, media) = if is_sticker {
            if let Some(mxc) = mxc_url {
                let (raw_data, downloaded_mime) = self.prefetch_sticker_media(mxc).await;
                let mime_type = raw_data
                    .as_deref()
                    .and_then(crate::utils::ffmpeg::sniff_media_mime)
                    .map(ToOwned::to_owned)
                    .or(declared_mime.filter(|m| m != "application/octet-stream"))
                    .or(downloaded_mime)
                    .or_else(|| mime_guess::from_path(raw_text.trim()).first_raw().map(ToOwned::to_owned))
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let size = if declared_size > 0 {
                    declared_size
                } else {
                    raw_data.as_ref().map_or(0, |b| b.len() as u64)
                };
                let emoji = extract_sticker_emoji(&raw_text).unwrap_or("🖼️");
                (
                    String::new(),
                    Some(format!("[{emoji} 贴纸] ")),
                    Some(GenericMedia {
                        media_type: MediaType::Sticker,
                        url: self.mxc_to_url(mxc),
                        thumbnail: None,
                        mime_type,
                        filename: target_content
                            .get("filename")
                            .and_then(|v| v.as_str())
                            .and_then(crate::clients::sanitize_filename),
                        size,
                        width,
                        height,
                        telegram_file_id: None,
                        is_animation: None,
                        raw_data,
                    }),
                )
            } else {
                (raw_text, None, None)
            }
        } else {
            let media = match (declared_mime, mxc_url) {
                (Some(mt), Some(mxc)) => Some(GenericMedia {
                    media_type: if mt.starts_with("image/") {
                        MediaType::Photo
                    } else if mt.starts_with("video/") {
                        MediaType::Video
                    } else {
                        MediaType::File
                    },
                    url: self.mxc_to_url(mxc),
                    thumbnail: None,
                    mime_type: mt,
                    filename: target_content
                        .get("filename")
                        .and_then(|v| v.as_str())
                        .or_else(|| target_content.get("body").and_then(|v| v.as_str()))
                        .and_then(crate::clients::sanitize_filename),
                    size: declared_size,
                    width,
                    height,
                    telegram_file_id: None,
                    is_animation: None,
                    raw_data: None,
                }),
                _ => None,
            };
            (raw_text, None, media)
        };

        let event_id = if edited.is_some() {
            content.pointer("/m.relates_to/event_id")
        } else {
            ev.get("event_id")
        }
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

        let replied_id = content
            .pointer("/m.relates_to/m.in_reply_to/event_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let message_replied = match replied_id.as_deref() {
            Some(id) if resolve_reply => self.fetch_event(room_id, id).await,
            _ => None,
        };
        let user_id_replied = message_replied
            .as_ref()
            .map(|m| m.user_id.clone())
            .filter(|id| !id.is_empty());
        let user_name_replied = message_replied
            .as_ref()
            .and_then(|m| m.user_display_name.clone());

        Some(GenericMessage {
            client_name: "matrix".to_string(),
            text,
            media_bridging_prefix,
            user_id: sender.to_string(),
            user_handle: Some(handle.clone()),
            user_display_name: Some(display_name.unwrap_or(handle)),
            user_link: Some(format!("https://matrix.to/#/{sender}")),
            user_avatar_url: avatar_url,
            chat_id: room_id.to_string(),
            message_id: event_id,
            media,
            message_id_replied: replied_id,
            message_replied,
            user_id_replied,
            user_name_replied,
            unix_date: ev
                .get("origin_server_ts")
                .and_then(|v| v.as_i64())
                .map(|ms| ms / 1000),
            platform_message: Some(ev.clone()),
            ..Default::default()
        })
    }

    async fn prefetch_sticker_media(&self, mxc: &str) -> (Option<Vec<u8>>, Option<String>) {
        let Some((srv, media_id)) = mxc.strip_prefix("mxc://").and_then(|s| s.split_once('/')) else {
            return (None, None);
        };
        if srv.is_empty() || media_id.is_empty() {
            return (None, None);
        }
        match self.download_media(srv, media_id).await {
            Ok((ct, bytes)) => {
                let raw = (bytes.len() <= 10 * 1024 * 1024).then(|| bytes.to_vec());
                let mime = ct
                    .split(';')
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "application/octet-stream")
                    .map(ToOwned::to_owned);
                (raw, mime)
            }
            Err(err) => {
                tracing::debug!("[MatrixUserBotClient] Failed to prefetch sticker media {mxc}: {err:#}");
                (None, None)
            }
        }
    }

    fn fetch_event<'a>(
        &'a self,
        room_id: &'a str,
        event_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Box<GenericMessage>>> + Send + 'a>>
    {
        Box::pin(async move {
            let sdk = self.sdk().await.ok()?;
            let rid = OwnedRoomId::try_from(room_id).ok()?;
            let eid = OwnedEventId::try_from(event_id).ok()?;
            let resp = sdk.send(get_room_event::v3::Request::new(rid, eid)).await.ok()?;
            let ev: Value = serde_json::from_str(resp.event.json().get()).ok()?;
            self.build_message(room_id, &ev, false).await.map(Box::new)
        })
    }

    async fn handle_sync_timeline_event(
        &self,
        room_id: &str,
        ev: &Value,
        tx: &mpsc::UnboundedSender<ClientEvent>,
    ) {
        match ev.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "m.room.message" | "m.sticker" => {
                if let Some(gm) = self.transform_event(room_id, ev).await {
                    let is_edit = ev.pointer("/content/m.new_content").is_some();
                    let _ = tx.send(if is_edit {
                        ClientEvent::EditMessage(gm)
                    } else {
                        ClientEvent::Message(gm)
                    });
                }
            }
            "m.reaction" => {
                let sender = ev.get("sender").and_then(|v| v.as_str()).unwrap_or("");
                if ev.pointer("/content/mx.rkm.tietie-bot.message").is_some()
                    || self.is_self_or_local_puppet(sender).await
                {
                    return;
                }
                let (Some(target_ev), Some(emoji)) = (
                    ev.pointer("/content/m.relates_to/event_id").and_then(|v| v.as_str()),
                    ev.pointer("/content/m.relates_to/key").and_then(|v| v.as_str()),
                ) else {
                    return;
                };
                let (disp, _) = self.get_user_profile(sender).await;
                let react = GenericMessageReaction {
                    client_name: "matrix".to_string(),
                    chat_id: room_id.to_string(),
                    message_id: target_ev.to_string(),
                    user_id: Some(sender.to_string()),
                    user_display_name: Some(disp.unwrap_or_else(|| sender.to_string())),
                    reaction: emoji.to_string(),
                    ..Default::default()
                };
                if let Some(ev_id) = ev.get("event_id").and_then(|v| v.as_str()) {
                    self.0
                        .recent_received_reactions
                        .lock()
                        .await
                        .insert(ev_id.to_string(), react.clone());
                }
                let _ = tx.send(ClientEvent::Reaction(react));
            }
            "m.room.member" => {
                let target_uid = ev.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
                if target_uid.is_empty() || self.is_self_or_local_puppet(target_uid).await {
                    return;
                }
                let new_mem = ev.pointer("/content/membership").and_then(|v| v.as_str()).unwrap_or("");
                let prev_mem = ev
                    .pointer("/unsigned/prev_content/membership")
                    .and_then(|v| v.as_str());
                let action = match (prev_mem, new_mem) {
                    (Some("join"), "join") => None,
                    (_, "join") => Some(ChatMembershipAction::Join),
                    (Some("join") | None, "leave" | "ban") => Some(ChatMembershipAction::Leave),
                    _ => None,
                };
                if let Some(action) = action {
                    let handle = mxid_localpart(target_uid);
                    let display = ev
                        .pointer("/content/displayname")
                        .or_else(|| ev.pointer("/unsigned/prev_content/displayname"))
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| handle.clone());
                    let avatar = ev
                        .pointer("/content/avatar_url")
                        .or_else(|| ev.pointer("/unsigned/prev_content/avatar_url"))
                        .and_then(|v| v.as_str())
                        .map(|u| self.mxc_to_url(u));
                    let _ = tx.send(ClientEvent::MemberChanged(GenericChatMemberEvent {
                        member: GenericChatMember {
                            client_name: "matrix".to_string(),
                            chat_id: room_id.to_string(),
                            user_id: target_uid.to_string(),
                            user_handle: Some(handle),
                            user_display_name: Some(display),
                            user_avatar_url: avatar,
                        },
                        action,
                    }));
                }
            }
            "m.room.redaction" => {
                if let Some(redacts) = ev
                    .get("redacts")
                    .or_else(|| ev.pointer("/content/redacts"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(mut react) =
                        self.0.recent_received_reactions.lock().await.remove(redacts)
                    {
                        react.is_retracted = Some(true);
                        let _ = tx.send(ClientEvent::Reaction(react));
                    }
                }
            }
            _ => {}
        }
    }

    async fn try_send_as_puppet(
        &self,
        message: &MessageToSend,
        target: PuppetTarget,
    ) -> Option<GenericMessage> {
        let (text_no_media, entities_no_media) = format_outgoing_text(
            &message.text,
            message.entities.as_deref(),
            message.bridging_prefix.as_deref(),
            message.media_bridging_prefix.as_deref(),
            None,
            false,
        );
        let has_extra_text = !text_no_media.trim().is_empty();
        let mut first_media_id: Option<String> = None;
        let mut resolved_mxid: Option<String> = None;

        for (idx, media) in message.all_media().into_iter().enumerate() {
            let filename = media.resolved_filename();
            let preferred_mime = media.resolved_mime_type();
            let mxc_res = match &target {
                PuppetTarget::Custom { puppet, .. } => match self
                    .upload_url_to_mxc_with_sdk(
                        &puppet.sdk,
                        &puppet.base_url,
                        &media.url,
                        Some(&preferred_mime),
                        Some(&filename),
                    )
                    .await
                {
                    Ok(res) => Ok(res),
                    Err(_) => self.upload_media_to_mxc(media).await,
                },
                PuppetTarget::Federation { fed, .. } => fed
                    .register_proxied_media_with_filename(
                        &media.url,
                        &preferred_mime,
                        Some(&filename),
                    )
                    .await
                    .map(|mxc| (mxc, preferred_mime.clone(), 0u64)),
            };
            let Ok((mxc_uri, resolved_mime, uploaded_size)) = mxc_res else {
                continue;
            };
            let media_reply = (idx == 0 && !has_extra_text)
                .then_some(message.message_id_replied.as_deref())
                .flatten();
            let (ev_type, content) = build_matrix_media_event_content(
                media,
                &mxc_uri,
                Some(&resolved_mime),
                (uploaded_size > 0).then_some(uploaded_size),
                media_reply,
            );
            match self
                .dispatch_puppet_event(&target, &message.chat_id, ev_type, content)
                .await
            {
                Ok((ev_id, mxid)) => {
                    first_media_id.get_or_insert(ev_id);
                    resolved_mxid = Some(mxid);
                }
                Err(err) => {
                    self.handle_puppet_error(&target, &message.chat_id, "media send", &err)
                        .await;
                    return None;
                }
            }
        }

        if let Some(media_ev_id) = first_media_id.as_ref().filter(|_| !has_extra_text) {
            let (uid, display) = puppet_identity(&target, resolved_mxid.as_deref());
            return Some(build_sent_generic_message(
                &message.chat_id,
                media_ev_id.clone(),
                Some(media_ev_id.clone()),
                String::new(),
                uid,
                display,
            ));
        }

        let (puppet_text, puppet_entities) = if first_media_id.is_some() {
            (text_no_media, entities_no_media)
        } else {
            format_outgoing_text(
                &message.text,
                message.entities.as_deref(),
                message.bridging_prefix.as_deref(),
                message.media_bridging_prefix.as_deref(),
                None,
                true,
            )
        };
        let (ev_type, content) = build_matrix_text_event_content(
            &puppet_text,
            puppet_entities.as_deref(),
            message.message_id_replied.as_deref(),
        );
        match self
            .dispatch_puppet_event(&target, &message.chat_id, ev_type, content)
            .await
        {
            Ok((event_id, mxid)) => {
                let (uid, display) = puppet_identity(&target, Some(&mxid));
                Some(build_sent_generic_message(
                    &message.chat_id,
                    event_id,
                    first_media_id,
                    puppet_text,
                    uid,
                    display,
                ))
            }
            Err(err) => {
                self.handle_puppet_error(&target, &message.chat_id, "send", &err)
                    .await;
                None
            }
        }
    }

    async fn try_edit_as_puppet(&self, message: &MessageToEdit, target: PuppetTarget) -> bool {
        let (puppet_text, puppet_entities) = format_outgoing_text(
            &message.text,
            message.entities.as_deref(),
            message.bridging_prefix.as_deref(),
            message.media_bridging_prefix.as_deref(),
            None,
            message.media.is_none(),
        );

        if message.media_message_id.as_deref() == Some(message.message_id.as_str()) {
            if puppet_text.trim().is_empty() {
                return true;
            }
            let (ev_type, content) = build_matrix_text_event_content(
                &puppet_text,
                puppet_entities.as_deref(),
                Some(&message.message_id),
            );
            return self
                .dispatch_puppet_event(&target, &message.chat_id, ev_type, content)
                .await
                .map_err(|err| {
                    tracing::warn!(
                        "[MatrixUserBotClient] Puppet caption reply failed in {}, falling back: {err:#}",
                        message.chat_id
                    );
                })
                .is_ok();
        }

        let res = match &target {
            PuppetTarget::Custom { puppet, .. } => {
                let (ev_type, content) = build_matrix_edit_event_content(
                    &message.message_id,
                    &puppet_text,
                    puppet_entities.as_deref(),
                );
                Self::send_raw_event_with_sdk(&puppet.sdk, &message.chat_id, ev_type, &content)
                    .await
                    .map(|_| ())
            }
            PuppetTarget::Federation { fed, input, via } => {
                let (_, new_content) =
                    build_matrix_text_event_content(&puppet_text, puppet_entities.as_deref(), None);
                fed.edit_puppet_message(
                    &message.chat_id,
                    input,
                    &message.message_id,
                    new_content,
                    via.as_deref(),
                    Some(self.make_invite_callback(false)),
                )
                .await
                .map(|_| ())
            }
        };
        res.map_err(|err| {
            tracing::warn!(
                "[MatrixUserBotClient] Puppet edit failed in {}, falling back: {err:#}",
                message.chat_id
            );
        })
        .is_ok()
    }

    async fn dispatch_puppet_event(
        &self,
        target: &PuppetTarget,
        room_id: &str,
        ev_type: &str,
        content: Value,
    ) -> Result<(String, String)> {
        match target {
            PuppetTarget::Custom { puppet, .. } => {
                let ev_id =
                    Self::send_raw_event_with_sdk(&puppet.sdk, room_id, ev_type, &content).await?;
                if !ev_id.is_empty() {
                    bounded_insert(
                        &self.0.custom_puppet_message_creds,
                        (room_id.to_string(), ev_id.clone()),
                        puppet.clone(),
                    )
                    .await;
                }
                Ok((ev_id, puppet.user_id.clone()))
            }
            PuppetTarget::Federation { fed, input, via } => {
                fed.send_puppet_event(
                    room_id,
                    input,
                    ev_type,
                    content,
                    via.as_deref(),
                    Some(self.make_invite_callback(false)),
                )
                .await
            }
        }
    }

    async fn handle_puppet_error(
        &self,
        target: &PuppetTarget,
        room_id: &str,
        op: &str,
        err: &anyhow::Error,
    ) {
        match target {
            PuppetTarget::Custom {
                puppet,
                source_client,
                source_user_id,
            } => {
                if is_matrix_invalid_token_error(err) {
                    self.mark_custom_puppet_token_invalid(
                        source_client,
                        source_user_id,
                        &puppet.raw_token,
                    )
                    .await;
                }
                self.0.custom_puppet_cache.lock().await.remove(&(
                    source_client.clone(),
                    source_user_id.clone(),
                    room_id.to_string(),
                ));
                tracing::warn!(
                    "[MatrixUserBotClient] Custom puppet {op} failed in {room_id}, falling back: {err:#}"
                );
            }
            PuppetTarget::Federation { .. } => {
                tracing::warn!(
                    "[MatrixUserBotClient] Puppet {op} failed in {room_id}, falling back to bot user: {err:#}"
                );
            }
        }
    }

    async fn try_apply_puppet_reaction(&self, reaction: &GenericMessageReaction) -> bool {
        let Some(uid) = reaction.user_id.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        let pkey = format!("{}|{}|{}", reaction.message_id, reaction.reaction, uid);
        let retracted = reaction.is_retracted.unwrap_or(false);

        // 1. User-configured Matrix self-puppet
        if retracted {
            if let Some((puppet, ev_id)) = self
                .0
                .custom_puppet_sent_reactions
                .lock()
                .await
                .remove(&pkey)
            {
                if Self::redact_event_with_sdk(&puppet.sdk, &reaction.chat_id, &ev_id)
                    .await
                    .map_err(|err| {
                        tracing::warn!(
                            "[MatrixUserBotClient] Custom puppet reaction redact failed: {err:#}"
                        );
                    })
                    .is_ok()
                {
                    return true;
                }
            }
        } else if reaction.client_name != "matrix" {
            if let Some(puppet) = self
                .get_custom_puppet_for_user(&reaction.client_name, uid, &reaction.chat_id)
                .await
            {
                let (ev_type, content) =
                    build_matrix_reaction_event_content(&reaction.message_id, &reaction.reaction);
                match Self::send_raw_event_with_sdk(&puppet.sdk, &reaction.chat_id, ev_type, &content)
                    .await
                {
                    Ok(ev_id) => {
                        self.0
                            .custom_puppet_sent_reactions
                            .lock()
                            .await
                            .insert(pkey, (puppet, ev_id));
                        return true;
                    }
                    Err(err) if is_duplicate_annotation(&err) => return true,
                    Err(err) => {
                        if is_matrix_invalid_token_error(&err) {
                            self.mark_custom_puppet_token_invalid(
                                &reaction.client_name,
                                uid,
                                &puppet.raw_token,
                            )
                            .await;
                        }
                        tracing::warn!(
                            "[MatrixUserBotClient] Custom puppet reaction failed in {}, falling back: {err:#}",
                            reaction.chat_id
                        );
                    }
                }
            }
        }

        // 2. Federated Matrix puppet
        let Some(fed) = self.get_federation().await else {
            return false;
        };
        if retracted {
            if let Some((mxid, ev_id)) = self.0.puppet_sent_reactions.lock().await.remove(&pkey) {
                return fed
                    .redact_puppet_event(&reaction.chat_id, &mxid, &ev_id, None)
                    .await
                    .map_err(|err| {
                        tracing::warn!("[MatrixUserBotClient] Puppet reaction redact failed: {err:#}");
                    })
                    .is_ok();
            }
            return false;
        }
        let input = build_puppet_profile(
            &reaction.client_name,
            uid,
            reaction.user_display_name.as_deref(),
            None,
            None,
        );
        let via = self.via_server_name().await;
        match fed
            .send_puppet_reaction(
                &reaction.chat_id,
                &input,
                &reaction.message_id,
                &reaction.reaction,
                via.as_deref(),
                Some(self.make_invite_callback(false)),
            )
            .await
        {
            Ok(ev_id) => {
                let mxid = fed.build_puppet_mxid(&reaction.client_name, uid);
                self.0
                    .puppet_sent_reactions
                    .lock()
                    .await
                    .insert(pkey, (mxid, ev_id));
                true
            }
            Err(err) => {
                tracing::warn!(
                    "[MatrixUserBotClient] Puppet reaction failed in {}, falling back to bot user: {err:#}",
                    reaction.chat_id
                );
                false
            }
        }
    }

    async fn read_room_state_str(
        &self,
        sdk: &SdkClient,
        room_id: &OwnedRoomId,
        event_type: StateEventType,
        field: &str,
    ) -> Option<String> {
        let resp = sdk
            .send(get_state_event_for_key::v3::Request::new(
                room_id.clone(),
                event_type,
                String::new(),
            ))
            .await
            .ok()?;
        serde_json::from_str::<Value>(resp.event_or_content.get())
            .ok()?
            .get(field)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }
}

async fn bounded_insert<K: Eq + std::hash::Hash, V>(map: &Mutex<HashMap<K, V>>, key: K, val: V) {
    let mut guard = map.lock().await;
    if guard.len() > 2000 {
        guard.clear();
    }
    guard.insert(key, val);
}

fn mxid_localpart(mxid: &str) -> String {
    mxid.trim_start_matches('@')
        .split(':')
        .next()
        .unwrap_or(mxid)
        .to_string()
}

fn build_puppet_profile(
    source_client: &str,
    source_user_id: &str,
    display_name: Option<&str>,
    handle: Option<&str>,
    avatar_url: Option<&str>,
) -> PuppetProfileInput {
    let displayname = display_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| handle.filter(|s| !s.trim().is_empty()))
        .unwrap_or(source_user_id)
        .to_string();
    PuppetProfileInput {
        source_client: source_client.to_string(),
        source_user_id: source_user_id.to_string(),
        displayname,
        avatar_url: avatar_url.map(ToOwned::to_owned),
    }
}

fn puppet_identity(target: &PuppetTarget, resolved_mxid: Option<&str>) -> (String, String) {
    match target {
        PuppetTarget::Custom { puppet, .. } => (puppet.user_id.clone(), puppet.user_id.clone()),
        PuppetTarget::Federation { fed, input, .. } => (
            resolved_mxid
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| fed.build_puppet_mxid(&input.source_client, &input.source_user_id)),
            fed.format_puppet_displayname(&input.source_client, &input.displayname),
        ),
    }
}

fn build_sent_generic_message(
    chat_id: &str,
    message_id: String,
    media_message_id: Option<String>,
    text: String,
    user_id: String,
    display_name: String,
) -> GenericMessage {
    GenericMessage {
        client_name: "matrix".to_string(),
        chat_id: chat_id.to_string(),
        message_id,
        media_message_id,
        text,
        user_id: user_id.clone(),
        user_handle: Some(user_id),
        user_display_name: Some(display_name),
        ..Default::default()
    }
}

fn is_puppetable(is_service: bool, bridged: Option<&GenericMessage>) -> bool {
    !is_service
        && bridged.is_some_and(|b| !b.is_service_message.unwrap_or(false) && !b.user_id.trim().is_empty())
}

fn sender_prefix_of(bridged: Option<&GenericMessage>) -> Option<String> {
    bridged
        .and_then(|b| b.user_display_name.as_deref())
        .filter(|s| !s.is_empty())
        .map(|name| format!("{name}: "))
}

#[async_trait]
impl GenericClient for MatrixUserBotClient {
    fn name(&self) -> &'static str {
        "matrix"
    }

    async fn start(&self, tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        if self.0.access_token.trim().is_empty() {
            return Ok(());
        }
        let probe_sdk = build_sdk_client(&self.0.base_url, &self.0.access_token, None).await?;
        let user_id = probe_sdk
            .whoami()
            .await
            .map_err(sdk_http_error)?
            .user_id
            .to_string();
        *self.0.self_user_id.lock().await = Some(user_id.clone());
        let sdk = build_sdk_client(&self.0.base_url, &self.0.access_token, Some(&user_id))
            .await
            .unwrap_or(probe_sdk);
        *self.0.sdk.lock().await = Some(sdk.clone());
        tracing::info!("[MatrixUserBotClient] Connected as {user_id}");

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.0.stop_tx.lock().await = Some(stop_tx);

        let poller = self.clone();
        tokio::spawn(async move {
            let mut since = poller.load_sync_token().await;
            let mut initial = since.is_none();
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let settings = SyncSettings::new()
                    .token(SyncToken::from_optional_token(since.clone()))
                    .timeout(if since.is_some() {
                        Duration::from_secs(30)
                    } else {
                        Duration::ZERO
                    });
                let sync_res = tokio::select! {
                    _ = stop_rx.changed() => break,
                    r = sdk.sync_once(settings) => r,
                };
                match sync_res {
                    Ok(resp) => {
                        if !resp.next_batch.is_empty() {
                            since = Some(resp.next_batch.clone());
                            poller.save_sync_token(&resp.next_batch).await;
                        }
                        for room_id in resp.rooms.invited.keys() {
                            let _ = sdk
                                .send(join_room_by_id_or_alias::v3::Request::new(
                                    room_id.clone().into(),
                                ))
                                .await;
                        }
                        if initial {
                            initial = false;
                            continue;
                        }
                        for (room_id, room_update) in resp.rooms.joined {
                            for ev in room_update.timeline.events {
                                if let Ok(ev_val) =
                                    serde_json::from_str::<Value>(ev.raw().json().get())
                                {
                                    poller
                                        .handle_sync_timeline_event(room_id.as_str(), &ev_val, &tx)
                                        .await;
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
        if let Some(tx) = self.0.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        Ok(())
    }

    async fn send_message(&self, message: MessageToSend) -> Result<GenericMessage> {
        if is_puppetable(message.is_service_message, message.bridged_message.as_deref()) {
            let bridged = message.bridged_message.as_ref().expect("checked");
            if let Some(puppet) = self
                .get_custom_puppet_for_user(
                    &bridged.client_name,
                    &bridged.user_id,
                    &message.chat_id,
                )
                .await
            {
                if let Some(sent) = self
                    .try_send_as_puppet(
                        &message,
                        PuppetTarget::Custom {
                            puppet,
                            source_client: bridged.client_name.clone(),
                            source_user_id: bridged.user_id.clone(),
                        },
                    )
                    .await
                {
                    return Ok(sent);
                }
            }
            if let Some(fed) = self.get_federation().await {
                let target = PuppetTarget::Federation {
                    fed,
                    input: build_puppet_profile(
                        &bridged.client_name,
                        &bridged.user_id,
                        bridged.user_display_name.as_deref(),
                        bridged.user_handle.as_deref(),
                        bridged.user_avatar_url.as_deref(),
                    ),
                    via: self.via_server_name().await,
                };
                if let Some(sent) = self.try_send_as_puppet(&message, target).await {
                    return Ok(sent);
                }
            }
        }

        let sender_prefix = sender_prefix_of(message.bridged_message.as_deref());
        let (text, entities) = format_outgoing_text(
            &message.text,
            message.entities.as_deref(),
            message.bridging_prefix.as_deref(),
            message.media_bridging_prefix.as_deref(),
            sender_prefix.as_deref(),
            true,
        );

        let sdk = self.sdk().await?;
        let mut media_message_id = None;
        for media in message.all_media() {
            if let Ok((mxc_uri, uploaded_mime, uploaded_size)) = self.upload_media_to_mxc(media).await
            {
                let (ev_type, content) = build_matrix_media_event_content(
                    media,
                    &mxc_uri,
                    Some(&uploaded_mime),
                    (uploaded_size > 0).then_some(uploaded_size),
                    None,
                );
                let ev_id =
                    Self::send_raw_event_with_sdk(&sdk, &message.chat_id, ev_type, &content)
                        .await?;
                media_message_id.get_or_insert(ev_id);
            }
        }

        let (text_ev_type, text_content) = build_matrix_text_event_content(
            &text,
            entities.as_deref(),
            message.message_id_replied.as_deref(),
        );
        let message_id =
            Self::send_raw_event_with_sdk(&sdk, &message.chat_id, text_ev_type, &text_content)
                .await?;
        let self_id = self.0.self_user_id.lock().await.clone().unwrap_or_default();
        Ok(build_sent_generic_message(
            &message.chat_id,
            message_id,
            media_message_id,
            text,
            self_id.clone(),
            self_id,
        ))
    }

    async fn edit_message(&self, message: MessageToEdit) -> Result<()> {
        if is_puppetable(message.is_service_message, message.bridged_message.as_deref()) {
            let bridged = message.bridged_message.as_ref().expect("checked");
            if let Some(puppet) = self
                .0
                .custom_puppet_message_creds
                .lock()
                .await
                .get(&(message.chat_id.clone(), message.message_id.clone()))
                .cloned()
            {
                let target = PuppetTarget::Custom {
                    puppet,
                    source_client: bridged.client_name.clone(),
                    source_user_id: bridged.user_id.clone(),
                };
                if self.try_edit_as_puppet(&message, target).await {
                    return Ok(());
                }
            }
            if let Some(fed) = self.get_federation().await {
                let target = PuppetTarget::Federation {
                    fed,
                    input: build_puppet_profile(
                        &bridged.client_name,
                        &bridged.user_id,
                        bridged.user_display_name.as_deref(),
                        bridged.user_handle.as_deref(),
                        bridged.user_avatar_url.as_deref(),
                    ),
                    via: self.via_server_name().await,
                };
                if self.try_edit_as_puppet(&message, target).await {
                    return Ok(());
                }
            }
        }

        let sender_prefix = sender_prefix_of(message.bridged_message.as_deref());
        let (text, entities) = format_outgoing_text(
            &message.text,
            message.entities.as_deref(),
            message.bridging_prefix.as_deref(),
            message.media_bridging_prefix.as_deref(),
            sender_prefix.as_deref(),
            true,
        );
        let sdk = self.sdk().await?;
        let (ev_type, content) =
            build_matrix_edit_event_content(&message.message_id, &text, entities.as_deref());
        Self::send_raw_event_with_sdk(&sdk, &message.chat_id, ev_type, &content).await?;
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        if self.try_apply_puppet_reaction(&reaction).await {
            return Ok(());
        }

        let sdk = self.sdk().await?;
        let key = format!("{}|{}", reaction.message_id, reaction.reaction);
        let user = reaction.user_id.unwrap_or_default();

        if reaction.is_retracted.unwrap_or(false) {
            let should_redact = {
                let mut users_map = self.0.outgoing_reaction_users.lock().await;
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
            if should_redact {
                if let Some(ev_id) = self.0.recent_sent_reactions.lock().await.remove(&key) {
                    Self::redact_event_with_sdk(&sdk, &reaction.chat_id, &ev_id).await?;
                }
            }
            return Ok(());
        }

        let already_sent = {
            let mut users_map = self.0.outgoing_reaction_users.lock().await;
            let sent_map = self.0.recent_sent_reactions.lock().await;
            let set = users_map.entry(key.clone()).or_default();
            let had = !set.is_empty() || sent_map.contains_key(&key);
            set.insert(user.clone());
            had
        };
        if already_sent {
            return Ok(());
        }

        let (ev_type, content) =
            build_matrix_reaction_event_content(&reaction.message_id, &reaction.reaction);
        match Self::send_raw_event_with_sdk(&sdk, &reaction.chat_id, ev_type, &content).await {
            Ok(ev_id) => {
                self.0.recent_sent_reactions.lock().await.insert(key, ev_id);
                Ok(())
            }
            Err(err) if is_duplicate_annotation(&err) => Ok(()),
            Err(err) => {
                let mut users_map = self.0.outgoing_reaction_users.lock().await;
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
        let sdk = self.sdk().await?;
        let rid = OwnedRoomId::try_from(chat_id)
            .map_err(|e| anyhow!("invalid Matrix room_id {chat_id}: {e}"))?;
        if let Some(name) = self
            .read_room_state_str(&sdk, &rid, StateEventType::RoomName, "name")
            .await
        {
            return Ok(Some(name));
        }
        Ok(self
            .read_room_state_str(&sdk, &rid, StateEventType::RoomCanonicalAlias, "alias")
            .await)
    }

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let (Ok(sdk), Ok(rid)) = (self.sdk().await, OwnedRoomId::try_from(chat_id)) else {
            return Ok(None);
        };
        let Ok(resp) = sdk.send(joined_members::v3::Request::new(rid)).await else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for (uid, info) in resp.joined {
            if self.is_self_or_local_puppet(uid.as_str()).await {
                continue;
            }
            let handle = uid.localpart().to_string();
            let display = info
                .display_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| handle.clone());
            out.push(GenericChatMember {
                client_name: "matrix".to_string(),
                chat_id: chat_id.to_string(),
                user_id: uid.to_string(),
                user_handle: Some(handle),
                user_display_name: Some(display),
                user_avatar_url: info.avatar_url.map(|u| self.mxc_to_url(u.as_str())),
            });
        }
        Ok((!out.is_empty()).then_some(out))
    }

    async fn sync_chat_members(
        &self,
        chat_id: &str,
        _source_client: &str,
        members: &[GenericChatMember],
    ) -> Result<()> {
        for member in members {
            self.maybe_enqueue_member_sync(chat_id, member, ChatMembershipAction::Join)
                .await;
        }
        Ok(())
    }

    async fn handle_bridged_member_event(
        &self,
        chat_id: &str,
        event: &GenericChatMemberEvent,
    ) -> Result<()> {
        self.maybe_enqueue_member_sync(chat_id, &event.member, event.action)
            .await;
        Ok(())
    }

    fn is_possibly_kicked_error(&self, error: &anyhow::Error) -> bool {
        let Some(me) = error.downcast_ref::<MatrixApiError>() else {
            return false;
        };
        me.errcode == "M_NOT_FOUND"
            || (me.errcode == "M_FORBIDDEN"
                && ["not in room", "not a member", "kicked", "banned"]
                    .iter()
                    .any(|p| me.error.to_ascii_lowercase().contains(p)))
    }

    async fn verify_removed_from_chat(&self, chat_id: &str, _error: &anyhow::Error) -> bool {
        let Ok(sdk) = self.sdk().await else {
            return false;
        };
        sdk.send(joined_rooms::v3::Request::new())
            .await
            .is_ok_and(|resp| !resp.joined_rooms.iter().any(|r| r.as_str() == chat_id))
    }
}
