pub mod helpers;

use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::clients::telegram::TelegramBotClient;
use crate::clients::{ClientSet, GenericMessage, MessageToSend};
use crate::config::AppConfig;
use crate::db::Database;

#[derive(Clone)]
pub struct CommandContext {
    pub config: Arc<AppConfig>,
    pub db: Database,
    pub clients: Arc<ClientSet>,
    pub telegram: Option<Arc<TelegramBotClient>>,
    pub http: reqwest::Client,
}

pub enum CommandOutcome {
    NotFound,
    Handled(Option<String>),
}

// Auto-generated at compile time from src/commands/*.rs by build.rs
include!(concat!(env!("OUT_DIR"), "/commands_registry.rs"));

pub async fn handle_incoming_message(ctx: &CommandContext, mut message: GenericMessage) {
    static BOT_MENTION_RE: OnceLock<Regex> = OnceLock::new();
    let re = BOT_MENTION_RE.get_or_init(|| Regex::new(r"@(\w+bot)\b").expect("valid regex"));
    if let Some(cap) = re.captures(&message.text) {
        let mentioned = &cap[1];
        let bots = ctx.config.bot_usernames();
        if !bots.iter().any(|b| b == mentioned) {
            ctx.clients.bridge_message(message).await;
            return;
        }
        message.text = re.replace_all(&message.text, "").into_owned();
    }

    dispatch_all_message_handlers(ctx, &message).await;

    if !message.text.starts_with('/') {
        ctx.clients.bridge_message(message.clone()).await;
        dispatch_general_handlers(ctx, &message).await;
        return;
    }

    let cmd_name = message
        .text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();

    match dispatch_registered_command(ctx, &cmd_name, &mut message).await {
        CommandOutcome::NotFound => {
            ctx.clients.bridge_message(message.clone()).await;
            let _ = dispatch_unknown_slash_handlers(ctx, &cmd_name, &message).await;
        }
        CommandOutcome::Handled(reply) => {
            if !message.disable_bridging.unwrap_or(false) {
                ctx.clients.bridge_message(message.clone()).await;
            }
            if let Some(text) = reply {
                let _ = ctx
                    .clients
                    .send_bot_message(MessageToSend {
                        client_name: message.client_name.clone(),
                        chat_id: message.chat_id.clone(),
                        text,
                        ..Default::default()
                    })
                    .await;
            }
        }
    }
}
