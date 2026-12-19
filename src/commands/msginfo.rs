use crate::clients::GenericMessage;
use crate::commands::helpers::send_blockquote_reply;
use crate::commands::CommandContext;

pub const USAGE: &str = "显示被引用的消息的原始数据";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看消息原始数据".to_string());
    };
    let code = serde_json::to_string_pretty(replied).unwrap_or_default();
    send_blockquote_reply(
        ctx,
        message,
        code,
        Some("json".to_string()),
        "回显消息结构体失败",
    )
    .await
}
