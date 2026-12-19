use crate::clients::GenericMessage;
use crate::commands::helpers::{handle_toggle_command, parse_on_off};
use crate::commands::CommandContext;

pub const USAGE: &str = "<on|off> 开启/关闭自动更新通知";
pub const ALIASES: &[&str] = &["update_receiver"];

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let msg = &*message;
    handle_toggle_command(
        parse_on_off(&msg.text),
        "update",
        "自动更新通知",
        false,
        || async { false },
        |v| async move {
            let _ = ctx
                .db
                .set_update_receiver_enabled(&msg.client_name, &msg.chat_id, v)
                .await;
        },
    )
    .await
}
