use crate::clients::GenericMessage;
use crate::commands::CommandContext;

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    _message: &mut GenericMessage,
) -> Option<String> {
    Some("喵～".to_string())
}
