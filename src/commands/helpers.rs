pub fn command_args(text: &str) -> Vec<&str> {
    text.split_whitespace().skip(1).collect()
}
