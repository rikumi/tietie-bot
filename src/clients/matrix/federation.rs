use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use ruma_common::api::{OutgoingResponse, OutgoingResponseExt};
use ruma_common::{MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedMxcUri, OwnedServerName};
use ruma_events::room::member::{MembershipState, RoomMemberEventContent};
use ruma_events::room::message::{ReplacementMetadata, RoomMessageEventContent};
use ruma_events::StaticEventContent;
use ruma_federation_api::authorization::get_event_authorization;
use ruma_federation_api::backfill::get_backfill;
use ruma_federation_api::discovery::discover_homeserver;
use ruma_federation_api::event::{get_event, get_missing_events, get_room_state, get_room_state_ids};
use ruma_federation_api::query::get_profile_information;
use ruma_federation_api::transactions::send_transaction_message;
use serde_json::value::RawValue as RawJsonValue;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::config::MatrixFederationConfig;
use crate::db::Database;
use self::signing::{
    canonical_json_bytes, now_millis, pct_encode, SigningKeyManager, SUPPORTED_ROOM_VERSIONS,
};
use self::state::{
    extract_joined_remote_servers, resolve_room_state_v2, select_auth_events,
    server_name_from_room_id,
};
use crate::db::matrix_federation::{
    extract_event_id_ref, FedPuppetMembership, FedPuppetRecord, FedRoomMeta, FederationStore,
};

fn ruma_outgoing_to_json<R: OutgoingResponse>(resp: R) -> Result<Value> {
    let http_resp = resp
        .try_into_http_response::<Vec<u8>>()
        .map_err(|e| anyhow!("failed to serialize ruma federation response: {e}"))?;
    serde_json::from_slice(http_resp.body())
        .context("failed to parse serialized ruma federation response as JSON")
}

fn value_to_raw_json(val: &Value) -> Result<Box<RawJsonValue>> {
    RawJsonValue::from_string(serde_json::to_string(val)?)
        .context("failed to encode JSON value as RawJsonValue")
}

fn now_matrix_ts() -> MilliSecondsSinceUnixEpoch {
    MilliSecondsSinceUnixEpoch(
        (now_millis().max(0) as u64)
            .min((1u64 << 53) - 1)
            .try_into()
            .unwrap_or_default(),
    )
}

pub type InviteCallback<'a> =
    Box<dyn FnOnce(String, String) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + 'a>;

#[derive(Debug, Clone)]
pub struct PuppetProfileInput {
    pub source_client: String,
    pub source_user_id: String,
    pub displayname: String,
    pub avatar_url: Option<String>,
}

pub struct MatrixFederationServer {
    pub config: MatrixFederationConfig,
    pub store: FederationStore,
    pub keys: Arc<SigningKeyManager>,
    pub http: reqwest::Client,
    room_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl MatrixFederationServer {
    pub async fn new(
        config: MatrixFederationConfig,
        db: Database,
        http: reqwest::Client,
    ) -> Result<Arc<Self>> {
        if config.server_name.trim().is_empty() {
            return Err(anyhow!("matrix.federation.serverName must not be empty"));
        }
        let store = FederationStore::new(db);
        store.init().await?;
        let key_path = Path::new(&config.signing_key_path);
        let keys = SigningKeyManager::load_or_generate(
            config.server_name.clone(),
            key_path,
            config.key_version.clone(),
            store.clone(),
            http.clone(),
            config.notary_servers.clone(),
        )?;
        Ok(Arc::new(Self {
            config,
            store,
            keys,
            http,
            room_locks: Mutex::new(HashMap::new()),
        }))
    }

    async fn room_lock(&self, room_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.room_locks.lock().await;
        guard
            .entry(room_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn server_name(&self) -> &str {
        &self.config.server_name
    }

    pub fn well_known_server_json(&self) -> Value {
        let target = self
            .config
            .delegate_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}:443", self.config.server_name));
        OwnedServerName::try_from(target.as_str())
            .ok()
            .and_then(|server| ruma_outgoing_to_json(discover_homeserver::Response::new(server)).ok())
            .unwrap_or_else(|| json!({ "m.server": target }))
    }

    fn owned_server_name(&self) -> Result<OwnedServerName> {
        OwnedServerName::try_from(self.server_name())
            .map_err(|e| anyhow!("invalid federation server_name {}: {e}", self.server_name()))
    }

    pub fn is_local_user(&self, mxid: &str) -> bool {
        mxid.rsplit_once(':')
            .is_some_and(|(_, domain)| domain == self.config.server_name)
    }

    pub fn build_puppet_mxid(&self, source_client: &str, source_user_id: &str) -> String {
        let prefix = if self.config.user_prefix.is_empty() {
            "_tietie_"
        } else {
            &self.config.user_prefix
        };
        let clean_client: String = source_client
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let clean_uid: String = source_user_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '=' | '-'))
            .map(|c| c.to_ascii_lowercase())
            .collect();

        let localpart = if clean_uid == source_user_id.to_ascii_lowercase()
            && !clean_uid.is_empty()
            && clean_uid.len() <= 48
        {
            format!("{prefix}{clean_client}_{clean_uid}")
        } else {
            let mut hasher = Sha256::new();
            hasher.update(source_client.as_bytes());
            hasher.update(b":");
            hasher.update(source_user_id.as_bytes());
            let hash = hex::encode(&hasher.finalize()[..8]);
            let stem: String = clean_uid.chars().take(24).collect();
            if stem.is_empty() {
                format!("{prefix}{clean_client}_{hash}")
            } else {
                format!("{prefix}{clean_client}_{stem}_{hash}")
            }
        };
        format!("@{localpart}:{}", self.config.server_name)
    }

    pub async fn register_proxied_media(
        &self,
        source_url: &str,
        content_type: &str,
    ) -> Result<String> {
        self.register_proxied_media_with_filename(source_url, content_type, None)
            .await
    }

    pub async fn register_proxied_media_with_filename(
        &self,
        source_url: &str,
        content_type: &str,
        filename: Option<&str>,
    ) -> Result<String> {
        let mut hasher = Sha256::new();
        hasher.update(source_url.as_bytes());
        let digest = hasher.finalize();
        let media_id = hex::encode(&digest[..12]);
        let clean_name = filename.and_then(crate::clients::sanitize_filename);
        let declared = content_type
            .split(';')
            .next()
            .unwrap_or(content_type)
            .trim();
        let mime = if !declared.is_empty() && declared != "application/octet-stream" {
            declared
        } else {
            clean_name
                .as_deref()
                .and_then(crate::clients::mime_from_filename)
                .unwrap_or("application/octet-stream")
        };
        self.store
            .register_media(&media_id, source_url, mime, clean_name.as_deref())
            .await?;
        Ok(format!("mxc://{}/{media_id}", self.config.server_name))
    }

    pub async fn serve_federation_media(&self, media_id: &str) -> Result<(String, Vec<u8>)> {
        let Some(rec) = self.store.get_media(media_id).await? else {
            return Err(anyhow!("media not found: {media_id}"));
        };
        let (bytes, resolved_mime) = if let Some(rest) = rec.source_url.strip_prefix("data:") {
            let (meta, payload) = rest
                .split_once(',')
                .ok_or_else(|| anyhow!("invalid data URL in fed_media"))?;
            let mime = meta
                .split(';')
                .next()
                .filter(|s| !s.is_empty() && *s != "application/octet-stream")
                .unwrap_or(&rec.content_type)
                .to_string();
            let decoded = if meta.ends_with(";base64") {
                base64::engine::general_purpose::STANDARD.decode(payload)?
            } else {
                payload.as_bytes().to_vec()
            };
            (decoded, mime)
        } else {
            let resp = self
                .http
                .get(&rec.source_url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .with_context(|| format!("failed to fetch upstream media {}", rec.source_url))?;
            if !resp.status().is_success() {
                return Err(anyhow!(
                    "upstream media fetch returned HTTP {}",
                    resp.status()
                ));
            }
            let upstream_mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                .filter(|s| !s.is_empty() && s != "application/octet-stream");
            let bytes = resp.bytes().await?.to_vec();
            let stored_mime = (!rec.content_type.trim().is_empty()
                && rec.content_type.trim() != "application/octet-stream")
                .then(|| rec.content_type.trim().to_string());
            let mime = upstream_mime
                .or(stored_mime)
                .or_else(|| {
                    crate::utils::ffmpeg::sniff_media_mime(&bytes).map(ToOwned::to_owned)
                })
                .or_else(|| {
                    rec.filename
                        .as_deref()
                        .and_then(crate::clients::mime_from_filename)
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| "application/octet-stream".to_string());
            (bytes, mime)
        };

        let disposition = match rec.filename.as_deref().and_then(crate::clients::sanitize_filename) {
            Some(name) => {
                let ascii_fallback: String = name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | ';') {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let encoded = pct_encode(&name);
                format!(
                    "inline; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}"
                )
            }
            None => "inline".to_string(),
        };

        let boundary = format!("tietie_fed_{}", Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(bytes.len() + 256);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: application/json\r\n\r\n{{}}\r\n--{boundary}\r\nContent-Type: {resolved_mime}\r\nContent-Disposition: {disposition}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        Ok((boundary, body))
    }

    pub fn format_puppet_displayname(&self, source_client: &str, raw_name: &str) -> String {
        let base = raw_name.trim();
        let lower = source_client.to_ascii_lowercase();
        let platform_label = match lower.as_str() {
            "telegram" => "Telegram",
            "discord" | "discord-bot" => "Discord",
            "twitter" => "Twitter",
            "matrix" => "Matrix",
            other => other,
        };
        let suffix = self
            .config
            .displayname_suffix
            .replace("{platform}", platform_label);
        if suffix.is_empty() || base.ends_with(&suffix) {
            base.to_string()
        } else {
            format!("{base}{suffix}")
        }
    }

    pub async fn ensure_puppet_record(
        &self,
        input: &PuppetProfileInput,
    ) -> Result<FedPuppetRecord> {
        let existing = self
            .store
            .get_puppet_by_source(&input.source_client, &input.source_user_id)
            .await?;
        let mxid = existing
            .as_ref()
            .map(|r| r.mxid.clone())
            .unwrap_or_else(|| self.build_puppet_mxid(&input.source_client, &input.source_user_id));
        let formatted_displayname =
            self.format_puppet_displayname(&input.source_client, &input.displayname);

        let avatar_mxc = match &input.avatar_url {
            Some(url) if !url.trim().is_empty() => {
                if let Some(prev) = &existing {
                    if prev.avatar_source_url.as_deref() == Some(url.as_str())
                        && prev.avatar_mxc.is_some()
                    {
                        prev.avatar_mxc.clone()
                    } else if url.starts_with("mxc://") {
                        Some(url.clone())
                    } else {
                        Some(self.register_proxied_media(url, "image/jpeg").await?)
                    }
                } else if url.starts_with("mxc://") {
                    Some(url.clone())
                } else {
                    Some(self.register_proxied_media(url, "image/jpeg").await?)
                }
            }
            _ => existing.as_ref().and_then(|r| r.avatar_mxc.clone()),
        };

        let record = FedPuppetRecord {
            source_client: input.source_client.clone(),
            source_user_id: input.source_user_id.clone(),
            mxid,
            displayname: Some(formatted_displayname),
            avatar_source_url: input.avatar_url.clone(),
            avatar_mxc,
        };
        self.store.upsert_puppet(&record).await?;
        Ok(record)
    }

    pub async fn signed_federation_request(
        &self,
        destination: &str,
        method: reqwest::Method,
        uri: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response> {
        let base = self.keys.resolve_server_base_url(destination).await;
        let full_url = format!("{base}{uri}");
        let auth = self
            .keys
            .sign_x_matrix_header(method.as_str(), uri, destination, body)?;

        let mut req = self
            .http
            .request(method, &full_url)
            .header(reqwest::header::AUTHORIZATION, auth)
            .timeout(Duration::from_secs(20));

        if let Some(val) = body {
            let raw_bytes = canonical_json_bytes(val)?;
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(raw_bytes);
        }

        req.send()
            .await
            .with_context(|| format!("federation request to {destination}{uri} failed"))
    }

    pub async fn ensure_puppet_joined(
        &self,
        room_id: &str,
        input: &PuppetProfileInput,
        via_server: Option<&str>,
        invite_cb: Option<InviteCallback<'_>>,
    ) -> Result<FedPuppetRecord> {
        let puppet = self.ensure_puppet_record(input).await?;
        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;

        let room_exists = self.store.get_room(room_id).await?.is_some();
        let existing_mem = self
            .store
            .get_puppet_membership(&puppet.mxid, room_id)
            .await?;

        if room_exists
            && existing_mem
                .as_ref()
                .is_some_and(|m| m.membership == "join")
        {
            let mem = existing_mem.expect("checked is_some");
            if mem.last_displayname != puppet.displayname || mem.last_avatar_mxc != puppet.avatar_mxc
            {
                let mut member_content = RoomMemberEventContent::new(MembershipState::Join);
                member_content.displayname = puppet.displayname.clone();
                member_content.avatar_url = puppet.avatar_mxc.as_deref().map(OwnedMxcUri::from);
                let content = serde_json::to_value(&member_content)?;
                if let Err(err) = self
                    .build_and_send_pdu_locked(
                        room_id,
                        &puppet.mxid,
                        RoomMemberEventContent::TYPE,
                        Some(&puppet.mxid),
                        content,
                        None,
                    )
                    .await
                {
                    tracing::warn!(
                        "[MatrixFed] failed to update puppet profile in {room_id}: {err}"
                    );
                } else {
                    let _ = self
                        .store
                        .upsert_puppet_membership(&FedPuppetMembership {
                            mxid: puppet.mxid.clone(),
                            room_id: room_id.to_string(),
                            membership: "join".to_string(),
                            last_displayname: puppet.displayname.clone(),
                            last_avatar_mxc: puppet.avatar_mxc.clone(),
                        })
                        .await;
                }
            }
            return Ok(puppet);
        }

        let target_server = if let Some(via) = via_server {
            via.to_string()
        } else if let Some(room) = self.store.get_room(room_id).await? {
            if !room.origin_server.is_empty() {
                room.origin_server
            } else {
                server_name_from_room_id(room_id)
                    .ok_or_else(|| anyhow!("cannot determine target server for {room_id}"))?
            }
        } else {
            server_name_from_room_id(room_id)
                .ok_or_else(|| anyhow!("cannot determine target server for {room_id}"))?
        };

        let ver_query: String = SUPPORTED_ROOM_VERSIONS
            .iter()
            .map(|v| format!("ver={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let make_join_uri = format!(
            "/_matrix/federation/v1/make_join/{}/{}?{ver_query}",
            pct_encode(room_id),
            pct_encode(&puppet.mxid)
        );

        let mut resp = self
            .signed_federation_request(&target_server, reqwest::Method::GET, &make_join_uri, None)
            .await?;

        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            if let Some(cb) = invite_cb {
                cb(room_id.to_string(), puppet.mxid.clone()).await?;
                resp = self
                    .signed_federation_request(
                        &target_server,
                        reqwest::Method::GET,
                        &make_join_uri,
                        None,
                    )
                    .await?;
                if resp.status() == reqwest::StatusCode::FORBIDDEN {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    resp = self
                        .signed_federation_request(
                            &target_server,
                            reqwest::Method::GET,
                            &make_join_uri,
                            None,
                        )
                        .await?;
                }
            }
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("make_join failed ({status}): {text}"));
        }

        let make_join_json: Value = resp.json().await?;
        let room_version = make_join_json
            .get("room_version")
            .and_then(|v| v.as_str())
            .unwrap_or("10")
            .to_string();
        let mut join_event = make_join_json
            .get("event")
            .cloned()
            .ok_or_else(|| anyhow!("make_join response missing event"))?;

        if let Some(obj) = join_event.as_object_mut() {
            obj.insert("origin".to_string(), json!(self.server_name()));
            obj.insert("origin_server_ts".to_string(), json!(now_millis()));
            if let Some(content) = obj.get_mut("content").and_then(|v| v.as_object_mut()) {
                content.insert("membership".to_string(), json!("join"));
                if let Some(name) = &puppet.displayname {
                    content.insert("displayname".to_string(), json!(name));
                }
                if let Some(av) = &puppet.avatar_mxc {
                    content.insert("avatar_url".to_string(), json!(av));
                }
            }
        }

        let join_event_id = self.keys.hash_and_sign_pdu(&mut join_event, &room_version)?;
        let send_join_uri = format!(
            "/_matrix/federation/v2/send_join/{}/{}?omit_members=false",
            pct_encode(room_id),
            pct_encode(&join_event_id)
        );

        let send_resp = self
            .signed_federation_request(
                &target_server,
                reqwest::Method::PUT,
                &send_join_uri,
                Some(&join_event),
            )
            .await?;

        if !send_resp.status().is_success() {
            let status = send_resp.status();
            let text = send_resp.text().await.unwrap_or_default();
            return Err(anyhow!("send_join failed ({status}): {text}"));
        }

        let send_join_val: Value = send_resp.json().await?;
        let body_obj = if let Some(arr) = send_join_val.as_array() {
            arr.get(1).cloned().unwrap_or(send_join_val)
        } else {
            send_join_val
        };

        let mut new_state: HashMap<(String, String), String> = self
            .store
            .get_room_state(room_id)
            .await
            .unwrap_or_default();
        let mut max_depth = join_event.get("depth").and_then(|v| v.as_i64()).unwrap_or(0);

        if let Some(auth_chain) = body_obj.get("auth_chain").and_then(|v| v.as_array()) {
            for ev in auth_chain {
                if let Ok(eid) = self.keys.compute_event_id(ev, &room_version) {
                    let _ = self.store.save_event(&eid, room_id, ev).await;
                    if let Some(d) = ev.get("depth").and_then(|v| v.as_i64()) {
                        max_depth = max_depth.max(d);
                    }
                }
            }
        }

        if let Some(state_list) = body_obj.get("state").and_then(|v| v.as_array()) {
            for ev in state_list {
                if let Ok(eid) = self.keys.compute_event_id(ev, &room_version) {
                    let _ = self.store.save_event(&eid, room_id, ev).await;
                    if let (Some(et), Some(sk)) = (
                        ev.get("type").and_then(|v| v.as_str()),
                        ev.get("state_key").and_then(|v| v.as_str()),
                    ) {
                        new_state.insert((et.to_string(), sk.to_string()), eid);
                    }
                    if let Some(d) = ev.get("depth").and_then(|v| v.as_i64()) {
                        max_depth = max_depth.max(d);
                    }
                }
            }
        }

        let final_join_event = body_obj.get("event").cloned().unwrap_or(join_event);
        let final_join_id = self
            .keys
            .compute_event_id(&final_join_event, &room_version)
            .unwrap_or(join_event_id);
        self.store
            .save_event(&final_join_id, room_id, &final_join_event)
            .await?;
        new_state.insert(
            ("m.room.member".to_string(), puppet.mxid.clone()),
            final_join_id.clone(),
        );

        let mut extremities = self
            .store
            .get_room(room_id)
            .await?
            .map(|r| r.latest_extremities)
            .unwrap_or_default();
        if let Some(prevs) = final_join_event.get("prev_events").and_then(|v| v.as_array()) {
            let prev_set: HashSet<String> = prevs.iter().filter_map(extract_event_id_ref).collect();
            extremities.retain(|e| !prev_set.contains(e));
        }
        if !extremities.contains(&final_join_id) {
            extremities.push(final_join_id.clone());
        }

        self.store.set_room_state(room_id, &new_state).await?;
        self.store
            .upsert_room(&FedRoomMeta {
                room_id: room_id.to_string(),
                room_version,
                latest_extremities: extremities,
                max_depth,
                origin_server: target_server,
                tombstone_replacement: None,
            })
            .await?;

        self.store
            .upsert_puppet_membership(&FedPuppetMembership {
                mxid: puppet.mxid.clone(),
                room_id: room_id.to_string(),
                membership: "join".to_string(),
                last_displayname: puppet.displayname.clone(),
                last_avatar_mxc: puppet.avatar_mxc.clone(),
            })
            .await?;

        Ok(puppet)
    }

    pub async fn leave_room(&self, room_id: &str, mxid: &str) -> Result<String> {
        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;

        let room = self
            .store
            .get_room(room_id)
            .await?
            .ok_or_else(|| anyhow!("unknown federation room {room_id}"))?;
        let target_server = if !room.origin_server.is_empty() {
            room.origin_server.clone()
        } else {
            server_name_from_room_id(room_id)
                .ok_or_else(|| anyhow!("cannot determine target server for {room_id}"))?
        };

        let make_leave_uri = format!(
            "/_matrix/federation/v1/make_leave/{}/{}",
            pct_encode(room_id),
            pct_encode(mxid)
        );
        let resp = self
            .signed_federation_request(&target_server, reqwest::Method::GET, &make_leave_uri, None)
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("make_leave failed ({status}): {text}"));
        }
        let val: Value = resp.json().await?;
        let room_version = val
            .get("room_version")
            .and_then(|v| v.as_str())
            .unwrap_or(&room.room_version)
            .to_string();
        let mut leave_event = val
            .get("event")
            .cloned()
            .ok_or_else(|| anyhow!("make_leave response missing event"))?;
        if let Some(obj) = leave_event.as_object_mut() {
            obj.insert("origin".to_string(), json!(self.server_name()));
            obj.insert("origin_server_ts".to_string(), json!(now_millis()));
        }
        let leave_id = self.keys.hash_and_sign_pdu(&mut leave_event, &room_version)?;
        let send_leave_uri = format!(
            "/_matrix/federation/v2/send_leave/{}/{}",
            pct_encode(room_id),
            pct_encode(&leave_id)
        );
        let send_resp = self
            .signed_federation_request(
                &target_server,
                reqwest::Method::PUT,
                &send_leave_uri,
                Some(&leave_event),
            )
            .await?;
        if !send_resp.status().is_success() {
            let status = send_resp.status();
            let text = send_resp.text().await.unwrap_or_default();
            return Err(anyhow!("send_leave failed ({status}): {text}"));
        }

        self.store.save_event(&leave_id, room_id, &leave_event).await?;
        let mut state = self.store.get_room_state(room_id).await?;
        state.insert(("m.room.member".to_string(), mxid.to_string()), leave_id.clone());
        self.store.set_room_state(room_id, &state).await?;
        self.store
            .upsert_puppet_membership(&FedPuppetMembership {
                mxid: mxid.to_string(),
                room_id: room_id.to_string(),
                membership: "leave".to_string(),
                last_displayname: None,
                last_avatar_mxc: None,
            })
            .await?;
        Ok(leave_id)
    }

    pub async fn send_puppet_event(
        &self,
        room_id: &str,
        puppet_input: &PuppetProfileInput,
        event_type: &str,
        content: Value,
        via_server: Option<&str>,
        invite_cb: Option<InviteCallback<'_>>,
    ) -> Result<(String, String)> {
        let puppet = self
            .ensure_puppet_joined(room_id, puppet_input, via_server, invite_cb)
            .await?;
        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;
        let event_id = self
            .build_and_send_pdu_locked(
                room_id,
                &puppet.mxid,
                event_type,
                None,
                content,
                None,
            )
            .await?;
        Ok((event_id, puppet.mxid))
    }

    pub async fn send_puppet_message(
        &self,
        room_id: &str,
        puppet_input: &PuppetProfileInput,
        content: Value,
        via_server: Option<&str>,
        invite_cb: Option<InviteCallback<'_>>,
    ) -> Result<(String, String)> {
        self.send_puppet_event(
            room_id,
            puppet_input,
            RoomMessageEventContent::TYPE,
            content,
            via_server,
            invite_cb,
        )
        .await
    }

    pub async fn edit_puppet_message(
        &self,
        room_id: &str,
        puppet_input: &PuppetProfileInput,
        target_event_id: &str,
        new_content: Value,
        via_server: Option<&str>,
        invite_cb: Option<InviteCallback<'_>>,
    ) -> Result<String> {
        let puppet = self
            .ensure_puppet_joined(room_id, puppet_input, via_server, invite_cb)
            .await?;
        let tietie_marker = new_content.get("mx.rkm.tietie-bot.message").cloned();
        let content = match (
            OwnedEventId::try_from(target_event_id),
            serde_json::from_value::<RoomMessageEventContent>(new_content.clone()),
        ) {
            (Ok(target_id), Ok(typed_msg)) => {
                let replacement =
                    typed_msg.make_replacement(ReplacementMetadata::new(target_id, None));
                let mut val = serde_json::to_value(&replacement)?;
                if let Some(marker) = tietie_marker {
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("mx.rkm.tietie-bot.message".to_string(), marker.clone());
                    }
                    if let Some(inner) = val.get_mut("m.new_content").and_then(|v| v.as_object_mut())
                    {
                        inner.insert("mx.rkm.tietie-bot.message".to_string(), marker);
                    }
                }
                val
            }
            _ => {
                let fallback_body = new_content
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mut val = json!({
                    "msgtype": new_content.get("msgtype").and_then(|v| v.as_str()).unwrap_or("m.text"),
                    "body": format!("* {fallback_body}"),
                    "m.new_content": new_content,
                    "m.relates_to": {
                        "rel_type": "m.replace",
                        "event_id": target_event_id,
                    }
                });
                if let Some(fmt) = val["m.new_content"].get("format").cloned() {
                    val["format"] = fmt;
                }
                if let Some(fb) = val["m.new_content"]
                    .get("formatted_body")
                    .and_then(|v| v.as_str())
                {
                    val["formatted_body"] = json!(format!("* {fb}"));
                }
                val
            }
        };

        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;
        self.build_and_send_pdu_locked(
            room_id,
            &puppet.mxid,
            RoomMessageEventContent::TYPE,
            None,
            content,
            None,
        )
        .await
    }

    pub async fn send_puppet_reaction(
        &self,
        room_id: &str,
        puppet_input: &PuppetProfileInput,
        target_event_id: &str,
        reaction_key: &str,
        via_server: Option<&str>,
        invite_cb: Option<InviteCallback<'_>>,
    ) -> Result<String> {
        let puppet = self
            .ensure_puppet_joined(room_id, puppet_input, via_server, invite_cb)
            .await?;
        let (event_type, content) =
            super::build_matrix_reaction_event_content(target_event_id, reaction_key);
        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;
        self.build_and_send_pdu_locked(room_id, &puppet.mxid, event_type, None, content, None)
            .await
    }

    pub async fn redact_puppet_event(
        &self,
        room_id: &str,
        mxid: &str,
        target_event_id: &str,
        reason: Option<&str>,
    ) -> Result<String> {
        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;
        let (event_type, content) =
            super::build_matrix_redaction_event_content(target_event_id, reason);
        self.build_and_send_pdu_locked(
            room_id,
            mxid,
            event_type,
            None,
            content,
            Some(target_event_id),
        )
        .await
    }

    async fn build_and_send_pdu_locked(
        &self,
        room_id: &str,
        sender: &str,
        event_type: &str,
        state_key: Option<&str>,
        content: Value,
        redacts: Option<&str>,
    ) -> Result<String> {
        let mut room = self
            .store
            .get_room(room_id)
            .await?
            .ok_or_else(|| anyhow!("room {room_id} not joined in federation store"))?;
        let mut state = self.store.get_room_state(room_id).await?;
        let auth_events = select_auth_events(
            &room.room_version,
            event_type,
            sender,
            state_key,
            &content,
            &state,
        )?;
        let prev_events: Vec<String> = room.latest_extremities.iter().take(10).cloned().collect();
        let depth = room.max_depth + 1;

        let mut pdu = json!({
            "room_id": room_id,
            "sender": sender,
            "origin": self.server_name(),
            "origin_server_ts": now_millis(),
            "type": event_type,
            "content": content,
            "prev_events": prev_events,
            "auth_events": auth_events,
            "depth": depth,
        });
        if let Some(sk) = state_key {
            pdu["state_key"] = json!(sk);
        }
        if let Some(r) = redacts {
            pdu["redacts"] = json!(r);
        }

        let event_id = self.keys.hash_and_sign_pdu(&mut pdu, &room.room_version)?;
        self.store.save_event(&event_id, room_id, &pdu).await?;

        room.latest_extremities = vec![event_id.clone()];
        room.max_depth = depth;
        self.store.upsert_room(&room).await?;

        if let Some(sk) = state_key {
            state.insert((event_type.to_string(), sk.to_string()), event_id.clone());
            self.store.set_room_state(room_id, &state).await?;
        }

        let events_map = self.store.get_room_events_map(room_id).await?;
        let mut destinations = extract_joined_remote_servers(&state, &events_map, self.server_name());
        if destinations.is_empty() && !room.origin_server.is_empty() && room.origin_server != self.server_name() {
            destinations.push(room.origin_server.clone());
        }

        self.fanout_pdu(&destinations, &pdu).await;
        Ok(event_id)
    }

    pub async fn fanout_pdu(&self, destinations: &[String], pdu: &Value) {
        let pdu_json = match serde_json::to_string(pdu) {
            Ok(s) => s,
            Err(_) => return,
        };
        for dest in destinations {
            if dest == self.server_name() {
                continue;
            }
            let txn_id = format!("txn_{}_{}", now_millis(), Uuid::new_v4().simple());
            if let Err(err) = self.send_transaction_to_server(dest, &txn_id, std::slice::from_ref(pdu)).await {
                tracing::warn!(
                    "[MatrixFed] failed to deliver txn {txn_id} to {dest}, enqueueing retry: {err}"
                );
                let _ = self.store.enqueue_outbound(dest, &txn_id, &pdu_json, 5_000).await;
            }
        }
    }

    pub async fn send_transaction_to_server(
        &self,
        destination: &str,
        txn_id: &str,
        pdus: &[Value],
    ) -> Result<Value> {
        let body = json!({
            "origin": self.server_name(),
            "origin_server_ts": now_millis(),
            "pdus": pdus,
        });
        let uri = format!(
            "/_matrix/federation/v1/send/{}",
            pct_encode(txn_id)
        );
        let resp = self
            .signed_federation_request(destination, reqwest::Method::PUT, &uri, Some(&body))
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "PUT {uri} to {destination} returned HTTP {status}: {text}"
            ));
        }
        Ok(resp.json().await.unwrap_or_else(|_| json!({ "pdus": {} })))
    }

    pub fn start_outbound_worker(self: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if let Err(err) = self.process_outbound_queue_once().await {
                    tracing::warn!("[MatrixFed] outbound queue worker error: {err}");
                }
            }
        });
    }

    pub async fn process_outbound_queue_once(&self) -> Result<usize> {
        let due = self.store.fetch_due_outbound(20).await?;
        let mut delivered = 0;
        for item in due {
            let Ok(pdu) = serde_json::from_str::<Value>(&item.pdu_json) else {
                let _ = self.store.delete_outbound(item.id).await;
                continue;
            };
            match self
                .send_transaction_to_server(&item.destination, &item.txn_id, &[pdu])
                .await
            {
                Ok(_) => {
                    let _ = self.store.delete_outbound(item.id).await;
                    delivered += 1;
                }
                Err(err) => {
                    let next_attempts = item.attempts + 1;
                    if next_attempts > 15 {
                        tracing::warn!(
                            "[MatrixFed] dropping outbound txn {} to {} after {} attempts: {err}",
                            item.txn_id,
                            item.destination,
                            item.attempts
                        );
                        let _ = self.store.delete_outbound(item.id).await;
                    } else {
                        let exp = (next_attempts as u32).min(10);
                        let delay_ms = (5_000i64 * (1i64 << exp)).min(3_600_000);
                        let _ = self
                            .store
                            .reschedule_outbound(item.id, next_attempts, delay_ms)
                            .await;
                    }
                }
            }
        }
        Ok(delivered)
    }

    // --- Inbound Federation Handlers ---

    pub async fn handle_inbound_transaction(
        &self,
        origin: &str,
        txn_id: &str,
        body: &Value,
    ) -> Result<Value> {
        let is_new = self.store.mark_inbound_txn(origin, txn_id).await?;
        if !is_new {
            return ruma_outgoing_to_json(send_transaction_message::v1::Response::default());
        }

        let mut pdu_results: BTreeMap<OwnedEventId, std::result::Result<(), String>> =
            BTreeMap::new();
        let pdus = body
            .get("pdus")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        for pdu in pdus {
            let Some(room_id) = pdu.get("room_id").and_then(|v| v.as_str()).map(ToOwned::to_owned) else {
                continue;
            };
            let lock = self.room_lock(&room_id).await;
            let _guard = lock.lock().await;

            let room_opt = self.store.get_room(&room_id).await?;
            let room_version = room_opt
                .as_ref()
                .map(|r| r.room_version.clone())
                .unwrap_or_else(|| "10".to_string());

            let event_id = match self.keys.compute_event_id(&pdu, &room_version) {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!("[MatrixFed] skipping malformed inbound PDU in {room_id}: {err}");
                    continue;
                }
            };
            let owned_event_id = OwnedEventId::try_from(event_id.as_str()).ok();

            if let Err(err) = self.keys.verify_remote_pdu(&pdu, &room_version).await {
                tracing::warn!("[MatrixFed] rejecting unverified PDU {event_id} from {origin}: {err}");
                if let Some(oid) = owned_event_id {
                    pdu_results.insert(oid, Err(err.to_string()));
                }
                continue;
            }

            if self.store.has_event(&event_id).await? {
                if let Some(oid) = owned_event_id {
                    pdu_results.insert(oid, Ok(()));
                }
                continue;
            }

            // Fetch missing prev_events from origin if any
            if let Some(prevs) = pdu.get("prev_events").and_then(|v| v.as_array()) {
                let mut missing_detected = false;
                for p in prevs {
                    if let Some(pid) = extract_event_id_ref(p) {
                        if !self.store.has_event(&pid).await? {
                            missing_detected = true;
                            break;
                        }
                    }
                }
                if missing_detected {
                    let earliest = room_opt
                        .as_ref()
                        .map(|r| r.latest_extremities.clone())
                        .unwrap_or_default();
                    let _ = self
                        .fetch_missing_events_from_remote(
                            origin,
                            &room_id,
                            &room_version,
                            &earliest,
                            std::slice::from_ref(&event_id),
                        )
                        .await;
                }
            }

            self.store.save_event(&event_id, &room_id, &pdu).await?;

            // Update room extremities & depth
            let mut room = room_opt.unwrap_or(FedRoomMeta {
                room_id: room_id.clone(),
                room_version: room_version.clone(),
                latest_extremities: Vec::new(),
                max_depth: 0,
                origin_server: origin.to_string(),
                tombstone_replacement: None,
            });
            if let Some(prevs) = pdu.get("prev_events").and_then(|v| v.as_array()) {
                let prev_set: HashSet<String> = prevs.iter().filter_map(extract_event_id_ref).collect();
                room.latest_extremities.retain(|e| !prev_set.contains(e));
            }
            if !room.latest_extremities.contains(&event_id) {
                room.latest_extremities.push(event_id.clone());
            }
            if let Some(d) = pdu.get("depth").and_then(|v| v.as_i64()) {
                room.max_depth = room.max_depth.max(d);
            }

            // State update via State Resolution v2
            if let (Some(ev_type), Some(state_key)) = (
                pdu.get("type").and_then(|v| v.as_str()),
                pdu.get("state_key").and_then(|v| v.as_str()),
            ) {
                let current_state = self.store.get_room_state(&room_id).await?;
                let mut incoming_branch = current_state.clone();
                incoming_branch.insert((ev_type.to_string(), state_key.to_string()), event_id.clone());

                let resolved_state = if current_state.is_empty() {
                    incoming_branch
                } else {
                    let events_map = self.store.get_room_events_map(&room_id).await?;
                    match resolve_room_state_v2(
                        &room.room_version,
                        &[current_state.clone(), incoming_branch.clone()],
                        &events_map,
                    ) {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            tracing::debug!(
                                "[MatrixFed] state resolution fallback in {room_id} for {event_id}: {err}"
                            );
                            incoming_branch
                        }
                    }
                };
                self.store.set_room_state(&room_id, &resolved_state).await?;

                // Reflect remote kicks/bans/leaves of our puppets
                if ev_type == "m.room.member" && self.is_local_user(state_key) {
                    if let Some(membership) = pdu
                        .get("content")
                        .and_then(|c| c.get("membership"))
                        .and_then(|v| v.as_str())
                    {
                        let prev = self.store.get_puppet_membership(state_key, &room_id).await?;
                        let _ = self
                            .store
                            .upsert_puppet_membership(&FedPuppetMembership {
                                mxid: state_key.to_string(),
                                room_id: room_id.clone(),
                                membership: membership.to_string(),
                                last_displayname: prev.and_then(|p| p.last_displayname),
                                last_avatar_mxc: None,
                            })
                            .await;
                    }
                }

                // Track room upgrades (m.room.tombstone)
                if ev_type == "m.room.tombstone" {
                    if let Some(replacement) = pdu
                        .get("content")
                        .and_then(|c| c.get("replacement_room"))
                        .and_then(|v| v.as_str())
                    {
                        room.tombstone_replacement = Some(replacement.to_string());
                        tracing::info!(
                            "[MatrixFed] room {room_id} tombstoned -> replacement {replacement}"
                        );
                    }
                }
            }

            self.store.upsert_room(&room).await?;
            if let Some(oid) = owned_event_id {
                pdu_results.insert(oid, Ok(()));
            }
        }

        ruma_outgoing_to_json(send_transaction_message::v1::Response::new(pdu_results))
    }

    async fn fetch_missing_events_from_remote(
        &self,
        remote: &str,
        room_id: &str,
        room_version: &str,
        earliest: &[String],
        latest: &[String],
    ) -> Result<()> {
        let uri = format!(
            "/_matrix/federation/v1/get_missing_events/{}",
            pct_encode(room_id)
        );
        let req_body = json!({
            "limit": 20,
            "min_depth": 0,
            "earliest_events": earliest,
            "latest_events": latest,
        });
        let resp = self
            .signed_federation_request(remote, reqwest::Method::POST, &uri, Some(&req_body))
            .await?;
        if !resp.status().is_success() {
            return Ok(());
        }
        let val: Value = resp.json().await?;
        if let Some(events) = val.get("events").and_then(|v| v.as_array()) {
            for ev in events {
                if let Ok(eid) = self.keys.compute_event_id(ev, room_version) {
                    if !self.store.has_event(&eid).await? {
                        let _ = self.store.save_event(&eid, room_id, ev).await;
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn handle_inbound_invite(
        &self,
        _origin: &str,
        room_id: &str,
        _event_id: &str,
        body: &Value,
    ) -> Result<Value> {
        let room_version = body
            .get("room_version")
            .and_then(|v| v.as_str())
            .unwrap_or("10");
        let mut event = body
            .get("event")
            .cloned()
            .ok_or_else(|| anyhow!("invite request missing event"))?;

        let state_key = event
            .get("state_key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("invite event missing state_key"))?;
        if !self.is_local_user(state_key) {
            return Err(anyhow!(
                "invite target {state_key} does not belong to {}",
                self.server_name()
            ));
        }

        // Verify remote signature on invite PDU
        self.keys.verify_remote_pdu(&event, room_version).await?;
        // Co-sign the invite event with our server key
        self.keys.add_signature_to_event(&mut event, room_version)?;

        if let Ok(eid) = self.keys.compute_event_id(&event, room_version) {
            let _ = self.store.save_event(&eid, room_id, &event).await;
        }
        Ok(json!({ "event": event }))
    }

    // --- Passive Backfill & Inspection Endpoints ---

    pub async fn get_event_response(&self, event_id: &str) -> Result<Option<Value>> {
        let Some(pdu) = self.store.get_event(event_id).await? else {
            return Ok(None);
        };
        let resp = get_event::v1::Response::new(
            self.owned_server_name()?,
            now_matrix_ts(),
            value_to_raw_json(&pdu)?,
        );
        Ok(Some(ruma_outgoing_to_json(resp)?))
    }

    pub async fn get_event_auth_response(&self, event_id: &str) -> Result<Value> {
        let ids = self.store.get_auth_chain_ids(&[event_id.to_string()]).await?;
        let mut chain = Vec::new();
        for id in ids {
            if id == event_id {
                continue;
            }
            if let Some(ev) = self.store.get_event(&id).await? {
                chain.push(value_to_raw_json(&ev)?);
            }
        }
        ruma_outgoing_to_json(get_event_authorization::v1::Response::new(chain))
    }

    pub async fn get_state_response(&self, room_id: &str) -> Result<Option<Value>> {
        if self.store.get_room(room_id).await?.is_none() {
            return Ok(None);
        }
        let state = self.store.get_room_state(room_id).await?;
        let pdu_ids: Vec<String> = state.values().cloned().collect();
        let auth_ids = self.store.get_auth_chain_ids(&pdu_ids).await?;
        let mut pdus = Vec::new();
        for id in &pdu_ids {
            if let Some(ev) = self.store.get_event(id).await? {
                pdus.push(value_to_raw_json(&ev)?);
            }
        }
        let pdu_set: HashSet<&str> = pdu_ids.iter().map(String::as_str).collect();
        let mut auth_chain = Vec::new();
        for id in auth_ids {
            if !pdu_set.contains(id.as_str()) {
                if let Some(ev) = self.store.get_event(&id).await? {
                    auth_chain.push(value_to_raw_json(&ev)?);
                }
            }
        }
        Ok(Some(ruma_outgoing_to_json(
            get_room_state::v1::Response::new(auth_chain, pdus),
        )?))
    }

    pub async fn get_state_ids_response(&self, room_id: &str) -> Result<Option<Value>> {
        if self.store.get_room(room_id).await?.is_none() {
            return Ok(None);
        }
        let state = self.store.get_room_state(room_id).await?;
        let pdu_ids: Vec<String> = state.values().cloned().collect();
        let auth_chain_ids = self.store.get_auth_chain_ids(&pdu_ids).await?;
        let typed_pdu_ids = pdu_ids
            .into_iter()
            .filter_map(|id| OwnedEventId::try_from(id).ok())
            .collect();
        let typed_auth_ids = auth_chain_ids
            .into_iter()
            .filter_map(|id| OwnedEventId::try_from(id).ok())
            .collect();
        Ok(Some(ruma_outgoing_to_json(
            get_room_state_ids::v1::Response::new(typed_auth_ids, typed_pdu_ids),
        )?))
    }

    pub async fn get_missing_events_response(
        &self,
        room_id: &str,
        earliest: &[String],
        latest: &[String],
        limit: usize,
    ) -> Result<Value> {
        let events = self
            .store
            .get_missing_events_between(room_id, earliest, latest, limit.clamp(1, 100))
            .await?;
        let raw_events = events
            .iter()
            .map(value_to_raw_json)
            .collect::<Result<Vec<_>>>()?;
        ruma_outgoing_to_json(get_missing_events::v1::Response::new(raw_events))
    }

    pub async fn get_backfill_response(
        &self,
        room_id: &str,
        v_ids: &[String],
        limit: usize,
    ) -> Result<Value> {
        let pdus = self
            .store
            .backfill_events(room_id, v_ids, limit.clamp(1, 100))
            .await?;
        let raw_pdus = pdus
            .iter()
            .map(value_to_raw_json)
            .collect::<Result<Vec<_>>>()?;
        ruma_outgoing_to_json(get_backfill::v1::Response::new(
            self.owned_server_name()?,
            now_matrix_ts(),
            raw_pdus,
        ))
    }

    pub async fn get_profile_response(
        &self,
        user_id: &str,
        field: Option<&str>,
    ) -> Result<Option<Value>> {
        let Some(puppet) = self.store.get_puppet_by_mxid(user_id).await? else {
            return Ok(None);
        };
        let mut resp = get_profile_information::v1::Response::new();
        match field {
            Some("displayname") => {
                if let Some(dn) = puppet.displayname {
                    resp.set("displayname".to_string(), json!(dn));
                }
            }
            Some("avatar_url") => {
                if let Some(av) = puppet.avatar_mxc {
                    resp.set("avatar_url".to_string(), json!(av));
                }
            }
            _ => {
                if let Some(dn) = puppet.displayname {
                    resp.set("displayname".to_string(), json!(dn));
                }
                if let Some(av) = puppet.avatar_mxc {
                    resp.set("avatar_url".to_string(), json!(av));
                }
            }
        }
        Ok(Some(ruma_outgoing_to_json(resp)?))
    }
}

pub mod signing {
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use anyhow::{anyhow, Context, Result};
    use axum::http;
    use base64::Engine as _;
    use ruma_common::api::IncomingResponseExt;
    use ruma_common::room_version_rules::RoomVersionRules;
    use ruma_common::serde::Base64;
    use ruma_common::{
        CanonicalJsonObject, CanonicalJsonValue, MilliSecondsSinceUnixEpoch, OwnedServerName,
        OwnedServerSigningKeyId, RoomVersionId,
    };
    use ruma_federation_api::authentication::{XMatrix, XMatrixSigningInput};
    use ruma_federation_api::discovery::{
        discover_homeserver, ServerSigningKeys, VerifyKey,
    };
    use ruma_signatures::{
        hash_and_sign_event, reference_hash, sign_json, verify_event, verify_json, Ed25519KeyPair,
        PublicKeyMap, Verified,
    };
    use serde_json::{json, Value};
    use tokio::sync::Mutex;

    use crate::db::matrix_federation::FederationStore;

    pub const SUPPORTED_ROOM_VERSIONS: &[&str] = &["6", "7", "8", "9", "10", "11"];

    pub fn now_millis() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    pub fn room_version_rules(version: &str) -> Result<RoomVersionRules> {
        let rv = RoomVersionId::try_from(version)
            .map_err(|e| anyhow!("unsupported room version {version}: {e}"))?;
        rv.rules()
            .ok_or_else(|| anyhow!("room version {version} has no known rules"))
    }

    pub fn json_to_canonical_object(val: &Value) -> Result<CanonicalJsonObject> {
        serde_json::from_value(val.clone()).context("value is not valid Matrix CanonicalJsonObject")
    }

    pub fn canonical_object_to_json(obj: &CanonicalJsonObject) -> Result<Value> {
        serde_json::to_value(obj).context("failed to convert CanonicalJsonObject to Value")
    }

    pub struct SigningKeyManager {
        pub server_name: String,
        pub key_pair: Arc<Ed25519KeyPair>,
        pub key_id: String,
        pub public_key_b64: String,
        store: FederationStore,
        http: reqwest::Client,
        notary_servers: Vec<String>,
        endpoint_cache: Mutex<HashMap<String, (String, i64)>>,
        endpoint_overrides: Mutex<HashMap<String, String>>,
    }

    impl SigningKeyManager {
        pub fn load_or_generate(
            server_name: String,
            key_path: &Path,
            key_version: String,
            store: FederationStore,
            http: reqwest::Client,
            notary_servers: Vec<String>,
        ) -> Result<Arc<Self>> {
            let der = if key_path.exists() {
                let raw = std::fs::read_to_string(key_path)
                    .with_context(|| format!("failed to read federation key {}", key_path.display()))?;
                base64::engine::general_purpose::STANDARD
                    .decode(raw.trim())
                    .context("invalid base64 in federation signing key file")?
            } else {
                let generated = Ed25519KeyPair::generate();
                if let Some(parent) = key_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                let encoded = base64::engine::general_purpose::STANDARD.encode(generated.as_slice());
                std::fs::write(key_path, encoded)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600));
                }
                generated.to_vec()
            };

            let key_pair = Ed25519KeyPair::from_der(&der, key_version.clone())
                .map_err(|e| anyhow!("failed to parse Ed25519 federation key: {e}"))?;
            let pub_b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(key_pair.public_key());
            let key_id = format!("ed25519:{key_version}");

            Ok(Arc::new(Self {
                server_name,
                key_pair: Arc::new(key_pair),
                key_id,
                public_key_b64: pub_b64,
                store,
                http,
                notary_servers,
                endpoint_cache: Mutex::new(HashMap::new()),
                endpoint_overrides: Mutex::new(HashMap::new()),
            }))
        }

        pub async fn set_endpoint_override(&self, server_name: &str, base_url: &str) {
            self.endpoint_overrides.lock().await.insert(
                server_name.to_string(),
                base_url.trim_end_matches('/').to_string(),
            );
        }

        pub fn build_server_keys_response(&self) -> Result<Value> {
            let server_name = OwnedServerName::try_from(self.server_name.as_str())
                .map_err(|e| anyhow!("invalid server_name {}: {e}", self.server_name))?;
            let key_id = OwnedServerSigningKeyId::try_from(self.key_id.as_str())
                .map_err(|e| anyhow!("invalid key_id {}: {e}", self.key_id))?;
            let valid_until_ts = MilliSecondsSinceUnixEpoch(
                ((now_millis() + 7 * 24 * 60 * 60 * 1000).max(0) as u64)
                    .min((1u64 << 53) - 1)
                    .try_into()
                    .unwrap_or_default(),
            );
            let mut keys = ServerSigningKeys::new(server_name, valid_until_ts);
            keys.verify_keys.insert(
                key_id,
                VerifyKey::new(Base64::new(self.key_pair.public_key().to_vec())),
            );
            let mut canonical = json_to_canonical_object(&serde_json::to_value(&keys)?)?;
            sign_json(&self.server_name, self.key_pair.as_ref(), &mut canonical)
                .map_err(|e| anyhow!("failed to self-sign /_matrix/key/v2/server: {e}"))?;
            canonical_object_to_json(&canonical)
        }

        pub fn sign_x_matrix_header(
            &self,
            method: &str,
            uri: &str,
            destination: &str,
            content: Option<&Value>,
        ) -> Result<String> {
            let origin = OwnedServerName::try_from(self.server_name.as_str())
                .map_err(|e| anyhow!("invalid origin server_name {}: {e}", self.server_name))?;
            let dest = OwnedServerName::try_from(destination)
                .map_err(|e| anyhow!("invalid destination server_name {destination}: {e}"))?;
            let http_method = http::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
                .map_err(|e| anyhow!("invalid HTTP method {method}: {e}"))?;
            let body_bytes = match content {
                Some(val) => canonical_json_bytes(val)?,
                None => Vec::new(),
            };
            let req = http::Request::builder()
                .method(http_method)
                .uri(uri)
                .body(body_bytes)
                .map_err(|e| anyhow!("failed to build HTTP request for X-Matrix signing: {e}"))?;
            let xmatrix = XMatrix::sign_http_request(
                &req,
                XMatrixSigningInput::new(origin, dest, self.key_pair.as_ref()),
            )
            .map_err(|e| anyhow!("failed to sign X-Matrix request: {e}"))?;
            Ok(xmatrix.to_string())
        }

        pub async fn verify_x_matrix_request(
            &self,
            auth_header: &str,
            method: &str,
            uri: &str,
            content: Option<&Value>,
        ) -> Result<String> {
            let parsed = XMatrix::parse(auth_header)
                .map_err(|e| anyhow!("invalid X-Matrix Authorization header: {e}"))?;
            let local_server = OwnedServerName::try_from(self.server_name.as_str())
                .map_err(|e| anyhow!("invalid local server_name {}: {e}", self.server_name))?;
            if let Some(dest) = &parsed.destination {
                if dest != &local_server {
                    return Err(anyhow!(
                        "X-Matrix destination mismatch: expected {}, got {dest}",
                        self.server_name
                    ));
                }
            }
            let origin_str = parsed.origin.as_str();
            let key_id_str = parsed.key.as_str();
            let pub_b64 = self.get_remote_verify_key(origin_str, key_id_str).await?;
            let pk_map = build_public_key_map(origin_str, key_id_str, &pub_b64)?;

            let http_method = http::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
                .map_err(|e| anyhow!("invalid HTTP method {method}: {e}"))?;
            let body_bytes = match content {
                Some(val) => canonical_json_bytes(val)?,
                None => Vec::new(),
            };

            let mut last_err = None;
            for candidate_uri in build_x_matrix_uri_candidates(uri) {
                let Ok(req) = http::Request::builder()
                    .method(http_method.clone())
                    .uri(candidate_uri.as_str())
                    .body(body_bytes.as_slice())
                else {
                    continue;
                };
                match parsed.verify_http_request(&req, &local_server, &pk_map) {
                    Ok(()) => return Ok(origin_str.to_string()),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(anyhow!(
                "invalid X-Matrix signature from {}: {}",
                parsed.origin,
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "unknown error".to_string())
            ))
        }

        pub fn hash_and_sign_pdu(&self, pdu: &mut Value, room_version: &str) -> Result<String> {
            let rules = room_version_rules(room_version)?;
            let mut canonical = json_to_canonical_object(pdu)?;
            hash_and_sign_event(
                &self.server_name,
                self.key_pair.as_ref(),
                &mut canonical,
                &rules.redaction,
            )
            .map_err(|e| anyhow!("hash_and_sign_event failed: {e}"))?;
            let ref_hash = reference_hash(&canonical, &rules)
                .map_err(|e| anyhow!("reference_hash failed: {e}"))?;
            *pdu = canonical_object_to_json(&canonical)?;
            Ok(format!("${ref_hash}"))
        }

        pub fn add_signature_to_event(&self, event: &mut Value, room_version: &str) -> Result<()> {
            let rules = room_version_rules(room_version)?;
            let mut canonical = json_to_canonical_object(event)?;
            ruma_signatures::sign_event(
                &self.server_name,
                self.key_pair.as_ref(),
                &mut canonical,
                &rules.redaction,
            )
            .map_err(|e| anyhow!("sign_event failed: {e}"))?;
            *event = canonical_object_to_json(&canonical)?;
            Ok(())
        }

        pub fn compute_event_id(&self, pdu: &Value, room_version: &str) -> Result<String> {
            let rules = room_version_rules(room_version)?;
            let canonical = json_to_canonical_object(pdu)?;
            let ref_hash = reference_hash(&canonical, &rules)
                .map_err(|e| anyhow!("reference_hash failed: {e}"))?;
            Ok(format!("${ref_hash}"))
        }

        pub async fn verify_remote_pdu(
            &self,
            pdu: &Value,
            room_version: &str,
        ) -> Result<Verified> {
            let rules = room_version_rules(room_version)?;
            let canonical = json_to_canonical_object(pdu)?;
            let sigs = pdu
                .get("signatures")
                .and_then(|v| v.as_object())
                .ok_or_else(|| anyhow!("PDU missing signatures"))?;

            let mut pk_map: PublicKeyMap = BTreeMap::new();
            for (entity, keys_val) in sigs {
                if let Some(keys_obj) = keys_val.as_object() {
                    let mut key_set = BTreeMap::new();
                    for key_id in keys_obj.keys() {
                        if entity == &self.server_name && key_id == &self.key_id {
                            if let Ok(b) = Base64::parse(self.public_key_b64.as_bytes()) {
                                key_set.insert(key_id.clone(), b);
                            }
                        } else if let Ok(pub_b64) = self.get_remote_verify_key(entity, key_id).await {
                            if let Ok(b) = Base64::parse(pub_b64.as_bytes()) {
                                key_set.insert(key_id.clone(), b);
                            }
                        }
                    }
                    if !key_set.is_empty() {
                        pk_map.insert(entity.clone(), key_set);
                    }
                }
            }
            verify_event(&pk_map, &canonical, &rules)
                .map_err(|e| anyhow!("PDU verification failed: {e}"))
        }

        pub async fn resolve_server_base_url(&self, server_name: &str) -> String {
            if let Some(over) = self.endpoint_overrides.lock().await.get(server_name).cloned() {
                return over;
            }
            if server_name.starts_with("http://") || server_name.starts_with("https://") {
                return server_name.trim_end_matches('/').to_string();
            }
            let now = now_millis();
            if let Some((cached, exp)) = self.endpoint_cache.lock().await.get(server_name).cloned() {
                if exp > now {
                    return cached;
                }
            }
            // Matrix Server Discovery: explicit port bypasses .well-known
            if has_explicit_port(server_name) {
                let url = format!("https://{server_name}");
                self.endpoint_cache
                    .lock()
                    .await
                    .insert(server_name.to_string(), (url.clone(), now + 3_600_000));
                return url;
            }
            // Try .well-known/matrix/server
            let wk_url = format!("https://{server_name}/.well-known/matrix/server");
            if let Ok(resp) = self
                .http
                .get(&wk_url)
                .timeout(Duration::from_secs(6))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if let Ok(http_resp) = http::Response::builder()
                            .status(http::StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "application/json")
                            .body(bytes.as_ref())
                        {
                            if let Ok(parsed) =
                                discover_homeserver::Response::try_from_http_response(http_resp)
                            {
                                let target = parsed.server.as_str().trim();
                                if !target.is_empty() {
                                    let url = if has_explicit_port(target) {
                                        format!("https://{target}")
                                    } else {
                                        format!("https://{target}:8448")
                                    };
                                    self.endpoint_cache.lock().await.insert(
                                        server_name.to_string(),
                                        (url.clone(), now + 3_600_000),
                                    );
                                    return url;
                                }
                            }
                        }
                    }
                }
            }
            let fallback = format!("https://{server_name}:8448");
            self.endpoint_cache
                .lock()
                .await
                .insert(server_name.to_string(), (fallback.clone(), now + 600_000));
            fallback
        }

        pub async fn get_remote_verify_key(&self, server_name: &str, key_id: &str) -> Result<String> {
            if server_name == self.server_name && key_id == self.key_id {
                return Ok(self.public_key_b64.clone());
            }
            if let Some(cached) = self.store.get_server_key(server_name, key_id).await? {
                return Ok(cached);
            }

            // Direct fetch from remote HS /_matrix/key/v2/server
            let base = self.resolve_server_base_url(server_name).await;
            let direct_url = format!("{base}/_matrix/key/v2/server");
            if let Ok(resp) = self
                .http
                .get(&direct_url)
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(doc) = resp.json::<Value>().await {
                        if let Ok(found) = self.ingest_key_response(server_name, &doc).await {
                            if let Some(k) = found.get(key_id) {
                                return Ok(k.clone());
                            }
                        }
                    }
                }
            }

            // Fallback to notary servers (e.g., matrix.org)
            let notaries: Vec<String> = if self.notary_servers.is_empty() {
                vec!["matrix.org".to_string()]
            } else {
                self.notary_servers.clone()
            };
            for notary in notaries {
                if notary == server_name {
                    continue;
                }
                let nbase = self.resolve_server_base_url(&notary).await;
                let qurl = format!("{nbase}/_matrix/key/v2/query");
                let req_body = json!({
                    "server_keys": {
                        server_name: {
                            key_id: {
                                "minimum_valid_until_ts": now_millis()
                            }
                        }
                    }
                });
                if let Ok(resp) = self
                    .http
                    .post(&qurl)
                    .json(&req_body)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        if let Ok(val) = resp.json::<Value>().await {
                            if let Some(list) = val.get("server_keys").and_then(|v| v.as_array()) {
                                for doc in list {
                                    if let Ok(found) = self.ingest_key_response(server_name, doc).await
                                    {
                                        if let Some(k) = found.get(key_id) {
                                            return Ok(k.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Err(anyhow!(
                "unable to resolve signing key {key_id} for server {server_name}"
            ))
        }

        async fn ingest_key_response(
            &self,
            expected_server: &str,
            doc: &Value,
        ) -> Result<HashMap<String, String>> {
            let parsed: ServerSigningKeys = serde_json::from_value(doc.clone())
                .context("invalid Matrix ServerSigningKeys document")?;
            if parsed.server_name.as_str() != expected_server {
                return Err(anyhow!("key doc server_name mismatch"));
            }
            let valid_until_ts = u64::from(parsed.valid_until_ts.0) as i64;
            let mut keys = HashMap::new();
            let mut verify_set = BTreeMap::new();
            for (kid, entry) in parsed.verify_keys {
                let kid_str = kid.to_string();
                keys.insert(kid_str.clone(), entry.key.encode());
                verify_set.insert(kid_str, entry.key);
            }
            for (kid, entry) in parsed.old_verify_keys {
                keys.insert(kid.to_string(), entry.key.encode());
            }
            if !verify_set.is_empty() {
                let canonical = json_to_canonical_object(doc)?;
                let mut pk_map = BTreeMap::new();
                pk_map.insert(expected_server.to_string(), verify_set);
                verify_json(&pk_map, &canonical).map_err(|e| {
                    anyhow!("invalid self-signature on key doc from {expected_server}: {e}")
                })?;
            }
            for (kid, pub_b64) in &keys {
                let _ = self
                    .store
                    .save_server_key(expected_server, kid, pub_b64, valid_until_ts)
                    .await;
            }
            Ok(keys)
        }

        pub fn key_version(&self) -> &str {
            self.key_pair.version()
        }
    }

    fn build_public_key_map(server: &str, key_id: &str, pub_b64: &str) -> Result<PublicKeyMap> {
        let key = Base64::parse(pub_b64.as_bytes())
            .map_err(|e| anyhow!("invalid base64 public key for {server}/{key_id}: {e}"))?;
        let mut set = BTreeMap::new();
        set.insert(key_id.to_string(), key);
        let mut map = BTreeMap::new();
        map.insert(server.to_string(), set);
        Ok(map)
    }

    fn has_explicit_port(host: &str) -> bool {
        if let Some(after_bracket) = host.strip_prefix('[') {
            after_bracket.contains("]:")
        } else {
            host.contains(':')
        }
    }

    pub fn canonical_json_bytes(val: &Value) -> Result<Vec<u8>> {
        let obj = json_to_canonical_object(val)?;
        let s = serde_json::to_string(&CanonicalJsonValue::Object(obj))?;
        Ok(s.into_bytes())
    }

    pub fn pct_encode(s: &str) -> String {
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

    pub fn pct_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let (Some(h), Some(l)) = (
                    (bytes[i + 1] as char).to_digit(16),
                    (bytes[i + 2] as char).to_digit(16),
                ) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Generate candidate URIs for X-Matrix verification to tolerate reverse proxies
    /// (such as nginx `proxy_pass http://host:port/;`) that percent-decode path segments
    /// containing Matrix sigils (`!`, `:`, `$`, `@`).
    fn build_x_matrix_uri_candidates(uri: &str) -> Vec<String> {
        let mut candidates = vec![uri.to_string()];
        let (path, query) = match uri.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (uri, None),
        };
        let append_query = |p: String| match query {
            Some(q) => format!("{p}?{q}"),
            None => p,
        };

        // Candidate 2: standard RFC 3986 percent-encoding on each path segment (Synapse default)
        let encoded_rfc3986 = path
            .split('/')
            .map(|seg| pct_encode(&pct_decode(seg)))
            .collect::<Vec<_>>()
            .join("/");
        let c2 = append_query(encoded_rfc3986);
        if !candidates.contains(&c2) {
            candidates.push(c2);
        }

        // Candidate 3: encode segment except ':' (some Matrix implementations leave ':' unencoded)
        let encoded_keep_colon = path
            .split('/')
            .map(|seg| {
                let decoded = pct_decode(seg);
                let mut out = String::with_capacity(decoded.len());
                for b in decoded.bytes() {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':') {
                        out.push(b as char);
                    } else {
                        out.push_str(&format!("%{b:02X}"));
                    }
                }
                out
            })
            .collect::<Vec<_>>()
            .join("/");
        let c3 = append_query(encoded_keep_colon);
        if !candidates.contains(&c3) {
            candidates.push(c3);
        }

        candidates
    }
}

pub mod state {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::Arc;

    use anyhow::{anyhow, Result};
    use ruma_common::room_version_rules::StateResolutionVersion;
    use ruma_common::{
        EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
    };
    use ruma_events::{StateEventType, TimelineEventType};
    use ruma_state_res::utils::event_id_set::EventIdSet;
    use ruma_state_res::{
        auth_types_for_event, check_state_dependent_auth_rules, check_state_independent_auth_rules,
        resolve, Event, StateMap,
    };
    use serde_json::value::RawValue as RawJsonValue;
    use serde_json::Value;

    use super::signing::room_version_rules;
    use crate::db::matrix_federation::extract_event_id_ref;

    #[derive(Debug, Clone)]
    pub struct FedPdu {
        pub event_id: OwnedEventId,
        pub room_id: Option<OwnedRoomId>,
        pub sender: OwnedUserId,
        pub origin_server_ts: MilliSecondsSinceUnixEpoch,
        pub event_type: TimelineEventType,
        pub content: Arc<RawJsonValue>,
        pub state_key: Option<String>,
        pub prev_events: Vec<OwnedEventId>,
        pub auth_events: Vec<OwnedEventId>,
        pub redacts: Option<OwnedEventId>,
        pub rejected: bool,
    }

    impl FedPdu {
        pub fn from_value(event_id: &str, val: &Value) -> Result<Self> {
            let event_id =
                OwnedEventId::try_from(event_id).map_err(|e| anyhow!("invalid event_id {event_id}: {e}"))?;
            let room_id = val
                .get("room_id")
                .and_then(|v| v.as_str())
                .map(|s| OwnedRoomId::try_from(s).map_err(|e| anyhow!("invalid room_id {s}: {e}")))
                .transpose()?;
            let sender_str = val
                .get("sender")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("PDU missing sender"))?;
            let sender =
                OwnedUserId::try_from(sender_str).map_err(|e| anyhow!("invalid sender {sender_str}: {e}"))?;
            let ts_u64 = val
                .get("origin_server_ts")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let origin_server_ts = MilliSecondsSinceUnixEpoch(
                ts_u64
                    .min((1u64 << 53) - 1)
                    .try_into()
                    .unwrap_or_default(),
            );
            let type_str = val
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("PDU missing type"))?;
            let event_type = TimelineEventType::from(type_str);
            let content_val = val.get("content").cloned().unwrap_or_else(|| Value::Object(Default::default()));
            let content_raw = RawJsonValue::from_string(serde_json::to_string(&content_val)?)?;
            let state_key = val
                .get("state_key")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);

            let prev_events = val
                .get("prev_events")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(extract_event_id_ref)
                        .filter_map(|id| OwnedEventId::try_from(id.as_str()).ok())
                        .collect()
                })
                .unwrap_or_default();

            let auth_events = val
                .get("auth_events")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(extract_event_id_ref)
                        .filter_map(|id| OwnedEventId::try_from(id.as_str()).ok())
                        .collect()
                })
                .unwrap_or_default();

            let redacts = val
                .get("redacts")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    val.get("content")
                        .and_then(|c| c.get("redacts"))
                        .and_then(|v| v.as_str())
                })
                .and_then(|s| OwnedEventId::try_from(s).ok());

            Ok(Self {
                event_id,
                room_id,
                sender,
                origin_server_ts,
                event_type,
                content: Arc::from(content_raw),
                state_key,
                prev_events,
                auth_events,
                redacts,
                rejected: false,
            })
        }
    }

    impl Event for FedPdu {
        type Id = OwnedEventId;

        fn event_id(&self) -> &Self::Id {
            &self.event_id
        }

        fn room_id(&self) -> Option<&RoomId> {
            self.room_id.as_deref()
        }

        fn sender(&self) -> &UserId {
            &self.sender
        }

        fn origin_server_ts(&self) -> MilliSecondsSinceUnixEpoch {
            self.origin_server_ts
        }

        fn event_type(&self) -> &TimelineEventType {
            &self.event_type
        }

        fn content(&self) -> &RawJsonValue {
            &self.content
        }

        fn state_key(&self) -> Option<&str> {
            self.state_key.as_deref()
        }

        fn prev_events(&self) -> Box<dyn DoubleEndedIterator<Item = &Self::Id> + '_> {
            Box::new(self.prev_events.iter())
        }

        fn auth_events(&self) -> Box<dyn DoubleEndedIterator<Item = &Self::Id> + '_> {
            Box::new(self.auth_events.iter())
        }

        fn redacts(&self) -> Option<&Self::Id> {
            self.redacts.as_ref()
        }

        fn rejected(&self) -> bool {
            self.rejected
        }
    }

    pub fn select_auth_events(
        room_version: &str,
        event_type: &str,
        sender: &str,
        state_key: Option<&str>,
        content: &Value,
        current_state: &HashMap<(String, String), String>,
    ) -> Result<Vec<String>> {
        let rules = room_version_rules(room_version)?;
        let tl_type = TimelineEventType::from(event_type);
        let sender_id = OwnedUserId::try_from(sender)
            .map_err(|e| anyhow!("invalid sender {sender} for auth_types_for_event: {e}"))?;
        let raw_content = RawJsonValue::from_string(serde_json::to_string(content)?)?;
        let auth_types = auth_types_for_event(
            &tl_type,
            &sender_id,
            state_key,
            &raw_content,
            &rules.authorization,
        )
        .map_err(|e| anyhow!("auth_types_for_event failed: {e}"))?;

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (st, sk) in auth_types {
            if let Some(ev_id) = current_state.get(&(st.to_string(), sk)) {
                if seen.insert(ev_id.clone()) {
                    out.push(ev_id.clone());
                }
            }
        }
        Ok(out)
    }

    pub fn check_pdu_auth(
        room_version: &str,
        pdu: &FedPdu,
        events: &HashMap<OwnedEventId, Arc<FedPdu>>,
        current_state: &HashMap<(String, String), String>,
    ) -> Result<()> {
        let rules = room_version_rules(room_version)?;
        let fetch_event = |id: &EventId| -> Option<Arc<FedPdu>> { events.get(id).cloned() };

        check_state_independent_auth_rules(&rules.authorization, pdu, fetch_event)
            .map_err(|e| anyhow!("state-independent auth check failed: {e}"))?;

        let fetch_state = |ev_type: &StateEventType, state_key: &str| -> Option<Arc<FedPdu>> {
            let id_str = current_state.get(&(ev_type.to_string(), state_key.to_string()))?;
            let ev_id = OwnedEventId::try_from(id_str.as_str()).ok()?;
            events.get(&ev_id).cloned()
        };

        check_state_dependent_auth_rules(&rules.authorization, pdu, fetch_state)
            .map_err(|e| anyhow!("state-dependent auth check failed: {e}"))?;

        Ok(())
    }

    pub fn resolve_room_state_v2(
        room_version: &str,
        state_maps: &[HashMap<(String, String), String>],
        raw_events: &HashMap<String, Value>,
    ) -> Result<HashMap<(String, String), String>> {
        let rules = room_version_rules(room_version)?;
        let StateResolutionVersion::V2(state_res_rules) = rules.state_res else {
            return Err(anyhow!(
                "room version {room_version} does not use State Resolution v2"
            ));
        };

        let mut parsed_events: HashMap<OwnedEventId, Arc<FedPdu>> = HashMap::new();
        for (id_str, val) in raw_events {
            if let Ok(pdu) = FedPdu::from_value(id_str, val) {
                parsed_events.insert(pdu.event_id.clone(), Arc::new(pdu));
            }
        }

        let mut typed_maps: Vec<StateMap<OwnedEventId>> = Vec::with_capacity(state_maps.len());
        let mut auth_chains: Vec<EventIdSet<OwnedEventId>> = Vec::with_capacity(state_maps.len());

        for sm in state_maps {
            let mut typed: StateMap<OwnedEventId> = HashMap::with_capacity(sm.len());
            let mut chain_set: EventIdSet<OwnedEventId> = EventIdSet::new();
            let mut queue: VecDeque<OwnedEventId> = VecDeque::new();
            let mut visited: HashSet<OwnedEventId> = HashSet::new();

            for ((ev_type, sk), ev_id_str) in sm {
                let Ok(ev_id) = OwnedEventId::try_from(ev_id_str.as_str()) else {
                    continue;
                };
                typed.insert((StateEventType::from(ev_type.as_str()), sk.clone()), ev_id.clone());
                if visited.insert(ev_id.clone()) {
                    queue.push_back(ev_id);
                }
            }

            while let Some(cur) = queue.pop_front() {
                chain_set.insert(cur.clone());
                if let Some(ev) = parsed_events.get(&cur) {
                    for ae in &ev.auth_events {
                        if visited.insert(ae.clone()) {
                            queue.push_back(ae.clone());
                        }
                    }
                }
            }

            typed_maps.push(typed);
            auth_chains.push(chain_set);
        }

        let fetch_event = |id: &EventId| -> Option<Arc<FedPdu>> { parsed_events.get(id).cloned() };
        let fetch_conflicted_subgraph = |_conflicted: &StateMap<Vec<OwnedEventId>>| -> Option<EventIdSet<OwnedEventId>> {
            Some(EventIdSet::new())
        };

        let resolved = resolve(
            &rules.authorization,
            &state_res_rules,
            typed_maps.iter(),
            auth_chains,
            fetch_event,
            fetch_conflicted_subgraph,
        )
        .map_err(|e| anyhow!("State Resolution v2 failed: {e}"))?;

        let mut out = HashMap::with_capacity(resolved.len());
        for ((st, sk), ev_id) in resolved {
            out.insert((st.to_string(), sk), ev_id.to_string());
        }
        Ok(out)
    }

    pub fn extract_joined_remote_servers(
        state: &HashMap<(String, String), String>,
        events: &HashMap<String, Value>,
        self_server_name: &str,
    ) -> Vec<String> {
        let mut servers = HashSet::new();
        for ((ev_type, state_key), ev_id) in state {
            if ev_type != "m.room.member" {
                continue;
            }
            let Some(ev) = events.get(ev_id) else {
                continue;
            };
            let membership = ev
                .get("content")
                .and_then(|c| c.get("membership"))
                .and_then(|v| v.as_str());
            if membership != Some("join") {
                continue;
            }
            if let Some((_, domain)) = state_key.split_once(':') {
                if !domain.is_empty() && domain != self_server_name {
                    servers.insert(domain.to_string());
                }
            }
        }
        let mut list: Vec<String> = servers.into_iter().collect();
        list.sort();
        list
    }

    pub fn server_name_from_room_id(room_id: &str) -> Option<String> {
        room_id
            .split_once(':')
            .map(|(_, domain)| domain.to_string())
            .filter(|s| !s.is_empty())
    }
}
