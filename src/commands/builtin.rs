use std::collections::HashSet;
use std::sync::OnceLock;

use jieba_rs::Jieba;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::clients::telegram::TELEGRAM_EMOJI;
use crate::clients::{
    utf16_len, GenericMedia, GenericMessage, GenericMessageEntity, MediaType, MessageToSend,
};
use crate::commands::CommandContext;

fn jieba_instance() -> &'static Jieba {
    static JIEBA: OnceLock<Jieba> = OnceLock::new();
    JIEBA.get_or_init(Jieba::new)
}

pub fn expand_braces(input: &str) -> Vec<String> {
    let Some(start) = input.find('{') else {
        return vec![input.to_string()];
    };
    let mut depth = 0usize;
    let mut end = None;
    for (idx, ch) in input[start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(start + idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end) = end else {
        return vec![input.to_string()];
    };
    let prefix = &input[..start];
    let inner = &input[start + 1..end];
    let suffix = &input[end + 1..];

    let mut alts = Vec::new();
    let mut cur = String::new();
    let mut d = 0usize;
    for ch in inner.chars() {
        match ch {
            '{' => {
                d += 1;
                cur.push(ch);
            }
            '}' => {
                d = d.saturating_sub(1);
                cur.push(ch);
            }
            ',' if d == 0 => {
                alts.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    alts.push(cur);

    if alts.len() <= 1 {
        return expand_braces(suffix)
            .into_iter()
            .map(|s| format!("{prefix}{{{inner}}}{s}"))
            .collect();
    }
    alts.into_iter()
        .flat_map(|alt| {
            let combined = format!("{alt}{suffix}");
            expand_braces(&combined)
                .into_iter()
                .map(move |s| format!("{prefix}{s}"))
        })
        .collect()
}

pub fn eval_mc_count(raw: &str) -> Option<String> {
    let body = raw
        .trim()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let mut stack_count: i64 = 64;
    let mut cleaned = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '#' {
            let mut digits = String::new();
            while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                digits.push(chars.next().unwrap());
            }
            if let Ok(n) = digits.parse::<i64>() {
                if n > 0 {
                    stack_count = n;
                }
            }
        } else if c.is_ascii_digit() || "+-*/() ".contains(c) {
            cleaned.push(c);
        }
    }
    if cleaned.trim().is_empty() {
        return None;
    }
    let val = eval_arith(&cleaned).ok()?;
    let mut remaining = val.round().max(0.0) as u64;
    if remaining == 0 {
        return Some("什么也没有！".to_string());
    }
    let units = ['个', '组', '盒', '桶', '箱'];
    let bases = [stack_count as u64, 27, 27, 2, u64::MAX];
    let mut parts = Vec::new();
    for (level, &base) in bases.iter().enumerate() {
        let m = if base == u64::MAX {
            remaining
        } else {
            let r = remaining % base;
            remaining /= base;
            r
        };
        if m > 0 {
            parts.push(format!("{m}{}", units[level]));
        }
    }
    parts.reverse();
    Some(parts.join(" 零"))
}

fn eval_arith(expr: &str) -> Result<f64, ()> {
    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl<'a> Parser<'a> {
        fn skip_ws(&mut self) {
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
        }
        fn parse_expr(&mut self) -> Result<f64, ()> {
            let mut v = self.parse_term()?;
            loop {
                self.skip_ws();
                match self.bytes.get(self.pos).copied() {
                    Some(b'+') => {
                        self.pos += 1;
                        v += self.parse_term()?;
                    }
                    Some(b'-') => {
                        self.pos += 1;
                        v -= self.parse_term()?;
                    }
                    _ => break,
                }
            }
            Ok(v)
        }
        fn parse_term(&mut self) -> Result<f64, ()> {
            let mut v = self.parse_factor()?;
            loop {
                self.skip_ws();
                match self.bytes.get(self.pos).copied() {
                    Some(b'*') => {
                        self.pos += 1;
                        v *= self.parse_factor()?;
                    }
                    Some(b'/') => {
                        self.pos += 1;
                        let d = self.parse_factor()?;
                        if d == 0.0 {
                            return Err(());
                        }
                        v /= d;
                    }
                    _ => break,
                }
            }
            Ok(v)
        }
        fn parse_factor(&mut self) -> Result<f64, ()> {
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b'+') => {
                    self.pos += 1;
                    self.parse_factor()
                }
                Some(b'-') => {
                    self.pos += 1;
                    Ok(-self.parse_factor()?)
                }
                Some(b'(') => {
                    self.pos += 1;
                    let v = self.parse_expr()?;
                    self.skip_ws();
                    if self.bytes.get(self.pos).copied() == Some(b')') {
                        self.pos += 1;
                        Ok(v)
                    } else {
                        Err(())
                    }
                }
                _ => {
                    let start = self.pos;
                    while self.pos < self.bytes.len()
                        && (self.bytes[self.pos].is_ascii_digit() || self.bytes[self.pos] == b'.')
                    {
                        self.pos += 1;
                    }
                    if self.pos == start {
                        return Err(());
                    }
                    std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| ())?
                        .parse::<f64>()
                        .map_err(|_| ())
                }
            }
        }
    }
    let mut p = Parser {
        bytes: expr.as_bytes(),
        pos: 0,
    };
    let v = p.parse_expr()?;
    p.skip_ws();
    if p.pos == p.bytes.len() {
        Ok(v)
    } else {
        Err(())
    }
}

pub fn handle_expand(message: &GenericMessage) -> Option<String> {
    let input = message
        .text
        .split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ");
    if input.is_empty() {
        Some("用法：/expand <字符串...> 展开参数中的花括号组合，每种组合输出一行".to_string())
    } else {
        Some(expand_braces(&input).join("\n"))
    }
}

pub fn handle_pick(message: &GenericMessage) -> Option<String> {
    let options: Vec<&str> = message.text.split_whitespace().skip(1).collect();
    if options.is_empty() {
        return None;
    }
    let idx = fastrand::usize(..options.len());
    Some(options[idx].to_string())
}

pub fn handle_pk(message: &GenericMessage) -> Option<String> {
    let options: Vec<&str> = message.text.split_whitespace().skip(1).collect();
    if options.is_empty() {
        return Some("缺少选项".to_string());
    }
    let sha = |s: &str| {
        let mut h = Sha256::new();
        h.update(s.as_bytes());
        hex::encode(h.finalize())
    };
    if options.len() == 1 {
        return Some(format!(
            "\"{}\" 的 SHA256 为：{}，输入多个选项以进行 pk",
            options[0],
            sha(options[0])
        ));
    }
    let winner = options
        .into_iter()
        .max_by(|a, b| sha(a).cmp(&sha(b)))
        .unwrap();
    Some(winner.to_string())
}

pub fn handle_roll(message: &GenericMessage) -> Option<String> {
    let nums: Vec<f64> = message
        .text
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() < 2 {
        return Some(
            "用法：/roll <start> <end> [step] [times] 随机选取一个数字，若超过一次则输出均值"
                .to_string(),
        );
    }
    let start = nums[0];
    let end = nums[1];
    let step = nums.get(2).copied().unwrap_or(1.0);
    if step <= 0.0 || end < start {
        return Some("参数范围无效".to_string());
    }
    let times = nums.get(3).copied().unwrap_or(1.0).floor().max(1.0) as usize;
    let steps = ((end - start) / step).floor() as u64 + 1;
    let mut sum = 0.0;
    for _ in 0..times {
        let k = fastrand::u64(..steps);
        sum += (k as f64) * step + start;
    }
    let avg = sum / (times as f64);
    if (avg.fract()).abs() < f64::EPSILON {
        Some(format!("{}", avg as i64))
    } else {
        Some(format!("{avg}"))
    }
}

pub fn handle_jieba(message: &GenericMessage) -> Option<String> {
    let mut sentence = message
        .text
        .trim()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    if sentence.is_empty() {
        sentence = message
            .message_replied
            .as_deref()
            .map(|m| m.text.as_str())
            .unwrap_or("");
    }
    if sentence.is_empty() {
        return Some(
            "用法：`/jieba <句子>` 或者 `/jieba` 回复一条消息（后者仅支持 Telegram）".to_string(),
        );
    }
    if sentence.chars().count() > 128 {
        return Some("句子太长了！".to_string());
    }
    let tags = jieba_instance().tag(sentence, true);
    Some(
        tags.into_iter()
            .map(|t| format!("{}({})", t.word, t.tag))
            .collect::<String>(),
    )
}

pub async fn handle_nbnhhsh(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let text = message
        .message_replied
        .as_deref()
        .map(|m| m.text.clone())
        .unwrap_or_else(|| {
            message
                .text
                .split_once(char::is_whitespace)
                .map(|(_, r)| r.to_string())
                .unwrap_or_default()
        });
    #[derive(Deserialize)]
    struct Entry {
        name: String,
        trans: Option<Vec<String>>,
    }
    let Ok(resp) = ctx
        .http
        .post("https://lab.magiconch.com/api/nbnhhsh/guess")
        .json(&json!({ "text": text }))
        .send()
        .await
    else {
        return Some("bn".to_string());
    };
    let Ok(entries) = resp.json::<Vec<Entry>>().await else {
        return Some("bn".to_string());
    };
    let lines: Vec<String> = entries
        .into_iter()
        .filter_map(|e| {
            let trans = e.trans?;
            if trans.is_empty() {
                None
            } else {
                Some(format!("{}: {}", e.name, trans.join(", ")))
            }
        })
        .collect();
    Some(if lines.is_empty() {
        "bn".to_string()
    } else {
        lines.join("\n")
    })
}

pub async fn handle_me(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let content = message
        .text
        .trim()
        .split_once(char::is_whitespace)
        .map(|(_, r)| r.trim())
        .unwrap_or("");
    if content.is_empty() {
        return None;
    }
    if message.client_name == "telegram"
        && ctx.db.is_autodel_enabled(&message.user_id).await.unwrap_or(false)
    {
        if let Some(tg) = ctx.clients.get_client("telegram").await {
            let _ = tg.delete_message(&message.chat_id, &message.message_id).await;
        }
    }
    let display = message.user_display_name.as_deref().unwrap_or("?");
    Some(format!("{display} {content}！"))
}

pub async fn handle_del(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    if message.client_name != "telegram" {
        return None;
    }
    let replied_id = message.message_id_replied.as_deref()?;
    if let Some(tg) = ctx.clients.get_client("telegram").await {
        let _ = tg.delete_message(&message.chat_id, replied_id).await;
    }
    None
}

pub async fn handle_echo(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看 text".to_string());
    };
    let text = replied.text.clone();
    let entity = GenericMessageEntity {
        entity_type: "expandable_blockquote".to_string(),
        offset: 0,
        length: utf16_len(&text),
        url: None,
        code_language: None,
    };
    if let Err(err) = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            message_id_replied: Some(message.message_id.clone()),
            text,
            entities: Some(vec![entity]),
            ..Default::default()
        })
        .await
    {
        return Some(format!("回显消息文字失败：{err}"));
    }
    None
}

pub async fn handle_msginfo(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看消息原始数据".to_string());
    };
    let code = serde_json::to_string_pretty(replied).unwrap_or_default();
    let entity = GenericMessageEntity {
        entity_type: "expandable_blockquote".to_string(),
        offset: 0,
        length: utf16_len(&code),
        url: None,
        code_language: Some("json".to_string()),
    };
    if let Err(err) = ctx
        .clients
        .send_bot_message(MessageToSend {
            client_name: message.client_name.clone(),
            chat_id: message.chat_id.clone(),
            message_id_replied: Some(message.message_id.clone()),
            text: code,
            entities: Some(vec![entity]),
            ..Default::default()
        })
        .await
    {
        return Some(format!("回显消息结构体失败：{err}"));
    }
    None
}

pub async fn handle_reactions(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let Some(replied) = message.message_replied.as_deref() else {
        return Some("回复给其它消息以查看表情回应".to_string());
    };
    let all = ctx.clients.get_all_reactions_for_message(replied).await;
    if all.is_empty() {
        return Some("该消息暂无回应".to_string());
    }
    let lines: Vec<String> = all
        .into_iter()
        .map(|r| {
            let who = r
                .user_display_name
                .or(r.user_id)
                .unwrap_or_else(|| "未知用户".to_string());
            let extra = r.custom_reaction_url.unwrap_or_default();
            format!("[{}] {} 回应了 {} {}", r.client_name, who, r.reaction, extra)
                .trim()
                .to_string()
        })
        .collect();
    Some(format!("该消息的所有回应：\n\n{}", lines.join("\n")))
}

pub async fn handle_autodel(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let arg = message.text.split_whitespace().nth(1);
    let enable = match arg {
        Some("on") => true,
        Some("off") => false,
        _ => return Some("用法: /autodel <on|off>".to_string()),
    };
    if ctx.db.is_autodel_enabled(&message.user_id).await.unwrap_or(false) == enable {
        return Some(format!(
            "已为你{}过自动删除源指令功能。",
            if enable { "开启" } else { "关闭" }
        ));
    }
    let _ = ctx.db.set_autodel_enabled(&message.user_id, enable).await;
    Some(if enable {
        "已为你开启自动删除源指令功能，将会在任意群尽可能删除你的源「贴贴」、「/me」指令消息，只保留 Bot 的回复消息。".to_string()
    } else {
        "已为你关闭自动删除源指令功能。".to_string()
    })
}

pub async fn handle_autoreact(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let parts: Vec<&str> = message.text.split_whitespace().collect();
    let (Some(&keyword), Some(&emoji)) = (parts.get(1), parts.get(2)) else {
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
        out.push("使用 /autoreact <keyword> <emoji> | del <keyword> 为本会话中的特定关键词消息设置自动回应".to_string());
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

pub async fn handle_paren(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    match message.text.split_whitespace().nth(1) {
        Some("on") => {
            let _ = ctx
                .db
                .set_paren_enabled(&message.client_name, &message.chat_id, true)
                .await;
            Some("已为当前会话开启括号平衡功能。".to_string())
        }
        Some("off") => {
            let _ = ctx
                .db
                .set_paren_enabled(&message.client_name, &message.chat_id, false)
                .await;
            Some("已为当前会话关闭括号平衡功能。".to_string())
        }
        _ => {
            let cur = ctx
                .db
                .is_paren_enabled(&message.client_name, &message.chat_id)
                .await
                .unwrap_or(false);
            Some(format!(
                "当前会话括号平衡功能已{}，使用 /paren {} 来切换",
                if cur { "开启" } else { "关闭" },
                if cur { "off" } else { "on" }
            ))
        }
    }
}

pub async fn handle_repeat(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    match message.text.split_whitespace().nth(1) {
        Some("on") => {
            let _ = ctx
                .db
                .set_repeat_enabled(&message.client_name, &message.chat_id, true)
                .await;
            Some("已为当前会话开启感叹句复读功能。".to_string())
        }
        Some("off") => {
            let _ = ctx
                .db
                .set_repeat_enabled(&message.client_name, &message.chat_id, false)
                .await;
            Some("已为当前会话关闭感叹句复读功能。".to_string())
        }
        _ => {
            let cur = ctx
                .db
                .is_repeat_enabled(&message.client_name, &message.chat_id)
                .await
                .unwrap_or(false);
            Some(format!(
                "当前会话感叹句复读功能已{}，使用 /repeat {} 来切换",
                if cur { "开启" } else { "关闭" },
                if cur { "off" } else { "on" }
            ))
        }
    }
}

pub async fn handle_tietie_toggle(
    ctx: &CommandContext,
    message: &GenericMessage,
) -> Option<String> {
    match message.text.split_whitespace().nth(1) {
        Some("on") => {
            let _ = ctx
                .db
                .set_tietie_enabled(&message.client_name, &message.chat_id, true)
                .await;
            Some("已为当前会话开启贴贴功能。".to_string())
        }
        Some("off") => {
            let _ = ctx
                .db
                .set_tietie_enabled(&message.client_name, &message.chat_id, false)
                .await;
            Some("已为当前会话关闭贴贴功能。".to_string())
        }
        _ => Some("用法: /tietie <on|off>".to_string()),
    }
}

pub async fn handle_add_drink(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let mut seen = HashSet::new();
    let items: Vec<String> = message
        .text
        .split_whitespace()
        .skip(1)
        .filter(|s| seen.insert(*s))
        .map(ToOwned::to_owned)
        .collect();
    if items.is_empty() {
        return Some("不可以什么都不加👊".to_string());
    }
    if items.len() > 10 {
        return Some("什么几把玩意儿，一次加这么多？".to_string());
    }
    if items.iter().any(|s| s.chars().count() > 10) {
        return Some("什么几把玩意儿，一次加这么长？".to_string());
    }
    if !ctx
        .db
        .check_drinks(&items, &message.chat_id)
        .await
        .unwrap_or_default()
        .is_empty()
    {
        return Some("这个已经有了👊".to_string());
    }
    match ctx.db.add_drinks(&items, &message.chat_id).await {
        Ok(()) => Some(format!("添加了 {}！", items.join("，"))),
        Err(_) => Some("添加失败了😭".to_string()),
    }
}

pub async fn handle_drink(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    match ctx.db.pick_drink(&message.chat_id).await {
        Ok(Some(d)) => Some(format!("{d}！")),
        _ => Some("没有好喝的😭".to_string()),
    }
}

pub async fn handle_eat(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let args: Vec<String> = message
        .text
        .split_whitespace()
        .skip(1)
        .map(ToOwned::to_owned)
        .collect();
    if args.is_empty() {
        return match ctx.db.pick_food(&message.chat_id).await {
            Ok(Some(food)) => Some(format!("今天吃 {}！（共有 {} 人推荐）", food.name, food.count)),
            _ => Some("群里还没有人添加想吃的东西，使用 /eat <菜名...> 来设置！".to_string()),
        };
    }
    if args.first().map(String::as_str) == Some("list") {
        let mine = ctx
            .db
            .get_my_foods(&message.chat_id, &message.user_id)
            .await
            .unwrap_or_default();
        if mine.is_empty() {
            return Some("你还没有设置想吃的东西。".to_string());
        }
        return Some(format!(
            "你设置的菜单：{}",
            mine.into_iter().map(|f| f.name).collect::<Vec<_>>().join("、")
        ));
    }
    let _ = ctx
        .db
        .set_my_foods(&args, &message.chat_id, &message.user_id)
        .await;
    Some(format!("已更新你的菜单：{}", args.join("、")))
}

pub async fn handle_webhook(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    if message.client_name != "discord" {
        return Some("此命令仅在 Discord 上可用。".to_string());
    }
    match message.text.split_whitespace().nth(1) {
        Some("on") => {
            let _ = ctx.db.set_discord_webhook_enabled(&message.chat_id, true).await;
            Some("已为当前会话开启 Discord Webhook 假人功能。".to_string())
        }
        Some("off") => {
            let _ = ctx.db.set_discord_webhook_enabled(&message.chat_id, false).await;
            Some("已为当前会话关闭 Discord Webhook 假人功能。".to_string())
        }
        _ => {
            let cur = ctx
                .db
                .is_discord_webhook_enabled(&message.chat_id)
                .await
                .unwrap_or(true);
            Some(format!(
                "当前会话 Discord Webhook 假人功能已{}，使用 /webhook {} 来切换",
                if cur { "开启" } else { "关闭" },
                if cur { "off" } else { "on" }
            ))
        }
    }
}

pub async fn handle_live(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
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

pub async fn handle_s(ctx: &CommandContext, message: &mut GenericMessage) -> Option<String> {
    let sticker_name = message
        .text
        .split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ");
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

pub async fn handle_set_video(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let command = message.text.split_whitespace().nth(1);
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

pub async fn handle_video_reply_message(
    ctx: &CommandContext,
    message: &GenericMessage,
    cmd_name: &str,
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

pub async fn handle_tag(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let new_tag = message
        .text
        .trim()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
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

pub async fn handle_update(ctx: &CommandContext, message: &GenericMessage) -> Option<String> {
    let arg = message.text.split_whitespace().nth(1);
    let enable = match arg {
        Some("on") => true,
        Some("off") => false,
        _ => return Some("用法: /update <on|off>".to_string()),
    };
    let _ = ctx
        .db
        .set_update_receiver_enabled(&message.client_name, &message.chat_id, enable)
        .await;
    Some(format!(
        "已为当前会话{}自动更新通知。",
        if enable { "开启" } else { "关闭" }
    ))
}
