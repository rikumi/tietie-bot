use crate::clients::{GenericMessage, MessageToSend};
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str =
    "<bot_token> | clear - (仅非 Telegram 用户可用) 设置自己在 Telegram 的假人 bot，用于代理发送被桥接的消息";

fn is_valid_telegram_bot_token(token: &str) -> bool {
    let Some((id_part, secret_part)) = token.split_once(':') else {
        return false;
    };
    !id_part.is_empty()
        && id_part.chars().all(|c| c.is_ascii_digit())
        && !secret_part.is_empty()
        && !secret_part.chars().any(char::is_whitespace)
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    // Never bridge /puppet commands to other platforms because they may contain a bot token.
    message.disable_bridging = Some(true);

    let reply_local = |text: String| {
        let clients = ctx.clients.clone();
        let client_name = message.client_name.clone();
        let chat_id = message.chat_id.clone();
        let message_id = message.message_id.clone();
        async move {
            let _ = clients
                .send_bot_message(MessageToSend {
                    client_name,
                    chat_id,
                    text,
                    disable_bridging: true,
                    message_id_replied: Some(message_id),
                    ..Default::default()
                })
                .await;
        }
    };

    if message.client_name == "telegram" {
        reply_local(format!(
            "请在非 Telegram 平台使用该指令。\n用法: /puppet {USAGE}"
        ))
        .await;
        return None;
    }

    let args = command_args(&message.text);
    let action_or_token = match args.as_slice() {
        ["clear"] | ["telegram", "clear"] => "clear",
        ["telegram", token] => *token,
        ["matrix", ..] => {
            reply_local(
                "Matrix 端已内置联邦假人服务器自动同步假人，无需手动配置；/puppet 仅用于设置 Telegram 假人 bot。"
                    .to_string(),
            )
            .await;
            return None;
        }
        [token] => *token,
        _ => {
            reply_local(format!("用法: /puppet {USAGE}")).await;
            return None;
        }
    };

    if action_or_token == "clear" {
        if let Err(err) = ctx
            .db
            .del_puppets(&message.client_name, &message.user_id, Some("telegram"))
            .await
        {
            reply_local(format!("清除 Telegram 假人配置失败: {err:#}")).await;
            return None;
        }
        if let Some(tg) = &ctx.telegram {
            tg.invalidate_puppet_cache(&message.client_name, &message.user_id)
                .await;
        }
        reply_local("已清除你的 Telegram 假人 bot 配置。".to_string()).await;
        return None;
    }

    if !is_valid_telegram_bot_token(action_or_token) {
        reply_local(format!(
            "Telegram Bot Token 格式无效（应为 <数字ID>:<密钥>）。\n用法: /puppet {USAGE}"
        ))
        .await;
        return None;
    }

    if let Err(err) = ctx
        .db
        .set_puppet(
            &message.client_name,
            &message.user_id,
            "telegram",
            action_or_token,
        )
        .await
    {
        reply_local(format!("保存 Telegram 假人配置失败: {err:#}")).await;
        return None;
    }
    if let Some(tg) = &ctx.telegram {
        tg.invalidate_puppet_cache(&message.client_name, &message.user_id)
            .await;
        match tg.get_puppet_bot_info(action_or_token).await {
            Ok(info) => {
                let bot_label = info
                    .get("username")
                    .and_then(|v| v.as_str())
                    .map(|u| format!("@{u}"))
                    .or_else(|| {
                        info.get("first_name")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned)
                    })
                    .unwrap_or_else(|| "未知 Bot".to_string());
                reply_local(format!(
                    "已设置你的 Telegram 假人 bot：{bot_label}。请确保已将该 bot 拉入目标 Telegram 群聊，并建议及时撤回包含 token 的消息。"
                ))
                .await;
            }
            Err(err) => {
                reply_local(format!(
                    "已保存你的 Telegram 假人 bot token，但校验 getMe 失败（{err}）。请确认 token 正确且已将该 bot 拉入目标 Telegram 群聊。"
                ))
                .await;
            }
        }
    } else {
        reply_local("已设置你的 Telegram 假人 bot 配置。".to_string()).await;
    }

    None
}
