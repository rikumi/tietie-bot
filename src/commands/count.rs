use std::sync::{Mutex, OnceLock};

use numbat::module_importer::BuiltinModuleImporter;
use numbat::resolver::CodeSource;
use numbat::value::Value;
use numbat::{Context, InterpreterResult};

use crate::clients::GenericMessage;
use crate::commands::helpers::command_rest;
use crate::commands::CommandContext;

pub const USAGE: &str = "[#stackCount] <number|expression> 计算在 MC 中的易读数字表达";

/// A calculator expression, not a program: long inputs and deep nesting cost
/// stack in the parser (numbat overflows a worker stack at ~250 nested
/// parentheses), and statement keywords would mutate the shared context.
const MAX_EXPR_CHARS: usize = 128;
const MAX_NESTING: usize = 16;

/// Identifiers a `/count` expression may use. Anything else (statement
/// keywords, `print`, `now`, `random`, list builders) is refused so one user's
/// input cannot change the shared context or block the command handler.
///
/// `gcd` and `lcm` are deliberately absent: numbat defines them as f64
/// recursion over `mod`, so an overflowing argument (e.g. `gcd(2^700, 3^700)`,
/// where `3^700` is `inf` and the remainder is NaN) never reaches the base
/// case. There is no step limit, so the call spins forever holding the shared
/// interpreter.
const ALLOWED_IDENTIFIERS: &[&str] = &[
    "pi", "e", "tau", "phi", "golden_ratio",
    "sqrt", "cbrt", "sqr", "abs", "exp", "ln", "log", "log10", "log2",
    "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh",
    "floor", "ceil", "round", "trunc", "fract", "hypot2", "hypot3", "mod",
];

/// One shared interpreter: building it and loading the prelude costs ~130 ms,
/// and an expression evaluates in about a millisecond.
fn numbat_context() -> &'static Mutex<Context> {
    static CTX: OnceLock<Mutex<Context>> = OnceLock::new();
    CTX.get_or_init(|| {
        let mut ctx = Context::new(BuiltinModuleImporter::default());
        let _ = ctx.interpret("use prelude", CodeSource::Internal);
        Mutex::new(ctx)
    })
}

/// Identifiers in `expr`: a run that starts with an ASCII letter and
/// continues with letters, digits or `_` (numbat's identifier shape). Digits
/// and operators are skipped, and a leading `_` is not an identifier, so
/// `1_000` is a number rather than a name.
fn identifiers(expr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in expr.chars() {
        if cur.is_empty() {
            if c.is_ascii_alphabetic() {
                cur.push(c);
            }
        } else if c.is_ascii_alphanumeric() || c == '_' {
            cur.push(c);
        } else {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Evaluate `expr` to a plain number, or `None` when it is not a calculator
/// expression this command accepts.
fn eval_expression(expr: &str) -> Option<f64> {
    if expr.chars().count() > MAX_EXPR_CHARS {
        return None;
    }
    let mut depth = 0usize;
    let mut deepest = 0usize;
    for c in expr.chars() {
        match c {
            '(' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if deepest > MAX_NESTING {
        return None;
    }
    if identifiers(expr)
        .iter()
        .any(|name| !ALLOWED_IDENTIFIERS.contains(&name.as_str()))
    {
        return None;
    }
    let ctx = numbat_context();
    // A poisoned lock would otherwise disable /count for the rest of the
    // process; the interpreter holds no state a panic could corrupt.
    let mut ctx = ctx.lock().unwrap_or_else(|e| e.into_inner());
    match ctx.interpret(expr, CodeSource::Internal) {
        Ok((_, InterpreterResult::Value(Value::Quantity(q)))) => {
            let value = q.as_scalar().ok()?.to_f64();
            value.is_finite().then_some(value)
        }
        _ => None,
    }
}

pub fn eval_mc_count(raw: &str) -> Option<String> {
    let body = command_rest(raw);
    let mut stack_count: i64 = 64;
    let mut cleaned = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '#' {
            let mut digits = String::new();
            while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                digits.push(chars.next().unwrap());
            }
            if let Ok(n) = digits.parse::<i64>() {
                if n > 0 {
                    stack_count = n;
                }
            }
        } else if c.is_ascii_alphanumeric() || " +-*/^().,%!_".contains(c) {
            cleaned.push(c);
        }
    }
    if cleaned.trim().is_empty() {
        return None;
    }
    let val = eval_expression(&cleaned)?;
    let mut remaining = val.round().max(0.0) as u64;
    if remaining == 0 {
        return Some("什么也没有！".to_string());
    }
    let units = ['个', '组', '盒', '桶', '箱'];
    let bases = [stack_count as u64, 27, 27, 2, u64::MAX];
    let mut parts = Vec::new();
    for (level, &base) in bases.iter().enumerate() {
        let m = if base == u64::MAX {
            remaining
        } else {
            let r = remaining % base;
            remaining /= base;
            r
        };
        if m > 0 {
            parts.push(format!("{m}{}", units[level]));
        }
    }
    parts.reverse();
    Some(parts.join(" 零"))
}

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    eval_mc_count(&message.text)
}
