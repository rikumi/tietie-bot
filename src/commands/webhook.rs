use crate::clients::GenericMessage;
use crate::commands::helpers::{handle_toggle_command, parse_on_off};
use crate::commands::CommandContext;

pub const USAGE: &str = "<on|off> 开启/关闭 Discord Webhook 假人功能";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    if message.client_name != "discord" {
        return Some("此命令仅在 Discord 上可用。".to_string());
    }
    let msg = &*message;
    handle_toggle_command(
        parse_on_off(&msg.text),
        "webhook",
        " Discord Webhook 假人功能",
        true,
        || async move {
            ctx.db
                .is_discord_webhook_enabled(&msg.chat_id)
                .await
                .unwrap_or(true)
        },
        |v| async move {
            let _ = ctx.db.set_discord_webhook_enabled(&msg.chat_id, v).await;
        },
    )
    .await
}
