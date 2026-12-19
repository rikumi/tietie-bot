use serde_json::json;

use crate::clients::{
    apply_bridging_prefix, prepend_bridging_prefix, utf16_len, GenericMessage,
    GenericMessageEntity, MessageToSend,
};
use crate::commands::helpers::{handle_toggle_command, parse_on_off};
use crate::commands::CommandContext;

pub const USAGE: &str = "<on|off> 开启/关闭任意非 ASCII 指令贴贴功能";

pub async fn handle_unknown_slash(
    ctx: &CommandContext,
    cmd_name: &str,
    message: &GenericMessage,
) -> bool {
    if !cmd_name.chars().any(|c| ('\u{2E00}'..='\u{FFFF}').contains(&c)) {
        return false;
    }
    if !ctx
        .db
        .is_tietie_enabled(&message.client_name, &message.chat_id)
        .await
        .unwrap_or(true)
    {
        return false;
    }

    let sender_name = message.user_display_name.as_deref().unwrap_or("?");
    let sender_link = message.user_link.clone();
    let receiver_link = message
        .user_link_replied
        .clone()
        .or_else(|| sender_link.clone());
    let receiver_name = if receiver_link == sender_link {
        "自己"
    } else {
        message.user_name_replied.as_deref().unwrap_or("自己")
    };

    let mut parts = message.text[1..].split_whitespace();
    let action = parts.next().unwrap_or("");
    let suffix = parts.collect::<Vec<_>>().join(" ");
    let suffix = suffix.trim();

    let mut text = String::new();
    let mut entities: Option<Vec<GenericMessageEntity>> = Some(Vec::new());
    let mut prefix: Option<String> = None;

    prepend_bridging_prefix(&mut prefix, &format!("{receiver_name} {suffix}！"));
    apply_bridging_prefix(&mut text, &mut entities, &mut prefix);
    if let Some(list) = entities.as_mut() {
        list.insert(
            0,
            GenericMessageEntity {
                entity_type: "link".to_string(),
                offset: 0,
                length: utf16_len(receiver_name),
                url: receiver_link,
                code_language: None,
            },
        );
    }

    let le = if !suffix.is_empty() || action.contains('了') {
        ""
    } else {
        "了"
    };
    prepend_bridging_prefix(&mut prefix, &format!("{sender_name} {action}{le} "));
    apply_bridging_prefix(&mut text, &mut entities, &mut prefix);
    if let Some(list) = entities.as_mut() {
        list.insert(
            0,
            GenericMessageEntity {
                entity_type: "link".to_string(),
                offset: 0,
                length: utf16_len(sender_name),
                url: sender_link,
                code_language: None,
            },
        );
    }

    let should_autodel = ctx
        .db
        .is_autodel_enabled(&message.user_id)
        .await
        .unwrap_or(false);
    if should_autodel && message.client_name == "telegram" {
        if let Some(tg) = ctx.clients.get_client("telegram").await {
            let _ = tg.delete_message(&message.chat_id, &message.message_id).await;
        }
    }
    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            message_id_replied: if should_autodel {
                None
            } else {
                Some(message.message_id.clone())
            },
            text,
            entities,
            platform_message_extra: Some(json!({ "disable_web_page_preview": true })),
            ..Default::default()
        })
        .await;
    true
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let msg = &*message;
    handle_toggle_command(
        parse_on_off(&msg.text),
        "tietie",
        "贴贴功能",
        false,
        || async { true },
        |v| async move {
            let _ = ctx
                .db
                .set_tietie_enabled(&msg.client_name, &msg.chat_id, v)
                .await;
        },
    )
    .await
}
