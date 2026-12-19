use crate::clients::GenericMessage;
use crate::commands::helpers::command_rest;
use crate::commands::CommandContext;

pub const USAGE: &str = "[newTag] 查看或更改被回复群成员的头衔";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let new_tag = command_rest(&message.text);
    let user_id = message
        .user_id_replied
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&message.user_id);
    let is_self = user_id == message.user_id;
    let label = if is_self {
        "你".to_string()
    } else {
        format!("{} ", message.user_name_replied.as_deref().unwrap_or(user_id))
    };

    let Some(tg) = &ctx.telegram else {
        return Some("Telegram 客户端未启用。".to_string());
    };
    let Ok(uid) = user_id.parse::<i64>() else {
        return Some("无法解析用户 ID。".to_string());
    };

    if !new_tag.is_empty() {
        if message.client_name != "telegram" {
            return Some("只有 telegram 用户可以查看和设置头衔。".to_string());
        }
        if !is_self {
            let admins = tg
                .get_chat_administrators(&message.chat_id)
                .await
                .unwrap_or_default();
            let is_admin = admins.iter().any(|a| {
                a.pointer("/user/id")
                    .and_then(|v| v.as_i64())
                    .is_some_and(|id| id.to_string() == message.user_id)
            });
            if !is_admin {
                return Some("只有管理员可以更改别人的头衔。".to_string());
            }
        }
        return match tg.set_chat_member_tag(&message.chat_id, uid, new_tag).await {
            Ok(_) => None,
            Err(_) => Some("更改头衔失败，请检查参数".to_string()),
        };
    }

    let Ok(member) = tg.get_chat_member(&message.chat_id, uid).await else {
        return Some("获取头衔信息失败。".to_string());
    };
    let tag = member
        .get("tag")
        .or_else(|| member.get("custom_title"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    match tag {
        Some(t) => Some(format!("{label}目前的头衔是 {t}。")),
        None => Some(format!("{label}目前没有头衔。")),
    }
}
