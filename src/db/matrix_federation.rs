use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::db::Database;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct FedRoomMeta {
    pub room_id: String,
    pub room_version: String,
    pub latest_extremities: Vec<String>,
    pub max_depth: i64,
    pub origin_server: String,
    pub tombstone_replacement: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FedPuppetRecord {
    pub source_client: String,
    pub source_user_id: String,
    pub mxid: String,
    pub displayname: Option<String>,
    pub avatar_source_url: Option<String>,
    pub avatar_mxc: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FedPuppetMembership {
    pub mxid: String,
    pub room_id: String,
    pub membership: String,
    pub last_displayname: Option<String>,
    pub last_avatar_mxc: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FedMediaRecord {
    pub media_id: String,
    pub source_url: String,
    pub content_type: String,
    pub filename: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OutboundQueueItem {
    pub id: i64,
    pub destination: String,
    pub txn_id: String,
    pub pdu_json: String,
    pub attempts: i64,
}

#[derive(Clone)]
pub struct FederationStore {
    db: Database,
}

impl FederationStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub async fn init(&self) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS fed_rooms (
                room_id TEXT PRIMARY KEY,
                room_version TEXT NOT NULL,
                latest_extremities_json TEXT NOT NULL,
                max_depth INTEGER NOT NULL DEFAULT 0,
                origin_server TEXT NOT NULL DEFAULT '',
                tombstone_replacement TEXT
            );
            CREATE TABLE IF NOT EXISTS fed_events (
                event_id TEXT PRIMARY KEY,
                room_id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                state_key TEXT,
                sender TEXT NOT NULL,
                depth INTEGER NOT NULL DEFAULT 0,
                origin_server_ts INTEGER NOT NULL DEFAULT 0,
                raw_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS fed_events_room_depth_idx ON fed_events (room_id, depth);
            CREATE TABLE IF NOT EXISTS fed_room_state (
                room_id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                state_key TEXT NOT NULL,
                event_id TEXT NOT NULL,
                PRIMARY KEY (room_id, event_type, state_key)
            );
            CREATE TABLE IF NOT EXISTS fed_auth_chain (
                event_id TEXT NOT NULL,
                auth_event_id TEXT NOT NULL,
                PRIMARY KEY (event_id, auth_event_id)
            );
            CREATE TABLE IF NOT EXISTS fed_puppets (
                source_client TEXT NOT NULL,
                source_user_id TEXT NOT NULL,
                mxid TEXT NOT NULL UNIQUE,
                displayname TEXT,
                avatar_source_url TEXT,
                avatar_mxc TEXT,
                PRIMARY KEY (source_client, source_user_id)
            );
            CREATE TABLE IF NOT EXISTS fed_puppet_rooms (
                mxid TEXT NOT NULL,
                room_id TEXT NOT NULL,
                membership TEXT NOT NULL,
                last_displayname TEXT,
                last_avatar_mxc TEXT,
                PRIMARY KEY (mxid, room_id)
            );
            CREATE TABLE IF NOT EXISTS fed_server_keys (
                server_name TEXT NOT NULL,
                key_id TEXT NOT NULL,
                public_key_b64 TEXT NOT NULL,
                valid_until_ts INTEGER NOT NULL,
                PRIMARY KEY (server_name, key_id)
            );
            CREATE TABLE IF NOT EXISTS fed_media (
                media_id TEXT PRIMARY KEY,
                source_url TEXT NOT NULL,
                content_type TEXT NOT NULL,
                filename TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS fed_inbound_txns (
                origin TEXT NOT NULL,
                txn_id TEXT NOT NULL,
                received_at INTEGER NOT NULL,
                PRIMARY KEY (origin, txn_id)
            );
            CREATE TABLE IF NOT EXISTS fed_outbound_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                destination TEXT NOT NULL,
                txn_id TEXT NOT NULL,
                pdu_json TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_ts INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS fed_outbound_retry_idx ON fed_outbound_queue (next_retry_ts);
            ",
        )?;
        let _ = conn.execute("ALTER TABLE fed_media ADD COLUMN filename TEXT", []);
        Ok(())
    }

    // --- Remote signing keys ---
    pub async fn save_server_key(
        &self,
        server_name: &str,
        key_id: &str,
        public_key_b64: &str,
        valid_until_ts: i64,
    ) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute(
            "INSERT OR REPLACE INTO fed_server_keys (server_name, key_id, public_key_b64, valid_until_ts)
             VALUES (?1, ?2, ?3, ?4)",
            params![server_name, key_id, public_key_b64, valid_until_ts],
        )?;
        Ok(())
    }

    pub async fn get_server_key(&self, server_name: &str, key_id: &str) -> Result<Option<String>> {
        let conn = self.db.lock_conn().await;
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT public_key_b64, valid_until_ts FROM fed_server_keys WHERE server_name = ?1 AND key_id = ?2",
                params![server_name, key_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(k, exp)| if exp > now_millis() { Some(k) } else { None }))
    }

    // --- Rooms & Events ---
    pub async fn upsert_room(&self, room: &FedRoomMeta) -> Result<()> {
        let conn = self.db.lock_conn().await;
        let ext_json = serde_json::to_string(&room.latest_extremities)?;
        conn.execute(
            "INSERT OR REPLACE INTO fed_rooms (room_id, room_version, latest_extremities_json, max_depth, origin_server, tombstone_replacement)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                room.room_id,
                room.room_version,
                ext_json,
                room.max_depth,
                room.origin_server,
                room.tombstone_replacement
            ],
        )?;
        Ok(())
    }

    pub async fn get_room(&self, room_id: &str) -> Result<Option<FedRoomMeta>> {
        let conn = self.db.lock_conn().await;
        let row = conn
            .query_row(
                "SELECT room_id, room_version, latest_extremities_json, max_depth, origin_server, tombstone_replacement
                 FROM fed_rooms WHERE room_id = ?1",
                params![room_id],
                |r| {
                    let ext_str: String = r.get(2)?;
                    let exts = serde_json::from_str(&ext_str).unwrap_or_default();
                    Ok(FedRoomMeta {
                        room_id: r.get(0)?,
                        room_version: r.get(1)?,
                        latest_extremities: exts,
                        max_depth: r.get(3)?,
                        origin_server: r.get(4)?,
                        tombstone_replacement: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub async fn save_event(&self, event_id: &str, room_id: &str, pdu: &Value) -> Result<()> {
        let conn = self.db.lock_conn().await;
        let event_type = pdu
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let state_key = pdu
            .get("state_key")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let sender = pdu
            .get("sender")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let depth = pdu.get("depth").and_then(|v| v.as_i64()).unwrap_or(0);
        let ts = pdu
            .get("origin_server_ts")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let raw_json = serde_json::to_string(pdu)?;
        conn.execute(
            "INSERT OR IGNORE INTO fed_events (event_id, room_id, event_type, state_key, sender, depth, origin_server_ts, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![event_id, room_id, event_type, state_key, sender, depth, ts, raw_json],
        )?;
        if let Some(auth_events) = pdu.get("auth_events").and_then(|v| v.as_array()) {
            for ae in auth_events {
                if let Some(ae_id) = extract_event_id_ref(ae) {
                    conn.execute(
                        "INSERT OR IGNORE INTO fed_auth_chain (event_id, auth_event_id) VALUES (?1, ?2)",
                        params![event_id, ae_id],
                    )?;
                }
            }
        }
        Ok(())
    }

    pub async fn get_event(&self, event_id: &str) -> Result<Option<Value>> {
        let conn = self.db.lock_conn().await;
        let raw: Option<String> = conn
            .query_row(
                "SELECT raw_json FROM fed_events WHERE event_id = ?1",
                params![event_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub async fn has_event(&self, event_id: &str) -> Result<bool> {
        let conn = self.db.lock_conn().await;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM fed_events WHERE event_id = ?1",
                params![event_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub async fn get_room_events_map(&self, room_id: &str) -> Result<HashMap<String, Value>> {
        let conn = self.db.lock_conn().await;
        let mut stmt = conn.prepare("SELECT event_id, raw_json FROM fed_events WHERE room_id = ?1")?;
        let rows = stmt
            .query_map(params![room_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut map = HashMap::with_capacity(rows.len());
        for (id, raw) in rows {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                map.insert(id, v);
            }
        }
        Ok(map)
    }

    pub async fn set_room_state(
        &self,
        room_id: &str,
        state: &HashMap<(String, String), String>,
    ) -> Result<()> {
        let mut conn = self.db.lock_conn().await;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM fed_room_state WHERE room_id = ?1", params![room_id])?;
        for ((ev_type, state_key), event_id) in state {
            tx.execute(
                "INSERT INTO fed_room_state (room_id, event_type, state_key, event_id) VALUES (?1, ?2, ?3, ?4)",
                params![room_id, ev_type, state_key, event_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub async fn get_room_state(&self, room_id: &str) -> Result<HashMap<(String, String), String>> {
        let conn = self.db.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT event_type, state_key, event_id FROM fed_room_state WHERE room_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![room_id], |r| {
                Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, String>(2)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().collect())
    }

    pub async fn get_auth_chain_ids(&self, seed_ids: &[String]) -> Result<Vec<String>> {
        let conn = self.db.lock_conn().await;
        let mut visited = HashSet::new();
        let mut queue: VecDeque<String> = seed_ids.iter().cloned().collect();
        let mut out = Vec::new();

        while let Some(cur) = queue.pop_front() {
            if !visited.insert(cur.clone()) {
                continue;
            }
            out.push(cur.clone());
            let mut stmt =
                conn.prepare("SELECT auth_event_id FROM fed_auth_chain WHERE event_id = ?1")?;
            let parents = stmt
                .query_map(params![cur], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for p in parents {
                if !visited.contains(&p) {
                    queue.push_back(p);
                }
            }
        }
        Ok(out)
    }

    pub async fn get_missing_events_between(
        &self,
        room_id: &str,
        earliest: &[String],
        latest: &[String],
        limit: usize,
    ) -> Result<Vec<Value>> {
        let stop_set: HashSet<&str> = earliest.iter().map(String::as_str).collect();
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = latest.iter().cloned().collect();
        let mut results = Vec::new();
        let events = self.get_room_events_map(room_id).await?;

        while let Some(id) = queue.pop_front() {
            if results.len() >= limit {
                break;
            }
            if stop_set.contains(id.as_str()) || !visited.insert(id.clone()) {
                continue;
            }
            if let Some(ev) = events.get(&id) {
                if !latest.contains(&id) {
                    results.push(ev.clone());
                }
                if let Some(prevs) = ev.get("prev_events").and_then(|v| v.as_array()) {
                    for p in prevs {
                        if let Some(pid) = extract_event_id_ref(p) {
                            if !stop_set.contains(pid.as_str()) && !visited.contains(&pid) {
                                queue.push_back(pid);
                            }
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    pub async fn backfill_events(
        &self,
        room_id: &str,
        from_ids: &[String],
        limit: usize,
    ) -> Result<Vec<Value>> {
        let events = self.get_room_events_map(room_id).await?;
        let mut visited = HashSet::new();
        let mut queue: VecDeque<String> = from_ids.iter().cloned().collect();
        let mut out = Vec::new();

        while let Some(id) = queue.pop_front() {
            if out.len() >= limit {
                break;
            }
            if !visited.insert(id.clone()) {
                continue;
            }
            if let Some(ev) = events.get(&id) {
                out.push(ev.clone());
                if let Some(prevs) = ev.get("prev_events").and_then(|v| v.as_array()) {
                    for p in prevs {
                        if let Some(pid) = extract_event_id_ref(p) {
                            if !visited.contains(&pid) {
                                queue.push_back(pid);
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    // --- Puppets ---
    pub async fn upsert_puppet(&self, puppet: &FedPuppetRecord) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute(
            "INSERT OR REPLACE INTO fed_puppets (source_client, source_user_id, mxid, displayname, avatar_source_url, avatar_mxc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                puppet.source_client,
                puppet.source_user_id,
                puppet.mxid,
                puppet.displayname,
                puppet.avatar_source_url,
                puppet.avatar_mxc
            ],
        )?;
        Ok(())
    }

    pub async fn get_puppet_by_source(
        &self,
        source_client: &str,
        source_user_id: &str,
    ) -> Result<Option<FedPuppetRecord>> {
        let conn = self.db.lock_conn().await;
        let row = conn
            .query_row(
                "SELECT source_client, source_user_id, mxid, displayname, avatar_source_url, avatar_mxc
                 FROM fed_puppets WHERE source_client = ?1 AND source_user_id = ?2",
                params![source_client, source_user_id],
                |r| {
                    Ok(FedPuppetRecord {
                        source_client: r.get(0)?,
                        source_user_id: r.get(1)?,
                        mxid: r.get(2)?,
                        displayname: r.get(3)?,
                        avatar_source_url: r.get(4)?,
                        avatar_mxc: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub async fn get_puppet_by_mxid(&self, mxid: &str) -> Result<Option<FedPuppetRecord>> {
        let conn = self.db.lock_conn().await;
        let row = conn
            .query_row(
                "SELECT source_client, source_user_id, mxid, displayname, avatar_source_url, avatar_mxc
                 FROM fed_puppets WHERE mxid = ?1",
                params![mxid],
                |r| {
                    Ok(FedPuppetRecord {
                        source_client: r.get(0)?,
                        source_user_id: r.get(1)?,
                        mxid: r.get(2)?,
                        displayname: r.get(3)?,
                        avatar_source_url: r.get(4)?,
                        avatar_mxc: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub async fn upsert_puppet_membership(&self, m: &FedPuppetMembership) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute(
            "INSERT OR REPLACE INTO fed_puppet_rooms (mxid, room_id, membership, last_displayname, last_avatar_mxc)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![m.mxid, m.room_id, m.membership, m.last_displayname, m.last_avatar_mxc],
        )?;
        Ok(())
    }

    pub async fn get_puppet_membership(
        &self,
        mxid: &str,
        room_id: &str,
    ) -> Result<Option<FedPuppetMembership>> {
        let conn = self.db.lock_conn().await;
        let row = conn
            .query_row(
                "SELECT mxid, room_id, membership, last_displayname, last_avatar_mxc
                 FROM fed_puppet_rooms WHERE mxid = ?1 AND room_id = ?2",
                params![mxid, room_id],
                |r| {
                    Ok(FedPuppetMembership {
                        mxid: r.get(0)?,
                        room_id: r.get(1)?,
                        membership: r.get(2)?,
                        last_displayname: r.get(3)?,
                        last_avatar_mxc: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub async fn list_room_puppets(&self, room_id: &str) -> Result<Vec<String>> {
        let conn = self.db.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT mxid FROM fed_puppet_rooms WHERE room_id = ?1 AND membership = 'join'",
        )?;
        let rows = stmt
            .query_map(params![room_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // --- Media proxy registry ---
    pub async fn register_media(
        &self,
        media_id: &str,
        source_url: &str,
        content_type: &str,
        filename: Option<&str>,
    ) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute(
            "INSERT OR REPLACE INTO fed_media (media_id, source_url, content_type, filename, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![media_id, source_url, content_type, filename, now_millis()],
        )?;
        Ok(())
    }

    pub async fn get_media(&self, media_id: &str) -> Result<Option<FedMediaRecord>> {
        let conn = self.db.lock_conn().await;
        let row = conn
            .query_row(
                "SELECT media_id, source_url, content_type, filename FROM fed_media WHERE media_id = ?1",
                params![media_id],
                |r| {
                    Ok(FedMediaRecord {
                        media_id: r.get(0)?,
                        source_url: r.get(1)?,
                        content_type: r.get(2)?,
                        filename: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    // --- Inbound txn deduplication ---
    pub async fn mark_inbound_txn(&self, origin: &str, txn_id: &str) -> Result<bool> {
        let conn = self.db.lock_conn().await;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO fed_inbound_txns (origin, txn_id, received_at) VALUES (?1, ?2, ?3)",
            params![origin, txn_id, now_millis()],
        )?;
        Ok(changed > 0)
    }

    // --- Outbound retry queue ---
    pub async fn enqueue_outbound(
        &self,
        destination: &str,
        txn_id: &str,
        pdu_json: &str,
        delay_ms: i64,
    ) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute(
            "INSERT INTO fed_outbound_queue (destination, txn_id, pdu_json, attempts, next_retry_ts)
             VALUES (?1, ?2, ?3, 1, ?4)",
            params![destination, txn_id, pdu_json, now_millis() + delay_ms],
        )?;
        Ok(())
    }

    pub async fn fetch_due_outbound(&self, limit: usize) -> Result<Vec<OutboundQueueItem>> {
        let conn = self.db.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT id, destination, txn_id, pdu_json, attempts
             FROM fed_outbound_queue
             WHERE next_retry_ts <= ?1
             ORDER BY next_retry_ts ASC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![now_millis(), limit as i64], |r| {
                Ok(OutboundQueueItem {
                    id: r.get(0)?,
                    destination: r.get(1)?,
                    txn_id: r.get(2)?,
                    pdu_json: r.get(3)?,
                    attempts: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub async fn delete_outbound(&self, id: i64) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute("DELETE FROM fed_outbound_queue WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub async fn reschedule_outbound(&self, id: i64, attempts: i64, delay_ms: i64) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute(
            "UPDATE fed_outbound_queue SET attempts = ?1, next_retry_ts = ?2 WHERE id = ?3",
            params![attempts, now_millis() + delay_ms, id],
        )?;
        Ok(())
    }

    pub async fn mark_all_outbound_due_now(&self) -> Result<()> {
        let conn = self.db.lock_conn().await;
        conn.execute("UPDATE fed_outbound_queue SET next_retry_ts = 0", [])?;
        Ok(())
    }
}

pub fn extract_event_id_ref(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    // Room v1-v2 tuple format ["$id", {"sha256": "..."}]
    val.as_array()
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
}
