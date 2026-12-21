use crate::clients::{GenericMedia, GenericMessage, MediaType, MessageToSend};
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str =
    "<贴纸名称> 发送已收藏的贴纸 | 回复贴纸消息并使用 /s <名称> 收藏该贴纸";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let sticker_name = command_args(&message.text).join(" ");
    let sticker_name = sticker_name.trim().to_string();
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
                    text: format!("{text}\n本消息仅在当前平台可见"),
                    disable_bridging: true,
                    message_id_replied: Some(message_id),
                    ..Default::default()
                })
                .await;
        }
    };

    if message.client_name == "telegram" {
        reply_local("请在第三方平台使用该功能".to_string()).await;
        return None;
    }
    if sticker_name.is_empty() {
        reply_local("用法: /s <贴纸名称>".to_string()).await;
        return None;
    }

    let replied_media = message
        .message_replied
        .as_deref()
        .and_then(|r| r.bridged_message.as_deref().unwrap_or(r).media.as_ref());
    if let Some(media) = replied_media {
        if media.media_type == MediaType::Sticker {
            if let Some(tg_fid) = media.telegram_file_id.as_deref() {
                if ctx
                    .db
                    .get_sticker(&message.user_id, &message.client_name, &sticker_name)
                    .await
                    .ok()
                    .flatten()
                    .is_some()
                {
                    reply_local(format!(
                        "你已经使用过名称 \"{sticker_name}\" 收藏了其他贴纸，请使用不同的名称。"
                    ))
                    .await;
                    return None;
                }
                let _ = ctx
                    .db
                    .add_sticker(&message.user_id, &message.client_name, &sticker_name, tg_fid)
                    .await;
                reply_local(format!("已收藏贴纸为 \"{sticker_name}\"。")).await;
                return None;
            }
        }
    }

    let Some(sticker) = ctx
        .db
        .get_sticker(&message.user_id, &message.client_name, &sticker_name)
        .await
        .ok()
        .flatten()
    else {
        reply_local(format!("未找到名称为 \"{sticker_name}\" 的贴纸。")).await;
        return None;
    };

    let sender_name = message
        .user_display_name
        .as_deref()
        .or(message.user_handle.as_deref())
        .unwrap_or("Unknown")
        .to_string();
    let mut bridged = message.clone();
    bridged.user_display_name = Some(sender_name.clone());
    if bridged.user_handle.is_none() {
        bridged.user_handle = Some(sender_name.clone());
    }
    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            text: sender_name,
            disable_bridging: true,
            media: Some(GenericMedia {
                media_type: MediaType::Sticker,
                url: String::new(),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 0,
                width: None,
                height: None,
                telegram_file_id: Some(sticker.telegram_file_id),
                is_animation: None,
                raw_data: None,
            }),
            bridged_message: Some(Box::new(bridged)),
            ..Default::default()
        })
        .await;
    None
}
