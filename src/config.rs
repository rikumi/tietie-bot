use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default = "default_general_name")]
    pub general_name: String,
    #[serde(default)]
    pub telegram: Option<TelegramConfig>,
    #[serde(default)]
    pub discord: Option<DiscordUserConfig>,
    #[serde(default, rename = "discord-bot")]
    pub discord_bot: Option<DiscordBotConfig>,
    #[serde(default)]
    pub matrix: Option<MatrixConfig>,
    #[serde(default)]
    pub twitter: Option<TwitterConfig>,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub log: Option<LogConfig>,
}

fn default_general_name() -> String {
    "贴贴 Bot".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramConfig {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscordUserConfig {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordBotConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub client_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixConfig {
    #[serde(default)]
    pub username: String,
    #[serde(default = "default_matrix_server")]
    pub server: String,
    #[serde(default)]
    pub token: String,
}

fn default_matrix_server() -> String {
    "matrix.org".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwitterConversationKey {
    pub key: String,
    pub version: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwitterConfig {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub auth_token: String,
    #[serde(default)]
    pub ct0: String,
    #[serde(default)]
    pub identity_private_key: String,
    #[serde(default)]
    pub signing_private_key: String,
    #[serde(default)]
    pub public_key_version: String,
    #[serde(default)]
    pub conversation_keys: HashMap<String, TwitterConversationKey>,
    #[serde(default)]
    pub poll_interval_ms: Option<u64>,
    #[serde(default)]
    pub group_only: Option<bool>,
    #[serde(default)]
    pub conversation_ids: Option<Vec<String>>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub max_media_bytes: Option<usize>,
    #[serde(default)]
    pub media_cache_ttl_hours: Option<u64>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub gif_target_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub fallback_url: Option<String>,
}

fn default_port() -> u16 {
    8383
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: default_port(),
            fallback_url: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogConfig {
    #[serde(default)]
    pub chat_id: Value,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub level: Option<String>,
}

impl LogConfig {
    pub fn chat_id_string(&self) -> Option<String> {
        match &self.chat_id {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
}

impl AppConfig {
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self> {
        let content = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("failed to read config file {}", path.as_ref().display()))?;
        let cfg: Self = serde_json::from_str(&content).context("failed to parse config.json")?;
        Ok(cfg)
    }

    pub fn server_root(&self) -> String {
        let host = self.server.host.trim();
        if host.starts_with("http://") || host.starts_with("https://") {
            host.trim_end_matches('/').to_string()
        } else if host.is_empty() {
            format!("http://127.0.0.1:{}", self.server.port)
        } else {
            format!("https://{}", host.trim_end_matches('/'))
        }
    }

    pub fn bot_usernames(&self) -> Vec<String> {
        [
            self.telegram.as_ref().map(|c| c.username.as_str()),
            self.discord.as_ref().map(|c| c.username.as_str()),
            self.matrix.as_ref().map(|c| c.username.as_str()),
            self.twitter.as_ref().map(|c| c.username.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
    }

    pub fn client_username(&self, client_name: &str) -> Option<&str> {
        match client_name {
            "telegram" => self.telegram.as_ref().map(|c| c.username.as_str()),
            "discord" => self.discord.as_ref().map(|c| c.username.as_str()),
            "matrix" => self.matrix.as_ref().map(|c| c.username.as_str()),
            "twitter" => self.twitter.as_ref().map(|c| c.username.as_str()),
            _ => None,
        }
        .filter(|s| !s.is_empty())
    }

    pub fn collect_secrets(&self) -> Vec<String> {
        let Ok(val) = serde_json::to_value(self) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        collect_secrets_recursive(&val, "", &mut out);
        out
    }
}

fn collect_secrets_recursive(value: &Value, key: &str, out: &mut Vec<String>) {
    match value {
        Value::String(s) if s.len() >= 8 => {
            let lower = key.to_ascii_lowercase();
            let is_secret_key = ["token", "key", "secret", "password", "ct0", "cookie"]
                .iter()
                .any(|kw| lower.contains(kw));
            if is_secret_key && !lower.contains("version") {
                out.push(s.clone());
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_secrets_recursive(v, k, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_secrets_recursive(item, key, out);
            }
        }
        _ => {}
    }
}
