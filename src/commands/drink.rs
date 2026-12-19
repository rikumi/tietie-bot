use crate::clients::GenericMessage;
use crate::commands::CommandContext;

pub const USAGE: &str = "随机选择一种饮料";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    match ctx.db.pick_drink(&message.chat_id).await {
        Ok(Some(d)) => Some(format!("{d}！")),
        _ => Some("没有好喝的😭".to_string()),
    }
}
