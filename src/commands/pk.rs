use sha2::{Digest, Sha256};

use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "从给出的多个选项中找出 SHA256 最大的一个";

pub fn run_pk(message: &GenericMessage) -> Option<String> {
    let options = command_args(&message.text);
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

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    run_pk(message)
}
