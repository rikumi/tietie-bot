use crate::clients::GenericMessage;
use crate::commands::helpers::parse_on_off;
use crate::commands::CommandContext;

pub const USAGE: &str = "<on|off> 设置自动删除自己触发的贴贴指令";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let Some(enable) = parse_on_off(&message.text) else {
        return Some("用法: /autodel <on|off>".to_string());
    };
    if ctx.db.is_autodel_enabled(&message.user_id).await.unwrap_or(false) == enable {
        return Some(format!(
            "已为你{}过自动删除源指令功能。",
            if enable { "开启" } else { "关闭" }
        ));
    }
    let _ = ctx.db.set_autodel_enabled(&message.user_id, enable).await;
    Some(if enable {
        "已为你开启自动删除源指令功能，将会在任意群尽可能删除你的源「贴贴」、「/me」指令消息，只保留 Bot 的回复消息。".to_string()
    } else {
        "已为你关闭自动删除源指令功能。".to_string()
    })
}
