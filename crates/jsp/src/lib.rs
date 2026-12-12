//! JSP 页面的结构切分与路径解析，供 LSP 层把模板里的路径接到工程里的文件。
//!
//! 给定一个 `.jsp` 的文本，产出
//!
//! - [`Region`]：模板文本里每一段 Java / 指令 / EL / 注释区域的位置（[`scan`]），只切结构，
//!   不求值、不分析 Java；
//! - `<%@ include file>` 与 `<jsp:include page>` 的目标（[`include_targets`] / [`include_target_at`]），
//!   以及 `include` 路径的解析规则（[`resolve_include`]：`/` 开头按 webapp 根，其余相对当前页面）；
//! - 模板里引号中的 URL 字面量（[`url_literals`]）：按 EL 切成字面段，剥掉 `${...}` 前缀、
//!   `?query`、`#frag`，取第一个以 `/` 开头的段，同样按 webapp 根解析。
//!
//! ## 已知边界
//!
//! - EL（`${}`）只切出来，不参与任何分析；`${ctx}` 之类的上下文前缀只在切 URL 时被剥掉；
//! - 静态 include 是文本级拼接，但这里不合并被包含文件的 import / 声明（那是 scriptlet 分析的事，
//!   本期不做）；
//! - Java 区域内的 `%>` 判定参照 Jasper 的 `skipUntil`：字符串字面量和块注释里的 `%>` 不算结束，
//!   行注释里的算结束；
//! - 散文里的撇号（`don't`）不会被当成 URL 的起始引号：引号前必须是 `=`、`(`、`,`、`+`、`:`、`[`。

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

/// 一段区域在原文里的字节区间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// `<%-- ... --%>`
    Comment,
    /// `<%@ ... %>`（page / taglib / include / tag）
    Directive,
    /// `<%! ... %>`：类成员，不属于方法体
    Declaration,
    /// `<%= ... %>`：表达式，值是页面输出的一部分
    Expression,
    /// `<% ... %>`：语句，属于 `_jspService` 的方法体
    Scriptlet,
    /// `${...}` / `#{...}`
    El,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub kind: RegionKind,
    /// 含定界符的整段
    pub range: Range<usize>,
    /// 定界符之间的内容
    pub inner: Range<usize>,
}

/// 扫描出所有区域；结果按 `range.start` 递增。
pub fn scan(text: &str) -> Vec<Region> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // `<\%` 是模板文本里的转义，不开启区域
        if bytes[i..].starts_with(b"<\\%") {
            i += 3;
            continue;
        }
        if (bytes[i] == b'$' || bytes[i] == b'#') && bytes.get(i + 1) == Some(&b'{') {
            if let Some(end) = scan_el(text, i + 2) {
                out.push(Region {
                    kind: RegionKind::El,
                    range: i..end,
                    inner: i + 2..end - 1,
                });
                i = end;
                continue;
            }
        }
        if bytes[i..].starts_with(b"<%") {
            let after = i + 2;
            let rest = &bytes[after..];
            if rest.starts_with(b"--") {
                let end = text[after + 2..]
                    .find("--%>")
                    .map_or(bytes.len(), |pos| after + 2 + pos + 4);
                out.push(Region {
                    kind: RegionKind::Comment,
                    range: i..end,
                    inner: i..end,
                });
                i = end;
                continue;
            }
            let (kind, open_len) = if rest.starts_with(b"=") {
                (RegionKind::Expression, 3)
            } else if rest.starts_with(b"!") {
                (RegionKind::Declaration, 3)
            } else if rest.starts_with(b"@") {
                (RegionKind::Directive, 3)
            } else {
                (RegionKind::Scriptlet, 2)
            };
            let open = i + open_len;
            let close = scan_java_close(text, open);
            let (inner, end) = match close {
                Some(pos) => (open..pos, pos + 2),
                None => (open..bytes.len(), bytes.len()),
            };
            out.push(Region {
                kind,
                range: i..end,
                inner,
            });
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

/// 从 `from` 起找结束 Java 区域的 `%>`：字符串字面量和块注释里的不算，行注释里的算。
fn scan_java_close(text: &str, from: usize) -> Option<usize> {
    #[derive(PartialEq)]
    enum State {
        Code,
        Str(u8),
        Block,
        Line,
    }
    let bytes = text.as_bytes();
    let mut state = State::Code;
    let mut i = from;
    while i < bytes.len() {
        let c = bytes[i];
        match state {
            State::Code => {
                if c == b'%' && bytes.get(i + 1) == Some(&b'>') {
                    return Some(i);
                }
                if c == b'"' || c == b'\'' {
                    state = State::Str(c);
                    i += 1;
                    continue;
                }
                if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = State::Block;
                    i += 2;
                    continue;
                }
                if c == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    state = State::Line;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            State::Str(quote) => {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == quote {
                    state = State::Code;
                }
                i += 1;
            }
            State::Block => {
                if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = State::Code;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            State::Line => {
                if c == b'%' && bytes.get(i + 1) == Some(&b'>') {
                    return Some(i);
                }
                if c == b'\n' {
                    state = State::Code;
                }
                i += 1;
            }
        }
    }
    None
}

/// 从 `from` 起找 EL 的结束 `}`（支持嵌套和引号里的花括号）；返回结束位置（已越过 `}`）。
fn scan_el(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            quote @ (b'\'' | b'"') => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 指令里的属性：`page import="a.b.C, d.E"` → `("import", "a.b.C, d.E")`。
fn directive_attributes(inner: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // 跳过名字前的空白和指令名（page / include / taglib …）
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
        {
            i += 1;
        }
        let name = &inner[name_start..i];
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            if i >= bytes.len() {
                break;
            }
            if name.is_empty() {
                // 不是标识符的字符（引号、斜杠等）：往前挪一格，避免原地打转
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(b) if *b == b'"' || *b == b'\'' => *b,
            _ => continue,
        };
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if !name.is_empty() {
            out.push((name.to_owned(), inner[value_start..i].to_owned()));
        }
        i += 1;
    }
    out
}

/// 静态 include 的目标（`<%@ include file="x.jsp" %>`），按出现顺序去重。
pub fn static_includes(text: &str, regions: &[Region]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for region in regions {
        if region.kind != RegionKind::Directive {
            continue;
        }
        let inner = &text[region.inner.clone()];
        let is_include = directive_attributes(inner)
            .iter()
            .any(|(name, _)| name == "include" || name == "file");
        if !is_include {
            continue;
        }
        for (name, value) in directive_attributes(inner) {
            if name == "file" && !value.is_empty() && !out.contains(&value) {
                out.push(value);
            }
        }
    }
    out
}

/// 规范化路径：Windows 上去掉 `\\?\` 前缀，好和普通路径比较（和 `project-model` 的处理一致）。
pub fn canonical_path(path: &Path) -> PathBuf {
    let Ok(path) = std::fs::canonicalize(path) else {
        return path.to_path_buf();
    };
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                if rest.as_bytes().get(1) == Some(&b':') {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

/// 页面对应的 webapp 根：从页面所在目录往上找第一个含 `WEB-INF` 的目录。
pub fn webapp_root(page: &Path) -> Option<PathBuf> {
    let mut dir = page.parent()?;
    loop {
        if dir.join("WEB-INF").is_dir() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// include 目标 → 文件路径。以 `/` 开头的是**上下文相对**路径（相对 webapp 根），其余相对当前页面。
///
/// 结果按字面化简（`jsp/../include` → `include`）：`read_dir` 之类的调用不保证能吃下带 `..`
/// 的路径，而 JSP 里的相对路径经常带 `../`。
pub fn resolve_include(page: &Path, target: &str) -> PathBuf {
    let joined = if let Some(rest) = target.strip_prefix('/') {
        match webapp_root(page) {
            Some(root) => root.join(rest),
            None => page.parent().unwrap_or(Path::new(".")).join(target),
        }
    } else {
        page.parent().unwrap_or(Path::new(".")).join(target)
    };
    normalize(&joined)
}

/// 按字面化简路径里的 `.` 和 `..`（不访问文件系统）。
pub fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 模板文本里的一个 URL 字面量（`src="/js/a.js?v=1"`、`${ctx}/x.css`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlLiteral {
    /// 引号里的整个值
    pub value: Range<usize>,
    /// 值里真正是本工程路径的那一段：去掉 `${...}` 前缀和 `?query` / `#frag`
    pub path: Range<usize>,
}

/// 模板文本里的所有 URL 字面量（引号里、以 `/` 开头的路径）。
pub fn url_literals(text: &str, regions: &[Region]) -> Vec<UrlLiteral> {
    let mut out = Vec::new();
    for span in template_spans(text, regions) {
        let chunk = &text[span.clone()];
        let bytes = chunk.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let quote = bytes[i];
            if quote != b'"' && quote != b'\'' {
                i += 1;
                continue;
            }
            // 只认"像属性值/JS 字符串开头"的引号：前面（跳过空白）是 `=`、`(`、`,`、`+`、`:`、`[`。
            // 否则散文里的撇号（`don't`）会让整段引号配对错位，把 `/>` 之类当成 URL。
            let open_at = span.start + i;
            let prev = text[span.start..open_at]
                .chars()
                .rev()
                .find(|c| !c.is_whitespace());
            if !matches!(prev, Some('=' | '(' | ',' | '+' | ':' | '[')) {
                i += 1;
                continue;
            }
            let value_start = span.start + i + 1;
            let Some(close) = text[value_start..span.end].find(quote as char) else {
                break;
            };
            let value_end = value_start + close;
            if let Some(path) = url_path_in(text, value_start..value_end, regions) {
                out.push(UrlLiteral {
                    value: value_start..value_end,
                    path,
                });
            }
            i += close + 2;
        }
    }
    out
}

/// 光标在某个 URL 字面量里时返回它。
pub fn url_literal_at(text: &str, regions: &[Region], offset: usize) -> Option<UrlLiteral> {
    url_literals(text, regions)
        .into_iter()
        .find(|literal| literal.path.start <= offset && offset <= literal.path.end)
}

/// 引号里的值 → 本工程路径：按 EL 把值切成字面段，取第一个以 `/` 开头的段，
/// 并截掉 `?query` / `#frag`。
fn url_path_in(text: &str, value: Range<usize>, regions: &[Region]) -> Option<Range<usize>> {
    let mut parts = Vec::new();
    let mut pos = value.start;
    for region in regions.iter().filter(|region| {
        region.kind == RegionKind::El
            && value.start <= region.range.start
            && region.range.end <= value.end
    }) {
        if region.range.start > pos {
            parts.push(pos..region.range.start);
        }
        pos = pos.max(region.range.end);
    }
    if pos < value.end {
        parts.push(pos..value.end);
    }
    for part in parts {
        // 截到第一个不可能出现在路径里的字符：`?query`、`#frag`，以及嵌在 JS 调用里时
        // 尾随的 `')`、`'; return false;` 之类
        let end = text[part.clone()]
            .find(|c: char| {
                matches!(
                    c,
                    '?' | '#'
                        | '\''
                        | '"'
                        | '('
                        | ')'
                        | ','
                        | ';'
                        | '<'
                        | '>'
                        | '{'
                        | '}'
                        | '|'
                        | '`'
                        | '\\'
                ) || c.is_whitespace()
            })
            .map_or(part.end, |index| part.start + index);
        let path = part.start..end;
        if text[path.clone()].starts_with('/') && path.len() > 1 {
            return Some(path);
        }
    }
    None
}

/// include 的两种写法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncludeKind {
    /// `<%@ include file="..." %>`：文本级拼接
    Static,
    /// `<jsp:include page="..." />`：运行时包含
    Runtime,
}

/// 光标的 include 目标：哪种 include、路径在原文里的字节范围。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeTarget {
    pub kind: IncludeKind,
    pub value: Range<usize>,
}

/// 光标落在 include 路径上时返回它（两种写法都认）。
pub fn include_target_at(text: &str, regions: &[Region], offset: usize) -> Option<IncludeTarget> {
    if let Some(value) = include_page_value_at(text, regions, offset) {
        return Some(IncludeTarget {
            kind: IncludeKind::Runtime,
            value,
        });
    }
    for region in regions
        .iter()
        .filter(|region| region.kind == RegionKind::Directive)
    {
        if !region.inner.contains(&offset) {
            continue;
        }
        let inner = &text[region.inner.clone()];
        // `<%@ page ... %>` 也有 `file` 之类的属性，先确认这是 include 指令
        if !inner.trim_start().starts_with("include") {
            continue;
        }
        let Some((start, end)) = attribute_value(inner, "file") else {
            continue;
        };
        let value = region.inner.start + start..region.inner.start + end;
        if value.start <= offset && offset <= value.end {
            return Some(IncludeTarget {
                kind: IncludeKind::Static,
                value,
            });
        }
    }
    None
}

/// 页面里所有 include 目标（`documentLink` 用）。
pub fn include_targets(text: &str, regions: &[Region]) -> Vec<IncludeTarget> {
    let mut out = Vec::new();
    // 静态 include：指令区域里的 `file` 属性（指令区域不在模板文本里）
    for region in regions
        .iter()
        .filter(|region| region.kind == RegionKind::Directive)
    {
        let inner = &text[region.inner.clone()];
        if !inner.trim_start().starts_with("include") {
            continue;
        }
        if let Some((start, end)) = attribute_value(inner, "file") {
            out.push(IncludeTarget {
                kind: IncludeKind::Static,
                value: region.inner.start + start..region.inner.start + end,
            });
        }
    }
    // 运行时 include：模板文本里的 `<jsp:include ... page="...">`
    for span in template_spans(text, regions) {
        let chunk = &text[span.clone()];
        let mut search = 0;
        while let Some(pos) = chunk[search..].find("<jsp:include") {
            let tag_start = span.start + search + pos;
            let Some(tag_len) = text[tag_start..].find('>') else {
                break;
            };
            let tag = &text[tag_start..tag_start + tag_len];
            if let Some((start, end)) = attribute_value(tag, "page") {
                out.push(IncludeTarget {
                    kind: IncludeKind::Runtime,
                    value: tag_start + start..tag_start + end,
                });
            }
            search += pos + tag_len.max(1);
            if search >= chunk.len() {
                break;
            }
        }
    }
    out
}

/// 光标落在 `<jsp:include page="...">` 的 `page` 属性值里时，返回这个值的字节范围。
///
/// 只看模板文本（Java 区域里的字符串不参与），这样补全只在这种上下文里触发。
pub fn include_page_value_at(
    text: &str,
    regions: &[Region],
    offset: usize,
) -> Option<Range<usize>> {
    for span in template_spans(text, regions) {
        if !(span.start..=span.end).contains(&offset) {
            continue;
        }
        let mut search_end = offset;
        while let Some(pos) = text[span.start..search_end].rfind("<jsp:include") {
            let tag_start = span.start + pos;
            let tag_end = tag_start + text[tag_start..].find('>')?;
            if tag_end >= offset {
                if let Some((start, end)) = attribute_value(&text[tag_start..tag_end], "page") {
                    let value = tag_start + start..tag_start + end;
                    if value.start <= offset && offset <= value.end {
                        return Some(value);
                    }
                }
            }
            search_end = tag_start;
        }
    }
    None
}

/// 标签里 `name="value"` 的 value 在 `tag` 内的字节范围。
fn attribute_value(tag: &str, name: &str) -> Option<(usize, usize)> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let name_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
        {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let found = &tag[name_start..i];
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(quote) if *quote == b'"' || *quote == b'\'' => *quote,
            _ => continue,
        };
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if found == name {
            return Some((value_start, i));
        }
        i += 1;
    }
    None
}

/// `<jsp:include page="...">`（运行时 include）：只用来检查路径，不参与静态闭包。
pub fn runtime_includes(text: &str, regions: &[Region]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for span in template_spans(text, regions) {
        let chunk = &text[span];
        let mut rest = chunk;
        while let Some(idx) = rest.find("<jsp:include") {
            rest = &rest[idx + "<jsp:include".len()..];
            let end = rest.find('>').unwrap_or(rest.len());
            let tag = &rest[..end];
            for (name, value) in directive_attributes(tag) {
                if name == "page" && !out.contains(&value) {
                    out.push(value);
                }
            }
            rest = &rest[end..];
        }
    }
    out
}

/// 模板文本（Java 区域之外的区间）。
///
/// EL 区域算模板文本：`src="${ctx}/js/a.js"` 的引号必须能跨过 `${...}` 找到闭合引号，
/// `<jsp:include page="${ctx}/a.jsp">` 的属性值也一样。EL 只用于把 URL 切成字面段。
fn template_spans(text: &str, regions: &[Region]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut pos = 0;
    for region in regions
        .iter()
        .filter(|region| region.kind != RegionKind::El)
    {
        if region.range.start > pos {
            out.push(pos..region.range.start);
        }
        pos = region.range.end;
    }
    if pos < text.len() {
        out.push(pos..text.len());
    }
    out
}

/// 页面声明的编码标签：`<%@ page pageEncoding="GBK" %>`，或
/// `contentType="text/html;charset=GBK"`。只看开头的一小段（指令都在文件头）。
fn declared_encoding(bytes: &[u8]) -> Option<&str> {
    let head = &bytes[..bytes.len().min(4096)];
    let head = std::str::from_utf8(head).ok().or_else(|| {
        // 编码标签本身是 ASCII：非法字节处截断后再找一次
        let end = head
            .iter()
            .position(|byte| *byte >= 0x80)
            .unwrap_or(head.len());
        std::str::from_utf8(&head[..end]).ok()
    })?;
    let value_after = |needle: &str| -> Option<&str> {
        let start = head.find(needle)? + needle.len();
        let rest = &head[start..];
        // `pageEncoding="GBK"` 带引号，`charset=GBK` 不带：都从值本身开始读
        let rest = rest.trim_start_matches([' ', '"', '\'']);
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        let label = &rest[..end];
        (!label.is_empty()).then_some(label)
    };
    value_after("pageEncoding=").or_else(|| value_after("charset="))
}

/// 按页面声明的编码解码。没有声明时按 UTF-8，非法字节替换而不是报错。
///
/// 用的是工作区里 `vfs` 已经在用的 `encoding_rs`：中文工程里 GBK 页面很常见，
/// 按 UTF-8 硬读会把整页变成替换字符，路径和位置就全错了。
pub fn decode_page(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(bytes);
    if let Some(encoding) = declared_encoding(bytes)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
    {
        if encoding != encoding_rs::UTF_8 {
            return encoding.decode(bytes).0.into_owned();
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// 读一个页面：按它自己声明的编码解码。
pub fn read_page(path: &Path) -> std::io::Result<String> {
    std::fs::read(path).map(|bytes| decode_page(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(RegionKind, &str)> {
        let regions = scan(text);
        regions
            .iter()
            .map(|region| (region.kind, &text[region.inner.clone()]))
            .collect()
    }

    #[test]
    fn scans_every_region_kind() {
        let text = "<%@page import=\"a.B\"%>\n<%-- c --%>\n<%! int n; %>\n<% if (n > 0) { %>\n<%= n %>\n${x.y}\n";
        assert_eq!(
            kinds(text),
            [
                (RegionKind::Directive, "page import=\"a.B\""),
                (RegionKind::Comment, "<%-- c --%>"),
                (RegionKind::Declaration, " int n; "),
                (RegionKind::Scriptlet, " if (n > 0) { "),
                (RegionKind::Expression, " n "),
                (RegionKind::El, "x.y"),
            ]
        );
    }

    #[test]
    fn percent_inside_strings_and_comments() {
        let text = "<% String s = \"%>\"; /* %> */ int a = 1; %>\n<% // tail %>";
        let regions = scan(text);
        assert_eq!(regions.len(), 2);
        assert_eq!(
            &text[regions[0].inner.clone()],
            " String s = \"%>\"; /* %> */ int a = 1; "
        );
        // 行注释里的 `%>` 仍然结束 scriptlet（和 Jasper 一致）
        assert_eq!(&text[regions[1].inner.clone()], " // tail ");
    }

    #[test]
    fn escaped_open_is_not_a_region() {
        let text = "literal <\\% here";
        assert!(scan(text).is_empty());
    }

    #[test]
    fn el_handles_nesting_and_quotes() {
        let text = "${a ? {'{'} : b}";
        let regions = scan(text);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].range, 0..text.len());
    }
    #[test]
    fn directives_and_includes() {
        let text = "<%@ page import=\"a.B, c.D\" %>\n<%@ page import='c.D' %>\n<%@ include file=\"../common/head.jsp\" %>\n";
        let regions = scan(text);
        assert_eq!(static_includes(text, &regions), ["../common/head.jsp"]);
        assert_eq!(
            include_targets(text, &regions).len(),
            1,
            "只有 <%@ include %> 有目标，page 指令没有"
        );
    }
    #[test]
    fn context_relative_includes_resolve_against_the_webapp_root() {
        let dir = std::env::temp_dir().join(format!("ja-jsp-webapp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("WEB-INF/jsp/common")).unwrap();
        std::fs::write(
            dir.join("WEB-INF/jsp/common/head.jsp"),
            "<%@ page import=\"a.B\" %>",
        )
        .unwrap();
        let page = dir.join("WEB-INF/jsp/common/page.jsp");
        std::fs::write(&page, "").unwrap();
        let text = "<%@ include file=\"/WEB-INF/jsp/common/head.jsp\" %>\n<%@ include file=\"head.jsp\" %>\n";
        let regions = scan(text);
        assert_eq!(
            static_includes(text, &regions),
            ["/WEB-INF/jsp/common/head.jsp", "head.jsp"]
        );
        // 以 `/` 开头的相对 webapp 根，其余相对当前页面：两种写法指向同一个文件
        assert_eq!(
            std::fs::canonicalize(resolve_include(&page, "/WEB-INF/jsp/common/head.jsp")).unwrap(),
            std::fs::canonicalize(resolve_include(&page, "head.jsp")).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_includes_are_collected_from_template_text_only() {
        let text = "<jsp:include page=\"a.jsp\" />\n<% String s = \"<jsp:include page=\\\"b.jsp\\\" />\"; %>\n<jsp:include page='c.jsp'/>";
        let regions = scan(text);
        assert_eq!(runtime_includes(text, &regions), ["a.jsp", "c.jsp"]);
        let targets = include_targets(text, &regions);
        assert_eq!(targets.len(), 2);
        assert_eq!(text[targets[0].value.clone()].trim(), "a.jsp");
    }

    #[test]
    fn url_literals_strip_context_path_and_query() {
        let text = "<script src=\"${pageContext.request.contextPath}/js/a.js?v=1.8\"></script>\n\
                    <link href='/css/b.css?x=1'>\n\
                    <img src=\"pic.png\">\n\
                    <a href=\"#top\">x</a>";
        let regions = scan(text);
        let paths: Vec<&str> = url_literals(text, &regions)
            .into_iter()
            .map(|literal| &text[literal.path.clone()])
            .collect();
        // EL 前缀、query、相对路径、纯 fragment 都不算本工程路径
        assert_eq!(paths, ["/js/a.js", "/css/b.css"]);
        // 光标落在路径上才命中（落在 `${...}` 里不算）
        let js = text.find("/js/a.js").unwrap();
        assert!(url_literal_at(text, &regions, js + 2).is_some());
        let el = text.find("pageContext").unwrap();
        assert!(url_literal_at(text, &regions, el).is_none());
    }

    #[test]
    fn apostrophe_in_prose_does_not_open_a_value() {
        // 散文里的撇号会让引号配对错位；只有 `=`、`(` 之类后面才当作值的开头
        let text = "<p>don't panic</p><a href=\"/a.html\">a</a>";
        let regions = scan(text);
        let paths: Vec<&str> = url_literals(text, &regions)
            .into_iter()
            .map(|literal| &text[literal.path.clone()])
            .collect();
        assert_eq!(paths, ["/a.html"]);
    }

    #[test]
    fn decode_page_follows_the_declared_encoding() {
        // GBK 页面按 UTF-8 硬读会整页变成替换字符
        let page = "<%@ page pageEncoding=\"GBK\" %>\n<p>证书持有人</p>\n";
        let (encoded, _, _) = encoding_rs::GBK.encode(page);
        assert_eq!(decode_page(&encoded), page);
        // contentType 里声明 charset 也一样
        let page = "<%@ page contentType=\"text/html; charset=GBK\" %>\n<p>证书</p>\n";
        let (encoded, _, _) = encoding_rs::GBK.encode(page);
        assert_eq!(decode_page(&encoded), page);
        // 没有声明：按 UTF-8 读；非法字节替换而不是报错
        let plain = "<p>证书</p>\n";
        assert_eq!(decode_page(plain.as_bytes()), plain);
        assert_eq!(decode_page(&[0xff, 0xfe, b'a']), "\u{fffd}\u{fffd}a");
    }

    /// fuzz 目标里的不变量：在本地用一组刁钻输入跑一遍（`fuzz/` 需要 nightly）。
    #[test]
    fn scan_invariants_hold_for_awkward_inputs() {
        let inputs = [
            "",
            "<%",
            "<% if (x) { %>",
            "<%= 1",
            "<%@ page",
            "<%-- 没有结束",
            "${",
            "${a ? {'{'} : b}",
            "<script src=\"${ctx}/js/a.js\">",
            "<jsp:include page=",
            "<a href=''>",
            "<% String s = \"<%\"; %>",
            "文本<%= \"中\" %>文本",
            "\u{feff}<%@ page pageEncoding=\"GBK\" %>",
        ];
        for text in inputs {
            let regions = scan(text);
            assert_eq!(scan(text), regions, "{text:?}");
            let mut previous_end = 0;
            for region in &regions {
                assert!(
                    region.range.start <= region.inner.start,
                    "{text:?} {region:?}"
                );
                assert!(region.inner.end <= region.range.end, "{text:?} {region:?}");
                assert!(region.range.end <= text.len(), "{text:?} {region:?}");
                assert!(text.is_char_boundary(region.range.start), "{text:?}");
                assert!(text.is_char_boundary(region.range.end), "{text:?}");
                assert!(previous_end <= region.range.start, "{text:?} {region:?}");
                previous_end = region.range.end;
            }
            for literal in url_literals(text, &regions) {
                assert!(literal.value.start <= literal.path.start);
                assert!(literal.path.end <= literal.value.end);
                assert!(literal.path.end <= text.len());
                assert!(text
                    .get(literal.path.clone())
                    .is_some_and(|path| path.starts_with('/')));
            }
            for target in include_targets(text, &regions) {
                assert!(target.value.end <= text.len());
                assert!(text.is_char_boundary(target.value.start));
            }
            let _ = static_includes(text, &regions);
            let _ = runtime_includes(text, &regions);
        }
    }
}
