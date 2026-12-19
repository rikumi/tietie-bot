use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use ruma_common::room_version_rules::RoomVersionRules;
use ruma_common::serde::Base64;
use ruma_common::{CanonicalJsonObject, CanonicalJsonValue, RoomVersionId};
use ruma_signatures::{
    hash_and_sign_event, reference_hash, sign_json, verify_event, verify_json, Ed25519KeyPair,
    PublicKeyMap, Verified,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::matrix_federation::store::FederationStore;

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
        let valid_until_ts = now_millis() + 7 * 24 * 60 * 60 * 1000;
        let payload = json!({
            "server_name": self.server_name,
            "valid_until_ts": valid_until_ts,
            "verify_keys": {
                &self.key_id: {
                    "key": self.public_key_b64
                }
            },
            "old_verify_keys": {}
        });
        let mut canonical = json_to_canonical_object(&payload)?;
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
        let mut envelope = json!({
            "method": method.to_ascii_uppercase(),
            "uri": uri,
            "origin": self.server_name,
            "destination": destination,
        });
        if let Some(body) = content {
            envelope["content"] = body.clone();
        }
        let mut canonical = json_to_canonical_object(&envelope)?;
        sign_json(&self.server_name, self.key_pair.as_ref(), &mut canonical)
            .map_err(|e| anyhow!("failed to sign X-Matrix request: {e}"))?;
        let sig = canonical
            .get("signatures")
            .and_then(|v| v.as_object())
            .and_then(|m| m.get(&self.server_name))
            .and_then(|v| v.as_object())
            .and_then(|m| m.get(&self.key_id))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing signature after sign_json"))?;
        Ok(format!(
            "X-Matrix origin=\"{}\",destination=\"{}\",key=\"{}\",sig=\"{}\"",
            self.server_name, destination, self.key_id, sig
        ))
    }

    pub async fn verify_x_matrix_request(
        &self,
        auth_header: &str,
        method: &str,
        uri: &str,
        content: Option<&Value>,
    ) -> Result<String> {
        let parsed = parse_x_matrix_header(auth_header)?;
        if let Some(dest) = &parsed.destination {
            if dest != &self.server_name {
                return Err(anyhow!(
                    "X-Matrix destination mismatch: expected {}, got {dest}",
                    self.server_name
                ));
            }
        }
        let pub_b64 = self
            .get_remote_verify_key(&parsed.origin, &parsed.key_id)
            .await?;
        let pk_map = build_public_key_map(&parsed.origin, &parsed.key_id, &pub_b64)?;

        let mut last_err = None;
        for candidate_uri in build_x_matrix_uri_candidates(uri) {
            let mut envelope = json!({
                "method": method.to_ascii_uppercase(),
                "uri": candidate_uri,
                "origin": parsed.origin,
                "destination": self.server_name,
                "signatures": {
                    &parsed.origin: {
                        &parsed.key_id: parsed.sig
                    }
                }
            });
            if let Some(body) = content {
                envelope["content"] = body.clone();
            }
            let canonical = json_to_canonical_object(&envelope)?;
            match verify_json(&pk_map, &canonical) {
                Ok(()) => return Ok(parsed.origin),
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
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(delegated) = val.get("m.server").and_then(|v| v.as_str()) {
                        let target = delegated.trim();
                        if !target.is_empty() {
                            let url = if has_explicit_port(target) {
                                format!("https://{target}")
                            } else {
                                format!("https://{target}:8448")
                            };
                            self.endpoint_cache
                                .lock()
                                .await
                                .insert(server_name.to_string(), (url.clone(), now + 3_600_000));
                            return url;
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
        let doc_server = doc
            .get("server_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("key doc missing server_name"))?;
        if doc_server != expected_server {
            return Err(anyhow!("key doc server_name mismatch"));
        }
        let valid_until_ts = doc
            .get("valid_until_ts")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| now_millis() + 86_400_000);
        let mut keys = HashMap::new();
        let mut verify_set = BTreeMap::new();
        if let Some(vk) = doc.get("verify_keys").and_then(|v| v.as_object()) {
            for (kid, entry) in vk {
                if let Some(k) = entry.get("key").and_then(|v| v.as_str()) {
                    keys.insert(kid.clone(), k.to_string());
                    if let Ok(b) = Base64::parse(k.as_bytes()) {
                        verify_set.insert(kid.clone(), b);
                    }
                }
            }
        }
        if let Some(old) = doc.get("old_verify_keys").and_then(|v| v.as_object()) {
            for (kid, entry) in old {
                if let Some(k) = entry.get("key").and_then(|v| v.as_str()) {
                    keys.insert(kid.clone(), k.to_string());
                }
            }
        }
        if !verify_set.is_empty() {
            let canonical = json_to_canonical_object(doc)?;
            let mut pk_map = BTreeMap::new();
            pk_map.insert(expected_server.to_string(), verify_set);
            verify_json(&pk_map, &canonical)
                .map_err(|e| anyhow!("invalid self-signature on key doc from {expected_server}: {e}"))?;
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

pub struct ParsedXMatrix {
    pub origin: String,
    pub destination: Option<String>,
    pub key_id: String,
    pub sig: String,
}

pub fn parse_x_matrix_header(header: &str) -> Result<ParsedXMatrix> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("X-Matrix ")
        .or_else(|| trimmed.strip_prefix("x-matrix "))
        .ok_or_else(|| anyhow!("Authorization header is not X-Matrix"))?;

    let mut origin = None;
    let mut destination = None;
    let mut key_id = None;
    let mut sig = None;

    for part in rest.split(',') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let val = v.trim().trim_matches('"').to_string();
        match k.trim() {
            "origin" => origin = Some(val),
            "destination" => destination = Some(val),
            "key" => key_id = Some(val),
            "sig" => sig = Some(val),
            _ => {}
        }
    }

    Ok(ParsedXMatrix {
        origin: origin.ok_or_else(|| anyhow!("X-Matrix missing origin"))?,
        destination,
        key_id: key_id.ok_or_else(|| anyhow!("X-Matrix missing key"))?,
        sig: sig.ok_or_else(|| anyhow!("X-Matrix missing sig"))?,
    })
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
