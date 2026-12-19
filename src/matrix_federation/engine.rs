use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::config::MatrixFederationConfig;
use crate::db::Database;
use crate::matrix_federation::signing::{
    canonical_json_bytes, now_millis, pct_encode, SigningKeyManager, SUPPORTED_ROOM_VERSIONS,
};
use crate::matrix_federation::state::{
    extract_joined_remote_servers, resolve_room_state_v2, select_auth_events,
    server_name_from_room_id,
};
use crate::matrix_federation::store::{
    extract_event_id_ref, FedPuppetMembership, FedPuppetRecord, FedRoomMeta, FederationStore,
};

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
        json!({ "m.server": target })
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
        let mut hasher = Sha256::new();
        hasher.update(source_url.as_bytes());
        let digest = hasher.finalize();
        let media_id = hex::encode(&digest[..12]);
        let mime = if content_type.trim().is_empty() {
            "application/octet-stream"
        } else {
            content_type.trim()
        };
        self.store.register_media(&media_id, source_url, mime).await?;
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
                .filter(|s| !s.is_empty())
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
            let mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| rec.content_type.clone());
            let bytes = resp.bytes().await?.to_vec();
            (bytes, mime)
        };

        let boundary = format!("tietie_fed_{}", Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(bytes.len() + 256);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: application/json\r\n\r\n{{}}\r\n--{boundary}\r\nContent-Type: {resolved_mime}\r\nContent-Disposition: inline\r\n\r\n"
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
                let mut content = json!({
                    "membership": "join",
                });
                if let Some(name) = &puppet.displayname {
                    content["displayname"] = json!(name);
                }
                if let Some(av) = &puppet.avatar_mxc {
                    content["avatar_url"] = json!(av);
                }
                if let Err(err) = self
                    .build_and_send_pdu_locked(
                        room_id,
                        &puppet.mxid,
                        "m.room.member",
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

    pub async fn send_puppet_message(
        &self,
        room_id: &str,
        puppet_input: &PuppetProfileInput,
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
                "m.room.message",
                None,
                content,
                None,
            )
            .await?;
        Ok((event_id, puppet.mxid))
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
        let fallback_body = new_content
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut content = json!({
            "msgtype": new_content.get("msgtype").and_then(|v| v.as_str()).unwrap_or("m.text"),
            "body": format!("* {fallback_body}"),
            "m.new_content": new_content,
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": target_event_id,
            }
        });
        if let Some(fmt) = content["m.new_content"].get("format").cloned() {
            content["format"] = fmt;
        }
        if let Some(fb) = content["m.new_content"]
            .get("formatted_body")
            .and_then(|v| v.as_str())
        {
            content["formatted_body"] = json!(format!("* {fb}"));
        }

        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;
        self.build_and_send_pdu_locked(room_id, &puppet.mxid, "m.room.message", None, content, None)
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
        let content = json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": target_event_id,
                "key": reaction_key,
            }
        });
        let lock = self.room_lock(room_id).await;
        let _guard = lock.lock().await;
        self.build_and_send_pdu_locked(room_id, &puppet.mxid, "m.reaction", None, content, None)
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
        let mut content = json!({ "redacts": target_event_id });
        if let Some(r) = reason {
            content["reason"] = json!(r);
        }
        self.build_and_send_pdu_locked(
            room_id,
            mxid,
            "m.room.redaction",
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
            return Ok(json!({ "pdus": {} }));
        }

        let mut pdu_results = serde_json::Map::new();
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

            if let Err(err) = self.keys.verify_remote_pdu(&pdu, &room_version).await {
                tracing::warn!("[MatrixFed] rejecting unverified PDU {event_id} from {origin}: {err}");
                pdu_results.insert(event_id, json!({ "error": err.to_string() }));
                continue;
            }

            if self.store.has_event(&event_id).await? {
                pdu_results.insert(event_id, json!({}));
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
            pdu_results.insert(event_id, json!({}));
        }

        Ok(json!({ "pdus": Value::Object(pdu_results) }))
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
        Ok(Some(json!({
            "origin": self.server_name(),
            "origin_server_ts": now_millis(),
            "pdus": [pdu],
        })))
    }

    pub async fn get_event_auth_response(&self, event_id: &str) -> Result<Value> {
        let ids = self.store.get_auth_chain_ids(&[event_id.to_string()]).await?;
        let mut chain = Vec::new();
        for id in ids {
            if id == event_id {
                continue;
            }
            if let Some(ev) = self.store.get_event(&id).await? {
                chain.push(ev);
            }
        }
        Ok(json!({ "auth_chain": chain }))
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
                pdus.push(ev);
            }
        }
        let pdu_set: HashSet<&str> = pdu_ids.iter().map(String::as_str).collect();
        let mut auth_chain = Vec::new();
        for id in auth_ids {
            if !pdu_set.contains(id.as_str()) {
                if let Some(ev) = self.store.get_event(&id).await? {
                    auth_chain.push(ev);
                }
            }
        }
        Ok(Some(json!({
            "pdus": pdus,
            "auth_chain": auth_chain,
        })))
    }

    pub async fn get_state_ids_response(&self, room_id: &str) -> Result<Option<Value>> {
        if self.store.get_room(room_id).await?.is_none() {
            return Ok(None);
        }
        let state = self.store.get_room_state(room_id).await?;
        let pdu_ids: Vec<String> = state.values().cloned().collect();
        let auth_chain_ids = self.store.get_auth_chain_ids(&pdu_ids).await?;
        Ok(Some(json!({
            "pdu_ids": pdu_ids,
            "auth_chain_ids": auth_chain_ids,
        })))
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
        Ok(json!({ "events": events }))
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
        Ok(json!({
            "origin": self.server_name(),
            "origin_server_ts": now_millis(),
            "pdus": pdus,
        }))
    }

    pub async fn get_profile_response(
        &self,
        user_id: &str,
        field: Option<&str>,
    ) -> Result<Option<Value>> {
        let Some(puppet) = self.store.get_puppet_by_mxid(user_id).await? else {
            return Ok(None);
        };
        let mut obj = serde_json::Map::new();
        match field {
            Some("displayname") => {
                if let Some(dn) = puppet.displayname {
                    obj.insert("displayname".to_string(), json!(dn));
                }
            }
            Some("avatar_url") => {
                if let Some(av) = puppet.avatar_mxc {
                    obj.insert("avatar_url".to_string(), json!(av));
                }
            }
            _ => {
                if let Some(dn) = puppet.displayname {
                    obj.insert("displayname".to_string(), json!(dn));
                }
                if let Some(av) = puppet.avatar_mxc {
                    obj.insert("avatar_url".to_string(), json!(av));
                }
            }
        }
        Ok(Some(Value::Object(obj)))
    }
}
