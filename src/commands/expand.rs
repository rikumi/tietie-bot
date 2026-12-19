use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "<字符串...> 展开参数中的花括号组合，每种组合输出一行";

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
            ',' if d == 0 => alts.push(std::mem::take(&mut cur)),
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

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let input = command_args(&message.text).join(" ");
    if input.is_empty() {
        Some(format!("用法：/expand {USAGE}"))
    } else {
        Some(expand_braces(&input).join("\n"))
    }
}
