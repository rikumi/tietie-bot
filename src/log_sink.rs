use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::json;
use tokio::sync::Mutex;

const TELEGRAM_MESSAGE_LIMIT: usize = 4096;
const MAX_ENTRY_CHARS: usize = 1500;
const MAX_BUFFERED_CHARS: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    fn tag(self) -> &'static str {
        match self {
            Self::Info => "",
            Self::Warn => "⚠️ ",
            Self::Error => "❌ ",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogSinkOptions {
    pub token: String,
    pub chat_id: String,
    pub forward_all: bool,
    pub secrets: Vec<String>,
    pub flush_interval: Duration,
    pub api_root: String,
}

struct SinkBuffer {
    entries: VecDeque<String>,
    buffered_chars: usize,
    dropped: usize,
    paused_until: Option<Instant>,
}

pub struct LogSink {
    client: reqwest::Client,
    url: String,
    chat_id: String,
    forward_all: bool,
    secrets: Vec<String>,
    state: Mutex<SinkBuffer>,
}

fn bot_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(?:bot)?\d{6,}:[A-Za-z0-9_-]{30,}").expect("valid regex"))
}

fn discord_webhook_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(/webhooks/\d+/)[^/?\s"')]+"#).expect("valid regex"))
}

/// Redact Telegram bot tokens and Discord webhook tokens embedded in URLs or error messages.
pub fn redact_url_secrets(text: &str) -> String {
    let step1 = bot_token_regex().replace_all(text, "[redacted]");
    discord_webhook_token_regex()
        .replace_all(&step1, "${1}[redacted]")
        .into_owned()
}

impl LogSink {
    pub fn new(options: LogSinkOptions) -> Arc<Self> {
        let mut secrets = options.secrets;
        if options.token.len() >= 8 {
            secrets.push(options.token.clone());
        }
        secrets.retain(|s| s.len() >= 8);

        let url = format!(
            "{}/bot{}/sendMessage",
            options.api_root.trim_end_matches('/'),
            options.token
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("reqwest client");

        let sink = Arc::new(Self {
            client,
            url,
            chat_id: options.chat_id,
            forward_all: options.forward_all,
            secrets,
            state: Mutex::new(SinkBuffer {
                entries: VecDeque::new(),
                buffered_chars: 0,
                dropped: 0,
                paused_until: None,
            }),
        });

        let bg = Arc::clone(&sink);
        let interval = options.flush_interval;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let _ = bg.send_one().await;
            }
        });

        sink
    }

    pub fn redact(&self, text: &str) -> String {
        let mut acc = text.to_string();
        for secret in &self.secrets {
            if !secret.is_empty() {
                acc = acc.replace(secret, "[redacted]");
            }
        }
        redact_url_secrets(&acc)
    }

    pub async fn log(&self, level: LogLevel, message: impl AsRef<str>) {
        let redacted = self.redact(message.as_ref());
        match level {
            LogLevel::Info => tracing::info!("{redacted}"),
            LogLevel::Warn => tracing::warn!("{redacted}"),
            LogLevel::Error => tracing::error!("{redacted}"),
        }
        if level == LogLevel::Info && !self.forward_all {
            return;
        }
        let mut entry = redacted;
        let char_len = entry.chars().count();
        if char_len > MAX_ENTRY_CHARS {
            let truncated: String = entry.chars().take(MAX_ENTRY_CHARS).collect();
            entry = format!("{truncated}… (+{})", char_len - MAX_ENTRY_CHARS);
        }
        entry = format!("{}{}", level.tag(), entry);

        let mut guard = self.state.lock().await;
        let len = entry.chars().count() + 1;
        guard.entries.push_back(entry);
        guard.buffered_chars += len;
        while guard.buffered_chars > MAX_BUFFERED_CHARS && guard.entries.len() > 1 {
            if let Some(old) = guard.entries.pop_front() {
                guard.buffered_chars = guard.buffered_chars.saturating_sub(old.chars().count() + 1);
                guard.dropped += 1;
            }
        }
    }

    pub async fn flush(&self) {
        while self.send_one().await {}
    }

    async fn send_one(&self) -> bool {
        let (text, taken, dropped_before) = {
            let mut guard = self.state.lock().await;
            if guard.entries.is_empty() {
                return false;
            }
            if guard
                .paused_until
                .is_some_and(|until| Instant::now() < until)
            {
                return false;
            }
            let dropped_before = guard.dropped;
            let header = if dropped_before > 0 {
                format!("({dropped_before} earlier log entries dropped)\n")
            } else {
                String::new()
            };
            let mut length = header.chars().count();
            let mut taken = Vec::new();
            while let Some(front) = guard.entries.front() {
                let entry_len = front.chars().count() + 1;
                if !taken.is_empty() && length + entry_len > TELEGRAM_MESSAGE_LIMIT {
                    break;
                }
                let entry = guard.entries.pop_front().unwrap();
                guard.buffered_chars = guard.buffered_chars.saturating_sub(entry_len);
                length += entry_len;
                taken.push(entry);
            }
            guard.dropped = 0;
            (format!("{header}{}", taken.join("\n")), taken, dropped_before)
        };

        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "disable_notification": true,
            "link_preview_options": { "is_disabled": true }
        });

        match self.client.post(&self.url).json(&payload).send().await {
            Ok(resp) if resp.status().is_success() => true,
            Ok(resp) if resp.status().as_u16() == 429 => {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let retry_after = body
                    .pointer("/parameters/retry_after")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30);
                self.put_back(taken, dropped_before, Duration::from_secs(retry_after))
                    .await;
                false
            }
            Ok(resp) => {
                let status = resp.status();
                let desc = resp.text().await.unwrap_or_default();
                tracing::error!(
                    "[LogSink] Could not post logs to Telegram: HTTP {} {}",
                    status,
                    self.redact(&desc)
                );
                false
            }
            Err(err) => {
                self.put_back(taken, dropped_before, Duration::from_secs(30))
                    .await;
                tracing::error!(
                    "[LogSink] Could not post logs to Telegram: {}",
                    self.redact(&err.to_string())
                );
                false
            }
        }
    }

    async fn put_back(&self, taken: Vec<String>, dropped_before: usize, pause: Duration) {
        let mut guard = self.state.lock().await;
        for entry in taken.into_iter().rev() {
            guard.buffered_chars += entry.chars().count() + 1;
            guard.entries.push_front(entry);
        }
        guard.dropped += dropped_before;
        guard.paused_until = Some(Instant::now() + pause);
    }
}
