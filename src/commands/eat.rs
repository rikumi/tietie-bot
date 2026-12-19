use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "[菜名... | list] 随机选择今天吃什么或管理自己的菜单";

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
                "今天吃 {}！（共有 {} 人推荐）",
                food.name, food.count
            )),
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
            mine.into_iter()
                .map(|f| f.name)
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    let _ = ctx
        .db
        .set_my_foods(&args, &message.chat_id, &message.user_id)
        .await;
    Some(format!("已更新你的菜单：{}", args.join("、")))
}
