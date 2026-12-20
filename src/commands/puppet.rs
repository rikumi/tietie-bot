use crate::clients::matrix::{parse_matrix_puppet_token, verify_matrix_puppet_token};
use crate::clients::{GenericMessage, MessageToSend};
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str =
    "<telegram|matrix> <token> [home_server] | <tg_bot_token> | clear [telegram|matrix] - 设置自己在另外平台的假人账号（Telegram Bot / Matrix Access Token），用来代替自己发送被桥接的消息";

fn is_valid_telegram_bot_token(token: &str) -> bool {
    let Some((id_part, secret_part)) = token.split_once(':') else {
        return false;
    };
    !id_part.is_empty()
        && id_part.chars().all(|c| c.is_ascii_digit())
        && !secret_part.is_empty()
        && !secret_part.chars().any(char::is_whitespace)
}

enum PuppetCommand<'a> {
    Clear(Option<&'a str>),
    SetTelegram(&'a str),
    SetMatrix { token: &'a str, home_server: &'a str },
    Invalid,
}

fn parse_puppet_args<'a>(args: &[&'a str]) -> PuppetCommand<'a> {
    match args {
        ["clear"] => PuppetCommand::Clear(None),
        ["clear", "telegram"] | ["telegram", "clear"] => PuppetCommand::Clear(Some("telegram")),
        ["clear", "matrix"] | ["matrix", "clear"] => PuppetCommand::Clear(Some("matrix")),
        ["telegram", token] => PuppetCommand::SetTelegram(token),
        ["matrix", token] => PuppetCommand::SetMatrix {
            token,
            home_server: "matrix.org",
        },
        ["matrix", token, home_server] => PuppetCommand::SetMatrix { token, home_server },
        [token] if *token != "telegram" && *token != "matrix" => PuppetCommand::SetTelegram(token),
        _ => PuppetCommand::Invalid,
    }
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    // Never bridge /puppet commands to other platforms because they may contain a secret token.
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

    let args = command_args(&message.text);
    match parse_puppet_args(&args) {
        PuppetCommand::Invalid => {
            reply_local(format!("用法: /puppet {USAGE}")).await;
        }
        PuppetCommand::Clear(target) => {
            if let Err(err) = ctx
                .db
                .del_puppets(&message.client_name, &message.user_id, target)
                .await
            {
                reply_local(format!("清除假人配置失败: {err:#}")).await;
                return None;
            }
            if target.is_none() || target == Some("telegram") {
                if let Some(tg) = &ctx.telegram {
                    tg.invalidate_puppet_cache(&message.client_name, &message.user_id)
                        .await;
                }
            }
            let scope = match target {
                Some("telegram") => " Telegram ",
                Some("matrix") => " Matrix ",
                _ => "全部",
            };
            reply_local(format!("已清除你的{scope}假人配置。")).await;
        }
        PuppetCommand::SetTelegram(token) => {
            if message.client_name == "telegram" {
                reply_local(format!(
                    "不能在 Telegram 端设置 Telegram 假人。\n用法: /puppet {USAGE}"
                ))
                .await;
                return None;
            }
            if !is_valid_telegram_bot_token(token) {
                reply_local(format!(
                    "Telegram Bot Token 格式无效（应为 <数字ID>:<密钥>）。\n用法: /puppet {USAGE}"
                ))
                .await;
                return None;
            }
            if let Err(err) = ctx
                .db
                .set_puppet(&message.client_name, &message.user_id, "telegram", token)
                .await
            {
                reply_local(format!("保存 Telegram 假人配置失败: {err:#}")).await;
                return None;
            }
            if let Some(tg) = &ctx.telegram {
                tg.invalidate_puppet_cache(&message.client_name, &message.user_id)
                    .await;
                match tg.get_puppet_bot_info(token).await {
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
        }
        PuppetCommand::SetMatrix { token, home_server } => {
            if message.client_name == "matrix" {
                reply_local(format!(
                    "不能在 Matrix 端设置 Matrix 假人。\n用法: /puppet {USAGE}"
                ))
                .await;
                return None;
            }
            let stored_value = if token.contains('@') && home_server == "matrix.org" {
                token.to_string()
            } else {
                format!("{token}@{home_server}")
            };
            let Some((base_url, access_token)) = parse_matrix_puppet_token(&stored_value) else {
                reply_local(format!(
                    "Matrix Access Token 格式无效。\n用法: /puppet {USAGE}"
                ))
                .await;
                return None;
            };
            if let Err(err) = ctx
                .db
                .set_puppet(
                    &message.client_name,
                    &message.user_id,
                    "matrix",
                    &stored_value,
                )
                .await
            {
                reply_local(format!("保存 Matrix 假人配置失败: {err:#}")).await;
                return None;
            }
            match verify_matrix_puppet_token(&ctx.http, &base_url, &access_token).await {
                Ok(mxid) => {
                    reply_local(format!(
                        "已设置你的 Matrix 假人账号：{mxid}（将优先于联邦假人使用，请确保该账号已加入目标 Matrix 房间，并建议及时撤回包含 token 的消息）。"
                    ))
                    .await;
                }
                Err(err) => {
                    reply_local(format!(
                        "已保存你的 Matrix 假人 token，但校验 whoami 失败（{err}）。请确认 access_token 与 homeserver（当前：{base_url}）正确，并已加入目标 Matrix 房间。"
                    ))
                    .await;
                }
            }
        }
    }

    None
}
