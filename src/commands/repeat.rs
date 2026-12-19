use crate::clients::{GenericMessage, MessageToSend};
use crate::commands::helpers::{handle_toggle_command, parse_on_off};
use crate::commands::CommandContext;

pub const USAGE: &str = "<on|off> 开启/关闭感叹句复读功能";

pub async fn handle_message(ctx: &CommandContext, message: &GenericMessage) {
    if !ctx
        .db
        .is_repeat_enabled(&message.client_name, &message.chat_id)
        .await
        .unwrap_or(false)
        || message.text.chars().count() > 30
        || !(message.text.ends_with('!') || message.text.ends_with('！'))
    {
        return;
    }
    let trimmed = message.text.trim_end_matches(['!', '！']);
    let mut text = format!("{trimmed}！");
    if text.contains('我') && text.contains('你') {
        text = text.replace('你', "伊").replace('我', "你");
    } else if text.contains('我') {
        text = text.replace('我', "你");
    }
    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            text: text.repeat(3),
            message_id_replied: Some(message.message_id.clone()),
            ..Default::default()
        })
        .await;
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let msg = &*message;
    handle_toggle_command(
        parse_on_off(&msg.text),
        "repeat",
        "感叹句复读功能",
        true,
        || async move {
            ctx.db
                .is_repeat_enabled(&msg.client_name, &msg.chat_id)
                .await
                .unwrap_or(false)
        },
        |v| async move {
            let _ = ctx
                .db
                .set_repeat_enabled(&msg.client_name, &msg.chat_id, v)
                .await;
        },
    )
    .await
}
