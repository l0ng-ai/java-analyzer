//! Javadoc 注释 → Markdown。
//!
//! 处理常见的行内标签（`{@code}`、`{@link}`、`{@literal}`、`{@value}`）、
//! 块标签（`@param`、`@return`、`@throws`、`@see`、`@since`、`@deprecated`）
//! 和一小部分 HTML（`<p>`、`<pre>`、`<code>`、`<b>`、`<i>`、`<li>` …）。
//! `///` 注释（JEP 467）的正文本来就是 Markdown：只处理标签和 `[Foo#bar]` 这样的引用链接。

use std::collections::HashSet;

/// 去掉 `/** ... */` 和每行开头的 ` * `，返回纯内容。
fn strip_comment_markers(raw: &str) -> String {
    let body = raw.trim();
    let body = body.strip_prefix("/**").unwrap_or(body);
    let body = body.strip_suffix("*/").unwrap_or(body);
    let mut out = String::new();
    for line in body.lines() {
        let line = line.trim_start();
        let line = match line.strip_prefix('*') {
            Some(rest) => rest.strip_prefix(' ').unwrap_or(rest),
            None => line,
        };
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.trim().to_owned()
}

/// 去掉每行开头的 `///` 和各行共同的缩进，返回纯内容。
fn strip_markdown_markers(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix("///").unwrap_or(line)
        })
        .collect();
    let indent_of = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_of(line))
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.get(indent..).unwrap_or(""))
        .collect();
    lines.join("\n").trim_matches('\n').to_owned()
}

/// Markdown 的每一行是否在代码块里（围栏，或空行之后缩进 4 格；列表项里从它的正文算起）。
pub(crate) fn markdown_code_lines(text: &str) -> Vec<bool> {
    let mut fence: Option<&str> = None;
    // 所在的各层列表项的正文从第几列开始
    let mut items: Vec<usize> = Vec::new();
    let mut indented = false;
    let mut after_blank = true;
    text.lines()
        .map(|line| {
            let trimmed = line.trim();
            if let Some(open) = fence {
                if trimmed.starts_with(open) && trimmed.trim_start_matches(&open[..1]).is_empty() {
                    fence = None;
                }
                return true;
            }
            // `- ```java`
            let item = list_marker(trimmed);
            let first = &trimmed[item.unwrap_or(0).min(trimmed.len())..];
            let marker = first
                .find(|c| !first.starts_with(c))
                .map_or(first, |end| &first[..end]);
            // 反引号围栏的同一行后面不能再有反引号：```` ```x``` ```` 是行内代码
            if marker.len() >= 3
                && (marker.starts_with('~')
                    || marker.starts_with('`') && !first[marker.len()..].contains('`'))
            {
                fence = Some(marker);
                return true;
            }
            if !trimmed.is_empty() {
                let indent: usize = line
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .map(|c| if c == '\t' { 4 } else { 1 })
                    .sum();
                if after_blank || indented || item.is_some() {
                    while items.last().is_some_and(|&content| indent < content) {
                        items.pop();
                    }
                }
                indented =
                    (after_blank || indented) && indent >= items.last().copied().unwrap_or(0) + 4;
                if let Some(marker) = item.filter(|_| !indented) {
                    items.push(indent + marker);
                }
            }
            after_blank = trimmed.is_empty();
            indented
        })
        .collect()
}

/// 列表项的正文从第几个字节开始：标记（`-`、`1.`）和后面的空格，超过 4 个空格时只算一个。
fn list_marker(line: &str) -> Option<usize> {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = match rest.len() == line.len() {
        true => rest.strip_prefix(['-', '*', '+']),
        false => rest.strip_prefix(['.', ')']),
    }?;
    let spaces = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let marker = line.len() - rest.len();
    (spaces > 0).then(|| marker + if spaces > 4 { 1 } else { spaces })
}

/// `Foo#bar(int)` → `Foo.bar(int)`；`#bar` → `bar`；带标签时取标签。
fn render_link_target(content: &str) -> String {
    let content = content.trim();
    // `{@link Target label}`：括号里的空格不算分隔
    let mut depth = 0i32;
    let mut split = None;
    for (i, c) in content.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c.is_whitespace() && depth == 0 => {
                split = Some(i);
                break;
            }
            _ => {}
        }
    }
    let (target, label) = match split {
        Some(i) => (&content[..i], content[i..].trim()),
        None => (content, ""),
    };
    if !label.is_empty() {
        return label.to_owned();
    }
    target.trim_start_matches('#').replace('#', ".")
}

/// 行内标签配对的右花括号在哪里，`after` 从 `{@` 后面开始（`{@code}` 里可以嵌套花括号）。
pub(crate) fn inline_tag_end(after: &str) -> Option<usize> {
    let mut depth = 1i32;
    for (i, c) in after.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Emit a CommonMark code span with a delimiter longer than every run of
/// backticks in the source. Spaces separate a delimiter from a literal tick
/// at either edge; the Markdown renderer removes this padding.
fn push_code_span(out: &mut String, content: &str) {
    if !content.contains('`') {
        out.push('`');
        out.push_str(content);
        out.push('`');
        return;
    }
    let longest = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let delimiter = "`".repeat(longest + 1);
    let padded = content.starts_with('`') || content.ends_with('`');
    out.push_str(&delimiter);
    if padded {
        out.push(' ');
    }
    out.push_str(content);
    if padded {
        out.push(' ');
    }
    out.push_str(&delimiter);
}

/// 把 `{@tag ...}` 形式的行内标签换成 Markdown。
fn render_inline_tags(text: &str, inherit_doc: &str, legacy_html: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{@") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = inline_tag_end(after) else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after[..end];
        let (tag, content) = match inner.find(char::is_whitespace) {
            Some(i) => (&inner[..i], inner[i..].trim()),
            None => (inner, ""),
        };
        match tag {
            "code" | "literal" => {
                if legacy_html && content.contains(['&', '<', '>']) {
                    // The legacy comment goes through render_html afterwards.
                    // Protect the literal content from tag stripping and entity
                    // decoding; render_html decodes these escapes exactly once.
                    let escaped = content
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    push_code_span(&mut out, &escaped);
                } else {
                    push_code_span(&mut out, content);
                }
            }
            "link" | "linkplain" | "value" => {
                out.push('`');
                out.push_str(&render_link_target(content));
                out.push('`');
            }
            "inheritDoc" => out.push_str(inherit_doc),
            _ => out.push_str(content),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// 渲染 `///` 注释的正文：代码原样保留，其余部分的行内标签和引用链接换成 Markdown。
fn render_markdown(text: &str, inherit_doc: &str) -> String {
    map_markdown(
        text,
        &MarkdownMap {
            code: &|code| code.to_owned(),
            tag: &|tag| Some(render_inline_tags(tag, inherit_doc, false)),
            link: &|label, reference| {
                is_java_reference(reference).then(|| match label {
                    Some(label) => label.to_owned(),
                    None => format!("`{}`", render_link_target(&reference.replace('\\', ""))),
                })
            },
        },
    )
}

/// 把 `///` 注释写成 `/** */` 里的样子：代码去掉，`[Foo#bar]` 换成 `{@link Foo#bar}`。
pub(crate) fn markdown_to_block_tags(raw: &str) -> String {
    map_markdown(
        &strip_markdown_markers(raw),
        &MarkdownMap {
            // 代码块的一行留下换行，行内代码留一个字符：它后面的 `@see` 不在行首
            code: &|code| if code.ends_with('\n') { "\n" } else { "`" }.to_owned(),
            tag: &|tag| match tag[2..tag.len() - 1].split(char::is_whitespace).next() {
                Some("code" | "literal" | "snippet") => Some("`".to_owned()),
                // 里面的照样看：`{@return the [Foo]}`
                _ => None,
            },
            link: &|_, reference| {
                let reference = reference.replace('\\', "").replace(['\n', '\r'], " ");
                let reference = reference.trim();
                (!reference.is_empty() && !reference.contains('{'))
                    .then(|| format!("{{@link {reference}}}"))
            },
        },
    )
}

/// 代码（代码块的一行、行内代码）、行内标签和引用链接各换成什么；返回 `None` 的照原样，接着看里面。
struct MarkdownMap<'a> {
    code: &'a dyn Fn(&str) -> String,
    tag: &'a dyn Fn(&str) -> Option<String>,
    link: &'a dyn Fn(Option<&str>, &str) -> Option<String>,
}

fn map_markdown(text: &str, map: &MarkdownMap<'_>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prose = String::new();
    let definitions = link_definitions(text);
    for (line, is_code) in text.split_inclusive('\n').zip(markdown_code_lines(text)) {
        if is_code {
            out.push_str(&map_markdown_prose(&prose, &definitions, map));
            prose.clear();
            out.push_str(&(map.code)(line));
        } else {
            prose.push_str(line);
        }
    }
    out.push_str(&map_markdown_prose(&prose, &definitions, map));
    out
}

/// 代码块以外的一段。
fn map_markdown_prose(prose: &str, definitions: &HashSet<&str>, map: &MarkdownMap<'_>) -> String {
    let mut out = String::with_capacity(prose.len());
    let mut rest = prose;
    while let Some(start) = rest.find(['\\', '`', '{', '[']) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let (rendered, len) = match rest.as_bytes()[0] {
            b'\\' => (None, 1 + rest[1..].chars().next().map_or(0, char::len_utf8)),
            b'`' => match code_span_len(rest) {
                Some(len) => (Some((map.code)(&rest[..len])), len),
                None => (None, rest.len() - rest.trim_start_matches('`').len()),
            },
            b'{' => match rest.strip_prefix("{@").and_then(inline_tag_end) {
                Some(end) => {
                    let len = end + "{@}".len();
                    let mapped = (map.tag)(&rest[..len]);
                    let len = if mapped.is_some() { len } else { 1 };
                    (mapped, len)
                }
                None => (None, 1),
            },
            _ => reference_link(rest, definitions)
                .and_then(|(label, reference, len)| {
                    Some((Some((map.link)(label, reference)?), len))
                })
                .unwrap_or((None, 1)),
        };
        out.push_str(rendered.as_deref().unwrap_or(&rest[..len]));
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// 开头的 `` `code` `` 有多长；这一段里没有配对的反引号时不是代码。
fn code_span_len(text: &str) -> Option<usize> {
    let ticks = |s: &str| s.len() - s.trim_start_matches('`').len();
    let open = ticks(text);
    let mut pos = open;
    while let Some(start) = text[pos..].find('`') {
        let mut lines = text[pos..pos + start].split('\n').skip(1).peekable();
        while let Some(line) = lines.next() {
            if lines.peek().is_some() && line.trim().is_empty() {
                return None;
            }
        }
        pos += start;
        let close = ticks(&text[pos..]);
        pos += close;
        if close == open {
            return Some(pos);
        }
    }
    None
}

/// 开头的 `[Foo#bar]` 或 `[文字][Foo#bar]`：文字、引用和总长度。是不是 Java 的引用由调用方判断，普通的
/// Markdown 链接不算。
fn reference_link<'a>(
    text: &'a str,
    definitions: &HashSet<&str>,
) -> Option<(Option<&'a str>, &'a str, usize)> {
    let end = closing_bracket(text)?;
    let first = &text[1..end];
    let after = &text[end + 1..];
    if let Some((destination, _)) = after.strip_prefix('(').and_then(|s| s.split_once(')')) {
        if destination.trim().is_empty() || is_destination(destination) {
            return None;
        }
    }
    let second_end = after
        .starts_with('[')
        .then(|| closing_bracket(after))
        .flatten();
    let (label, reference, len) = match second_end {
        Some(second_end) if second_end > 1 => {
            (Some(first), &after[1..second_end], end + second_end + 2)
        }
        _ => (None, first, end + 1),
    };
    (!definitions.contains(reference)).then_some((label, reference, len))
}

/// `[label]: url` 定义的名字。段落中间的和 `[Foo]: 说明文字` 不是定义。
fn link_definitions(text: &str) -> HashSet<&str> {
    let mut found = HashSet::new();
    let mut in_paragraph = false;
    let mut lines = text.lines().zip(markdown_code_lines(text)).peekable();
    while let Some((line, is_code)) = lines.next() {
        let line = line.trim();
        let label = (!is_code && !in_paragraph && line.starts_with('['))
            .then(|| closing_bracket(line))
            .flatten()
            .filter(|end| {
                line[end + 1..].strip_prefix(':').is_some_and(|rest| {
                    // 地址可以写在下一行
                    let next = lines.peek().map_or("", |(next, _)| next);
                    is_destination(if rest.trim().is_empty() { next } else { rest })
                })
            });
        found.extend(label.map(|end| &line[1..end]));
        in_paragraph = !is_code && !line.is_empty() && !line.starts_with('#') && label.is_none();
    }
    found
}

/// `url`、`<url>` 或 `url "title"`。
fn is_destination(text: &str) -> bool {
    if text.trim_start().starts_with('<') {
        return true;
    }
    let mut words = text.split_whitespace();
    words.next().is_some()
        && words
            .next()
            .is_none_or(|title| title.starts_with(['"', '\'', '(']))
}

/// 与开头的 `[` 配对的 `]`，跳过转义的方括号（`[#f(int\[\])]`）。
fn closing_bracket(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            ']' => return Some(i),
            '[' => return None,
            _ => {}
        }
    }
    None
}

/// `java.base/java.util.List`、`Foo#bar(int)`、`#bar` 这样的引用。
fn is_java_reference(text: &str) -> bool {
    let path = match text.split_once('(') {
        Some((path, params)) if params.ends_with(')') => path,
        Some(_) => return false,
        None => text,
    };
    let is_start = |c: char| c.is_alphabetic() || c == '_' || c == '$';
    path.strip_prefix('#').unwrap_or(path).starts_with(is_start)
        && path.matches('#').count() <= 1
        && path
            .chars()
            .all(|c| is_start(c) || c.is_numeric() || matches!(c, '.' | '#' | '/'))
}

fn decode_html_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

// Find the end of an HTML tag without treating a quoted '>' as the end.
fn quoted_tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (offset, ch) in text.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == '>' {
            return Some(offset);
        }
    }
    None
}

fn anchor_open(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.get(1).is_some_and(|c| c.eq_ignore_ascii_case(&b'a'))
        && bytes
            .get(2)
            .is_some_and(|c| c.is_ascii_whitespace() || matches!(c, b'>' | b'/'))
}

// Parse attribute names (not substrings such as data-href), with the usual
// quoted and unquoted HTML values.
fn anchor_href(tag: &str) -> Option<&str> {
    let mut rest = tag.get(1..)?.trim_start();
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '=' | '/'))
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else {
            if name.eq_ignore_ascii_case("href") {
                return None;
            }
            continue;
        };
        rest = after_eq.trim_start();
        let value;
        if let Some(q) = rest.chars().next().filter(|c| matches!(c, '\'' | '"')) {
            let after = &rest[1..];
            let end = after.find(q)?;
            value = &after[..end];
            rest = after[end + 1..].trim_start();
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            value = &rest[..end];
            rest = rest[end..].trim_start();
        }
        if name.eq_ignore_ascii_case("href") {
            return Some(value);
        }
    }
    None
}

// A hover is rendered from untrusted project/library documentation. Keep
// only explicit web URLs and reject characters that could break a Markdown
// destination. Do not turn relative, command, file or script URLs into links.
fn web_destination(raw: &str) -> Option<String> {
    let decoded = decode_html_entities(raw);
    let href = decoded.trim();
    let (scheme, rest) = href.split_once("://")?;
    if href.contains(INHERIT_DOC)
        || !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.split(['/', '?', '#']).next()?.is_empty()
        || href.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '\\' | '\'' | '"')
        })
    {
        return None;
    }
    Some(href.to_owned())
}

// Only convert an inline anchor with a matching end tag. Keep the existing
// fallback for malformed/nested anchors and block content (which cannot be
// wrapped in a Markdown link without disturbing paragraph/list structure).
fn anchor_contents(mut rest: &str) -> Option<(&str, usize)> {
    let all = rest;
    while let Some(start) = rest.find('<') {
        let tail = &rest[start..];
        let name_end = tail[1..]
            .find(|c: char| c.is_whitespace() || c == '>')
            .map_or(tail.len(), |end| end + 1);
        let name = tail[1..name_end].trim_end_matches('/');
        if name.is_empty()
            || !name
                .trim_start_matches('/')
                .chars()
                .all(|c| c.is_ascii_alphanumeric())
        {
            rest = &tail[1..];
            continue;
        }
        let end = quoted_tag_end(tail)?;
        if name.eq_ignore_ascii_case("/a") && tail[2..end].trim().eq_ignore_ascii_case("a") {
            let label_end = all.len() - tail.len();
            return Some((&all[..label_end], label_end + end + 1));
        }
        let inline = [
            "b", "strong", "i", "em", "code", "tt", "span", "sub", "sup", "kbd", "var", "samp",
            "s", "u",
        ];
        if !inline
            .iter()
            .any(|allowed| name.trim_start_matches('/').eq_ignore_ascii_case(allowed))
        {
            return None;
        }
        rest = &tail[end + 1..];
    }
    None
}

// Backtick runs introduced by inline Javadoc code tags (or already in the
// text) delimit Markdown code spans, where we must not introduce links.
fn escaped_at(bytes: &[u8], offset: usize) -> bool {
    !bytes[..offset]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        .is_multiple_of(2)
}

fn advance_code_span(text: &str, active: &mut Option<usize>) {
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while let Some(next) = text[cursor..].find('`') {
        let start = cursor + next;
        let len = bytes[start..].iter().take_while(|&&b| b == b'`').count();
        if *active == Some(len) {
            *active = None;
        } else if active.is_none() && !escaped_at(bytes, start) {
            *active = Some(len);
        }
        cursor = start + len;
    }
}

fn escape_link_label(label: &str) -> Option<String> {
    let mut out = String::with_capacity(label.len());
    let mut active = None;
    let mut cursor = 0;
    while cursor < label.len() {
        let rest = &label[cursor..];
        let ch = rest.chars().next().unwrap();
        if ch == '`' {
            let len = rest.bytes().take_while(|&b| b == b'`').count();
            if active == Some(len) {
                active = None;
            } else if active.is_none() && !escaped_at(label.as_bytes(), cursor) {
                active = Some(len);
            }
            out.push_str(&rest[..len]);
            cursor += len;
        } else {
            if active.is_none() && ch == '&' {
                out.push_str("&amp;");
            } else {
                if active.is_none() && matches!(ch, '\\' | '[' | ']' | '<' | '>') {
                    out.push('\\');
                }
                out.push(ch);
            }
            cursor += ch.len_utf8();
        }
    }
    active.is_none().then_some(out)
}

fn render_anchor(tag: &str, after_tag: &str) -> Option<(String, usize)> {
    let href = web_destination(anchor_href(tag)?)?;
    let (raw_label, consumed) = anchor_contents(after_tag)?;
    if raw_label.contains(INHERIT_DOC) {
        return None;
    }
    // Use the same renderer for existing inline formatting. Nested anchors
    // have already been ruled out by anchor_contents.
    let label = render_html_impl(raw_label, false);
    if label.trim().is_empty() || label.contains("\n\n") {
        return None;
    }
    let label = escape_link_label(&label.replace('\n', " "))?;
    let href = href.replace('&', "&amp;");
    let link = format!("[{label}](<{href}>)");
    // render_html decodes entities on the whole result at the end; the label
    // and href have already been decoded once. Keep their ampersands intact.
    Some((link.replace('&', "&amp;"), consumed))
}

/// 把常见的 HTML 标签换成 Markdown，其余标签直接去掉。
fn render_html(text: &str) -> String {
    render_html_impl(text, true)
}

fn render_html_impl(text: &str, allow_anchors: bool) -> String {
    let allow_anchors = allow_anchors && (text.contains("<a") || text.contains("<A"));
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut in_pre = false;
    let mut html_code = 0usize;
    let mut code_span = None;
    while let Some(start) = rest.find('<') {
        let tail = &rest[start..];
        let len = if allow_anchors && anchor_open(tail) {
            quoted_tag_end(tail).or_else(|| tail.find('>'))
        } else {
            tail.find('>')
        };
        let Some(len) = len else { break };
        if allow_anchors && !in_pre && html_code == 0 {
            advance_code_span(&rest[..start], &mut code_span);
        }
        let tag = &rest[start + 1..start + len];
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let closing = tag.starts_with('/');
        // 不像标签的 `<`（例如 `a < b`、泛型）原样保留
        let looks_like_tag = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric());
        if !looks_like_tag {
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
            continue;
        }
        out.push_str(&rest[..start]);
        let after_tag = &rest[start + len + 1..];
        match (name.as_str(), closing) {
            ("p", false) | ("br", _) => out.push_str("\n\n"),
            ("pre", false) => {
                in_pre = true;
                out.push_str("\n```java");
                if !after_tag.starts_with('\n') {
                    out.push('\n');
                }
            }
            ("pre", true) => {
                in_pre = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n");
            }
            ("code" | "tt", _) if !in_pre => {
                if closing {
                    html_code = html_code.saturating_sub(1);
                } else {
                    html_code += 1;
                }
                out.push('`');
            }
            ("a", false) if allow_anchors && !in_pre && html_code == 0 && code_span.is_none() => {
                if let Some((link, consumed)) = render_anchor(tag, after_tag) {
                    // A literal '!' immediately before a link must not become
                    // Markdown image syntax and trigger an image fetch.
                    if out.ends_with('!') && !escaped_at(out.as_bytes(), out.len() - 1) {
                        out.insert(out.len() - 1, '\\');
                    } else if escaped_at(out.as_bytes(), out.len()) {
                        out.push('\\');
                    }
                    out.push_str(&link);
                    rest = &after_tag[consumed..];
                    continue;
                }
            }
            ("b" | "strong", _) => out.push_str("**"),
            ("i" | "em", _) => out.push('*'),
            ("li", false) => out.push_str("\n- "),
            ("ul" | "ol", _) => out.push('\n'),
            ("h1" | "h2" | "h3" | "h4", false) => out.push_str("\n\n#### "),
            ("h1" | "h2" | "h3" | "h4", true) => out.push_str("\n\n"),
            _ => {}
        }
        rest = after_tag;
    }
    out.push_str(rest);
    decode_html_entities(&out)
}

// Recognize an HTML tag with a quoted attribute value, without treating an
// arbitrary '<' in prose as a tag. The returned end includes '>'.
fn preformatted_html_tag(text: &str) -> Option<(&str, usize)> {
    let after = text.strip_prefix('<')?;
    let name_start = usize::from(after.starts_with('/'));
    let name = after[name_start..]
        .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .next()?;
    if !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':'))
    {
        return None;
    }
    let name = &after[..name_start + name.len()];
    let mut quote = None;
    for (i, c) in after.char_indices().skip(name.len()) {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some((name, i + 2)),
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

// Render only pre blocks composed of text, inline literals and optional
// code/tt markup. Other HTML falls back to the existing renderer.
fn preformatted_body(mut text: &str) -> Option<(String, usize)> {
    let original_len = text.len();
    let mut code = String::new();
    while let Some(start) = text.find(['<', '{']) {
        code.push_str(&decode_html_entities(&text[..start]));
        text = &text[start..];
        if let Some(after) = text.strip_prefix("{@") {
            let end = inline_tag_end(after)?;
            let inner = &after[..end];
            let delimiter = inner.find(char::is_whitespace).unwrap_or(inner.len());
            if !matches!(&inner[..delimiter], "code" | "literal") {
                return None;
            }
            // Javadoc consumes one separating space, not the code's indentation.
            let content = &inner[delimiter..];
            code.push_str(content.strip_prefix([' ', '\t']).unwrap_or(content));
            text = &after[end + 1..];
        } else if text.starts_with('{') {
            code.push('{');
            text = &text[1..];
        } else if let Some((name, end)) = preformatted_html_tag(text) {
            if name.eq_ignore_ascii_case("/pre") {
                return Some((code, original_len - text.len() + end));
            }
            if !["code", "/code", "tt", "/tt"]
                .iter()
                .any(|tag| name.eq_ignore_ascii_case(tag))
            {
                return None;
            }
            text = &text[end..];
        } else {
            return None;
        }
    }
    None
}

fn render_preformatted_blocks(text: &str, render_prose: impl Fn(&str) -> String) -> String {
    // Most Javadocs contain no HTML pre block at all.
    if !text
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"<pre"))
    {
        return render_prose(text);
    }
    let mut out = String::new();
    let mut rest = text;
    let mut scan = 0;
    let append = |out: &mut String, chunk: &str| {
        if !chunk.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(chunk);
        }
    };
    while let Some(offset) = rest[scan..].find(['<', '{']) {
        let start = scan + offset;
        let tail = &rest[start..];
        if let Some(after) = tail.strip_prefix("{@") {
            // Literal '<pre>' text inside an inline tag is not an HTML block.
            let Some(end) = inline_tag_end(after) else {
                break;
            };
            scan = start + end + 3;
        } else if let Some(comment) = tail.strip_prefix("<!--") {
            let Some(end) = comment.find("-->") else {
                break;
            };
            scan = start + 4 + end + 3;
        } else if let Some((name, end)) = preformatted_html_tag(tail) {
            if name.eq_ignore_ascii_case("pre") {
                if let Some((code, consumed)) = preformatted_body(&tail[end..]) {
                    append(&mut out, &render_prose(&rest[..start]));
                    let fence_len = code
                        .as_bytes()
                        .split(|&b| b != b'`')
                        .map(<[u8]>::len)
                        .max()
                        .unwrap_or(0)
                        .saturating_add(1)
                        .max(3);
                    let fence = "`".repeat(fence_len);
                    let code = code.strip_prefix('\n').unwrap_or(&code);
                    let mut block = format!("{fence}java\n{code}");
                    if !block.ends_with('\n') {
                        block.push('\n');
                    }
                    block.push_str(&fence);
                    append(&mut out, &block);
                    rest = &tail[end + consumed..];
                    scan = 0;
                    continue;
                }
            }
            scan = start + end;
        } else {
            scan = start + 1;
        }
    }
    if out.is_empty() {
        return render_prose(text);
    }
    append(&mut out, &render_prose(rest));
    out
}

/// 把一段 Javadoc 注释（含 `/** */` 或 `///`）转成 Markdown。
pub fn javadoc_to_markdown(raw: &str) -> String {
    let (_, description, sections) = javadoc_parts(raw, "");
    join_parts(&description, &sections)
}

/// [`javadoc_inheriting`] 渲染正文时代替 `{@inheritDoc}` 的字符。
const INHERIT_DOC: char = '\u{E000}';

/// 分开渲染的正文和块标签部分。正文缺失或含 `{@inheritDoc}` 时调用一次 `inherited`（被覆写方法
/// 的正文），补上缺失的正文、就地展开 `{@inheritDoc}`；块标签里的 `{@inheritDoc}` 照旧去掉。
pub fn javadoc_inheriting(raw: &str, inherited: impl FnOnce() -> String) -> (String, String) {
    // 注释里本来就有这个字符时分不清，照不继承处理
    if raw.contains(INHERIT_DOC) {
        let (_, description, sections) = javadoc_parts(raw, "");
        return (description, sections);
    }
    let (missing, description, sections) = javadoc_parts(raw, &INHERIT_DOC.to_string());
    if !missing && !description.contains(INHERIT_DOC) {
        return (description, sections);
    }
    let inherited = inherited();
    let description = if missing {
        inherited
    } else {
        description.replace(INHERIT_DOC, &inherited)
    };
    (description.trim().to_owned(), sections)
}

/// 正文和块标签部分拼成一份 Markdown。
pub fn join_parts(description: &str, sections: &str) -> String {
    format!("{description}{sections}").trim().to_owned()
}

/// A leading @ inside a balanced inline tag is literal content, not a block tag.
/// Match the same brace nesting as render_inline_tags; unclosed tags do not consume
/// the rest of the document while the user is typing.
fn inline_tag_continuation_lines(text: &str) -> Vec<bool> {
    let mut lines = Vec::new();
    let mut rest = text;
    let mut line = 0;
    let newlines = |s: &str| s.bytes().filter(|&b| b == b'\n').count();
    while let Some(start) = rest.find("{@") {
        line += newlines(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = inline_tag_end(after) else {
            break;
        };
        let count = newlines(&after[..end]);
        if count != 0 {
            if lines.is_empty() {
                lines.resize(text.lines().count(), false);
            }
            lines[line + 1..=line + count].fill(true);
        }
        line += count;
        rest = &after[end + 1..];
    }
    lines
}

/// 正文是否缺失（按原文判断，渲染成空串的图片之类不算缺失）、渲染后的正文、块标签部分。
fn javadoc_parts(raw: &str, inherit_doc: &str) -> (bool, String, String) {
    let is_markdown = raw.trim_start().starts_with("///");
    let (content, code_lines) = if is_markdown {
        let content = strip_markdown_markers(raw);
        let code_lines = markdown_code_lines(&content);
        (content, code_lines)
    } else {
        let content = strip_comment_markers(raw);
        let code_lines = inline_tag_continuation_lines(&content);
        (content, code_lines)
    };

    // 正文与块标签分开：块标签从行首的 `@` 开始
    let mut description = String::new();
    let mut tags: Vec<(String, String)> = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        let is_code = code_lines.get(i).is_some_and(|code| *code);
        let is_block_tag = !is_code
            && trimmed.starts_with('@')
            && trimmed[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic());
        if is_block_tag {
            let (tag, rest) = match trimmed.find(char::is_whitespace) {
                Some(i) => (&trimmed[1..i], trimmed[i..].trim()),
                None => (&trimmed[1..], ""),
            };
            tags.push((tag.to_owned(), rest.to_owned()));
        } else if let Some((_, body)) = tags.last_mut() {
            body.push(' ');
            body.push_str(trimmed);
        } else {
            description.push_str(line);
            description.push('\n');
        }
    }

    let render = |text: &str, inherit_doc: &str| {
        let rendered = if is_markdown {
            render_markdown(text, inherit_doc)
        } else {
            render_html(&render_inline_tags(text, inherit_doc, true))
        };
        rendered.trim().to_owned()
    };
    let render = |text: &str, inherit_doc: &str| {
        if is_markdown {
            render(text, inherit_doc)
        } else {
            render_preformatted_blocks(text, |chunk| render(chunk, inherit_doc))
        }
    };
    let missing = description.trim().is_empty();
    let description = render(&description, inherit_doc);
    let mut out = String::new();

    let section = |title: &str, tag_names: &[&str], named: bool, out: &mut String| {
        let items: Vec<&(String, String)> = tags
            .iter()
            .filter(|(tag, _)| tag_names.contains(&tag.as_str()))
            .collect();
        if items.is_empty() {
            return;
        }
        out.push_str("\n\n**");
        out.push_str(title);
        out.push_str("**\n");
        for (_, body) in items {
            if named {
                // 先取参数名 / 异常类型，避免 `<T>` 被当作 HTML 标签去掉。
                let body = body.trim();
                let (name, desc) = match body.find(char::is_whitespace) {
                    Some(i) => (&body[..i], &body[i..]),
                    None => (body, ""),
                };
                let desc = render(desc, "");
                if desc.is_empty() {
                    out.push_str(&format!("\n- `{name}`"));
                } else {
                    out.push_str(&format!("\n- `{name}` — {desc}"));
                }
            } else {
                out.push_str(&format!("\n- {}", render(body, "")));
            }
        }
    };
    section(
        base_db::trs!("参数", "Parameters"),
        &["param"],
        true,
        &mut out,
    );
    section(
        base_db::trs!("返回", "Returns"),
        &["return", "returns"],
        false,
        &mut out,
    );
    section(
        base_db::trs!("抛出", "Throws"),
        &["throws", "exception"],
        true,
        &mut out,
    );
    section(base_db::trs!("参见", "See also"), &["see"], false, &mut out);
    section(base_db::trs!("始于", "Since"), &["since"], false, &mut out);
    section(
        base_db::trs!("已弃用", "Deprecated"),
        &["deprecated"],
        false,
        &mut out,
    );
    (missing, description, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_common_javadoc() {
        let doc = r#"/**
     * Returns the {@code n}-th element, see {@link List#get(int)}.
     * <p>
     * Example:
     * <pre>
     * list.get(0);
     * </pre>
     *
     * @param index the index, must be &gt;= 0
     * @return the element
     * @throws IndexOutOfBoundsException if out of range
     */"#;
        let md = javadoc_to_markdown(doc);
        assert!(
            md.starts_with("Returns the `n`-th element, see `List.get(int)`."),
            "{md}"
        );
        assert!(md.contains("```java\nlist.get(0);\n```"), "{md}");
        assert!(md.contains("- `index` — the index, must be >= 0"), "{md}");
        assert!(md.contains("**返回**"), "{md}");
        assert!(
            md.contains("- `IndexOutOfBoundsException` — if out of range"),
            "{md}"
        );
    }

    #[test]
    fn inline_code_keeps_generic_types_and_literal_html() {
        assert_eq!(
            javadoc_to_markdown("/** Use {@code List<String>} or {@code Map<K,V>}. */"),
            "Use `List<String>` or `Map<K,V>`."
        );
        assert_eq!(
            javadoc_to_markdown("/** Literal {@literal <b>text</b>} and {@code &lt;}. */"),
            "Literal `<b>text</b>` and `&lt;`."
        );
        assert_eq!(
            javadoc_to_markdown("/** <b>Bold</b>, <code>&lt;b&gt;</code> and {@code <b>}. */"),
            "**Bold**, `<b>` and `<b>`."
        );
    }

    #[test]
    fn inline_code_uses_a_delimiter_longer_than_embedded_backticks() {
        assert_eq!(
            javadoc_to_markdown("/** {@code a`b} and {@code `edge`}. */"),
            "``a`b`` and `` `edge` ``."
        );
        assert_eq!(javadoc_to_markdown("/// {@code a`b}"), "``a`b``");
    }

    #[test]
    fn html_anchor_preserves_http_destination_and_label() {
        let md = javadoc_to_markdown(
            r#"/** Read <a href="https://example.org/guide">the guide</a>.
              * And <A title="a > b" HREF='https://example.org/path(a)?x=1&amp;y=2'>a [label] &amp; code</A>.
              * <a href=https://example.org/other><code>foo[0]</code> and <b>bold</b></a>.
              * @see <a href="http://example.org/reference">reference</a>
              */"#,
        );
        assert!(
            md.contains("[the guide](<https://example.org/guide>)"),
            "{md}"
        );
        assert!(
            md.contains("[a \\[label\\] &amp; code](<https://example.org/path(a)?x=1&amp;y=2>)"),
            "{md}"
        );
        assert!(
            md.contains("[`foo[0]` and **bold**](<https://example.org/other>)"),
            "{md}"
        );
        assert!(
            md.contains("- [reference](<http://example.org/reference>)"),
            "{md}"
        );
    }

    #[test]
    fn html_anchor_preserves_list_and_inline_whitespace() {
        let before = render_html("<ul><li>One: the guide</li><li>Two: more</li></ul><p>Next</p>");
        let after = render_html(
            r#"<ul><li>One: <a href="https://example.org/guide">the guide</a></li><li>Two: more</li></ul><p>Next</p>"#,
        );
        assert_eq!(
            after,
            before.replace("the guide", "[the guide](<https://example.org/guide>)")
        );
        assert_eq!(
            render_html(r#"a<a href="https://example.org/guide"> text </a>b"#),
            "a[ text ](<https://example.org/guide>)b"
        );
        assert_eq!(
            render_html(r#"!<a href="https://example.org/guide">guide</a>"#),
            r"\![guide](<https://example.org/guide>)"
        );
        assert_eq!(
            render_html("<a href='https://example.org/guide'>the\n guide</a>"),
            "[the  guide](<https://example.org/guide>)"
        );
    }

    #[test]
    fn html_anchor_does_not_activate_unsafe_or_code_links() {
        for doc in [
            r#"/** <a href="javascript:alert(1)">unsafe</a> */"#,
            r#"/** <a href="command:workbench.action.openSettings">unsafe</a> */"#,
            r#"/** <a href="file:///tmp/file">local</a> */"#,
            r#"/** <a href="relative.html">relative</a> */"#,
            r#"/** <a data-href="https://example.org">not href</a> */"#,
            r#"/** <a href="https://example.org/&gt;)(command:test)">unsafe</a> */"#,
            r#"/** <a href="https://example.org/">unclosed */"#,
            r#"/** <a href="https://example.org/"><p>block</p></a> */"#,
            r#"/** {@code <a href="https://example.org/">example</a>} */"#,
            r#"/** <pre><a href="https://example.org/">example</a></pre> */"#,
            r#"/** <code><a href="https://example.org/">example</a></code> */"#,
        ] {
            let md = javadoc_to_markdown(doc);
            assert!(!md.contains("](<"), "{doc}: {md}");
        }
    }

    #[test]
    fn html_anchor_preserves_entities_and_does_not_wrap_inherited_documentation() {
        let md = render_html(
            r#"<a href="https://example.org/?x=&amp;copy;"><code>a&amp;b</code> &amp;copy;</a>"#,
        );
        assert_eq!(
            md,
            "[`a&b` &amp;copy;](<https://example.org/?x=&amp;copy;>)"
        );
        let (description, _) = javadoc_inheriting(
            r#"/** <a href="https://example.org/">{@inheritDoc}</a> */"#,
            || "inherited paragraph".to_owned(),
        );
        assert_eq!(description, "inherited paragraph");
        let (description, _) = javadoc_inheriting(
            r#"/** <a href="https://example.org/{@inheritDoc}">label</a> */"#,
            || "inherited paragraph".to_owned(),
        );
        assert_eq!(description, "label");
    }

    #[test]
    fn keeps_non_tag_angle_brackets() {
        let md = javadoc_to_markdown("/** a < b and List<String> */");
        assert!(md.contains("a < b"), "{md}");
    }

    #[test]
    fn multiline_inline_tags_do_not_start_block_tags() {
        let md = javadoc_to_markdown(
            r#"/** Example:
             * <pre>{@code
             * @Override
             * public String toString() { return "hi"; }
             * @param notABlockTag
             * }</pre>
             * More explanation.
             * @param real the real parameter
             * @return a result
             */"#,
        );
        assert!(md.contains("@Override"), "{md}");
        assert!(
            md.contains("public String toString() { return \"hi\"; }"),
            "{md}"
        );
        assert!(md.contains("@param notABlockTag"), "{md}");
        assert!(md.contains("More explanation."), "{md}");
        assert!(md.contains("- `real` — the real parameter"), "{md}");
        assert!(md.contains("a result"), "{md}");
        assert!(!md.contains("- `notABlockTag`"), "{md}");
    }

    #[test]
    fn nested_and_unclosed_inline_tags_preserve_block_tag_boundaries() {
        let md = javadoc_to_markdown(
            "/** Before {@literal {\n * @Deprecated\n * }} after.\n * @since 1\n */",
        );
        assert!(md.contains("@Deprecated"), "{md}");
        assert!(md.contains("after."), "{md}");
        assert!(md.contains("1"), "{md}");

        // An incomplete tag while typing should not swallow real block tags.
        let md = javadoc_to_markdown("/** Before {@code {\n * @param actual description\n */");
        assert!(md.contains("- `actual` — description"), "{md}");
    }

    #[test]
    fn markdown_comment_keeps_markdown() {
        let md = javadoc_to_markdown(
            "/// Sums the *values*, see [List#size()] or [the list][java.util.List].\n\
             ///\n\
             /// - keeps `a[0]`, a < b and {@code x}\n\
             ///\n\
             ///       @Override [String]\n\
             ///\n\
             /// ```java\n\
             /// @Test {@code y}\n\
             /// ```\n\
             /// @param a the [String]\n\
             ///   to sum\n\
             /// @return the sum",
        );
        let (description, sections) = md.split_once("\n\n**").unwrap();
        assert_eq!(
            description,
            "Sums the *values*, see `List.size()` or the list.\n\
             \n\
             - keeps `a[0]`, a < b and `x`\n\
             \n      @Override [String]\n\
             \n\
             ```java\n\
             @Test {@code y}\n\
             ```"
        );
        assert!(
            sections.contains("- `a` — the `String` to sum"),
            "{sections}"
        );
        assert!(sections.ends_with("- the sum"), "{sections}");
    }

    #[test]
    fn markdown_links_that_are_not_references() {
        for text in [
            "[Spec](https://example.com)",
            "[1] and \\[String]",
            "[the spec][jls]\n\n[jls]: https://example.com",
            "[List]\n\n# Links\n[List]:\n  https://example.com",
            "[List](<https://example.com/a b>)",
            "an unclosed [List or `tick",
        ] {
            let raw: Vec<String> = text.lines().map(|line| format!("/// {line}")).collect();
            assert_eq!(javadoc_to_markdown(&raw.join("\n")), text);
        }
        assert_eq!(javadoc_to_markdown("/// [#f(int\\[\\])]"), "`f(int[])`");
        // Followed by text, this is not the definition of a link.
        assert_eq!(
            javadoc_to_markdown("/// [List]: the values"),
            "`List`: the values"
        );
        assert_eq!(
            javadoc_to_markdown("/// [{@code a}, {@link List}] and [List](see below)"),
            "[`a`, `List`] and `List`(see below)"
        );
    }

    #[test]
    fn markdown_code_in_list_items() {
        let text = "\
- item

    a paragraph

     still one

        code
- ```x``` is not a fence
  1. nested

     a paragraph
  ~~~
  code
  ~~~";
        let code: Vec<&str> = text
            .lines()
            .zip(markdown_code_lines(text))
            .filter_map(|(line, code)| (code && !line.is_empty()).then_some(line.trim()))
            .collect();
        assert_eq!(code, ["code", "~~~", "code", "~~~"]);
    }

    #[test]
    fn preformatted_inline_literals_are_not_markdown_or_html() {
        let md = javadoc_to_markdown(
            r#"/** Before.
             * <pre>{@code
             * List<String> names = List.of("one");
             * if (names.size() < 2) {
             *     System.out.println("&lt; </pre> ```");
             * }
             * }</pre>
             * After {@code x}.
             */"#,
        );
        assert_eq!(
            md,
            "Before.\n\n````java\nList<String> names = List.of(\"one\");\nif (names.size() < 2) {\n    System.out.println(\"&lt; </pre> ```\");\n}\n````\n\nAfter `x`."
        );
        let md = javadoc_to_markdown(
            r#"/** <PRE class="example">{@literal
             *    leading
             *
             *    trailing
             * }</PRE>
             */"#,
        );
        assert_eq!(md, "```java\n   leading\n\n   trailing\n```");
        let md = javadoc_to_markdown("/** <pre>{@code    x  }</pre> */");
        assert_eq!(md, "```java\n   x  \n```");
    }

    #[test]
    fn preformatted_html_entities_and_fences_preserve_code() {
        let md = javadoc_to_markdown(
            r#"/** <pre><code>List&lt;String&gt; s = null;
             * String ticks = "```";
             * String literal = "&amp;lt;";</code></pre>
             * <pre>raw &lt; {@code "&lt;"} &amp;lt;</pre>
             */"#,
        );
        assert_eq!(
            md,
            "````java\nList<String> s = null;\nString ticks = \"```\";\nString literal = \"&lt;\";\n````\n\n```java\nraw < \"&lt;\" &lt;\n```"
        );
        // Unsupported and non-HTML pre text is left to the ordinary renderer.
        for prose in [
            "{@code <pre>{@code x}</pre>}",
            "<a title='<pre>{@code x}</pre>'>text</a>",
            "<!-- <pre>{@code x}</pre> -->",
            "<pre><b>unsupported markup</b></pre>",
            "<pre>{@code unclosed",
        ] {
            assert_eq!(render_preformatted_blocks(prose, str::to_owned), prose);
        }
        // Markdown documentation is not interpreted as classic Javadoc HTML.
        assert_eq!(
            javadoc_to_markdown("/// <pre>{`x`}</pre>"),
            "<pre>{`x`}</pre>"
        );
    }

    #[test]
    fn link_with_label() {
        assert_eq!(render_link_target("Foo#bar(int, int) the bar"), "the bar");
        assert_eq!(render_link_target("#baz"), "baz");
    }
}
