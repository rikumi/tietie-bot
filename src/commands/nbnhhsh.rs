use serde::Deserialize;
use serde_json::json;

use crate::clients::GenericMessage;
use crate::commands::helpers::command_rest;
use crate::commands::CommandContext;

pub async fn handle_slash_command(
    ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let text = message
        .message_replied
        .as_deref()
        .map(|m| m.text.clone())
        .unwrap_or_else(|| command_rest(&message.text).to_string());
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
