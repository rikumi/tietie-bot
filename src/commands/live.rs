use serde_json::json;

use crate::clients::GenericMessage;
use crate::commands::CommandContext;

pub const USAGE: &str = "查看被引用的 Telegram 消息内的动态照片";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    if message.client_name != "telegram" {
        return Some("目前仅支持在 Telegram 端查看动态照片".to_string());
    }
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看动态照片".to_string());
    };
    let live = replied
        .platform_message
        .as_ref()
        .and_then(|v| v.get("live_photo"));
    let photo_id = live
        .and_then(|l| l.get("photo"))
        .and_then(|p| p.as_array())
        .and_then(|arr| arr.last())
        .and_then(|item| item.get("file_id"))
        .and_then(|v| v.as_str());
    let video_id = live.and_then(|l| l.get("file_id")).and_then(|v| v.as_str());
    let (Some(photo_id), Some(video_id)) = (photo_id, video_id) else {
        return Some("该消息不包含动态照片，请长按选择正确消息后再试".to_string());
    };
    let Some(tg) = &ctx.telegram else {
        return Some("Telegram 客户端未启用".to_string());
    };
    let reply_id = message.message_id.parse::<i64>().ok();
    let media = vec![
        json!({ "type": "photo", "media": photo_id }),
        json!({ "type": "video", "media": video_id }),
    ];
    let _ = tg.send_media_group(&message.chat_id, &media, reply_id).await;
    None
}
