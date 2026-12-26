use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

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
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::{Annotation, InReplyTo, Reply};
use matrix_sdk::ruma::events::room::message::{
    AudioInfo, AudioMessageEventContent, FileInfo, FileMessageEventContent,
    ImageMessageEventContent, MessageType, Relation, ReplacementMetadata, RoomMessageEventContent,
    VideoInfo, VideoMessageEventContent,
};
use matrix_sdk::ruma::events::room::redaction::RoomRedactionEventContent;
use matrix_sdk::ruma::events::room::ImageInfo;
use matrix_sdk::ruma::events::sticker::StickerEventContent;
use matrix_sdk::ruma::events::{MessageLikeEventType, StateEventType, StaticEventContent};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedServerName, OwnedTransactionId, OwnedUserId,
};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client as SdkClient, HttpError, SessionMeta, SessionTokens};
use scraper::Html;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};
use uuid::Uuid;

pub mod federation;

use federation::{InviteCallback, MatrixFederationServer, PuppetProfileInput};

use super::{
    apply_outgoing_prefixes, render_entities, ChatMembershipAction, ClientEvent, GenericChatMember,
    GenericChatMemberEvent, GenericClient, GenericMedia, GenericMessage, GenericMessageEntity,
    GenericMessageReaction, MediaType, MessageToEdit, MessageToSend,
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
    if let Some(api_err) = err.as_client_api_error() {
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
        return MatrixApiError {
            status_code,
            errcode,
            error,
            retry_after_ms,
        }
        .into();
    }
    anyhow!("{err}")
}

fn is_matrix_invalid_token_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<MatrixApiError>()
        .is_some_and(|e| e.status_code == 401 || e.errcode == "M_UNKNOWN_TOKEN")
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
    let session = MatrixSession {
        meta: SessionMeta {
            user_id: uid,
            device_id: "TIETIEBOT".into(),
        },
        tokens: SessionTokens {
            access_token: access_token.to_string(),
            refresh_token: None,
        },
    };
    client
        .matrix_auth()
        .restore_session(session, RoomLoadSettings::default())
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
    let resp = sdk.whoami().await.map_err(sdk_http_error)?;
    Ok(resp.user_id.to_string())
}

#[derive(Debug, Clone)]
struct PuppetSyncTask {
    room_id: String,
    member: GenericChatMember,
    action: ChatMembershipAction,
    attempts: u8,
    not_before: Instant,
    seq: u64,
}

#[derive(Default)]
struct PuppetSyncQueueState {
    queue: VecDeque<PuppetSyncTask>,
    next_seq: u64,
    worker_running: bool,
    in_flight: bool,
}

impl PuppetSyncQueueState {
    fn sort_by_schedule(&mut self) {
        let mut items: Vec<PuppetSyncTask> = self.queue.drain(..).collect();
        items.sort_by_key(|t| (t.not_before, t.seq));
        self.queue = items.into();
    }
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

    async fn get_database(&self) -> Option<Database> {
        self.0.db.lock().await.clone()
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

    async fn has_custom_puppet(&self, from_client: &str, from_user_id: &str) -> bool {
        let Some(db) = self.get_database().await else {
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
        let db = self.get_database().await?;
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
        let mut cache = self.0.custom_puppet_cache.lock().await;
        if cache.len() > 2000 {
            cache.clear();
        }
        cache.insert(cache_key, puppet.clone());
        Some(puppet)
    }

    async fn mark_custom_puppet_token_invalid(
        &self,
        from_client: &str,
        from_user_id: &str,
        raw_token: &str,
    ) {
        {
            let mut invalid = self.0.invalid_custom_puppet_tokens.lock().await;
            if invalid.len() > 2000 {
                invalid.clear();
            }
            invalid.insert(
                (from_client.to_string(), from_user_id.to_string()),
                raw_token.to_string(),
            );
        }
        let mut cache = self.0.custom_puppet_cache.lock().await;
        cache.retain(|(fc, uid, _), _| !(fc == from_client && uid == from_user_id));
    }

    async fn record_custom_puppet_message(
        &self,
        room_id: &str,
        event_id: &str,
        puppet: &CustomMatrixPuppet,
    ) {
        if event_id.is_empty() {
            return;
        }
        let mut map = self.0.custom_puppet_message_creds.lock().await;
        if map.len() > 2000 {
            map.clear();
        }
        map.insert((room_id.to_string(), event_id.to_string()), puppet.clone());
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
        let fut = match cfg {
            Some(c) => sdk.send(req).with_request_config(c),
            None => sdk.send(req),
        };
        match fut.await.map_err(sdk_http_error) {
            Ok(_) => Ok(()),
            Err(err) => {
                if let Some(me) = err.downcast_ref::<MatrixApiError>() {
                    if me.errcode == "M_FORBIDDEN"
                        && me.error.to_ascii_lowercase().contains("already in the room")
                    {
                        return Ok(());
                    }
                }
                Err(err)
            }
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

    fn make_invite_callback(&self) -> InviteCallback<'static> {
        let client = self.clone();
        Box::new(move |room_id, user_id| {
            Box::pin(async move { client.invite_user(&room_id, &user_id).await })
        })
    }

    fn make_nonblocking_invite_callback(&self) -> InviteCallback<'static> {
        let client = self.clone();
        Box::new(move |room_id, user_id| {
            Box::pin(async move { client.invite_user_once(&room_id, &user_id).await })
        })
    }

    async fn enqueue_puppet_sync_task(
        &self,
        room_id: String,
        member: GenericChatMember,
        action: ChatMembershipAction,
    ) {
        let should_spawn = {
            let mut st = self.0.puppet_sync.lock().await;
            st.queue.retain(|t| {
                !(t.room_id == room_id
                    && t.member.client_name == member.client_name
                    && t.member.user_id == member.user_id)
            });
            let seq = st.next_seq;
            st.next_seq = st.next_seq.wrapping_add(1);
            st.queue.push_back(PuppetSyncTask {
                room_id,
                member,
                action,
                attempts: 0,
                not_before: Instant::now(),
                seq,
            });
            st.sort_by_schedule();
            if st.worker_running {
                false
            } else {
                st.worker_running = true;
                true
            }
        };
        if should_spawn {
            let worker = self.clone();
            tokio::spawn(async move {
                worker.run_puppet_sync_worker().await;
            });
        } else {
            self.0.puppet_sync_wake.notify_one();
        }
    }

    pub async fn flush_puppet_sync_queue(&self) {
        loop {
            let notified = self.0.puppet_sync_drained.notified();
            {
                let st = self.0.puppet_sync.lock().await;
                if st.queue.is_empty() && !st.in_flight && !st.worker_running {
                    return;
                }
            }
            notified.await;
        }
    }

    async fn run_puppet_sync_worker(&self) {
        loop {
            let next_task = {
                let mut st = self.0.puppet_sync.lock().await;
                if st.queue.is_empty() {
                    st.in_flight = false;
                    st.worker_running = false;
                    self.0.puppet_sync_drained.notify_waiters();
                    return;
                }
                let now = Instant::now();
                if st.queue.front().is_some_and(|t| t.not_before <= now) {
                    st.in_flight = true;
                    Ok(st.queue.pop_front().expect("non-empty queue"))
                } else {
                    let earliest = st.queue.front().map(|t| t.not_before).unwrap_or(now);
                    st.in_flight = false;
                    Err(earliest.saturating_duration_since(now))
                }
            };

            let task = match next_task {
                Ok(t) => t,
                Err(wait) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait.max(Duration::from_millis(10))) => {}
                        _ = self.0.puppet_sync_wake.notified() => {}
                    }
                    continue;
                }
            };

            let requeue_delay = self.execute_puppet_sync_task(&task).await;
            if let Some(delay) = requeue_delay {
                let mut st = self.0.puppet_sync.lock().await;
                st.in_flight = false;
                let retry_at = Instant::now() + delay;
                for pending in &mut st.queue {
                    if pending.member.client_name == task.member.client_name
                        && pending.not_before < retry_at
                    {
                        pending.not_before = retry_at;
                    }
                }
                if task.attempts < 10 {
                    let seq = st.next_seq;
                    st.next_seq = st.next_seq.wrapping_add(1);
                    st.queue.push_back(PuppetSyncTask {
                        room_id: task.room_id,
                        member: task.member,
                        action: task.action,
                        attempts: task.attempts + 1,
                        not_before: retry_at,
                        seq,
                    });
                } else {
                    tracing::warn!(
                        "[MatrixUserBotClient] Dropping rate-limited puppet task {}:{} in {} after {} attempts",
                        task.member.client_name,
                        task.member.user_id,
                        task.room_id,
                        task.attempts
                    );
                }
                st.sort_by_schedule();
            } else {
                self.0.puppet_sync.lock().await.in_flight = false;
            }
        }
    }

    async fn execute_puppet_sync_task(&self, task: &PuppetSyncTask) -> Option<Duration> {
        let fed = self.get_federation().await?;
        if task.member.client_name == "matrix" || task.member.user_id.trim().is_empty() {
            return None;
        }
        match task.action {
            ChatMembershipAction::Join => {
                let input = puppet_profile_from_member(&task.member);
                let mxid = fed.build_puppet_mxid(&input.source_client, &input.source_user_id);
                let formatted =
                    fed.format_puppet_displayname(&input.source_client, &input.displayname);
                let already_synced = fed
                    .store
                    .get_puppet_membership(&mxid, &task.room_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|m| {
                        m.membership == "join"
                            && m.last_displayname.as_deref() == Some(formatted.as_str())
                    });
                if already_synced {
                    return None;
                }
                let via = self.via_server_name().await;
                match fed
                    .ensure_puppet_joined(
                        &task.room_id,
                        &input,
                        via.as_deref(),
                        Some(self.make_nonblocking_invite_callback()),
                    )
                    .await
                {
                    Ok(_) => None,
                    Err(err) => {
                        if let Some(delay) = extract_matrix_429_delay(&err, task.attempts) {
                            tracing::info!(
                                "[MatrixUserBotClient] 429 rate-limited pre-join {}:{} in {}, deferring to queue tail ({}ms)",
                                task.member.client_name,
                                task.member.user_id,
                                task.room_id,
                                delay.as_millis()
                            );
                            return Some(delay);
                        }
                        tracing::warn!(
                            "[MatrixUserBotClient] Pre-provision puppet for {}:{} in {} failed: {err:#}",
                            task.member.client_name,
                            task.member.user_id,
                            task.room_id
                        );
                        None
                    }
                }
            }
            ChatMembershipAction::Leave => {
                let mxid = fed.build_puppet_mxid(&task.member.client_name, &task.member.user_id);
                let is_joined = fed
                    .store
                    .get_puppet_membership(&mxid, &task.room_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.membership == "join");
                if !is_joined {
                    return None;
                }
                if let Err(err) = fed.leave_room(&task.room_id, &mxid).await {
                    if let Some(delay) = extract_matrix_429_delay(&err, task.attempts) {
                        return Some(delay);
                    }
                    tracing::warn!(
                        "[MatrixUserBotClient] Remove puppet {mxid} from {} failed: {err:#}",
                        task.room_id
                    );
                }
                None
            }
        }
    }

    async fn via_server_name(&self) -> Option<String> {
        if let Some(me) = self.0.self_user_id.lock().await.as_deref() {
            if let Some((_, domain)) = me.rsplit_once(':') {
                if !domain.is_empty() {
                    return Some(domain.to_string());
                }
            }
        }
        let host = self
            .0
            .base_url
            .strip_prefix("https://")
            .and_then(|s| s.split('/').next())
            .unwrap_or("");
        if host.is_empty()
            || host.starts_with("127.0.0.1")
            || host.starts_with("localhost")
            || host.starts_with("[::1]")
        {
            None
        } else {
            Some(host.to_string())
        }
    }

    async fn send_raw_event_with_sdk(
        sdk: &SdkClient,
        room_id: &str,
        event_type: &str,
        content: &Value,
    ) -> Result<String> {
        let rid = OwnedRoomId::try_from(room_id)
            .map_err(|e| anyhow!("invalid Matrix room_id {room_id}: {e}"))?;
        let txn_id = OwnedTransactionId::from(Uuid::new_v4().to_string());
        let raw_body = Raw::new(content)?.cast_unchecked();
        let req = send_message_event::v3::Request::new_raw(
            rid,
            txn_id,
            MessageLikeEventType::from(event_type),
            raw_body,
        );
        let resp = sdk.send(req).await.map_err(sdk_http_error)?;
        Ok(resp.event_id.to_string())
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
        let uploaded = sdk.send(req).await.map_err(sdk_http_error)?;
        let mxc = uploaded.content_uri.to_string();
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
        let req = authenticated_media::get_content::v1::Request::new(media_id.to_string(), server);
        let resp = sdk.send(req).await.map_err(sdk_http_error)?;
        let content_type = resp
            .content_type
            .unwrap_or_else(|| "application/octet-stream".to_string());
        Ok((content_type, bytes::Bytes::from(resp.file)))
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
        let val: Value = serde_json::from_str(&text).ok()?;
        val.get("syncToken")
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
        if self
            .0
            .self_user_id
            .lock()
            .await
            .as_deref()
            .is_some_and(|me| me == sender)
        {
            return None;
        }
        if self
            .get_federation()
            .await
            .is_some_and(|fed| fed.is_local_user(sender))
        {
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
        let handle = sender
            .trim_start_matches('@')
            .split(':')
            .next()
            .unwrap_or(sender)
            .to_string();

        let declared_mime = target_content
            .pointer("/info/mimetype")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mxc_url = target_content.get("url").and_then(|v| v.as_str());

        let (text, media_bridging_prefix, media) = if is_sticker {
            if let Some(mxc) = mxc_url {
                let mut raw_data: Option<Vec<u8>> = None;
                let mut downloaded_mime: Option<String> = None;
                if let Some((srv, media_id)) =
                    mxc.strip_prefix("mxc://").and_then(|s| s.split_once('/'))
                {
                    if !srv.is_empty() && !media_id.is_empty() {
                        match self.download_media(srv, media_id).await {
                            Ok((ct, bytes)) => {
                                if bytes.len() <= 10 * 1024 * 1024 {
                                    raw_data = Some(bytes.to_vec());
                                }
                                let ct_clean = ct.split(';').next().unwrap_or("").trim().to_string();
                                if !ct_clean.is_empty() && ct_clean != "application/octet-stream" {
                                    downloaded_mime = Some(ct_clean);
                                }
                            }
                            Err(err) => {
                                tracing::debug!(
                                    "[MatrixUserBotClient] Failed to prefetch sticker media {mxc}: {err:#}"
                                );
                            }
                        }
                    }
                }
                let sniffed_mime = raw_data
                    .as_deref()
                    .and_then(crate::utils::ffmpeg::sniff_media_mime)
                    .map(ToOwned::to_owned);
                let guessed_mime = mime_guess::from_path(raw_text.trim())
                    .first_raw()
                    .map(ToOwned::to_owned);
                let mime_type = sniffed_mime
                    .or(declared_mime.filter(|m| m != "application/octet-stream"))
                    .or(downloaded_mime)
                    .or(guessed_mime)
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let size = target_content
                    .pointer("/info/size")
                    .and_then(|v| v.as_u64())
                    .filter(|&s| s > 0)
                    .or_else(|| raw_data.as_ref().map(|b| b.len() as u64))
                    .unwrap_or(0);
                let sticker_emoji = extract_sticker_emoji(&raw_text).unwrap_or("🖼️");
                (
                    String::new(),
                    Some(format!("[{sticker_emoji} 贴纸] ")),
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
                        raw_data,
                    }),
                )
            } else {
                (raw_text, None, None)
            }
        } else {
            let media = match (declared_mime, mxc_url) {
                (Some(mt), Some(mxc)) => {
                    let media_type = if mt.starts_with("image/") {
                        MediaType::Photo
                    } else if mt.starts_with("video/") {
                        MediaType::Video
                    } else {
                        MediaType::File
                    };
                    let incoming_filename = target_content
                        .get("filename")
                        .and_then(|v| v.as_str())
                        .or_else(|| target_content.get("body").and_then(|v| v.as_str()))
                        .and_then(crate::clients::sanitize_filename);
                    Some(GenericMedia {
                        media_type,
                        url: self.mxc_to_url(mxc),
                        thumbnail: None,
                        mime_type: mt,
                        filename: incoming_filename,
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
            (raw_text, None, media)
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
            let resp = sdk
                .send(get_room_event::v3::Request::new(rid, eid))
                .await
                .ok()?;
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
        let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match ev_type {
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
                if ev.pointer("/content/mx.rkm.tietie-bot.message").is_some() {
                    return;
                }
                let sender = ev.get("sender").and_then(|v| v.as_str()).unwrap_or("");
                if self
                    .0
                    .self_user_id
                    .lock()
                    .await
                    .as_deref()
                    .is_some_and(|me| me == sender)
                    || self
                        .get_federation()
                        .await
                        .is_some_and(|fed| fed.is_local_user(sender))
                {
                    return;
                }
                let target_ev = ev
                    .pointer("/content/m.relates_to/event_id")
                    .and_then(|v| v.as_str());
                let emoji = ev
                    .pointer("/content/m.relates_to/key")
                    .and_then(|v| v.as_str());
                if let (Some(target_ev), Some(emoji)) = (target_ev, emoji) {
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
            }
            "m.room.member" => {
                let target_uid = ev.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
                if target_uid.is_empty()
                    || self
                        .0
                        .self_user_id
                        .lock()
                        .await
                        .as_deref()
                        .is_some_and(|me| me == target_uid)
                    || self
                        .get_federation()
                        .await
                        .is_some_and(|fed| fed.is_local_user(target_uid))
                {
                    return;
                }
                let new_mem = ev
                    .pointer("/content/membership")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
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
                    let handle = target_uid
                        .trim_start_matches('@')
                        .split(':')
                        .next()
                        .unwrap_or(target_uid)
                        .to_string();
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
        let mut text_no_media = message.text.clone();
        let mut entities_no_media = message.entities.clone();
        let mut prefix_no_media = message.bridging_prefix.clone();
        let mut media_prefix_drop = message.media_bridging_prefix.clone();
        apply_outgoing_prefixes(
            &mut text_no_media,
            &mut entities_no_media,
            &mut prefix_no_media,
            &mut media_prefix_drop,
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
            let media_reply = if idx == 0 && !has_extra_text {
                message.message_id_replied.as_deref()
            } else {
                None
            };
            let (ev_type, media_content) = build_matrix_media_event_content(
                media,
                &mxc_uri,
                Some(&resolved_mime),
                (uploaded_size > 0).then_some(uploaded_size),
                media_reply,
            );
            match self
                .dispatch_puppet_event(&target, &message.chat_id, ev_type, media_content)
                .await
            {
                Ok((ev_id, mxid)) => {
                    if first_media_id.is_none() {
                        first_media_id = Some(ev_id);
                    }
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
            return Some(GenericMessage {
                client_name: "matrix".to_string(),
                chat_id: message.chat_id.clone(),
                message_id: media_ev_id.clone(),
                media_message_id: Some(media_ev_id.clone()),
                text: String::new(),
                user_id: uid.clone(),
                user_handle: Some(uid),
                user_display_name: Some(display),
                ..Default::default()
            });
        }

        let (puppet_text, puppet_entities) = if first_media_id.is_some() {
            (text_no_media, entities_no_media)
        } else {
            let mut text_with_prefix = message.text.clone();
            let mut entities_with_prefix = message.entities.clone();
            let mut prefix_copy = message.bridging_prefix.clone();
            let mut media_prefix_copy = message.media_bridging_prefix.clone();
            apply_outgoing_prefixes(
                &mut text_with_prefix,
                &mut entities_with_prefix,
                &mut prefix_copy,
                &mut media_prefix_copy,
                None,
                true,
            );
            (text_with_prefix, entities_with_prefix)
        };

        let (text_ev_type, text_content) = build_matrix_text_event_content(
            &puppet_text,
            puppet_entities.as_deref(),
            message.message_id_replied.as_deref(),
        );
        match self
            .dispatch_puppet_event(&target, &message.chat_id, text_ev_type, text_content)
            .await
        {
            Ok((event_id, mxid)) => {
                let (uid, display) = puppet_identity(&target, Some(&mxid));
                Some(GenericMessage {
                    client_name: "matrix".to_string(),
                    chat_id: message.chat_id.clone(),
                    message_id: event_id,
                    media_message_id: first_media_id,
                    text: puppet_text,
                    user_id: uid.clone(),
                    user_handle: Some(uid),
                    user_display_name: Some(display),
                    ..Default::default()
                })
            }
            Err(err) => {
                self.handle_puppet_error(&target, &message.chat_id, "send", &err)
                    .await;
                None
            }
        }
    }

    async fn try_edit_as_puppet(&self, message: &MessageToEdit, target: PuppetTarget) -> bool {
        let mut puppet_text = message.text.clone();
        let mut puppet_entities = message.entities.clone();
        let mut puppet_prefix = message.bridging_prefix.clone();
        let mut puppet_media_prefix = message.media_bridging_prefix.clone();
        apply_outgoing_prefixes(
            &mut puppet_text,
            &mut puppet_entities,
            &mut puppet_prefix,
            &mut puppet_media_prefix,
            None,
            message.media.is_none(),
        );

        let is_media_only = message.media_message_id.as_deref() == Some(message.message_id.as_str());
        if is_media_only {
            if puppet_text.trim().is_empty() {
                return true;
            }
            let (ev_type, reply_content) = build_matrix_text_event_content(
                &puppet_text,
                puppet_entities.as_deref(),
                Some(&message.message_id),
            );
            return match self
                .dispatch_puppet_event(&target, &message.chat_id, ev_type, reply_content)
                .await
            {
                Ok(_) => true,
                Err(err) => {
                    tracing::warn!(
                        "[MatrixUserBotClient] Puppet caption reply failed in {}, falling back: {err:#}",
                        message.chat_id
                    );
                    false
                }
            };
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
                    Some(self.make_invite_callback()),
                )
                .await
                .map(|_| ())
            }
        };
        match res {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(
                    "[MatrixUserBotClient] Puppet edit failed in {}, falling back: {err:#}",
                    message.chat_id
                );
                false
            }
        }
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
                self.record_custom_puppet_message(room_id, &ev_id, puppet)
                    .await;
                Ok((ev_id, puppet.user_id.clone()))
            }
            PuppetTarget::Federation { fed, input, via } => {
                fed.send_puppet_event(
                    room_id,
                    input,
                    ev_type,
                    content,
                    via.as_deref(),
                    Some(self.make_invite_callback()),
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
}

fn puppet_identity(target: &PuppetTarget, resolved_mxid: Option<&str>) -> (String, String) {
    match target {
        PuppetTarget::Custom { puppet, .. } => (puppet.user_id.clone(), puppet.user_id.clone()),
        PuppetTarget::Federation { fed, input, .. } => {
            let mxid = resolved_mxid
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| fed.build_puppet_mxid(&input.source_client, &input.source_user_id));
            let display = fed.format_puppet_displayname(&input.source_client, &input.displayname);
            (mxid, display)
        }
    }
}

fn extract_sticker_emoji(body: &str) -> Option<&str> {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 4 || trimmed.chars().any(|c| c.is_ascii()) {
        return None;
    }
    Some(trimmed)
}

fn serialize_tietie_event<T: StaticEventContent + Serialize>(content: &T) -> (&'static str, Value) {
    let mut val = serde_json::to_value(content).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("mx.rkm.tietie-bot.message".to_string(), json!(true));
    }
    (T::TYPE, val)
}

fn try_event_id(id: &str) -> Option<OwnedEventId> {
    OwnedEventId::try_from(id).ok()
}

fn attach_reply_fallback(val: &mut Value, reply_to: Option<&str>) {
    if let Some(replied) = reply_to.filter(|s| !s.is_empty()) {
        if val.get("m.relates_to").is_none() {
            val["m.relates_to"] = json!({ "m.in_reply_to": { "event_id": replied } });
        }
    }
}

pub(crate) fn build_matrix_media_event_content(
    media: &GenericMedia,
    mxc_uri: &str,
    resolved_mime_override: Option<&str>,
    resolved_size_override: Option<u64>,
    reply_to: Option<&str>,
) -> (&'static str, Value) {
    let mime = resolved_mime_override
        .map(|s| s.split(';').next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty() && *s != "application/octet-stream")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| media.resolved_mime_type());
    let filename = media.resolved_filename();
    let size = if media.size > 0 {
        Some(media.size)
    } else {
        resolved_size_override.filter(|&s| s > 0)
    };
    let mxc = OwnedMxcUri::from(mxc_uri);
    let reply_id = reply_to.and_then(try_event_id);

    let (ev_type, mut val) = match media.media_type {
        MediaType::Sticker if mime.starts_with("image/") => {
            let mut info = ImageInfo::new();
            info.mimetype = Some(mime);
            info.size = size.and_then(|s| s.try_into().ok());
            info.width = media.width.map(Into::into);
            info.height = media.height.map(Into::into);
            let mut sticker = StickerEventContent::new(filename, info, mxc);
            sticker.relates_to = reply_id.map(|id| Relation::Reply(Reply::new(InReplyTo::new(id))));
            serialize_tietie_event(&sticker)
        }
        MediaType::Photo => {
            let mut info = ImageInfo::new();
            info.mimetype = Some(mime);
            info.size = size.and_then(|s| s.try_into().ok());
            info.width = media.width.map(Into::into);
            info.height = media.height.map(Into::into);
            let mut img = ImageMessageEventContent::plain(filename.clone(), mxc);
            img.filename = Some(filename);
            img.info = Some(Box::new(info));
            let mut msg = RoomMessageEventContent::new(MessageType::Image(img));
            msg.relates_to = reply_id.map(|id| Relation::Reply(Reply::new(InReplyTo::new(id))));
            serialize_tietie_event(&msg)
        }
        MediaType::Video | MediaType::Sticker => {
            let mut info = VideoInfo::new();
            info.mimetype = Some(mime);
            info.size = size.and_then(|s| s.try_into().ok());
            info.width = media.width.map(Into::into);
            info.height = media.height.map(Into::into);
            let mut vid = VideoMessageEventContent::plain(filename.clone(), mxc);
            vid.filename = Some(filename);
            vid.info = Some(Box::new(info));
            let mut msg = RoomMessageEventContent::new(MessageType::Video(vid));
            msg.relates_to = reply_id.map(|id| Relation::Reply(Reply::new(InReplyTo::new(id))));
            serialize_tietie_event(&msg)
        }
        MediaType::File if mime.starts_with("audio/") => {
            let mut info = AudioInfo::new();
            info.mimetype = Some(mime);
            info.size = size.and_then(|s| s.try_into().ok());
            let mut audio = AudioMessageEventContent::plain(filename.clone(), mxc);
            audio.filename = Some(filename);
            audio.info = Some(Box::new(info));
            let mut msg = RoomMessageEventContent::new(MessageType::Audio(audio));
            msg.relates_to = reply_id.map(|id| Relation::Reply(Reply::new(InReplyTo::new(id))));
            serialize_tietie_event(&msg)
        }
        MediaType::File => {
            let mut info = FileInfo::new();
            info.mimetype = Some(mime);
            info.size = size.and_then(|s| s.try_into().ok());
            let mut file = FileMessageEventContent::plain(filename.clone(), mxc);
            file.filename = Some(filename);
            file.info = Some(Box::new(info));
            let mut msg = RoomMessageEventContent::new(MessageType::File(file));
            msg.relates_to = reply_id.map(|id| Relation::Reply(Reply::new(InReplyTo::new(id))));
            serialize_tietie_event(&msg)
        }
    };
    attach_reply_fallback(&mut val, reply_to);
    (ev_type, val)
}

fn make_room_text_message(
    text: &str,
    entities: Option<&[GenericMessageEntity]>,
) -> RoomMessageEventContent {
    match entities {
        Some(ents) => RoomMessageEventContent::text_html(text, render_entities_to_html(ents, text)),
        None => RoomMessageEventContent::text_plain(text),
    }
}

pub(crate) fn build_matrix_text_event_content(
    text: &str,
    entities: Option<&[GenericMessageEntity]>,
    reply_to: Option<&str>,
) -> (&'static str, Value) {
    let mut msg = make_room_text_message(text, entities);
    if let Some(id) = reply_to.and_then(try_event_id) {
        msg.relates_to = Some(Relation::Reply(Reply::new(InReplyTo::new(id))));
    }
    let (ev_type, mut val) = serialize_tietie_event(&msg);
    attach_reply_fallback(&mut val, reply_to);
    (ev_type, val)
}

pub(crate) fn build_matrix_edit_event_content(
    target_event_id: &str,
    new_text: &str,
    new_entities: Option<&[GenericMessageEntity]>,
) -> (&'static str, Value) {
    let new_msg = make_room_text_message(new_text, new_entities);
    if let Some(target_id) = try_event_id(target_event_id) {
        let replacement = new_msg.make_replacement(ReplacementMetadata::new(target_id, None));
        let (ev_type, mut val) = serialize_tietie_event(&replacement);
        if let Some(inner) = val.get_mut("m.new_content").and_then(|v| v.as_object_mut()) {
            inner.insert("mx.rkm.tietie-bot.message".to_string(), json!(true));
        }
        (ev_type, val)
    } else {
        let (_, new_val) = serialize_tietie_event(&new_msg);
        let fallback = match new_entities {
            Some(ents) => RoomMessageEventContent::text_html(
                format!("* {new_text}"),
                format!("* {}", render_entities_to_html(ents, new_text)),
            ),
            None => RoomMessageEventContent::text_plain(format!("* {new_text}")),
        };
        let (ev_type, mut val) = serialize_tietie_event(&fallback);
        val["m.new_content"] = new_val;
        val["m.relates_to"] = json!({ "rel_type": "m.replace", "event_id": target_event_id });
        (ev_type, val)
    }
}

pub(crate) fn build_matrix_reaction_event_content(
    target_event_id: &str,
    emoji: &str,
) -> (&'static str, Value) {
    if let Some(target_id) = try_event_id(target_event_id) {
        serialize_tietie_event(&ReactionEventContent::new(Annotation::new(
            target_id,
            emoji.to_string(),
        )))
    } else {
        (
            ReactionEventContent::TYPE,
            json!({
                "m.relates_to": {
                    "rel_type": "m.annotation",
                    "event_id": target_event_id,
                    "key": emoji,
                },
                "mx.rkm.tietie-bot.message": true,
            }),
        )
    }
}

pub(crate) fn build_matrix_redaction_event_content(
    target_event_id: &str,
    reason: Option<&str>,
) -> (&'static str, Value) {
    if let Some(target_id) = try_event_id(target_event_id) {
        let mut content = RoomRedactionEventContent::new_v11(target_id);
        if let Some(r) = reason {
            content = content.with_reason(r.to_string());
        }
        (
            RoomRedactionEventContent::TYPE,
            serde_json::to_value(&content).unwrap_or_else(|_| json!({ "redacts": target_event_id })),
        )
    } else {
        let mut content = json!({ "redacts": target_event_id });
        if let Some(r) = reason {
            content["reason"] = json!(r);
        }
        (RoomRedactionEventContent::TYPE, content)
    }
}

fn extract_matrix_429_delay(err: &anyhow::Error, attempts: u8) -> Option<Duration> {
    if let Some(me) = err.downcast_ref::<MatrixApiError>() {
        if me.status_code == 429 || me.errcode == "M_LIMIT_EXCEEDED" {
            let ms = me
                .retry_after_ms
                .unwrap_or(3000 * (attempts as u64 + 1))
                .clamp(50, 60_000);
            return Some(Duration::from_millis(ms + 50));
        }
    }
    let msg = err.to_string();
    if msg.contains("429") || msg.contains("M_LIMIT_EXCEEDED") {
        let ms = (3000 * (attempts as u64 + 1)).clamp(500, 60_000);
        return Some(Duration::from_millis(ms));
    }
    None
}

fn puppet_profile_from_member(member: &GenericChatMember) -> PuppetProfileInput {
    let displayname = member
        .user_display_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| member.user_handle.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or(&member.user_id)
        .to_string();
    PuppetProfileInput {
        source_client: member.client_name.clone(),
        source_user_id: member.user_id.clone(),
        displayname,
        avatar_url: member.user_avatar_url.clone(),
    }
}

fn puppet_profile_from_message(msg: &GenericMessage) -> PuppetProfileInput {
    let displayname = msg
        .user_display_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| msg.user_handle.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or(&msg.user_id)
        .to_string();
    PuppetProfileInput {
        source_client: msg.client_name.clone(),
        source_user_id: msg.user_id.clone(),
        displayname,
        avatar_url: msg.user_avatar_url.clone(),
    }
}

fn extract_matrix_body(content: &Value) -> String {
    if let Some(formatted) = content.get("formatted_body").and_then(|v| v.as_str()) {
        let after_reply = formatted.rsplit("</mx-reply>").next().unwrap_or(formatted);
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
                            let room_id_str = room_id.as_str();
                            for ev in room_update.timeline.events {
                                if let Ok(ev_val) = serde_json::from_str::<Value>(ev.raw().json().get()) {
                                    poller
                                        .handle_sync_timeline_event(room_id_str, &ev_val, &tx)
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

    async fn send_message(&self, mut message: MessageToSend) -> Result<GenericMessage> {
        let use_puppet = !message.is_service_message
            && message.bridged_message.as_ref().is_some_and(|b| {
                !b.is_service_message.unwrap_or(false) && !b.user_id.trim().is_empty()
            });

        if use_puppet {
            if let Some(bridged) = message.bridged_message.as_ref() {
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
                        input: puppet_profile_from_message(bridged),
                        via: self.via_server_name().await,
                    };
                    if let Some(sent) = self.try_send_as_puppet(&message, target).await {
                        return Ok(sent);
                    }
                }
            }
        }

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
                if media_message_id.is_none() {
                    media_message_id = Some(ev_id);
                }
            }
        }

        let (text_ev_type, text_content) = build_matrix_text_event_content(
            &message.text,
            message.entities.as_deref(),
            message.message_id_replied.as_deref(),
        );
        let message_id =
            Self::send_raw_event_with_sdk(&sdk, &message.chat_id, text_ev_type, &text_content)
                .await?;

        let self_id = self.0.self_user_id.lock().await.clone().unwrap_or_default();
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
        let use_puppet = !message.is_service_message
            && message.bridged_message.as_ref().is_some_and(|b| {
                !b.is_service_message.unwrap_or(false) && !b.user_id.trim().is_empty()
            });

        if use_puppet {
            if let Some(puppet) = self
                .0
                .custom_puppet_message_creds
                .lock()
                .await
                .get(&(message.chat_id.clone(), message.message_id.clone()))
                .cloned()
            {
                let bridged = message.bridged_message.as_ref();
                let target = PuppetTarget::Custom {
                    puppet,
                    source_client: bridged.map(|b| b.client_name.clone()).unwrap_or_default(),
                    source_user_id: bridged.map(|b| b.user_id.clone()).unwrap_or_default(),
                };
                if self.try_edit_as_puppet(&message, target).await {
                    return Ok(());
                }
            }
            if let (Some(fed), Some(bridged)) =
                (self.get_federation().await, message.bridged_message.as_ref())
            {
                let target = PuppetTarget::Federation {
                    fed,
                    input: puppet_profile_from_message(bridged),
                    via: self.via_server_name().await,
                };
                if self.try_edit_as_puppet(&message, target).await {
                    return Ok(());
                }
            }
        }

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
        let sdk = self.sdk().await?;
        let (ev_type, content) = build_matrix_edit_event_content(
            &message.message_id,
            &message.text,
            message.entities.as_deref(),
        );
        Self::send_raw_event_with_sdk(&sdk, &message.chat_id, ev_type, &content).await?;
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        // 1. Prefer user-configured Matrix self-puppet account for reactions
        if let Some(uid) = reaction.user_id.as_deref().filter(|s| !s.is_empty()) {
            let pkey = format!("{}|{}|{}", reaction.message_id, reaction.reaction, uid);
            if reaction.is_retracted.unwrap_or(false) {
                if let Some((custom_puppet, ev_id)) = self
                    .0
                    .custom_puppet_sent_reactions
                    .lock()
                    .await
                    .remove(&pkey)
                {
                    if let Err(err) =
                        Self::redact_event_with_sdk(&custom_puppet.sdk, &reaction.chat_id, &ev_id)
                            .await
                    {
                        tracing::warn!(
                            "[MatrixUserBotClient] Custom puppet reaction redact failed: {err:#}"
                        );
                    } else {
                        return Ok(());
                    }
                }
            } else if reaction.client_name != "matrix" {
                if let Some(custom_puppet) = self
                    .get_custom_puppet_for_user(&reaction.client_name, uid, &reaction.chat_id)
                    .await
                {
                    let (ev_type, content) = build_matrix_reaction_event_content(
                        &reaction.message_id,
                        &reaction.reaction,
                    );
                    match Self::send_raw_event_with_sdk(
                        &custom_puppet.sdk,
                        &reaction.chat_id,
                        ev_type,
                        &content,
                    )
                    .await
                    {
                        Ok(ev_id) => {
                            self.0
                                .custom_puppet_sent_reactions
                                .lock()
                                .await
                                .insert(pkey, (custom_puppet, ev_id));
                            return Ok(());
                        }
                        Err(err) => {
                            if err
                                .downcast_ref::<MatrixApiError>()
                                .is_some_and(|me| me.errcode == "M_DUPLICATE_ANNOTATION")
                            {
                                return Ok(());
                            }
                            if is_matrix_invalid_token_error(&err) {
                                self.mark_custom_puppet_token_invalid(
                                    &reaction.client_name,
                                    uid,
                                    &custom_puppet.raw_token,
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
        }

        // 2. Otherwise use federated Matrix puppet homeserver
        if let Some(fed) = self.get_federation().await {
            if let Some(uid) = reaction.user_id.as_deref().filter(|s| !s.is_empty()) {
                let pkey = format!("{}|{}|{}", reaction.message_id, reaction.reaction, uid);
                if reaction.is_retracted.unwrap_or(false) {
                    if let Some((mxid, ev_id)) =
                        self.0.puppet_sent_reactions.lock().await.remove(&pkey)
                    {
                        if let Err(err) = fed
                            .redact_puppet_event(&reaction.chat_id, &mxid, &ev_id, None)
                            .await
                        {
                            tracing::warn!(
                                "[MatrixUserBotClient] Puppet reaction redact failed: {err:#}"
                            );
                        } else {
                            return Ok(());
                        }
                    }
                } else {
                    let puppet_input = PuppetProfileInput {
                        source_client: reaction.client_name.clone(),
                        source_user_id: uid.to_string(),
                        displayname: reaction
                            .user_display_name
                            .clone()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| uid.to_string()),
                        avatar_url: None,
                    };
                    let via = self.via_server_name().await;
                    match fed
                        .send_puppet_reaction(
                            &reaction.chat_id,
                            &puppet_input,
                            &reaction.message_id,
                            &reaction.reaction,
                            via.as_deref(),
                            Some(self.make_invite_callback()),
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
                            return Ok(());
                        }
                        Err(err) => {
                            tracing::warn!(
                                "[MatrixUserBotClient] Puppet reaction failed in {}, falling back to bot user: {err:#}",
                                reaction.chat_id
                            );
                        }
                    }
                }
            }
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
            if !should_redact {
                return Ok(());
            }
            if let Some(ev_id) = self.0.recent_sent_reactions.lock().await.remove(&key) {
                Self::redact_event_with_sdk(&sdk, &reaction.chat_id, &ev_id).await?;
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
            Err(err) => {
                if err
                    .downcast_ref::<MatrixApiError>()
                    .is_some_and(|me| me.errcode == "M_DUPLICATE_ANNOTATION")
                {
                    return Ok(());
                }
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
        if let Ok(resp) = sdk
            .send(get_state_event_for_key::v3::Request::new(
                rid.clone(),
                StateEventType::RoomName,
                String::new(),
            ))
            .await
        {
            if let Ok(v) = serde_json::from_str::<Value>(resp.event_or_content.get()) {
                if let Some(name) = v
                    .get("name")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    return Ok(Some(name.trim().to_string()));
                }
            }
        }
        if let Ok(resp) = sdk
            .send(get_state_event_for_key::v3::Request::new(
                rid,
                StateEventType::RoomCanonicalAlias,
                String::new(),
            ))
            .await
        {
            if let Ok(v) = serde_json::from_str::<Value>(resp.event_or_content.get()) {
                if let Some(alias) = v
                    .get("alias")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    return Ok(Some(alias.trim().to_string()));
                }
            }
        }
        Ok(None)
    }

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let (Ok(sdk), Ok(rid)) = (self.sdk().await, OwnedRoomId::try_from(chat_id)) else {
            return Ok(None);
        };
        let Ok(resp) = sdk.send(joined_members::v3::Request::new(rid)).await else {
            return Ok(None);
        };
        let self_uid = self.0.self_user_id.lock().await.clone();
        let fed = self.get_federation().await;
        let mut out = Vec::new();
        for (uid, info) in resp.joined {
            let uid_str = uid.as_str();
            if self_uid.as_deref() == Some(uid_str)
                || fed.as_ref().is_some_and(|f| f.is_local_user(uid_str))
            {
                continue;
            }
            let handle = uid.localpart().to_string();
            let display = info
                .display_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| handle.clone());
            let avatar = info.avatar_url.map(|u| self.mxc_to_url(u.as_str()));
            out.push(GenericChatMember {
                client_name: "matrix".to_string(),
                chat_id: chat_id.to_string(),
                user_id: uid.to_string(),
                user_handle: Some(handle),
                user_display_name: Some(display),
                user_avatar_url: avatar,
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
        if self.get_federation().await.is_none() {
            return Ok(());
        }
        for member in members {
            if member.client_name == "matrix" || member.user_id.trim().is_empty() {
                continue;
            }
            if self
                .has_custom_puppet(&member.client_name, &member.user_id)
                .await
            {
                continue;
            }
            self.enqueue_puppet_sync_task(
                chat_id.to_string(),
                member.clone(),
                ChatMembershipAction::Join,
            )
            .await;
        }
        Ok(())
    }

    async fn handle_bridged_member_event(
        &self,
        chat_id: &str,
        event: &GenericChatMemberEvent,
    ) -> Result<()> {
        if self.get_federation().await.is_none() {
            return Ok(());
        }
        if event.member.client_name == "matrix" || event.member.user_id.trim().is_empty() {
            return Ok(());
        }
        if self
            .has_custom_puppet(&event.member.client_name, &event.member.user_id)
            .await
        {
            return Ok(());
        }
        self.enqueue_puppet_sync_task(chat_id.to_string(), event.member.clone(), event.action)
            .await;
        Ok(())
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
        let Ok(sdk) = self.sdk().await else {
            return false;
        };
        let Ok(resp) = sdk.send(joined_rooms::v3::Request::new()).await else {
            return false;
        };
        !resp.joined_rooms.iter().any(|r| r.as_str() == chat_id)
    }
}
