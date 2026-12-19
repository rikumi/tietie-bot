pub mod bridge;
pub mod builtin;

use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::json;

use crate::clients::telegram::TelegramBotClient;
use crate::clients::{
    apply_bridging_prefix, prepend_bridging_prefix, utf16_len, BotCommandSpec, ClientSet,
    GenericMessage, GenericMessageEntity, MessageToSend,
};
use crate::config::AppConfig;
use crate::db::Database;

#[derive(Clone)]
pub struct CommandContext {
    pub config: Arc<AppConfig>,
    pub db: Database,
    pub clients: Arc<ClientSet>,
    pub telegram: Option<Arc<TelegramBotClient>>,
    pub http: reqwest::Client,
}

pub fn command_specs() -> Vec<BotCommandSpec> {
    vec![
        ("add_drink", "<name> 添加一种饮料"),
        ("autodel", "<on|off> 设置自动删除自己触发的贴贴指令"),
        ("autoreact", "<keyword> <emoji> | del <keyword> 为本会话中的特定关键词消息设置自动回应"),
        ("bridge", bridge::USAGE),
        ("count", "[#stackCount] <number|expression> 计算在 MC 中的易读数字表达"),
        ("del", "删除被引用的贴贴 Bot 消息 (仅支持 Telegram)"),
        ("drink", "随机选择一种饮料"),
        ("eat", "[菜名... | list] 随机选择今天吃什么或管理自己的菜单"),
        ("echo", "显示被引用的消息的 text"),
        ("expand", "<字符串...> 展开参数中的花括号组合，每种组合输出一行"),
        ("isrust", "探测当前是否运行在 Rust 版本"),
        ("jieba", "[sentence] 使用 jieba 进行马尔可夫分词"),
        ("live", "查看被引用的 Telegram 消息内的动态照片"),
        ("me", "<description> 代表自己说一句话"),
        ("msginfo", "显示被引用的消息的原始数据"),
        ("paren", "<on|off> 开启/关闭括号平衡功能"),
        ("pick", "从给出的多个选项中随机选择一个"),
        ("pk", "从给出的多个选项中找出 SHA256 最大的一个"),
        ("reactions", "显示被引用的消息的所有表情回应"),
        ("repeat", "<on|off> 开启/关闭感叹句复读功能"),
        ("roll", "<start> <end> [step] [times] 随机选取一个数字，若超过一次则输出均值"),
        ("s", "<贴纸名称> 发送已收藏的贴纸 | 回复贴纸消息并使用 /s <名称> 收藏该贴纸"),
        ("set_video", "<command> 将被引用的视频设置为视频指令"),
        ("tag", "[newTag] 查看或更改被回复群成员的头衔"),
        ("tietie", "<on|off> 开启/关闭任意非 ASCII 指令贴贴功能"),
        ("update", "<on|off> 开启/关闭自动更新通知"),
        ("webhook", "<on|off> 开启/关闭 Discord Webhook 假人功能"),
    ]
    .into_iter()
    .map(|(command, description)| BotCommandSpec {
        command: command.to_string(),
        description: description.to_string(),
    })
    .collect()
}

pub async fn handle_incoming_message(ctx: &CommandContext, mut message: GenericMessage) {
    static BOT_MENTION_RE: OnceLock<Regex> = OnceLock::new();
    let re = BOT_MENTION_RE.get_or_init(|| Regex::new(r"@(\w+bot)\b").expect("valid regex"));
    if let Some(cap) = re.captures(&message.text) {
        let mentioned = &cap[1];
        let bots = ctx.config.bot_usernames();
        if !bots.iter().any(|b| b == mentioned) {
            ctx.clients.bridge_message(message).await;
            return;
        }
        message.text = re.replace_all(&message.text, "").into_owned();
    }

    handle_autoreact_message(ctx, &message).await;

    if !message.text.starts_with('/') {
        ctx.clients.bridge_message(message.clone()).await;
        handle_repeat_general(ctx, &message).await;
        handle_paren_general(ctx, &message).await;
        return;
    }

    let cmd_name = message
        .text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();

    let handled = dispatch_slash_command(ctx, &cmd_name, &mut message).await;
    match handled {
        CommandOutcome::NotFound => {
            ctx.clients.bridge_message(message.clone()).await;
            if !builtin::handle_video_reply_message(ctx, &message, &cmd_name).await {
                handle_tietie_non_ascii(ctx, &message).await;
            }
        }
        CommandOutcome::Handled(reply) => {
            if !message.disable_bridging.unwrap_or(false) {
                ctx.clients.bridge_message(message.clone()).await;
            }
            if let Some(text) = reply {
                let _ = ctx
                    .clients
                    .send_bot_message(MessageToSend {
                        client_name: message.client_name.clone(),
                        chat_id: message.chat_id.clone(),
                        text,
                        ..Default::default()
                    })
                    .await;
            }
        }
    }
}

enum CommandOutcome {
    NotFound,
    Handled(Option<String>),
}

async fn dispatch_slash_command(
    ctx: &CommandContext,
    cmd: &str,
    message: &mut GenericMessage,
) -> CommandOutcome {
    let reply = match cmd {
        "add_drink" => builtin::handle_add_drink(ctx, message).await,
        "autodel" => builtin::handle_autodel(ctx, message).await,
        "autoreact" => builtin::handle_autoreact(ctx, message).await,
        "bridge" => bridge::handle(ctx, message).await,
        "count" => builtin::eval_mc_count(&message.text),
        "del" => builtin::handle_del(ctx, message).await,
        "drink" => builtin::handle_drink(ctx, message).await,
        "eat" => builtin::handle_eat(ctx, message).await,
        "echo" => builtin::handle_echo(ctx, message).await,
        "expand" => builtin::handle_expand(message),
        "isrust" => Some("Yes, I am on Rust.".to_string()),
        "jieba" => builtin::handle_jieba(message),
        "live" => builtin::handle_live(ctx, message).await,
        "me" => builtin::handle_me(ctx, message).await,
        "msginfo" => builtin::handle_msginfo(ctx, message).await,
        "nbnhhsh" => builtin::handle_nbnhhsh(ctx, message).await,
        "paren" => builtin::handle_paren(ctx, message).await,
        "pick" => builtin::handle_pick(message),
        "pk" => builtin::handle_pk(message),
        "privacy" => Some("喵～".to_string()),
        "reactions" => builtin::handle_reactions(ctx, message).await,
        "repeat" => builtin::handle_repeat(ctx, message).await,
        "roll" => builtin::handle_roll(message),
        "s" => builtin::handle_s(ctx, message).await,
        "set_video" => builtin::handle_set_video(ctx, message).await,
        "tag" => builtin::handle_tag(ctx, message).await,
        "tietie" => builtin::handle_tietie_toggle(ctx, message).await,
        "update" | "update_receiver" => builtin::handle_update(ctx, message).await,
        "webhook" => builtin::handle_webhook(ctx, message).await,
        _ => return CommandOutcome::NotFound,
    };
    CommandOutcome::Handled(reply)
}

pub async fn handle_autoreact_message(ctx: &CommandContext, message: &GenericMessage) {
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

async fn handle_paren_general(ctx: &CommandContext, message: &GenericMessage) {
    if !ctx
        .db
        .is_paren_enabled(&message.client_name, &message.chat_id)
        .await
        .unwrap_or(false)
    {
        return;
    }
    let open = message
        .text
        .chars()
        .filter(|&c| c == '(' || c == '（')
        .count();
    let close = message
        .text
        .chars()
        .filter(|&c| c == ')' || c == '）')
        .count();
    if open > close {
        let _ = ctx
            .clients
            .send_bot_message(MessageToSend {
                client_name: message.client_name.clone(),
                chat_id: message.chat_id.clone(),
                text: "）".repeat(open - close),
                message_id_replied: Some(message.message_id.clone()),
                ..Default::default()
            })
            .await;
    }
}

async fn handle_repeat_general(ctx: &CommandContext, message: &GenericMessage) {
    if !ctx
        .db
        .is_repeat_enabled(&message.client_name, &message.chat_id)
        .await
        .unwrap_or(false)
        || message.text.chars().count() > 30
        || !(message.text.ends_with('!') || message.text.ends_with('！'))
    {
        return;
    }
    let trimmed = message.text.trim_end_matches(['!', '！']);
    let mut text = format!("{trimmed}！");
    if text.contains('我') && text.contains('你') {
        text = text.replace('你', "伊").replace('我', "你");
    } else if text.contains('我') {
        text = text.replace('我', "你");
    }
    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            text: text.repeat(3),
            message_id_replied: Some(message.message_id.clone()),
            ..Default::default()
        })
        .await;
}

async fn handle_tietie_non_ascii(ctx: &CommandContext, message: &GenericMessage) {
    let command = message
        .text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('/');
    if !command.chars().any(|c| ('\u{2E00}'..='\u{FFFF}').contains(&c)) {
        return;
    }
    if !ctx
        .db
        .is_tietie_enabled(&message.client_name, &message.chat_id)
        .await
        .unwrap_or(true)
    {
        return;
    }

    let sender_name = message.user_display_name.as_deref().unwrap_or("?");
    let sender_link = message.user_link.clone();
    let receiver_link = message
        .user_link_replied
        .clone()
        .or_else(|| sender_link.clone());
    let receiver_name = if receiver_link == sender_link {
        "自己"
    } else {
        message.user_name_replied.as_deref().unwrap_or("自己")
    };

    let mut parts = message.text[1..].split_whitespace();
    let action = parts.next().unwrap_or("");
    let suffix = parts.collect::<Vec<_>>().join(" ");
    let suffix = suffix.trim();

    let mut text = String::new();
    let mut entities: Option<Vec<GenericMessageEntity>> = Some(Vec::new());
    let mut prefix: Option<String> = None;

    prepend_bridging_prefix(&mut prefix, &format!("{receiver_name} {suffix}！"));
    apply_bridging_prefix(&mut text, &mut entities, &mut prefix);
    if let Some(list) = entities.as_mut() {
        list.insert(
            0,
            GenericMessageEntity {
                entity_type: "link".to_string(),
                offset: 0,
                length: utf16_len(receiver_name),
                url: receiver_link,
                code_language: None,
            },
        );
    }

    let le = if !suffix.is_empty() || action.contains('了') {
        ""
    } else {
        "了"
    };
    prepend_bridging_prefix(&mut prefix, &format!("{sender_name} {action}{le} "));
    apply_bridging_prefix(&mut text, &mut entities, &mut prefix);
    if let Some(list) = entities.as_mut() {
        list.insert(
            0,
            GenericMessageEntity {
                entity_type: "link".to_string(),
                offset: 0,
                length: utf16_len(sender_name),
                url: sender_link,
                code_language: None,
            },
        );
    }

    let should_autodel = ctx
        .db
        .is_autodel_enabled(&message.user_id)
        .await
        .unwrap_or(false);
    if should_autodel && message.client_name == "telegram" {
        if let Some(tg) = ctx.clients.get_client("telegram").await {
            let _ = tg.delete_message(&message.chat_id, &message.message_id).await;
        }
    }
    let _ = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            message_id_replied: if should_autodel {
                None
            } else {
                Some(message.message_id.clone())
            },
            text,
            entities,
            platform_message_extra: Some(json!({ "disable_web_page_preview": true })),
            ..Default::default()
        })
        .await;
}
