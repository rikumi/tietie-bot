use crate::clients::GenericMessage;
use crate::commands::helpers::command_rest;
use crate::commands::CommandContext;

pub const USAGE: &str = "<description> 代表自己说一句话";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let content = command_rest(&message.text);
    if content.is_empty() {
        return None;
    }
    if message.client_name == "telegram"
        && ctx.db.is_autodel_enabled(&message.user_id).await.unwrap_or(false)
    {
        if let Some(tg) = ctx.clients.get_client("telegram").await {
            let _ = tg.delete_message(&message.chat_id, &message.message_id).await;
        }
    }
    let display = message.user_display_name.as_deref().unwrap_or("?");
    Some(format!("{display} {content}！"))
}
