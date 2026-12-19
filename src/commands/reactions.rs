use crate::clients::GenericMessage;
use crate::commands::CommandContext;

pub const USAGE: &str = "显示被引用的消息的所有表情回应";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看表情回应".to_string());
    };
    let all = ctx.clients.get_all_reactions_for_message(replied).await;
    if all.is_empty() {
        return Some("该消息暂无回应".to_string());
    }
    let lines: Vec<String> = all
        .into_iter()
        .map(|r| {
            let who = r
                .user_display_name
                .or(r.user_id)
                .unwrap_or_else(|| "未知用户".to_string());
            let extra = r.custom_reaction_url.unwrap_or_default();
            format!("[{}] {} 回应了 {} {}", r.client_name, who, r.reaction, extra)
                .trim()
                .to_string()
        })
        .collect();
    Some(format!("该消息的所有回应：\n\n{}", lines.join("\n")))
}
