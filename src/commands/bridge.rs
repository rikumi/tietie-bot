use serde_json::json;

use crate::clients::{GenericMessage, MessageToSend, CLIENT_NAMES};
use crate::commands::CommandContext;

pub const USAGE: &str = "<platform> <chatId> | list | rm 加入/合并桥接组、查看组内会话或退出当前桥接组";

async fn format_chat_label(
    ctx: &CommandContext,
    client_name: &str,
    chat_id: &str,
    is_current: bool,
) -> String {
    let title = ctx.clients.get_chat_title(client_name, chat_id).await;
    let title_part = title.map(|t| format!("「{t}」")).unwrap_or_default();
    let cur_part = if is_current { "（当前会话）" } else { "" };
    format!("{client_name}: {chat_id}{title_part}{cur_part}")
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let args: Vec<&str> = message.text.split_whitespace().skip(1).collect();
    let first = args.first().copied();
    let second = args.get(1).copied();

    if first == Some("rm") {
        let Ok(res) = ctx
            .db
            .remove_bridge(&message.client_name, &message.chat_id)
            .await
        else {
            return Some("移出桥接组失败。".to_string());
        };
        if !res.removed {
            return Some("当前会话未加入任何桥接组。".to_string());
        }
        return Some(if res.dissolved {
            "已将当前会话移出桥接组（原桥接组剩余会话不足 2 个，已自动解散）。".to_string()
        } else {
            "已将当前会话移出桥接组，不再与组内其他会话互通。".to_string()
        });
    }

    if first == Some("list") {
        let Ok(Some(group)) = ctx
            .db
            .get_bridge_group(&message.client_name, &message.chat_id)
            .await
        else {
            return Some("当前会话尚未加入任何桥接组。".to_string());
        };
        let mut lines = Vec::with_capacity(group.members.len());
        for m in &group.members {
            let is_cur = m.client_name == message.client_name && m.chat_id == message.chat_id;
            let label = format_chat_label(ctx, &m.client_name, &m.chat_id, is_cur).await;
            lines.push(format!("- {label}"));
        }
        return Some(format!(
            "当前桥接组共有 {} 个会话（组内会话自动两两互通）：\n\n{}",
            group.members.len(),
            lines.join("\n")
        ));
    }

    let (Some(client_name), Some(chat_id)) = (first, second) else {
        return Some(format!(
            "当前会话：{} {}\n\n\
            在另一会话中发送以下命令即可加入同一桥接组（组内会话自动两两互通；若双方分属不同桥接组，将自动合并）：\n\
            /bridge {} {}\n\n\
            其他用法：\n\
            - /bridge list 查看当前桥接组内的所有会话\n\
            - /bridge rm 将当前会话移出所在桥接组",
            message.client_name, message.chat_id, message.client_name, message.chat_id
        ));
    };

    if !CLIENT_NAMES.contains(&client_name) {
        return Some(format!("平台名无效，可用平台：{}", CLIENT_NAMES.join(", ")));
    }
    if client_name == message.client_name && chat_id == message.chat_id {
        return Some("不能将当前会话与自身加入同一桥接组。".to_string());
    }

    let Ok(Some(result)) = ctx
        .db
        .register_bridge(&message.client_name, &message.chat_id, client_name, chat_id)
        .await
    else {
        return Some("加入桥接组失败。".to_string());
    };
    let target_label = format_chat_label(ctx, client_name, chat_id, false).await;
    if result.already_in_same_group {
        return Some(format!(
            "当前会话与 {target_label} 已在同一桥接组中（当前共 {} 个会话，组内两两互通）。",
            result.members.len()
        ));
    }

    let summary = if result.merged {
        format!(
            "已合并两个桥接组，当前桥接组共有 {} 个会话（组内会话自动两两互通）。",
            result.members.len()
        )
    } else {
        format!(
            "已将当前会话与 {target_label} 加入同一桥接组（当前共 {} 个会话，组内会话自动两两互通）。",
            result.members.len()
        )
    };
    let text = if client_name == "discord-bot" {
        format!(
            "{summary}\n\n点击链接邀请 Bot 到 Discord 服务器（如果是带锁频道，请给予加入权限）：\n{}/discord-invite",
            ctx.config.server_root()
        )
    } else {
        summary
    };

    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            text,
            platform_message_extra: Some(json!({ "disable_web_page_preview": true })),
            ..Default::default()
        })
        .await;

    let clients_sync = std::sync::Arc::clone(&ctx.clients);
    let members_to_sync = result.members;
    tokio::spawn(async move {
        for m in members_to_sync {
            clients_sync
                .sync_bridged_members_for_chat(&m.client_name, &m.chat_id)
                .await;
        }
    });
    None
}
