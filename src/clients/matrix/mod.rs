use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use ruma_common::{OwnedEventId, OwnedMxcUri};
use ruma_events::reaction::ReactionEventContent;
use ruma_events::relation::{Annotation, InReplyTo, Reply};
use ruma_events::room::message::{
    AudioInfo, AudioMessageEventContent, FileInfo, FileMessageEventContent,
    ImageMessageEventContent, MessageType, Relation, ReplacementMetadata, RoomMessageEventContent,
    VideoInfo, VideoMessageEventContent,
};
use ruma_events::room::redaction::RoomRedactionEventContent;
use ruma_events::room::ImageInfo;
use ruma_events::sticker::StickerEventContent;
use ruma_events::StaticEventContent;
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

#[derive(Debug, Clone)]
struct CustomMatrixPuppet {
    base_url: String,
    access_token: String,
    user_id: String,
    raw_token: String,
}

type CustomPuppetCache = HashMap<(String, String, String), CustomMatrixPuppet>;
type CustomPuppetMessageCreds = HashMap<(String, String), CustomMatrixPuppet>;
type CustomPuppetSentReactions = HashMap<String, (CustomMatrixPuppet, String)>;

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

fn is_matrix_invalid_token_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<MatrixApiError>()
        .is_some_and(|e| e.status_code == 401 || e.errcode == "M_UNKNOWN_TOKEN")
}

pub async fn verify_matrix_puppet_token(
    http: &reqwest::Client,
    base_url: &str,
    access_token: &str,
) -> Result<String> {
    let url = format!("{}/_matrix/client/v3/account/whoami", base_url.trim_end_matches('/'));
    let resp = http.get(&url).bearer_auth(access_token).send().await?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    if !(200..300).contains(&status) {
        return Err(MatrixApiError {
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
        .into());
    }
    parsed
        .get("user_id")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("Matrix whoami returned no user_id"))
}

pub struct MatrixUserBotClient {
    base_url: String,
    access_token: String,
    server_root: String,
    storage_path: PathBuf,
    http: reqwest::Client,
    db: Arc<Mutex<Option<Database>>>,
    self_user_id: Arc<Mutex<Option<String>>>,
    cached_media: Arc<Mutex<HashMap<String, String>>>,
    recent_received_reactions: Arc<Mutex<HashMap<String, GenericMessageReaction>>>,
    recent_sent_reactions: Arc<Mutex<HashMap<String, String>>>,
    outgoing_reaction_users: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    puppet_sent_reactions: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Verified user-configured Matrix self-puppet accounts per `(from_client, from_user_id, room_id)`.
    custom_puppet_cache: Arc<Mutex<CustomPuppetCache>>,
    /// Tokens known to be invalid/revoked (`HTTP 401` / `M_UNKNOWN_TOKEN`) per `(from_client, from_user_id)`,
    /// avoiding repeated `/whoami` requests and log spam until the user configures a new token.
    invalid_custom_puppet_tokens: Arc<Mutex<HashMap<(String, String), String>>>,
    /// Self-puppet credentials used to send `(room_id, event_id)` for subsequent edits.
    custom_puppet_message_creds: Arc<Mutex<CustomPuppetMessageCreds>>,
    /// Reactions sent by self-puppet accounts keyed by `message_id|emoji|source_user_id`.
    custom_puppet_sent_reactions: Arc<Mutex<CustomPuppetSentReactions>>,
    federation: Arc<Mutex<Option<Arc<MatrixFederationServer>>>>,
    puppet_sync: Arc<Mutex<PuppetSyncQueueState>>,
    puppet_sync_wake: Arc<Notify>,
    puppet_sync_drained: Arc<Notify>,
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
            db: Arc::new(Mutex::new(None)),
            self_user_id: Arc::new(Mutex::new(None)),
            cached_media: Arc::new(Mutex::new(HashMap::new())),
            recent_received_reactions: Arc::new(Mutex::new(HashMap::new())),
            recent_sent_reactions: Arc::new(Mutex::new(HashMap::new())),
            outgoing_reaction_users: Arc::new(Mutex::new(HashMap::new())),
            puppet_sent_reactions: Arc::new(Mutex::new(HashMap::new())),
            custom_puppet_cache: Arc::new(Mutex::new(HashMap::new())),
            invalid_custom_puppet_tokens: Arc::new(Mutex::new(HashMap::new())),
            custom_puppet_message_creds: Arc::new(Mutex::new(HashMap::new())),
            custom_puppet_sent_reactions: Arc::new(Mutex::new(HashMap::new())),
            federation: Arc::new(Mutex::new(None)),
            puppet_sync: Arc::new(Mutex::new(PuppetSyncQueueState::default())),
            puppet_sync_wake: Arc::new(Notify::new()),
            puppet_sync_drained: Arc::new(Notify::new()),
            stop_tx: Mutex::new(None),
        })
    }

    pub async fn set_database(&self, db: Database) {
        *self.db.lock().await = Some(db);
    }

    async fn get_database(&self) -> Option<Database> {
        self.db.lock().await.clone()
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
        if let Some(cached) = self.custom_puppet_cache.lock().await.get(&cache_key).cloned() {
            if cached.raw_token == raw_token {
                return Some(cached);
            }
        }

        let user_id = match verify_matrix_puppet_token(&self.http, &base_url, &access_token).await {
            Ok(uid) => uid,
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
        let enc_room = percent_encode_segment(room_id);
        let enc_uid = percent_encode_segment(&user_id);
        let member_state = self
            .request_json_with_auth(
                &base_url,
                &access_token,
                reqwest::Method::GET,
                &format!("/_matrix/client/v3/rooms/{enc_room}/state/m.room.member/{enc_uid}"),
                None,
            )
            .await;
        let in_room = match member_state {
            Ok(v) => v.get("membership").and_then(|m| m.as_str()) == Some("join"),
            Err(_) => self
                .request_json_with_auth(
                    &base_url,
                    &access_token,
                    reqwest::Method::GET,
                    &format!("/_matrix/client/v3/rooms/{enc_room}/state"),
                    None,
                )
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
            access_token,
            user_id,
            raw_token,
        };
        let mut cache = self.custom_puppet_cache.lock().await;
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
            let mut invalid = self.invalid_custom_puppet_tokens.lock().await;
            if invalid.len() > 2000 {
                invalid.clear();
            }
            invalid.insert(
                (from_client.to_string(), from_user_id.to_string()),
                raw_token.to_string(),
            );
        }
        let mut cache = self.custom_puppet_cache.lock().await;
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
        let mut map = self.custom_puppet_message_creds.lock().await;
        if map.len() > 2000 {
            map.clear();
        }
        map.insert((room_id.to_string(), event_id.to_string()), puppet.clone());
    }

    pub async fn set_federation(&self, fed: Arc<MatrixFederationServer>) {
        *self.federation.lock().await = Some(fed);
    }

    async fn get_federation(&self) -> Option<Arc<MatrixFederationServer>> {
        self.federation.lock().await.clone()
    }

    pub async fn invite_user_once(&self, room_id: &str, user_id: &str) -> Result<()> {
        let enc_room = percent_encode_segment(room_id);
        let path = format!("/_matrix/client/v3/rooms/{enc_room}/invite");
        match self
            .request_json(
                reqwest::Method::POST,
                &path,
                Some(&json!({ "user_id": user_id })),
            )
            .await
        {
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

    pub async fn invite_user(&self, room_id: &str, user_id: &str) -> Result<()> {
        for attempt in 0..=2u8 {
            match self.invite_user_once(room_id, user_id).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if let Some(me) = err.downcast_ref::<MatrixApiError>() {
                        if (me.status_code == 429 || me.errcode == "M_LIMIT_EXCEEDED")
                            && attempt < 2
                        {
                            let wait = me.retry_after_ms.unwrap_or(1500).clamp(50, 10_000);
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

    fn make_invite_callback(&self) -> InviteCallback<'static> {
        let client = self.share_handle();
        Box::new(move |room_id, user_id| {
            Box::pin(async move { client.invite_user(&room_id, &user_id).await })
        })
    }

    fn make_nonblocking_invite_callback(&self) -> InviteCallback<'static> {
        let client = self.share_handle();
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
            let mut st = self.puppet_sync.lock().await;
            // Replace any pending task for the same (room_id, source_client, user_id)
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
            let worker = self.share_handle();
            tokio::spawn(async move {
                worker.run_puppet_sync_worker().await;
            });
        } else {
            self.puppet_sync_wake.notify_one();
        }
    }

    pub async fn flush_puppet_sync_queue(&self) {
        loop {
            let notified = self.puppet_sync_drained.notified();
            {
                let st = self.puppet_sync.lock().await;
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
                let mut st = self.puppet_sync.lock().await;
                if st.queue.is_empty() {
                    st.in_flight = false;
                    st.worker_running = false;
                    self.puppet_sync_drained.notify_waiters();
                    return;
                }
                let now = Instant::now();
                // Queue is kept sorted by (not_before, seq), so front is always earliest ready
                if st.queue.front().is_some_and(|t| t.not_before <= now) {
                    st.in_flight = true;
                    Ok(st.queue.pop_front().expect("non-empty queue"))
                } else {
                    let earliest = st
                        .queue
                        .front()
                        .map(|t| t.not_before)
                        .unwrap_or(now);
                    st.in_flight = false;
                    Err(earliest.saturating_duration_since(now))
                }
            };

            let task = match next_task {
                Ok(t) => t,
                Err(wait) => {
                    // Wait like setTimeout until earliest retry time, or wake early if a new task arrives
                    tokio::select! {
                        _ = tokio::time::sleep(wait.max(Duration::from_millis(10))) => {}
                        _ = self.puppet_sync_wake.notified() => {}
                    }
                    continue;
                }
            };

            let requeue_delay = self.execute_puppet_sync_task(&task).await;
            if let Some(delay) = requeue_delay {
                let mut st = self.puppet_sync.lock().await;
                st.in_flight = false;
                let retry_at = Instant::now() + delay;
                // Defer all pending tasks of this source platform to the tail, ordered by retry time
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
                self.puppet_sync.lock().await.in_flight = false;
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
                let mxid =
                    fed.build_puppet_mxid(&task.member.client_name, &task.member.user_id);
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
        if let Some(me) = self.self_user_id.lock().await.as_deref() {
            if let Some((_, domain)) = me.rsplit_once(':') {
                if !domain.is_empty() {
                    return Some(domain.to_string());
                }
            }
        }
        let host = self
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

    fn share_handle(&self) -> Arc<Self> {
        Arc::new(Self {
            base_url: self.base_url.clone(),
            access_token: self.access_token.clone(),
            server_root: self.server_root.clone(),
            storage_path: self.storage_path.clone(),
            http: self.http.clone(),
            db: Arc::clone(&self.db),
            self_user_id: Arc::clone(&self.self_user_id),
            cached_media: Arc::clone(&self.cached_media),
            recent_received_reactions: Arc::clone(&self.recent_received_reactions),
            recent_sent_reactions: Arc::clone(&self.recent_sent_reactions),
            outgoing_reaction_users: Arc::clone(&self.outgoing_reaction_users),
            puppet_sent_reactions: Arc::clone(&self.puppet_sent_reactions),
            custom_puppet_cache: Arc::clone(&self.custom_puppet_cache),
            invalid_custom_puppet_tokens: Arc::clone(&self.invalid_custom_puppet_tokens),
            custom_puppet_message_creds: Arc::clone(&self.custom_puppet_message_creds),
            custom_puppet_sent_reactions: Arc::clone(&self.custom_puppet_sent_reactions),
            federation: Arc::clone(&self.federation),
            puppet_sync: Arc::clone(&self.puppet_sync),
            puppet_sync_wake: Arc::clone(&self.puppet_sync_wake),
            puppet_sync_drained: Arc::clone(&self.puppet_sync_drained),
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
        self.request_json_with_auth(&self.base_url, &self.access_token, method, path, body)
            .await
    }

    async fn request_json_with_auth(
        &self,
        base_url: &str,
        access_token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{base_url}{path}");
        let mut req = self.http.request(method, &url).bearer_auth(access_token);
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
        self.send_event_with_auth_retry(
            &self.base_url,
            &self.access_token,
            room_id,
            event_type,
            content,
        )
        .await
    }

    async fn send_event_with_auth_retry(
        &self,
        base_url: &str,
        access_token: &str,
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
                .request_json_with_auth(
                    base_url,
                    access_token,
                    reqwest::Method::PUT,
                    &path,
                    Some(content),
                )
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
        self.redact_event_with_auth_retry(&self.base_url, &self.access_token, room_id, event_id)
            .await
    }

    async fn redact_event_with_auth_retry(
        &self,
        base_url: &str,
        access_token: &str,
        room_id: &str,
        event_id: &str,
    ) -> Result<()> {
        let enc_room = percent_encode_segment(room_id);
        let enc_ev = percent_encode_segment(event_id);
        let txn_id = Uuid::new_v4().to_string();
        let path = format!("/_matrix/client/v3/rooms/{enc_room}/redact/{enc_ev}/{txn_id}");
        for attempt in 0..=2u8 {
            match self
                .request_json_with_auth(
                    base_url,
                    access_token,
                    reqwest::Method::PUT,
                    &path,
                    Some(&json!({})),
                )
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

    async fn upload_media_to_mxc(
        &self,
        media: &GenericMedia,
    ) -> Result<(String, String, u64)> {
        let filename = media.resolved_filename();
        let preferred_mime = media.resolved_mime_type();
        self.upload_url_to_mxc_with_auth(
            &self.base_url,
            &self.access_token,
            &media.url,
            Some(&preferred_mime),
            Some(&filename),
        )
        .await
    }

    async fn upload_url_to_mxc_with_auth(
        &self,
        base_url: &str,
        access_token: &str,
        url: &str,
        preferred_mime: Option<&str>,
        filename: Option<&str>,
    ) -> Result<(String, String, u64)> {
        let clean_name = filename.and_then(crate::clients::sanitize_filename);
        let preferred_clean = preferred_mime
            .map(|s| s.split(';').next().unwrap_or(s).trim())
            .filter(|s| !s.is_empty() && *s != "application/octet-stream");
        let cache_key = format!(
            "{base_url}|{url}|{}|{}",
            preferred_clean.unwrap_or(""),
            clean_name.as_deref().unwrap_or("")
        );
        if let Some(existing) = self.cached_media.lock().await.get(&cache_key).cloned() {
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
        let resp = self.http.get(url).send().await?;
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
            .or_else(|| {
                crate::utils::ffmpeg::sniff_media_mime(&bytes).map(ToOwned::to_owned)
            })
            .or_else(|| {
                clean_name
                    .as_deref()
                    .and_then(crate::clients::mime_from_filename)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let upload_url = match clean_name.as_deref() {
            Some(name) => format!(
                "{base_url}/_matrix/media/v3/upload?filename={}",
                percent_encode_segment(name)
            ),
            None => format!("{base_url}/_matrix/media/v3/upload"),
        };
        let res = self
            .http
            .post(&upload_url)
            .bearer_auth(access_token)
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
            .insert(cache_key, mxc.clone());
        Ok((mxc, content_type, byte_len))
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

    pub async fn transform_event(&self, room_id: &str, ev: &Value) -> Option<GenericMessage> {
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
        if self
            .get_federation()
            .await
            .is_some_and(|fed| fed.is_local_user(sender))
        {
            return None;
        }
        self.build_message(room_id, ev, true).await
    }

    /// Build a message from an event. `resolve_reply` fetches the replied-to
    /// event once; the replied message itself is built without resolving its
    /// own reply, so a reply chain cannot recurse or loop.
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
                if let Some((srv, media_id)) = mxc.strip_prefix("mxc://").and_then(|s| s.split_once('/')) {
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
        // /tag reads user_id_replied and /tietie reads user_name_replied; the
        // replied message already carries both, so no extra profile lookup.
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
}

fn extract_sticker_emoji(body: &str) -> Option<&str> {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 4 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_ascii()) {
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
        let react = ReactionEventContent::new(Annotation::new(target_id, emoji.to_string()));
        serialize_tietie_event(&react)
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

impl MatrixUserBotClient {
    /// Fetch one event of a room; used to fill the replied-to message.
    fn fetch_event<'a>(
        &'a self,
        room_id: &'a str,
        event_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Box<GenericMessage>>> + Send + 'a>>
    {
        Box::pin(async move {
            let path = format!(
                "/_matrix/client/v3/rooms/{}/event/{}",
                percent_encode_segment(room_id),
                percent_encode_segment(event_id)
            );
            let ev = self
                .request_json(reqwest::Method::GET, &path, None)
                .await
                .ok()?;
            self.build_message(room_id, &ev, false).await.map(Box::new)
        })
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
                                            if ev
                                                .pointer("/content/mx.rkm.tietie-bot.message")
                                                .is_some()
                                            {
                                                continue;
                                            }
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
                                            if poller
                                                .get_federation()
                                                .await
                                                .is_some_and(|fed| fed.is_local_user(sender))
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
                                        "m.room.member" => {
                                            let target_uid = ev
                                                .get("state_key")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            if target_uid.is_empty()
                                                || poller
                                                    .self_user_id
                                                    .lock()
                                                    .await
                                                    .as_deref()
                                                    .is_some_and(|me| me == target_uid)
                                                || poller
                                                    .get_federation()
                                                    .await
                                                    .is_some_and(|fed| fed.is_local_user(target_uid))
                                            {
                                                continue;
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
                                                (Some("join") | None, "leave" | "ban") => {
                                                    Some(ChatMembershipAction::Leave)
                                                }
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
                                                    .map(|u| poller.mxc_to_url(u));
                                                let _ = tx.send(ClientEvent::MemberChanged(
                                                    GenericChatMemberEvent {
                                                        member: GenericChatMember {
                                                            client_name: "matrix".to_string(),
                                                            chat_id: room_id.clone(),
                                                            user_id: target_uid.to_string(),
                                                            user_handle: Some(handle),
                                                            user_display_name: Some(display),
                                                            user_avatar_url: avatar,
                                                        },
                                                        action,
                                                    },
                                                ));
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
        // Prefer user-configured real Matrix self-puppet, then federated Matrix puppet;
        // bot/service messages always speak as the real Matrix bot account.
        let use_puppet = !message.is_service_message
            && message
                .bridged_message
                .as_ref()
                .is_some_and(|b| !b.is_service_message.unwrap_or(false) && !b.user_id.trim().is_empty());

        // 1. Prefer user-configured real Matrix self-puppet account (from puppet_v2)
        if use_puppet {
            if let Some(bridged) = message.bridged_message.as_ref() {
                if let Some(custom_puppet) = self
                    .get_custom_puppet_for_user(
                        &bridged.client_name,
                        &bridged.user_id,
                        &message.chat_id,
                    )
                    .await
                {
                    let mut puppet_text_no_media = message.text.clone();
                    let mut puppet_entities_no_media = message.entities.clone();
                    let mut puppet_prefix_no_media = message.bridging_prefix.clone();
                    let mut puppet_media_prefix_drop = message.media_bridging_prefix.clone();
                    apply_outgoing_prefixes(
                        &mut puppet_text_no_media,
                        &mut puppet_entities_no_media,
                        &mut puppet_prefix_no_media,
                        &mut puppet_media_prefix_drop,
                        None,
                        false,
                    );
                    let has_extra_text = !puppet_text_no_media.trim().is_empty();

                    let mut custom_media_id: Option<String> = None;
                    let mut custom_ok = true;
                    for (idx, media) in message.all_media().into_iter().enumerate() {
                        let filename = media.resolved_filename();
                        let preferred_mime = media.resolved_mime_type();
                        let mxc_res = match self
                            .upload_url_to_mxc_with_auth(
                                &custom_puppet.base_url,
                                &custom_puppet.access_token,
                                &media.url,
                                Some(&preferred_mime),
                                Some(&filename),
                            )
                            .await
                        {
                            Ok(res) => Ok(res),
                            Err(_) => self.upload_media_to_mxc(media).await,
                        };
                        if let Ok((mxc_uri, uploaded_mime, uploaded_size)) = mxc_res {
                            let media_reply = if idx == 0 && !has_extra_text {
                                message.message_id_replied.as_deref()
                            } else {
                                None
                            };
                            let (ev_type, media_content) = build_matrix_media_event_content(
                                media,
                                &mxc_uri,
                                Some(&uploaded_mime),
                                (uploaded_size > 0).then_some(uploaded_size),
                                media_reply,
                            );
                            match self
                                .send_event_with_auth_retry(
                                    &custom_puppet.base_url,
                                    &custom_puppet.access_token,
                                    &message.chat_id,
                                    ev_type,
                                    &media_content,
                                )
                                .await
                            {
                                Ok(ev_id) => {
                                    self.record_custom_puppet_message(
                                        &message.chat_id,
                                        &ev_id,
                                        &custom_puppet,
                                    )
                                    .await;
                                    if custom_media_id.is_none() {
                                        custom_media_id = Some(ev_id);
                                    }
                                }
                                Err(err) => {
                                    if is_matrix_invalid_token_error(&err) {
                                        self.mark_custom_puppet_token_invalid(
                                            &bridged.client_name,
                                            &bridged.user_id,
                                            &custom_puppet.raw_token,
                                        )
                                        .await;
                                    }
                                    tracing::warn!(
                                        "[MatrixUserBotClient] Custom puppet media send failed in {}, falling back: {err:#}",
                                        message.chat_id
                                    );
                                    custom_ok = false;
                                    break;
                                }
                            }
                        }
                    }

                    if custom_ok {
                        if let Some(media_ev_id) =
                            custom_media_id.as_ref().filter(|_| !has_extra_text)
                        {
                            return Ok(GenericMessage {
                                client_name: "matrix".to_string(),
                                chat_id: message.chat_id,
                                message_id: media_ev_id.clone(),
                                media_message_id: Some(media_ev_id.clone()),
                                text: String::new(),
                                user_id: custom_puppet.user_id.clone(),
                                user_handle: Some(custom_puppet.user_id.clone()),
                                user_display_name: Some(custom_puppet.user_id),
                                ..Default::default()
                            });
                        }

                        let (puppet_text, puppet_entities) = if custom_media_id.is_some() {
                            (puppet_text_no_media, puppet_entities_no_media)
                        } else {
                            let mut text_with_media_prefix = message.text.clone();
                            let mut entities_with_media_prefix = message.entities.clone();
                            let mut prefix_copy = message.bridging_prefix.clone();
                            let mut media_prefix_copy = message.media_bridging_prefix.clone();
                            apply_outgoing_prefixes(
                                &mut text_with_media_prefix,
                                &mut entities_with_media_prefix,
                                &mut prefix_copy,
                                &mut media_prefix_copy,
                                None,
                                true,
                            );
                            (text_with_media_prefix, entities_with_media_prefix)
                        };

                        let (text_ev_type, text_content) = build_matrix_text_event_content(
                            &puppet_text,
                            puppet_entities.as_deref(),
                            message.message_id_replied.as_deref(),
                        );
                        match self
                            .send_event_with_auth_retry(
                                &custom_puppet.base_url,
                                &custom_puppet.access_token,
                                &message.chat_id,
                                text_ev_type,
                                &text_content,
                            )
                            .await
                        {
                            Ok(event_id) => {
                                self.record_custom_puppet_message(
                                    &message.chat_id,
                                    &event_id,
                                    &custom_puppet,
                                )
                                .await;
                                return Ok(GenericMessage {
                                    client_name: "matrix".to_string(),
                                    chat_id: message.chat_id,
                                    message_id: event_id,
                                    media_message_id: custom_media_id,
                                    text: puppet_text,
                                    user_id: custom_puppet.user_id.clone(),
                                    user_handle: Some(custom_puppet.user_id.clone()),
                                    user_display_name: Some(custom_puppet.user_id),
                                    ..Default::default()
                                });
                            }
                            Err(err) => {
                                if is_matrix_invalid_token_error(&err) {
                                    self.mark_custom_puppet_token_invalid(
                                        &bridged.client_name,
                                        &bridged.user_id,
                                        &custom_puppet.raw_token,
                                    )
                                    .await;
                                }
                                tracing::warn!(
                                    "[MatrixUserBotClient] Custom puppet send failed in {}, falling back: {err:#}",
                                    message.chat_id
                                );
                                self.custom_puppet_cache.lock().await.remove(&(
                                    bridged.client_name.clone(),
                                    bridged.user_id.clone(),
                                    message.chat_id.clone(),
                                ));
                            }
                        }
                    } else {
                        self.custom_puppet_cache.lock().await.remove(&(
                            bridged.client_name.clone(),
                            bridged.user_id.clone(),
                            message.chat_id.clone(),
                        ));
                    }
                }
            }
        }

        // 2. Otherwise use federated Matrix puppet homeserver
        if use_puppet {
            if let (Some(fed), Some(bridged)) =
                (self.get_federation().await, message.bridged_message.as_ref())
            {
                let puppet_input = puppet_profile_from_message(bridged);
                let via = self.via_server_name().await;

                // Compute puppet text without redundant media placeholders (`[图片]` etc.),
                // since the media event itself already shows who sent it.
                let mut puppet_text_no_media = message.text.clone();
                let mut puppet_entities_no_media = message.entities.clone();
                let mut puppet_prefix_no_media = message.bridging_prefix.clone();
                let mut puppet_media_prefix_drop = message.media_bridging_prefix.clone();
                apply_outgoing_prefixes(
                    &mut puppet_text_no_media,
                    &mut puppet_entities_no_media,
                    &mut puppet_prefix_no_media,
                    &mut puppet_media_prefix_drop,
                    None,
                    false,
                );
                let has_extra_text = !puppet_text_no_media.trim().is_empty();

                let mut puppet_media_sent: Option<(String, String)> = None;
                let mut puppet_ok = true;
                for (idx, media) in message.all_media().into_iter().enumerate() {
                    let filename = media.resolved_filename();
                    let resolved_mime = media.resolved_mime_type();
                    let mxc_res = fed
                        .register_proxied_media_with_filename(
                            &media.url,
                            &resolved_mime,
                            Some(&filename),
                        )
                        .await;
                    if let Ok(mxc_uri) = mxc_res {
                        let media_reply = if idx == 0 && !has_extra_text {
                            message.message_id_replied.as_deref()
                        } else {
                            None
                        };
                        let (ev_type, media_content) = build_matrix_media_event_content(
                            media,
                            &mxc_uri,
                            Some(&resolved_mime),
                            None,
                            media_reply,
                        );
                        match fed
                            .send_puppet_event(
                                &message.chat_id,
                                &puppet_input,
                                ev_type,
                                media_content,
                                via.as_deref(),
                                Some(self.make_invite_callback()),
                            )
                            .await
                        {
                            Ok((ev_id, mxid)) => {
                                if puppet_media_sent.is_none() {
                                    puppet_media_sent = Some((ev_id, mxid));
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "[MatrixUserBotClient] Puppet media send failed in {}, falling back to bot user: {err:#}",
                                    message.chat_id
                                );
                                puppet_ok = false;
                                break;
                            }
                        }
                    }
                }

                if puppet_ok {
                    if let Some((media_ev_id, puppet_mxid)) =
                        puppet_media_sent.as_ref().filter(|_| !has_extra_text)
                    {
                        let formatted_name = fed.format_puppet_displayname(
                            &puppet_input.source_client,
                            &puppet_input.displayname,
                        );
                        return Ok(GenericMessage {
                            client_name: "matrix".to_string(),
                            chat_id: message.chat_id,
                            message_id: media_ev_id.clone(),
                            media_message_id: Some(media_ev_id.clone()),
                            text: String::new(),
                            user_id: puppet_mxid.clone(),
                            user_handle: Some(puppet_mxid.clone()),
                            user_display_name: Some(formatted_name),
                            ..Default::default()
                        });
                    }

                    let (puppet_text, puppet_entities) = if puppet_media_sent.is_some() {
                        (puppet_text_no_media, puppet_entities_no_media)
                    } else {
                        let mut text_with_media_prefix = message.text.clone();
                        let mut entities_with_media_prefix = message.entities.clone();
                        let mut prefix_copy = message.bridging_prefix.clone();
                        let mut media_prefix_copy = message.media_bridging_prefix.clone();
                        apply_outgoing_prefixes(
                            &mut text_with_media_prefix,
                            &mut entities_with_media_prefix,
                            &mut prefix_copy,
                            &mut media_prefix_copy,
                            None,
                            true,
                        );
                        (text_with_media_prefix, entities_with_media_prefix)
                    };

                    let (text_ev_type, text_content) = build_matrix_text_event_content(
                        &puppet_text,
                        puppet_entities.as_deref(),
                        message.message_id_replied.as_deref(),
                    );
                    match fed
                        .send_puppet_event(
                            &message.chat_id,
                            &puppet_input,
                            text_ev_type,
                            text_content,
                            via.as_deref(),
                            Some(self.make_invite_callback()),
                        )
                        .await
                    {
                        Ok((event_id, puppet_mxid)) => {
                            let formatted_name = fed.format_puppet_displayname(
                                &puppet_input.source_client,
                                &puppet_input.displayname,
                            );
                            return Ok(GenericMessage {
                                client_name: "matrix".to_string(),
                                chat_id: message.chat_id,
                                message_id: event_id,
                                media_message_id: puppet_media_sent.map(|(ev_id, _)| ev_id),
                                text: puppet_text,
                                user_id: puppet_mxid.clone(),
                                user_handle: Some(puppet_mxid),
                                user_display_name: Some(formatted_name),
                                ..Default::default()
                            });
                        }
                        Err(err) => {
                            tracing::warn!(
                                "[MatrixUserBotClient] Puppet send failed in {}, falling back to bot user: {err:#}",
                                message.chat_id
                            );
                        }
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

        let mut media_message_id = None;
        for media in message.all_media() {
            if let Ok((mxc_uri, uploaded_mime, uploaded_size)) = self.upload_media_to_mxc(media).await {
                let (ev_type, content) = build_matrix_media_event_content(
                    media,
                    &mxc_uri,
                    Some(&uploaded_mime),
                    (uploaded_size > 0).then_some(uploaded_size),
                    None,
                );
                let ev_id = self
                    .send_event_with_retry(&message.chat_id, ev_type, &content)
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
        let message_id = self
            .send_event_with_retry(&message.chat_id, text_ev_type, &text_content)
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
        let use_puppet = !message.is_service_message
            && message
                .bridged_message
                .as_ref()
                .is_some_and(|b| !b.is_service_message.unwrap_or(false) && !b.user_id.trim().is_empty());

        // 1. If the original message was sent via a user-configured Matrix self-puppet, edit with it.
        if use_puppet {
            let custom_puppet = self
                .custom_puppet_message_creds
                .lock()
                .await
                .get(&(message.chat_id.clone(), message.message_id.clone()))
                .cloned();
            if let Some(custom_puppet) = custom_puppet {
                let mut puppet_text = message.text.clone();
                let mut puppet_entities = message.entities.clone();
                let mut puppet_prefix = message.bridging_prefix.clone();
                let mut puppet_media_prefix = message.media_bridging_prefix.clone();
                let include_media_prefix = message.media.is_none();
                apply_outgoing_prefixes(
                    &mut puppet_text,
                    &mut puppet_entities,
                    &mut puppet_prefix,
                    &mut puppet_media_prefix,
                    None,
                    include_media_prefix,
                );
                if message.media_message_id.as_deref() == Some(message.message_id.as_str()) {
                    if puppet_text.trim().is_empty() {
                        return Ok(());
                    }
                    let (ev_type, reply_content) = build_matrix_text_event_content(
                        &puppet_text,
                        puppet_entities.as_deref(),
                        Some(&message.message_id),
                    );
                    match self
                        .send_event_with_auth_retry(
                            &custom_puppet.base_url,
                            &custom_puppet.access_token,
                            &message.chat_id,
                            ev_type,
                            &reply_content,
                        )
                        .await
                    {
                        Ok(_) => return Ok(()),
                        Err(err) => {
                            tracing::warn!(
                                "[MatrixUserBotClient] Custom puppet caption reply failed in {}, falling back: {err:#}",
                                message.chat_id
                            );
                        }
                    }
                } else {
                    let (ev_type, content) = build_matrix_edit_event_content(
                        &message.message_id,
                        &puppet_text,
                        puppet_entities.as_deref(),
                    );
                    match self
                        .send_event_with_auth_retry(
                            &custom_puppet.base_url,
                            &custom_puppet.access_token,
                            &message.chat_id,
                            ev_type,
                            &content,
                        )
                        .await
                    {
                        Ok(_) => return Ok(()),
                        Err(err) => {
                            tracing::warn!(
                                "[MatrixUserBotClient] Custom puppet edit failed in {}, falling back: {err:#}",
                                message.chat_id
                            );
                        }
                    }
                }
            }
        }

        if use_puppet {
            if let (Some(fed), Some(bridged)) =
                (self.get_federation().await, message.bridged_message.as_ref())
            {
                let puppet_input = puppet_profile_from_message(bridged);
                let via = self.via_server_name().await;
                let mut puppet_text = message.text.clone();
                let mut puppet_entities = message.entities.clone();
                let mut puppet_prefix = message.bridging_prefix.clone();
                let mut puppet_media_prefix = message.media_bridging_prefix.clone();
                let include_media_prefix = message.media.is_none();
                apply_outgoing_prefixes(
                    &mut puppet_text,
                    &mut puppet_entities,
                    &mut puppet_prefix,
                    &mut puppet_media_prefix,
                    None,
                    include_media_prefix,
                );

                // If the original puppet message only sent a media event without a text event,
                // avoid replacing the media event with m.text; send a reply caption if non-empty.
                if message.media_message_id.as_deref() == Some(message.message_id.as_str()) {
                    if puppet_text.trim().is_empty() {
                        return Ok(());
                    }
                    let (ev_type, reply_content) = build_matrix_text_event_content(
                        &puppet_text,
                        puppet_entities.as_deref(),
                        Some(&message.message_id),
                    );
                    match fed
                        .send_puppet_event(
                            &message.chat_id,
                            &puppet_input,
                            ev_type,
                            reply_content,
                            via.as_deref(),
                            Some(self.make_invite_callback()),
                        )
                        .await
                    {
                        Ok(_) => return Ok(()),
                        Err(err) => {
                            tracing::warn!(
                                "[MatrixUserBotClient] Puppet caption reply failed in {}, falling back to bot user: {err:#}",
                                message.chat_id
                            );
                        }
                    }
                } else {
                    let (_, new_content) = build_matrix_text_event_content(
                        &puppet_text,
                        puppet_entities.as_deref(),
                        None,
                    );
                    match fed
                        .edit_puppet_message(
                            &message.chat_id,
                            &puppet_input,
                            &message.message_id,
                            new_content,
                            via.as_deref(),
                            Some(self.make_invite_callback()),
                        )
                        .await
                    {
                        Ok(_) => return Ok(()),
                        Err(err) => {
                            tracing::warn!(
                                "[MatrixUserBotClient] Puppet edit failed in {}, falling back to bot user: {err:#}",
                                message.chat_id
                            );
                        }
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
        let (ev_type, content) = build_matrix_edit_event_content(
            &message.message_id,
            &message.text,
            message.entities.as_deref(),
        );
        self.send_event_with_retry(&message.chat_id, ev_type, &content)
            .await?;
        Ok(())
    }

    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        // 1. Prefer user-configured Matrix self-puppet account for reactions
        if let Some(uid) = reaction.user_id.as_deref().filter(|s| !s.is_empty()) {
            let pkey = format!("{}|{}|{}", reaction.message_id, reaction.reaction, uid);
            if reaction.is_retracted.unwrap_or(false) {
                if let Some((custom_puppet, ev_id)) = self
                    .custom_puppet_sent_reactions
                    .lock()
                    .await
                    .remove(&pkey)
                {
                    if let Err(err) = self
                        .redact_event_with_auth_retry(
                            &custom_puppet.base_url,
                            &custom_puppet.access_token,
                            &reaction.chat_id,
                            &ev_id,
                        )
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
                    match self
                        .send_event_with_auth_retry(
                            &custom_puppet.base_url,
                            &custom_puppet.access_token,
                            &reaction.chat_id,
                            ev_type,
                            &content,
                        )
                        .await
                    {
                        Ok(ev_id) => {
                            self.custom_puppet_sent_reactions
                                .lock()
                                .await
                                .insert(pkey, (custom_puppet, ev_id));
                            return Ok(());
                        }
                        Err(err) => {
                            if let Some(me) = err.downcast_ref::<MatrixApiError>() {
                                if me.errcode == "M_DUPLICATE_ANNOTATION" {
                                    return Ok(());
                                }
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
                    if let Some((mxid, ev_id)) = self.puppet_sent_reactions.lock().await.remove(&pkey)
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
                            self.puppet_sent_reactions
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

        let (ev_type, content) =
            build_matrix_reaction_event_content(&reaction.message_id, &reaction.reaction);
        match self
            .send_event_with_retry(&reaction.chat_id, ev_type, &content)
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

    async fn get_chat_members(&self, chat_id: &str) -> Result<Option<Vec<GenericChatMember>>> {
        let enc_room = percent_encode_segment(chat_id);
        let Ok(v) = self
            .request_json(
                reqwest::Method::GET,
                &format!("/_matrix/client/v3/rooms/{enc_room}/joined_members"),
                None,
            )
            .await
        else {
            return Ok(None);
        };
        let Some(joined) = v.get("joined").and_then(|j| j.as_object()) else {
            return Ok(None);
        };
        let self_uid = self.self_user_id.lock().await.clone();
        let fed = self.get_federation().await;
        let mut out = Vec::new();
        for (uid, info) in joined {
            if self_uid.as_deref() == Some(uid.as_str()) {
                continue;
            }
            if fed.as_ref().is_some_and(|f| f.is_local_user(uid)) {
                continue;
            }
            let handle = uid
                .trim_start_matches('@')
                .split(':')
                .next()
                .unwrap_or(uid)
                .to_string();
            let display = info
                .get("display_name")
                .and_then(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| handle.clone());
            let avatar = info
                .get("avatar_url")
                .and_then(|x| x.as_str())
                .map(|u| self.mxc_to_url(u));
            out.push(GenericChatMember {
                client_name: "matrix".to_string(),
                chat_id: chat_id.to_string(),
                user_id: uid.clone(),
                user_handle: Some(handle),
                user_display_name: Some(display),
                user_avatar_url: avatar,
            });
        }
        if out.is_empty() {
            Ok(None)
        } else {
            Ok(Some(out))
        }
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
