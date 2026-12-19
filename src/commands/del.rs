use crate::clients::GenericMessage;
use crate::commands::CommandContext;

pub const USAGE: &str = "删除被引用的贴贴 Bot 消息 (仅支持 Telegram)";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    if message.client_name != "telegram" {
        return None;
    }
    let replied_id = message.message_id_replied.as_deref()?;
    if let Some(tg) = ctx.clients.get_client("telegram").await {
        let _ = tg.delete_message(&message.chat_id, replied_id).await;
    }
    None
}
