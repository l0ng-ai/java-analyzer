/// 文本块：去掉开头的 `"""` 和换行、结尾的 `"""`，按最小缩进去掉每行的公共前导空白。转义还没有处理。
pub fn strip_text_block(text: &str) -> Option<String> {
    let body = text.strip_prefix("\"\"\"")?.strip_suffix("\"\"\"")?;
    let body = body.split_once('\n')?.1;
    let lines: Vec<&str> = body.split('\n').collect();
    let indent = lines
        .iter()
        .enumerate()
        .filter(|(i, line)| !line.trim_matches(is_white_space).is_empty() || *i == lines.len() - 1)
        .map(|(_, line)| line.chars().take_while(|c| is_white_space(*c)).count())
        .min()
        .unwrap_or(0);
    let stripped: Vec<&str> = lines
        .iter()
        .map(|line| {
            let start = line
                .char_indices()
                .nth(indent)
                .map_or(line.len(), |(i, _)| i);
            line[start..].trim_end_matches(is_white_space)
        })
        .collect();
    Some(stripped.join("\n"))
}

/// `Character.isWhitespace`：不包括不换行的空格。
fn is_white_space(c: char) -> bool {
    match c {
        '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}' => false,
        '\u{1c}'..='\u{1f}' => true,
        c => c.is_whitespace(),
    }
}

#[test]
fn strips_like_string_strip_indent() {
    let strip = |body: &str| strip_text_block(&format!("\"\"\"\n{body}\"\"\""));
    assert_eq!(strip("  a \n    b\n  ").as_deref(), Some("a\n  b\n"));
    assert_eq!(strip("  foo\u{a0}").as_deref(), Some("foo\u{a0}"));
    assert_eq!(strip("\u{3000}a\n b").as_deref(), Some("a\nb"));
}
