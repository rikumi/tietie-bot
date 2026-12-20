use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};

use super::Database;

#[derive(Debug, Clone)]
pub struct AutoReactRule {
    pub keyword: String,
    pub emoji_name: String,
}

#[derive(Debug, Clone)]
pub struct FoodCount {
    pub name: String,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct StickerRecord {
    pub user_id: String,
    pub client_name: String,
    pub name: String,
    pub telegram_file_id: String,
}

#[derive(Debug, Clone)]
pub struct UpdateReceiver {
    pub client_name: String,
    pub chat_id: String,
}

impl Database {
    pub async fn init_stores(&self) -> Result<()> {
        let conn = self.lock_conn().await;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS autodel (user_id INT NOT NULL, enabled INT NOT NULL);
            CREATE TABLE IF NOT EXISTS autoreact (id INTEGER PRIMARY KEY, group_id TEXT NOT NULL, keyword TEXT NOT NULL, emoji_name TEXT NOT NULL, client_name TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS discord_webhook (chat_id TEXT NOT NULL, enabled INT NOT NULL);
            CREATE TABLE IF NOT EXISTS drinks (id INTEGER PRIMARY KEY, name TEXT NOT NULL, group_id INT NOT NULL);
            CREATE TABLE IF NOT EXISTS foods (id INTEGER PRIMARY KEY, name TEXT NOT NULL, chat_id text NOT NULL, user_id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS paren (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);
            CREATE TABLE IF NOT EXISTS puppet_v2 (from_client TEXT NOT NULL DEFAULT 'matrix', from_user_id TEXT NOT NULL, to_client TEXT NOT NULL DEFAULT 'telegram', to_user_token TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS repeat (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);
            CREATE TABLE IF NOT EXISTS short_url (id TEXT PRIMARY KEY, url TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS stickers (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, client_name TEXT NOT NULL, name TEXT NOT NULL, telegram_file_id TEXT NOT NULL, UNIQUE(user_id, client_name, name));
            CREATE TABLE IF NOT EXISTS tgfile (file_unique_id TEXT PRIMARY KEY, file_id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS tietie (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);
            CREATE TABLE IF NOT EXISTS update_receiver (client_name TEXT NOT NULL, chat_id TEXT NOT NULL, enabled INT NOT NULL);
            CREATE TABLE IF NOT EXISTS video_reply (id INTEGER PRIMARY KEY, group_id TEXT NOT NULL, command TEXT NOT NULL, video_id TEXT NOT NULL, client_name TEXT NOT NULL);
            ",
        )?;
        Ok(())
    }

    // --- Toggle tables ---
    async fn set_toggle_1(&self, table: &str, col: &str, key: &str, enabled: bool) -> Result<()> {
        let conn = self.lock_conn().await;
        let exists: Option<i64> = conn
            .query_row(
                &format!("SELECT enabled FROM {table} WHERE {col} = ?1"),
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        let val = i64::from(enabled);
        if exists.is_some() {
            conn.execute(
                &format!("UPDATE {table} SET enabled = ?1 WHERE {col} = ?2"),
                params![val, key],
            )?;
        } else {
            conn.execute(
                &format!("INSERT INTO {table} ({col}, enabled) VALUES (?1, ?2)"),
                params![key, val],
            )?;
        }
        Ok(())
    }

    async fn is_toggle_1(&self, table: &str, col: &str, key: &str, default: bool) -> Result<bool> {
        let conn = self.lock_conn().await;
        let val: Option<i64> = conn
            .query_row(
                &format!("SELECT enabled FROM {table} WHERE {col} = ?1"),
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.map(|v| v != 0).unwrap_or(default))
    }

    async fn set_toggle_2(
        &self,
        table: &str,
        client_name: &str,
        chat_id: &str,
        enabled: bool,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        let exists: Option<i64> = conn
            .query_row(
                &format!("SELECT enabled FROM {table} WHERE client_name = ?1 AND chat_id = ?2"),
                params![client_name, chat_id],
                |r| r.get(0),
            )
            .optional()?;
        let val = i64::from(enabled);
        if exists.is_some() {
            conn.execute(
                &format!("UPDATE {table} SET enabled = ?1 WHERE client_name = ?2 AND chat_id = ?3"),
                params![val, client_name, chat_id],
            )?;
        } else {
            conn.execute(
                &format!(
                    "INSERT INTO {table} (client_name, chat_id, enabled) VALUES (?1, ?2, ?3)"
                ),
                params![client_name, chat_id, val],
            )?;
        }
        Ok(())
    }

    async fn is_toggle_2(
        &self,
        table: &str,
        client_name: &str,
        chat_id: &str,
        default: bool,
    ) -> Result<bool> {
        let conn = self.lock_conn().await;
        let val: Option<i64> = conn
            .query_row(
                &format!("SELECT enabled FROM {table} WHERE client_name = ?1 AND chat_id = ?2"),
                params![client_name, chat_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.map(|v| v != 0).unwrap_or(default))
    }

    pub async fn set_autodel_enabled(&self, user_id: &str, enabled: bool) -> Result<()> {
        self.set_toggle_1("autodel", "user_id", user_id, enabled)
            .await
    }
    pub async fn is_autodel_enabled(&self, user_id: &str) -> Result<bool> {
        self.is_toggle_1("autodel", "user_id", user_id, false).await
    }

    pub async fn set_discord_webhook_enabled(&self, chat_id: &str, enabled: bool) -> Result<()> {
        self.set_toggle_1("discord_webhook", "chat_id", chat_id, enabled)
            .await
    }
    pub async fn is_discord_webhook_enabled(&self, chat_id: &str) -> Result<bool> {
        self.is_toggle_1("discord_webhook", "chat_id", chat_id, true)
            .await
    }

    pub async fn set_paren_enabled(
        &self,
        client_name: &str,
        chat_id: &str,
        enabled: bool,
    ) -> Result<()> {
        self.set_toggle_2("paren", client_name, chat_id, enabled)
            .await
    }
    pub async fn is_paren_enabled(&self, client_name: &str, chat_id: &str) -> Result<bool> {
        self.is_toggle_2("paren", client_name, chat_id, false).await
    }

    pub async fn set_repeat_enabled(
        &self,
        client_name: &str,
        chat_id: &str,
        enabled: bool,
    ) -> Result<()> {
        self.set_toggle_2("repeat", client_name, chat_id, enabled)
            .await
    }
    pub async fn is_repeat_enabled(&self, client_name: &str, chat_id: &str) -> Result<bool> {
        self.is_toggle_2("repeat", client_name, chat_id, false)
            .await
    }

    pub async fn set_tietie_enabled(
        &self,
        client_name: &str,
        chat_id: &str,
        enabled: bool,
    ) -> Result<()> {
        self.set_toggle_2("tietie", client_name, chat_id, enabled)
            .await
    }
    pub async fn is_tietie_enabled(&self, client_name: &str, chat_id: &str) -> Result<bool> {
        self.is_toggle_2("tietie", client_name, chat_id, true).await
    }

    pub async fn set_update_receiver_enabled(
        &self,
        client_name: &str,
        chat_id: &str,
        enabled: bool,
    ) -> Result<()> {
        self.set_toggle_2("update_receiver", client_name, chat_id, enabled)
            .await
    }
    pub async fn is_update_receiver_enabled(
        &self,
        client_name: &str,
        chat_id: &str,
    ) -> Result<bool> {
        self.is_toggle_2("update_receiver", client_name, chat_id, false)
            .await
    }
    pub async fn get_update_receivers(&self) -> Result<Vec<UpdateReceiver>> {
        let conn = self.lock_conn().await;
        let mut stmt =
            conn.prepare("SELECT client_name, chat_id FROM update_receiver WHERE enabled = 1")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(UpdateReceiver {
                    client_name: r.get(0)?,
                    chat_id: r.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // --- autoreact ---
    pub async fn set_autoreact(
        &self,
        client_name: &str,
        chat_id: &str,
        keyword: &str,
        emoji_name: &str,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT id FROM autoreact WHERE client_name = ?1 AND group_id = ?2 AND keyword = ?3",
                params![client_name, chat_id, keyword],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            conn.execute(
                "UPDATE autoreact SET emoji_name = ?1 WHERE client_name = ?2 AND group_id = ?3 AND keyword = ?4",
                params![emoji_name, client_name, chat_id, keyword],
            )?;
        } else {
            conn.execute(
                "INSERT INTO autoreact (client_name, group_id, keyword, emoji_name) VALUES (?1, ?2, ?3, ?4)",
                params![client_name, chat_id, keyword, emoji_name],
            )?;
        }
        Ok(())
    }

    pub async fn get_autoreact(
        &self,
        client_name: &str,
        chat_id: &str,
    ) -> Result<Vec<AutoReactRule>> {
        let conn = self.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT keyword, emoji_name FROM autoreact WHERE client_name = ?1 AND group_id = ?2",
        )?;
        let rows = stmt
            .query_map(params![client_name, chat_id], |r| {
                Ok(AutoReactRule {
                    keyword: r.get(0)?,
                    emoji_name: r.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub async fn delete_autoreact(
        &self,
        client_name: &str,
        chat_id: &str,
        keyword: &str,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        conn.execute(
            "DELETE FROM autoreact WHERE client_name = ?1 AND group_id = ?2 AND keyword = ?3",
            params![client_name, chat_id, keyword],
        )?;
        Ok(())
    }

    // --- drinks ---
    pub async fn check_drinks(&self, names: &[String], group_id: &str) -> Result<Vec<String>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn().await;
        let placeholders = (1..=names.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT name FROM drinks WHERE name IN ({placeholders}) AND group_id = ?{}",
            names.len() + 1
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bind: Vec<&dyn rusqlite::ToSql> =
            names.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        bind.push(&group_id);
        let rows = stmt
            .query_map(bind.as_slice(), |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub async fn add_drinks(&self, names: &[String], group_id: &str) -> Result<()> {
        let conn = self.lock_conn().await;
        for name in names {
            conn.execute(
                "INSERT INTO drinks (name, group_id) VALUES (?1, ?2)",
                params![name, group_id],
            )?;
        }
        Ok(())
    }

    pub async fn pick_drink(&self, group_id: &str) -> Result<Option<String>> {
        let conn = self.lock_conn().await;
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM drinks WHERE group_id = ?1",
            params![group_id],
            |r| r.get(0),
        )?;
        if count <= 0 {
            return Ok(None);
        }
        let offset = fastrand::i64(0..count);
        let name: Option<String> = conn
            .query_row(
                "SELECT name FROM drinks WHERE group_id = ?1 LIMIT 1 OFFSET ?2",
                params![group_id, offset],
                |r| r.get(0),
            )
            .optional()?;
        Ok(name)
    }

    // --- foods ---
    pub async fn set_my_foods(&self, names: &[String], chat_id: &str, user_id: &str) -> Result<()> {
        let conn = self.lock_conn().await;
        conn.execute(
            "DELETE FROM foods WHERE chat_id = ?1 AND user_id = ?2",
            params![chat_id, user_id],
        )?;
        for name in names {
            conn.execute(
                "INSERT INTO foods (name, chat_id, user_id) VALUES (?1, ?2, ?3)",
                params![name, chat_id, user_id],
            )?;
        }
        Ok(())
    }

    pub async fn get_my_foods(&self, chat_id: &str, user_id: &str) -> Result<Vec<FoodCount>> {
        let conn = self.lock_conn().await;
        let mut stmt = conn.prepare(
            "SELECT name, count(*) FROM foods WHERE chat_id = ?1 AND user_id = ?2 GROUP BY name",
        )?;
        let rows = stmt
            .query_map(params![chat_id, user_id], |r| {
                Ok(FoodCount {
                    name: r.get(0)?,
                    count: r.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub async fn pick_food(&self, chat_id: &str) -> Result<Option<FoodCount>> {
        let conn = self.lock_conn().await;
        let total: i64 = conn.query_row(
            "SELECT count(*) FROM foods WHERE chat_id = ?1",
            params![chat_id],
            |r| r.get(0),
        )?;
        if total <= 0 {
            return Ok(None);
        }
        let offset = fastrand::i64(0..total);
        let name: String = conn.query_row(
            "SELECT name FROM foods WHERE chat_id = ?1 LIMIT 1 OFFSET ?2",
            params![chat_id, offset],
            |r| r.get(0),
        )?;
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM foods WHERE chat_id = ?1 AND name = ?2",
            params![chat_id, name],
            |r| r.get(0),
        )?;
        Ok(Some(FoodCount { name, count }))
    }

    // --- short_url ---
    pub async fn create_short_url(&self, server_root: &str, url: &str) -> Result<String> {
        let conn = self.lock_conn().await;
        for i in 0u64.. {
            let mut hasher = Sha256::new();
            hasher.update(format!("{url}|{i}"));
            let id = hex::encode(hasher.finalize())[..8].to_ascii_lowercase();
            let existing: Option<String> = conn
                .query_row(
                    "SELECT url FROM short_url WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            match existing {
                None => {
                    conn.execute(
                        "INSERT INTO short_url (id, url) VALUES (?1, ?2)",
                        params![id, url],
                    )?;
                    return Ok(format!("{}/s/{id}", server_root.trim_end_matches('/')));
                }
                Some(ref prev) if prev == url => {
                    return Ok(format!("{}/s/{id}", server_root.trim_end_matches('/')));
                }
                Some(_) => continue,
            }
        }
        unreachable!()
    }

    pub async fn get_original_url(&self, id: &str) -> Result<Option<String>> {
        let conn = self.lock_conn().await;
        let url = conn
            .query_row(
                "SELECT url FROM short_url WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(url)
    }

    // --- tgfile ---
    pub async fn set_telegram_file_id(&self, file_unique_id: &str, file_id: &str) -> Result<()> {
        let conn = self.lock_conn().await;
        conn.execute(
            "INSERT OR REPLACE INTO tgfile (file_unique_id, file_id) VALUES (?1, ?2)",
            params![file_unique_id, file_id],
        )?;
        Ok(())
    }

    pub async fn get_telegram_file_id(&self, file_unique_id: &str) -> Result<Option<String>> {
        let conn = self.lock_conn().await;
        let id = conn
            .query_row(
                "SELECT file_id FROM tgfile WHERE file_unique_id = ?1",
                params![file_unique_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    // --- stickers ---
    pub async fn add_sticker(
        &self,
        user_id: &str,
        client_name: &str,
        name: &str,
        telegram_file_id: &str,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        conn.execute(
            "INSERT OR REPLACE INTO stickers (user_id, client_name, name, telegram_file_id) VALUES (?1, ?2, ?3, ?4)",
            params![user_id, client_name, name, telegram_file_id],
        )?;
        Ok(())
    }

    pub async fn get_sticker(
        &self,
        user_id: &str,
        client_name: &str,
        name: &str,
    ) -> Result<Option<StickerRecord>> {
        let conn = self.lock_conn().await;
        let row = conn
            .query_row(
                "SELECT user_id, client_name, name, telegram_file_id FROM stickers WHERE user_id = ?1 AND client_name = ?2 AND name = ?3",
                params![user_id, client_name, name],
                |r| {
                    Ok(StickerRecord {
                        user_id: r.get(0)?,
                        client_name: r.get(1)?,
                        name: r.get(2)?,
                        telegram_file_id: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    // --- video_reply ---
    pub async fn set_video_reply(
        &self,
        client_name: &str,
        chat_id: &str,
        command: &str,
        video_id: &str,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT id FROM video_reply WHERE client_name = ?1 AND group_id = ?2 AND command = ?3",
                params![client_name, chat_id, command],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            conn.execute(
                "UPDATE video_reply SET video_id = ?1 WHERE client_name = ?2 AND group_id = ?3 AND command = ?4",
                params![video_id, client_name, chat_id, command],
            )?;
        } else {
            conn.execute(
                "INSERT INTO video_reply (client_name, group_id, command, video_id) VALUES (?1, ?2, ?3, ?4)",
                params![client_name, chat_id, command, video_id],
            )?;
        }
        Ok(())
    }

    pub async fn get_video_reply(
        &self,
        client_name: &str,
        chat_id: &str,
        command: &str,
    ) -> Result<Option<String>> {
        let conn = self.lock_conn().await;
        let video_id = conn
            .query_row(
                "SELECT video_id FROM video_reply WHERE client_name = ?1 AND group_id = ?2 AND command = ?3",
                params![client_name, chat_id, command],
                |r| r.get(0),
            )
            .optional()?;
        Ok(video_id)
    }

    // --- Puppet (puppet_v2, compatible with historical TS schema) ---
    pub async fn set_puppet(
        &self,
        from_client: &str,
        from_user_id: &str,
        to_client: &str,
        to_user_token: &str,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM puppet_v2 WHERE from_client = ?1 AND to_client = ?2 AND from_user_id = ?3",
                params![from_client, to_client, from_user_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            conn.execute(
                "UPDATE puppet_v2 SET to_user_token = ?1 WHERE from_client = ?2 AND to_client = ?3 AND from_user_id = ?4",
                params![to_user_token, from_client, to_client, from_user_id],
            )?;
        } else {
            conn.execute(
                "INSERT INTO puppet_v2 (from_client, from_user_id, to_client, to_user_token) VALUES (?1, ?2, ?3, ?4)",
                params![from_client, from_user_id, to_client, to_user_token],
            )?;
        }
        Ok(())
    }

    pub async fn get_puppet(
        &self,
        from_client: &str,
        from_user_id: &str,
        to_client: &str,
    ) -> Result<Option<String>> {
        let conn = self.lock_conn().await;
        let token = conn
            .query_row(
                "SELECT to_user_token FROM puppet_v2 WHERE from_client = ?1 AND to_client = ?2 AND from_user_id = ?3",
                params![from_client, to_client, from_user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(token)
    }

    pub async fn list_puppet_tokens(&self, to_client: &str) -> Result<Vec<String>> {
        let conn = self.lock_conn().await;
        let mut stmt =
            conn.prepare("SELECT to_user_token FROM puppet_v2 WHERE to_client = ?1")?;
        let rows = stmt.query_map(params![to_client], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub async fn del_puppets(
        &self,
        from_client: &str,
        from_user_id: &str,
        to_client: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock_conn().await;
        if let Some(target) = to_client {
            conn.execute(
                "DELETE FROM puppet_v2 WHERE from_client = ?1 AND from_user_id = ?2 AND to_client = ?3",
                params![from_client, from_user_id, target],
            )?;
        } else {
            conn.execute(
                "DELETE FROM puppet_v2 WHERE from_client = ?1 AND from_user_id = ?2",
                params![from_client, from_user_id],
            )?;
        }
        Ok(())
    }
}
