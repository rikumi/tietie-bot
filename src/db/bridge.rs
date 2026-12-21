use std::collections::{BTreeMap, HashMap};
use std::future::Future;

use anyhow::Result;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

use super::Database;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BridgedChat {
    pub client_name: String,
    pub chat_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeGroup {
    pub group_id: String,
    pub members: Vec<BridgedChat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterBridgeResult {
    pub group_id: String,
    pub members: Vec<BridgedChat>,
    pub merged: bool,
    pub already_in_same_group: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoveBridgeResult {
    pub removed: bool,
    pub dissolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeMigrationReport {
    pub legacy_row_count: usize,
    pub groups: Vec<BridgeGroup>,
}

/// Canonicalize platform-specific chat IDs stored in `bridge_v2`.
/// Twitter 1:1 DM URLs use `<uid1>-<uid2>` while the XChat API uses `<uid1>:<uid2>`.
pub fn canonicalize_bridge_chat_id(client_name: &str, chat_id: &str) -> String {
    let trimmed = chat_id.trim();
    if client_name == "twitter" {
        if let Some((a, b)) = trimmed.split_once('-') {
            if !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
            {
                return format!("{a}:{b}");
            }
        }
    }
    trimmed.to_string()
}

fn query_group_members(conn: &rusqlite::Connection, group_id: &str) -> Result<Vec<BridgedChat>> {
    let mut stmt = conn.prepare(
        "SELECT client_name, chat_id FROM bridge_v2 WHERE group_id = ?1 ORDER BY client_name, chat_id",
    )?;
    let rows = stmt
        .query_map(params![group_id], |row| {
            Ok(BridgedChat {
                client_name: row.get(0)?,
                chat_id: row.get(1)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_all_groups(conn: &rusqlite::Connection) -> Result<Vec<BridgeGroup>> {
    let mut stmt = conn.prepare(
        "SELECT group_id, client_name, chat_id FROM bridge_v2 ORDER BY group_id, client_name, chat_id",
    )?;
    let mut by_group: BTreeMap<String, Vec<BridgedChat>> = BTreeMap::new();
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            BridgedChat {
                client_name: row.get(1)?,
                chat_id: row.get(2)?,
            },
        ))
    })?;
    for row in rows {
        let (group_id, member) = row?;
        by_group.entry(group_id).or_default().push(member);
    }
    Ok(by_group
        .into_iter()
        .filter(|(_, members)| members.len() >= 2)
        .map(|(group_id, members)| BridgeGroup { group_id, members })
        .collect())
}

struct UnionFind {
    parent: HashMap<(String, String), (String, String)>,
}

impl UnionFind {
    fn new() -> Self {
        Self {
            parent: HashMap::new(),
        }
    }

    fn ensure(&mut self, node: (String, String)) {
        self.parent.entry(node.clone()).or_insert(node);
    }

    fn find(&mut self, node: &(String, String)) -> (String, String) {
        let mut root = node.clone();
        while let Some(p) = self.parent.get(&root) {
            if p == &root {
                break;
            }
            root = p.clone();
        }
        let mut cur = node.clone();
        while cur != root {
            let next = self.parent.get(&cur).cloned().unwrap();
            self.parent.insert(cur, root.clone());
            cur = next;
        }
        root
    }

    fn union(&mut self, a: (String, String), b: (String, String)) {
        self.ensure(a.clone());
        self.ensure(b.clone());
        let ra = self.find(&a);
        let rb = self.find(&b);
        if ra != rb {
            self.parent.insert(rb, ra);
        }
    }
}

impl Database {
    pub async fn init_bridge(&self) -> Result<()> {
        let report = {
            let mut conn = self.lock_conn().await;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "CREATE TABLE IF NOT EXISTS bridge_v2 (
                    group_id TEXT NOT NULL,
                    client_name TEXT NOT NULL,
                    chat_id TEXT NOT NULL,
                    PRIMARY KEY (client_name, chat_id)
                )",
                [],
            )?;
            tx.execute(
                "CREATE INDEX IF NOT EXISTS bridge_v2_group_index ON bridge_v2 (group_id)",
                [],
            )?;

            let legacy_exists: Option<String> = tx
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'bridge'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;

            let report = if legacy_exists.is_some() {
                let legacy_rows: Vec<(String, String, String, String)> = {
                    let mut stmt = tx.prepare(
                        "SELECT from_client, from_chat_id, to_client, to_chat_id FROM bridge",
                    )?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows
                };
                let existing_rows: Vec<(String, String, String)> = {
                    let mut stmt =
                        tx.prepare("SELECT group_id, client_name, chat_id FROM bridge_v2")?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows
                };

                let mut uf = UnionFind::new();
                let mut existing_group_by_node: HashMap<(String, String), String> = HashMap::new();
                let mut existing_by_group: HashMap<String, Vec<(String, String)>> = HashMap::new();
                for (gid, client, chat) in existing_rows {
                    let key = (client, chat);
                    uf.ensure(key.clone());
                    existing_group_by_node.insert(key.clone(), gid.clone());
                    existing_by_group.entry(gid).or_default().push(key);
                }
                for members in existing_by_group.values() {
                    for m in members.iter().skip(1) {
                        uf.union(members[0].clone(), m.clone());
                    }
                }
                for (fc, fchat, tc, tchat) in &legacy_rows {
                    if fc.is_empty() || fchat.is_empty() || tc.is_empty() || tchat.is_empty() {
                        continue;
                    }
                    let a = (fc.clone(), fchat.clone());
                    let b = (tc.clone(), tchat.clone());
                    if a == b {
                        continue;
                    }
                    uf.union(a, b);
                }

                let nodes: Vec<(String, String)> = uf.parent.keys().cloned().collect();
                let mut components: HashMap<(String, String), Vec<(String, String)>> =
                    HashMap::new();
                for node in nodes {
                    let root = uf.find(&node);
                    components.entry(root).or_default().push(node);
                }

                for comp in components.into_values() {
                    if comp.len() < 2 {
                        continue;
                    }
                    let group_id = comp
                        .iter()
                        .find_map(|n| existing_group_by_node.get(n).cloned())
                        .unwrap_or_else(|| Uuid::new_v4().to_string());
                    for (client_name, chat_id) in comp {
                        tx.execute(
                            "INSERT OR REPLACE INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?1, ?2, ?3)",
                            params![group_id, client_name, chat_id],
                        )?;
                    }
                }

                let has_backup: Option<String> = tx
                    .query_row(
                        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'bridge_legacy'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if has_backup.is_some() {
                    tx.execute("DROP TABLE bridge", [])?;
                } else {
                    tx.execute("ALTER TABLE bridge RENAME TO bridge_legacy", [])?;
                }

                let groups = query_all_groups(&tx)?;
                tracing::info!(
                    "[Database] Migrated legacy bridge table ({} rows) into {} bridge_v2 group(s)",
                    legacy_rows.len(),
                    groups.len()
                );
                Some(BridgeMigrationReport {
                    legacy_row_count: legacy_rows.len(),
                    groups,
                })
            } else {
                None
            };

            // Normalize any existing Twitter 1:1 DM chat IDs from `<uid1>-<uid2>` to `<uid1>:<uid2>`.
            let twitter_rows: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT group_id, chat_id FROM bridge_v2 WHERE client_name = 'twitter'",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for (gid, old_id) in twitter_rows {
                let canonical = canonicalize_bridge_chat_id("twitter", &old_id);
                if canonical == old_id {
                    continue;
                }
                let existing_gid: Option<String> = tx
                    .query_row(
                        "SELECT group_id FROM bridge_v2 WHERE client_name = 'twitter' AND chat_id = ?1",
                        params![canonical],
                        |r| r.get(0),
                    )
                    .optional()?;
                match existing_gid {
                    None => {
                        tx.execute(
                            "UPDATE bridge_v2 SET chat_id = ?1 WHERE client_name = 'twitter' AND chat_id = ?2",
                            params![canonical, old_id],
                        )?;
                    }
                    Some(target_gid) if target_gid == gid => {
                        tx.execute(
                            "DELETE FROM bridge_v2 WHERE client_name = 'twitter' AND chat_id = ?1",
                            params![old_id],
                        )?;
                    }
                    Some(target_gid) => {
                        tx.execute(
                            "DELETE FROM bridge_v2 WHERE client_name = 'twitter' AND chat_id = ?1",
                            params![old_id],
                        )?;
                        tx.execute(
                            "UPDATE bridge_v2 SET group_id = ?1 WHERE group_id = ?2",
                            params![target_gid, gid],
                        )?;
                    }
                }
            }

            tx.commit()?;
            report
        };

        if let Some(rep) = report {
            *self.bridge_migration_report.lock().await = Some(rep);
        }
        Ok(())
    }

    pub async fn consume_bridge_migration_report(&self) -> Option<BridgeMigrationReport> {
        self.bridge_migration_report.lock().await.take()
    }

    pub async fn get_bridged_chats(
        &self,
        client_name: &str,
        chat_id: &str,
    ) -> Result<Vec<BridgedChat>> {
        let chat_id = canonicalize_bridge_chat_id(client_name, chat_id);
        let conn = self.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT b2.client_name, b2.chat_id
             FROM bridge_v2 b1
             JOIN bridge_v2 b2 ON b1.group_id = b2.group_id
             WHERE b1.client_name = ?1 AND b1.chat_id = ?2
               AND NOT (b2.client_name = ?1 AND b2.chat_id = ?2)
             ORDER BY b2.client_name, b2.chat_id",
        )?;
        let rows = stmt
            .query_map(params![client_name, chat_id], |row| {
                Ok(BridgedChat {
                    client_name: row.get(0)?,
                    chat_id: row.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub async fn get_bridge_group(
        &self,
        client_name: &str,
        chat_id: &str,
    ) -> Result<Option<BridgeGroup>> {
        let chat_id = canonicalize_bridge_chat_id(client_name, chat_id);
        let conn = self.lock_conn().await;
        let group_id: Option<String> = conn
            .query_row(
                "SELECT group_id FROM bridge_v2 WHERE client_name = ?1 AND chat_id = ?2",
                params![client_name, chat_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(group_id) = group_id else {
            return Ok(None);
        };
        let members = query_group_members(&conn, &group_id)?;
        if members.len() < 2 {
            return Ok(None);
        }
        Ok(Some(BridgeGroup { group_id, members }))
    }

    pub async fn list_all_bridged_chats(&self) -> Result<Vec<BridgedChat>> {
        let conn = self.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT client_name, chat_id FROM bridge_v2
             ORDER BY CASE client_name
                 WHEN 'telegram' THEN 0
                 WHEN 'twitter' THEN 1
                 WHEN 'discord-bot' THEN 2
                 WHEN 'discord' THEN 3
                 ELSE 4
             END, group_id, chat_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(BridgedChat {
                    client_name: row.get(0)?,
                    chat_id: row.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub async fn register_bridge(
        &self,
        a_client: &str,
        a_chat_id: &str,
        b_client: &str,
        b_chat_id: &str,
    ) -> Result<Option<RegisterBridgeResult>> {
        let a_chat_id = canonicalize_bridge_chat_id(a_client, a_chat_id);
        let b_chat_id = canonicalize_bridge_chat_id(b_client, b_chat_id);
        if a_client == b_client && a_chat_id == b_chat_id {
            return Ok(None);
        }
        let mut conn = self.lock_conn().await;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let group_a: Option<String> = tx
            .query_row(
                "SELECT group_id FROM bridge_v2 WHERE client_name = ?1 AND chat_id = ?2",
                params![a_client, a_chat_id],
                |row| row.get(0),
            )
            .optional()?;
        let group_b: Option<String> = tx
            .query_row(
                "SELECT group_id FROM bridge_v2 WHERE client_name = ?1 AND chat_id = ?2",
                params![b_client, b_chat_id],
                |row| row.get(0),
            )
            .optional()?;

        let (group_id, merged, already_in_same_group) = match (group_a, group_b) {
            (None, None) => {
                let gid = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?1, ?2, ?3)",
                    params![gid, a_client, a_chat_id],
                )?;
                tx.execute(
                    "INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?1, ?2, ?3)",
                    params![gid, b_client, b_chat_id],
                )?;
                (gid, false, false)
            }
            (Some(gid), None) => {
                tx.execute(
                    "INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?1, ?2, ?3)",
                    params![gid, b_client, b_chat_id],
                )?;
                (gid, false, false)
            }
            (None, Some(gid)) => {
                tx.execute(
                    "INSERT INTO bridge_v2 (group_id, client_name, chat_id) VALUES (?1, ?2, ?3)",
                    params![gid, a_client, a_chat_id],
                )?;
                (gid, false, false)
            }
            (Some(ga), Some(gb)) if ga == gb => (ga, false, true),
            (Some(ga), Some(gb)) => {
                tx.execute(
                    "UPDATE bridge_v2 SET group_id = ?1 WHERE group_id = ?2",
                    params![ga, gb],
                )?;
                (ga, true, false)
            }
        };

        let members = query_group_members(&tx, &group_id)?;
        tx.commit()?;
        Ok(Some(RegisterBridgeResult {
            group_id,
            members,
            merged,
            already_in_same_group,
        }))
    }

    pub async fn remove_bridge(
        &self,
        client_name: &str,
        chat_id: &str,
    ) -> Result<RemoveBridgeResult> {
        let chat_id = canonicalize_bridge_chat_id(client_name, chat_id);
        let mut conn = self.lock_conn().await;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let group_id: Option<String> = tx
            .query_row(
                "SELECT group_id FROM bridge_v2 WHERE client_name = ?1 AND chat_id = ?2",
                params![client_name, chat_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(group_id) = group_id else {
            tx.commit()?;
            return Ok(RemoveBridgeResult {
                removed: false,
                dissolved: false,
            });
        };

        tx.execute(
            "DELETE FROM bridge_v2 WHERE client_name = ?1 AND chat_id = ?2",
            params![client_name, chat_id],
        )?;
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM bridge_v2 WHERE group_id = ?1",
            params![group_id],
            |row| row.get(0),
        )?;
        let mut dissolved = false;
        if remaining < 2 {
            tx.execute("DELETE FROM bridge_v2 WHERE group_id = ?1", params![group_id])?;
            dissolved = true;
        }
        tx.commit()?;
        Ok(RemoveBridgeResult {
            removed: true,
            dissolved,
        })
    }
}

pub async fn format_bridge_migration_report<F, Fut>(
    report: &BridgeMigrationReport,
    resolve_title: F,
    max_chunk_chars: usize,
) -> Vec<String>
where
    F: Fn(String, String) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let header = format!(
        "[BridgeV2] 已完成 bridge -> bridge_v2 迁移（处理旧记录 {} 条，共 {} 个桥接组）",
        report.legacy_row_count,
        report.groups.len()
    );
    if report.groups.is_empty() {
        return vec![format!("{header}：未生成有效桥接组")];
    }

    let mut blocks = Vec::with_capacity(report.groups.len());
    for (idx, group) in report.groups.iter().enumerate() {
        let mut lines = Vec::with_capacity(group.members.len());
        for m in &group.members {
            let title = resolve_title(m.client_name.clone(), m.chat_id.clone()).await;
            let suffix = title.map(|t| format!("「{t}」")).unwrap_or_default();
            lines.push(format!("  - {}: {}{}", m.client_name, m.chat_id, suffix));
        }
        let short_id: String = group.group_id.chars().take(8).collect();
        blocks.push(format!(
            "桥接组 #{}（{} 个会话，ID: {}）：\n{}",
            idx + 1,
            group.members.len(),
            short_id,
            lines.join("\n")
        ));
    }

    let mut chunks = Vec::new();
    let mut current = format!("{header}：\n");
    let mut push_piece = |piece: &str| {
        let next = if current.is_empty() {
            piece.to_string()
        } else {
            format!("{current}\n{piece}")
        };
        if !current.is_empty() && next.chars().count() > max_chunk_chars {
            chunks.push(current.trim_end().to_string());
            current = format!("[BridgeV2] 迁移桥接组列表（续）：\n{piece}");
        } else {
            current = next;
        }
    };

    for block in &blocks {
        if block.chars().count() <= max_chunk_chars.saturating_sub(40) {
            push_piece(block);
        } else {
            for line in block.lines() {
                push_piece(line);
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current.trim_end().to_string());
    }
    chunks
}
