use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::{Annotation, InReplyTo, Reply};
use matrix_sdk::ruma::events::room::message::{
    AudioInfo, AudioMessageEventContent, FileInfo, FileMessageEventContent,
    ImageMessageEventContent, MessageType, Relation, ReplacementMetadata, RoomMessageEventContent,
    VideoInfo, VideoMessageEventContent,
};
use matrix_sdk::ruma::events::room::redaction::RoomRedactionEventContent;
use matrix_sdk::ruma::events::room::ImageInfo;
use matrix_sdk::ruma::events::sticker::StickerEventContent;
use matrix_sdk::ruma::events::StaticEventContent;
use matrix_sdk::ruma::{OwnedEventId, OwnedMxcUri};
use scraper::Html;
use serde::Serialize;
use serde_json::{json, Value};

use crate::clients::{
    apply_outgoing_prefixes, render_entities, GenericMedia, GenericMessageEntity, MediaType,
};

fn serialize_tietie_event<T: StaticEventContent + Serialize>(content: &T) -> (&'static str, Value) {
    let mut val = serde_json::to_value(content).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("mx.rkm.tietie-bot.message".to_string(), json!(true));
    }
    (T::TYPE, val)
}

fn attach_reply_fallback(val: &mut Value, reply_to: Option<&str>) {
    if let Some(replied) = reply_to.filter(|s| !s.is_empty()) {
        if val.get("m.relates_to").is_none() {
            val["m.relates_to"] = json!({ "m.in_reply_to": { "event_id": replied } });
        }
    }
}

fn reply_relation<T>(reply_to: Option<&str>) -> Option<Relation<T>> {
    reply_to
        .and_then(|id| OwnedEventId::try_from(id).ok())
        .map(|id| Relation::Reply(Reply::new(InReplyTo::new(id))))
}

fn make_room_text_message(
    text: &str,
    entities: Option<&[GenericMessageEntity]>,
) -> RoomMessageEventContent {
    match entities {
        Some(ents) => RoomMessageEventContent::text_html(text, render_entities_to_html(ents, text)),
        None => RoomMessageEventContent::text_plain(text),
    }
}

pub(crate) fn format_outgoing_text(
    text: &str,
    entities: Option<&[GenericMessageEntity]>,
    bridging_prefix: Option<&str>,
    media_bridging_prefix: Option<&str>,
    sender_prefix: Option<&str>,
    include_media_prefix: bool,
) -> (String, Option<Vec<GenericMessageEntity>>) {
    let mut out_text = text.to_string();
    let mut out_entities = entities.map(|e| e.to_vec());
    let mut bp = bridging_prefix.map(ToOwned::to_owned);
    let mut mp = media_bridging_prefix.map(ToOwned::to_owned);
    apply_outgoing_prefixes(
        &mut out_text,
        &mut out_entities,
        &mut bp,
        &mut mp,
        sender_prefix,
        include_media_prefix,
    );
    (out_text, out_entities)
}

pub(crate) fn build_matrix_media_event_content(
    media: &GenericMedia,
    mxc_uri: &str,
    resolved_mime_override: Option<&str>,
    resolved_size_override: Option<u64>,
    reply_to: Option<&str>,
) -> (&'static str, Value) {
    let mime = resolved_mime_override
        .map(|s| s.split(';').next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty() && *s != "application/octet-stream")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| media.resolved_mime_type());
    let filename = media.resolved_filename();
    let size = if media.size > 0 {
        Some(media.size)
    } else {
        resolved_size_override.filter(|&s| s > 0)
    }
    .and_then(|s| s.try_into().ok());
    let mxc = OwnedMxcUri::from(mxc_uri);

    let (ev_type, mut val) = if media.media_type == MediaType::Sticker && mime.starts_with("image/")
    {
        let mut info = ImageInfo::new();
        info.mimetype = Some(mime);
        info.size = size;
        info.width = media.width.map(Into::into);
        info.height = media.height.map(Into::into);
        let mut sticker = StickerEventContent::new(filename, info, mxc);
        sticker.relates_to = reply_relation(reply_to);
        serialize_tietie_event(&sticker)
    } else {
        let msgtype = match media.media_type {
            MediaType::Photo => {
                let mut info = ImageInfo::new();
                info.mimetype = Some(mime);
                info.size = size;
                info.width = media.width.map(Into::into);
                info.height = media.height.map(Into::into);
                let mut c = ImageMessageEventContent::plain(filename.clone(), mxc);
                c.filename = Some(filename);
                c.info = Some(Box::new(info));
                MessageType::Image(c)
            }
            MediaType::Video | MediaType::Sticker => {
                let mut info = VideoInfo::new();
                info.mimetype = Some(mime);
                info.size = size;
                info.width = media.width.map(Into::into);
                info.height = media.height.map(Into::into);
                let mut c = VideoMessageEventContent::plain(filename.clone(), mxc);
                c.filename = Some(filename);
                c.info = Some(Box::new(info));
                MessageType::Video(c)
            }
            MediaType::File if mime.starts_with("audio/") => {
                let mut info = AudioInfo::new();
                info.mimetype = Some(mime);
                info.size = size;
                let mut c = AudioMessageEventContent::plain(filename.clone(), mxc);
                c.filename = Some(filename);
                c.info = Some(Box::new(info));
                MessageType::Audio(c)
            }
            MediaType::File => {
                let mut info = FileInfo::new();
                info.mimetype = Some(mime);
                info.size = size;
                let mut c = FileMessageEventContent::plain(filename.clone(), mxc);
                c.filename = Some(filename);
                c.info = Some(Box::new(info));
                MessageType::File(c)
            }
        };
        let mut msg = RoomMessageEventContent::new(msgtype);
        msg.relates_to = reply_relation(reply_to);
        serialize_tietie_event(&msg)
    };
    attach_reply_fallback(&mut val, reply_to);
    (ev_type, val)
}

pub(crate) fn build_matrix_text_event_content(
    text: &str,
    entities: Option<&[GenericMessageEntity]>,
    reply_to: Option<&str>,
) -> (&'static str, Value) {
    let mut msg = make_room_text_message(text, entities);
    msg.relates_to = reply_relation(reply_to);
    let (ev_type, mut val) = serialize_tietie_event(&msg);
    attach_reply_fallback(&mut val, reply_to);
    (ev_type, val)
}

pub(crate) fn build_matrix_edit_event_content(
    target_event_id: &str,
    new_text: &str,
    new_entities: Option<&[GenericMessageEntity]>,
) -> (&'static str, Value) {
    let new_msg = make_room_text_message(new_text, new_entities);
    if let Ok(target_id) = OwnedEventId::try_from(target_event_id) {
        let replacement = new_msg.make_replacement(ReplacementMetadata::new(target_id, None));
        let (ev_type, mut val) = serialize_tietie_event(&replacement);
        if let Some(inner) = val.get_mut("m.new_content").and_then(|v| v.as_object_mut()) {
            inner.insert("mx.rkm.tietie-bot.message".to_string(), json!(true));
        }
        return (ev_type, val);
    }
    let (_, new_val) = serialize_tietie_event(&new_msg);
    let fallback = match new_entities {
        Some(ents) => RoomMessageEventContent::text_html(
            format!("* {new_text}"),
            format!("* {}", render_entities_to_html(ents, new_text)),
        ),
        None => RoomMessageEventContent::text_plain(format!("* {new_text}")),
    };
    let (ev_type, mut val) = serialize_tietie_event(&fallback);
    val["m.new_content"] = new_val;
    val["m.relates_to"] = json!({ "rel_type": "m.replace", "event_id": target_event_id });
    (ev_type, val)
}

pub(crate) fn build_matrix_reaction_event_content(
    target_event_id: &str,
    emoji: &str,
) -> (&'static str, Value) {
    if let Ok(target_id) = OwnedEventId::try_from(target_event_id) {
        return serialize_tietie_event(&ReactionEventContent::new(Annotation::new(
            target_id,
            emoji.to_string(),
        )));
    }
    (
        ReactionEventContent::TYPE,
        json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": target_event_id,
                "key": emoji,
            },
            "mx.rkm.tietie-bot.message": true,
        }),
    )
}

pub(crate) fn build_matrix_redaction_event_content(
    target_event_id: &str,
    reason: Option<&str>,
) -> (&'static str, Value) {
    if let Ok(target_id) = OwnedEventId::try_from(target_event_id) {
        let mut content = RoomRedactionEventContent::new_v11(target_id);
        if let Some(r) = reason {
            content = content.with_reason(r.to_string());
        }
        return (
            RoomRedactionEventContent::TYPE,
            serde_json::to_value(&content).unwrap_or_else(|_| json!({ "redacts": target_event_id })),
        );
    }
    let mut content = json!({ "redacts": target_event_id });
    if let Some(r) = reason {
        content["reason"] = json!(r);
    }
    (RoomRedactionEventContent::TYPE, content)
}

pub(crate) fn extract_sticker_emoji(body: &str) -> Option<&str> {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 4 || trimmed.chars().any(|c| c.is_ascii()) {
        return None;
    }
    Some(trimmed)
}

pub(crate) fn extract_matrix_body(content: &Value) -> String {
    if let Some(formatted) = content.get("formatted_body").and_then(|v| v.as_str()) {
        let after_reply = formatted.rsplit("</mx-reply>").next().unwrap_or(formatted);
        let txt: String = Html::parse_fragment(after_reply)
            .root_element()
            .text()
            .collect();
        if !txt.trim().is_empty() {
            return txt;
        }
    }
    content
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

pub(crate) fn render_entities_to_html(entities: &[GenericMessageEntity], text: &str) -> String {
    render_entities(
        entities,
        text,
        |s| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#039;")
        },
        |e, is_open| {
            let tag = match e.entity_type.as_str() {
                "bold" => "strong",
                "italic" => "em",
                "strikethrough" => "del",
                "underline" => "u",
                "mention" | "link" => "a",
                "newline" => "br",
                other => other,
            };
            if is_open {
                match &e.url {
                    Some(url) => format!("<{tag} href=\"{}\">", url.replace('"', "&quot;")),
                    None => format!("<{tag}>"),
                }
            } else {
                format!("</{tag}>")
            }
        },
        true,
    )
}
