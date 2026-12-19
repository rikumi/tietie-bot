use std::collections::HashSet;

use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "<name> 添加一种饮料";

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let mut seen = HashSet::new();
    let items: Vec<String> = command_args(&message.text)
        .into_iter()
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
