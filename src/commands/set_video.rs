use crate::clients::{GenericMedia, GenericMessage, MediaType, MessageToSend};
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "<command> 将被引用的视频设置为视频指令";

pub async fn handle_unknown_slash(
    ctx: &CommandContext,
    cmd_name: &str,
    message: &GenericMessage,
) -> bool {
    let Ok(Some(video_id)) = ctx
        .db
        .get_video_reply(&message.client_name, &message.chat_id, cmd_name)
        .await
    else {
        return false;
    };
    let url = if video_id.starts_with("http://") || video_id.starts_with("https://") {
        video_id
    } else if let Some(tg) = &ctx.telegram {
        tg.file_id_to_url(&video_id, None, "video/mp4", false).await
    } else {
        video_id
    };
    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            text: String::new(),
            message_id_replied: Some(message.message_id.clone()),
            media: Some(GenericMedia {
                media_type: MediaType::Video,
                url,
                thumbnail: None,
                mime_type: "video/mp4".to_string(),
                filename: None,
                size: 0,
                width: None,
                height: None,
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }),
            ..Default::default()
        })
        .await;
    true
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let args = command_args(&message.text);
    let command = args.first().copied();
    let replied_video = message
        .message_replied
        .as_deref()
        .and_then(|m| m.media.as_ref())
        .filter(|m| m.media_type == MediaType::Video);
    let (Some(cmd), Some(video)) = (command, replied_video) else {
        return Some("用法：引用视频消息并回复 /set_video <响应指令名>".to_string());
    };
    let _ = ctx
        .db
        .set_video_reply(&message.client_name, &message.chat_id, cmd, &video.url)
        .await;
    Some("OK".to_string())
}
