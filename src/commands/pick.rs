use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "从给出的多个选项中随机选择一个";

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let options = command_args(&message.text);
    if options.is_empty() {
        return None;
    }
    let idx = fastrand::usize(..options.len());
    Some(options[idx].to_string())
}
