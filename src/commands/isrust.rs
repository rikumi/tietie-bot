use crate::clients::GenericMessage;
use crate::commands::CommandContext;

pub const USAGE: &str = "探测当前是否运行在 Rust 版本";

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    _message: &mut GenericMessage,
) -> Option<String> {
    Some("Yes, I am on Rust.".to_string())
}
