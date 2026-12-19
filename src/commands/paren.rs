use crate::clients::{GenericMessage, MessageToSend};
use crate::commands::helpers::{handle_toggle_command, parse_on_off};
use crate::commands::CommandContext;

pub const USAGE: &str = "<on|off> 开启/关闭括号平衡功能";

pub async fn handle_message(ctx: &CommandContext, message: &GenericMessage) {
    if !ctx
        .db
        .is_paren_enabled(&message.client_name, &message.chat_id)
        .await
        .unwrap_or(false)
    {
        return;
    }
    let open = message
        .text
        .chars()
        .filter(|&c| c == '(' || c == '（')
        .count();
    let close = message
        .text
        .chars()
        .filter(|&c| c == ')' || c == '）')
        .count();
    if open > close {
        let _ = ctx
            .clients
            .send_bot_message(MessageToSend {
                client_name: message.client_name.clone(),
                chat_id: message.chat_id.clone(),
                text: "）".repeat(open - close),
                message_id_replied: Some(message.message_id.clone()),
                ..Default::default()
            })
            .await;
    }
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let msg = &*message;
    handle_toggle_command(
        parse_on_off(&msg.text),
        "paren",
        "括号平衡功能",
        true,
        || async move {
            ctx.db
                .is_paren_enabled(&msg.client_name, &msg.chat_id)
                .await
                .unwrap_or(false)
        },
        |v| async move {
            let _ = ctx
                .db
                .set_paren_enabled(&msg.client_name, &msg.chat_id, v)
                .await;
        },
    )
    .await
}
