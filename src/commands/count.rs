use crate::clients::GenericMessage;
use crate::commands::helpers::command_rest;
use crate::commands::CommandContext;

pub const USAGE: &str = "[#stackCount] <number|expression> 计算在 MC 中的易读数字表达";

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
        } else if c.is_ascii_digit() || "+-*/() ".contains(c) {
            cleaned.push(c);
        }
    }
    if cleaned.trim().is_empty() {
        return None;
    }
    let val = eval_arith(&cleaned).ok()?;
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

fn eval_arith(expr: &str) -> Result<f64, ()> {
    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl<'a> Parser<'a> {
        fn skip_ws(&mut self) {
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
        }
        fn parse_expr(&mut self) -> Result<f64, ()> {
            let mut v = self.parse_term()?;
            loop {
                self.skip_ws();
                match self.bytes.get(self.pos).copied() {
                    Some(b'+') => {
                        self.pos += 1;
                        v += self.parse_term()?;
                    }
                    Some(b'-') => {
                        self.pos += 1;
                        v -= self.parse_term()?;
                    }
                    _ => break,
                }
            }
            Ok(v)
        }
        fn parse_term(&mut self) -> Result<f64, ()> {
            let mut v = self.parse_factor()?;
            loop {
                self.skip_ws();
                match self.bytes.get(self.pos).copied() {
                    Some(b'*') => {
                        self.pos += 1;
                        v *= self.parse_factor()?;
                    }
                    Some(b'/') => {
                        self.pos += 1;
                        let d = self.parse_factor()?;
                        if d == 0.0 {
                            return Err(());
                        }
                        v /= d;
                    }
                    _ => break,
                }
            }
            Ok(v)
        }
        fn parse_factor(&mut self) -> Result<f64, ()> {
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b'+') => {
                    self.pos += 1;
                    self.parse_factor()
                }
                Some(b'-') => {
                    self.pos += 1;
                    Ok(-self.parse_factor()?)
                }
                Some(b'(') => {
                    self.pos += 1;
                    let v = self.parse_expr()?;
                    self.skip_ws();
                    if self.bytes.get(self.pos).copied() == Some(b')') {
                        self.pos += 1;
                        Ok(v)
                    } else {
                        Err(())
                    }
                }
                _ => {
                    let start = self.pos;
                    while self.pos < self.bytes.len()
                        && (self.bytes[self.pos].is_ascii_digit() || self.bytes[self.pos] == b'.')
                    {
                        self.pos += 1;
                    }
                    if self.pos == start {
                        return Err(());
                    }
                    std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| ())?
                        .parse::<f64>()
                        .map_err(|_| ())
                }
            }
        }
    }
    let mut p = Parser {
        bytes: expr.as_bytes(),
        pos: 0,
    };
    let v = p.parse_expr()?;
    p.skip_ws();
    if p.pos == p.bytes.len() {
        Ok(v)
    } else {
        Err(())
    }
}

pub async fn handle_slash_command(
    _ctx: &CommandContext,
    message: &mut GenericMessage,
) -> Option<String> {
    eval_mc_count(&message.text)
}
