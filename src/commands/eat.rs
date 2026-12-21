use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

const MAX_FOODS_PER_USER: usize = 10;

pub const USAGE: &str = "[foods] | list | clear 随机选择一种食物或设置/查询自己推荐的食物，每位用户不可超过 10 个选项";

fn fmt_foods(items: &[crate::db::stores::FoodCount]) -> String {
    items
        .iter()
        .map(|f| {
            if f.count <= 1 {
                f.name.clone()
            } else {
                format!("{}(*{})", f.name, f.count)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let args: Vec<String> = command_args(&message.text)
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    if args.is_empty() {
        return match ctx.db.pick_food(&message.chat_id).await {
            Ok(Some(food)) => Some(format!(
                "猜你想吃：{} ({} 次推荐)",
                food.name, food.count
            )),
            _ => Some(format!(
                "本会话还未添加任何食物，每人可使用 /eat [foods] 推荐最多 {MAX_FOODS_PER_USER} 个。"
            )),
        };
    }
    if args.first().map(String::as_str) == Some("list") {
        let mine = ctx
            .db
            .get_my_foods(&message.chat_id, &message.user_id)
            .await
            .unwrap_or_default();
        if mine.is_empty() {
            return Some(format!(
                "你还未在本会话内推荐你喜爱的食物，使用 /eat [foods] 设置最多 {MAX_FOODS_PER_USER} 个。"
            ));
        }
        return Some(format!(
            "你推荐了以下食物（排名不分先后，多次重复可提高出现概率）：\n{}",
            fmt_foods(&mine)
        ));
    }
    if args.first().map(String::as_str) == Some("clear") {
        let _ = ctx
            .db
            .set_my_foods(&[], &message.chat_id, &message.user_id)
            .await;
        return Some("已成功清除你推荐的食物。".to_string());
    }
    if args.len() > MAX_FOODS_PER_USER {
        return Some(format!(
            "每位用户在本会话内不可推荐超过 {MAX_FOODS_PER_USER} 种食物。"
        ));
    }
    let failures = wiki_missing(ctx, &args).await;
    if !failures.is_empty() {
        return Some(format!(
            "以下词条未在维基百科收录，如果你想吃它，不妨去创建个词条：\n{}",
            failures.join(", ")
        ));
    }
    let _ = ctx
        .db
        .set_my_foods(&args, &message.chat_id, &message.user_id)
        .await;
    let mine = ctx
        .db
        .get_my_foods(&message.chat_id, &message.user_id)
        .await
        .unwrap_or_default();
    Some(format!(
        "已成功重置你推荐的食物：（排名不分先后，多次重复可提高出现概率）：\n{}",
        fmt_foods(&mine)
    ))
}

/// Base URL for the existence check; overridable so tests can point it at a
/// local server instead of the real wiki.
const WIKI_BASE: &str = "https://zh.wikipedia.org";

/// Names that zh.wikipedia has no article for. Lookups run concurrently, as
/// the TypeScript client did; a failed lookup counts as present so a flaky
/// network does not block setting the menu.
async fn wiki_missing(ctx: &CommandContext, names: &[String]) -> Vec<String> {
    let base = std::env::var("TIETIE_WIKI_BASE").unwrap_or_else(|_| WIKI_BASE.to_string());
    let base = base.trim_end_matches('/').to_string();
    let checks = names.iter().map(|name| {
        let url = format!("{base}/wiki/{}", urlencoding_for_path(name));
        let http = ctx.http.clone();
        let name = name.clone();
        async move {
            match http.get(&url).send().await {
                Ok(resp) if resp.status().as_u16() >= 400 => Some(name),
                _ => None,
            }
        }
    });
    futures_util::future::join_all(checks)
        .await
        .into_iter()
        .flatten()
        .collect()
}

fn urlencoding_for_path(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
