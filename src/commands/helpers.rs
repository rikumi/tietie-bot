use std::future::Future;

use crate::clients::{utf16_len, GenericMessage, GenericMessageEntity, MessageToSend};
use crate::commands::CommandContext;

pub fn command_args(text: &str) -> Vec<&str> {
    text.split_whitespace().skip(1).collect()
}

pub fn command_rest(text: &str) -> &str {
    text.trim()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("")
}

pub fn parse_on_off(text: &str) -> Option<bool> {
    match text.split_whitespace().nth(1) {
        Some("on") => Some(true),
        Some("off") => Some(false),
        _ => None,
    }
}

pub async fn handle_toggle_command<FGet, FutGet, FSet, FutSet>(
    parsed: Option<bool>,
    cmd_name: &str,
    feature_label: &str,
    show_status_on_missing: bool,
    get_cur: FGet,
    set_val: FSet,
) -> Option<String>
where
    FGet: FnOnce() -> FutGet,
    FutGet: Future<Output = bool>,
    FSet: FnOnce(bool) -> FutSet,
    FutSet: Future<Output = ()>,
{
    match parsed {
        Some(enable) => {
            set_val(enable).await;
            Some(format!(
                "已为当前会话{}{feature_label}。",
                if enable { "开启" } else { "关闭" }
            ))
        }
        None if show_status_on_missing => {
            let cur = get_cur().await;
            Some(format!(
                "当前会话{feature_label}已{}，使用 /{cmd_name} {} 来切换",
                if cur { "开启" } else { "关闭" },
                if cur { "off" } else { "on" }
            ))
        }
        None => Some(format!("用法: /{cmd_name} <on|off>")),
    }
}

pub async fn send_blockquote_reply(
    ctx: &CommandContext,
    message: &GenericMessage,
    text: String,
    code_language: Option<String>,
    fail_prefix: &str,
) -> Option<String> {
    let entity = GenericMessageEntity {
        entity_type: "expandable_blockquote".to_string(),
        offset: 0,
        length: utf16_len(&text),
        url: None,
        code_language,
    };
    if let Err(err) = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            message_id_replied: Some(message.message_id.clone()),
            text,
            entities: Some(vec![entity]),
            ..Default::default()
        })
        .await
    {
        return Some(format!("{fail_prefix}：{err}"));
    }
    None
}
