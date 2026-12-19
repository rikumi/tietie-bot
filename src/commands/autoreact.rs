use crate::clients::telegram::TELEGRAM_EMOJI;
use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str =
    "<keyword> <emoji> | del <keyword> 为本会话中的特定关键词消息设置自动回应";

pub async fn handle_all_messages(ctx: &CommandContext, message: &GenericMessage) {
    let Ok(rules) = ctx
        .db
        .get_autoreact(&message.client_name, &message.chat_id)
        .await
    else {
        return;
    };
    let best = rules
        .into_iter()
        .filter_map(|r| message.text.find(&r.keyword).map(|pos| (pos, r.emoji_name)))
        .min_by_key(|(pos, _)| *pos);
    if let Some((_, emoji)) = best {
        ctx.clients.react_to_message(message, &emoji).await;
    }
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let args = command_args(&message.text);
    let (Some(&keyword), Some(&emoji)) = (args.first(), args.get(1)) else {
        let records = ctx
            .db
            .get_autoreact(&message.client_name, &message.chat_id)
            .await
            .unwrap_or_default();
        let list = records
            .iter()
            .map(|r| format!("消息包含 \"{}\": 回应 \"{}\"", r.keyword, r.emoji_name))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = vec![format!("当前会话将根据 {} 条规则自动回应：", records.len())];
        if !list.is_empty() {
            out.push(list);
        }
        out.push(format!("使用 /autoreact {USAGE}"));
        return Some(out.join("\n\n"));
    };
    if keyword == "del" {
        let _ = ctx
            .db
            .delete_autoreact(&message.client_name, &message.chat_id, emoji)
            .await;
    } else {
        if !TELEGRAM_EMOJI.contains(&emoji) {
            return Some(format!(
                "请使用 Telegram 支持的 Emoji Reactions 之一：\n{}",
                TELEGRAM_EMOJI.join("")
            ));
        }
        let _ = ctx
            .db
            .set_autoreact(&message.client_name, &message.chat_id, keyword, emoji)
            .await;
    }
    ctx.clients.react_to_message(message, "👌").await;
    None
}
