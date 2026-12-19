use crate::clients::GenericMessage;
use crate::commands::helpers::send_blockquote_reply;
use crate::commands::CommandContext;

pub const USAGE: &str = "显示被引用的消息的 text";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看 text".to_string());
    };
    send_blockquote_reply(ctx, message, replied.text.clone(), None, "回显消息文字失败").await
}
