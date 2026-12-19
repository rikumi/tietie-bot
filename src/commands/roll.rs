use crate::clients::GenericMessage;
use crate::commands::helpers::command_args;
use crate::commands::CommandContext;

pub const USAGE: &str = "<start> <end> [step] [times] 随机选取一个数字，若超过一次则输出均值";

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    let nums: Vec<f64> = command_args(&message.text)
        .into_iter()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() < 2 {
        return Some(format!("用法：/roll {USAGE}"));
    }
    let start = nums[0];
    let end = nums[1];
    let step = nums.get(2).copied().unwrap_or(1.0);
    if step <= 0.0 || end < start {
        return Some("参数范围无效".to_string());
    }
    let times = nums.get(3).copied().unwrap_or(1.0).floor().max(1.0) as usize;
    let steps = ((end - start) / step).floor() as u64 + 1;
    let mut sum = 0.0;
    for _ in 0..times {
        let k = fastrand::u64(..steps);
        sum += (k as f64) * step + start;
    }
    let avg = sum / (times as f64);
    if avg.fract().abs() < f64::EPSILON {
        Some(format!("{}", avg as i64))
    } else {
        Some(format!("{avg}"))
    }
}
