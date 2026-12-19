use std::sync::OnceLock;

use jieba_rs::Jieba;

use crate::clients::GenericMessage;
use crate::commands::helpers::command_rest;
use crate::commands::CommandContext;

pub const USAGE: &str = "[sentence] 使用 jieba 进行马尔可夫分词";

fn jieba_instance() -> &'static Jieba {
    static JIEBA: OnceLock<Jieba> = OnceLock::new();
    JIEBA.get_or_init(Jieba::new)
}

pub fn run_jieba(message: &GenericMessage) -> Option<String> {
    let mut sentence = command_rest(&message.text);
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

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    run_jieba(message)
}
