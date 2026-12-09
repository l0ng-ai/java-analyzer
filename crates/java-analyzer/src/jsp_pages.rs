//! JSP 模板文本里的路径：include 的目标和模板引用的静态资源。
//!
//! 这里只做"位置 → 文件"的事：请求落在页面文本上时，把光标处的字节区间交给
//! [`jsp`] 认出路径，按 webapp 根解析成磁盘路径，**文件存在才算数**。
//! 不相干的写法（找不到目标、纯 fragment、外链）一律返回 `None`，交给 Java 的流程处理。

use std::path::{Path, PathBuf};

use lsp_types as lsp;
use syntax::{TextRange, TextSize};

use crate::proto::Doc;

/// 页面是不是 JSP（`.jsp` / `.jspx` / `.jspf` / `.tag`）。
pub fn is_jsp_page(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("jsp" | "jspx" | "jspf" | "tag")
    )
}

/// 光标在 include 路径上时，目标文件的路径（文件存在才算）。
pub fn include_target_file(page: &Path, text: &str, offset: usize) -> Option<PathBuf> {
    let regions = jsp::scan(text);
    let target = jsp::include_target_at(text, &regions, offset)?;
    let value = text.get(target.value.clone())?;
    if value.trim().is_empty() {
        return None;
    }
    let path = jsp::resolve_include(page, value.trim());
    path.is_file().then_some(path)
}

/// 光标在静态资源 URL（`src="/js/a.js?v=1"`、`${ctx}/x.css`）上时，目标文件（存在才算）。
pub fn resource_target_file(page: &Path, text: &str, offset: usize) -> Option<PathBuf> {
    let regions = jsp::scan(text);
    let literal = jsp::url_literal_at(text, &regions, offset)?;
    let path = text.get(literal.path.clone())?;
    let target = jsp::resolve_include(page, path);
    target.is_file().then_some(target)
}

/// 页面里所有能找到目标的 include（`documentLink` 用）。
pub fn include_links(page: &Path, text: &str, doc: &Doc) -> Vec<(lsp::Range, PathBuf)> {
    let regions = jsp::scan(text);
    let mut out = Vec::new();
    for target in jsp::include_targets(text, &regions) {
        let Some(value) = text.get(target.value.clone()) else {
            continue;
        };
        let path = jsp::resolve_include(page, value.trim());
        if !path.is_file() {
            continue;
        }
        out.push((doc.range(byte_range(&target.value)), path));
    }
    out
}

/// 页面里所有能找到文件的静态资源 URL（`documentLink` 用）。
pub fn resource_links(page: &Path, text: &str, doc: &Doc) -> Vec<(lsp::Range, PathBuf)> {
    let regions = jsp::scan(text);
    jsp::url_literals(text, &regions)
        .into_iter()
        .filter_map(|literal| {
            let path = text.get(literal.path.clone())?;
            let target = jsp::resolve_include(page, path);
            if !target.is_file() {
                return None;
            }
            Some((doc.range(byte_range(&literal.path)), target))
        })
        .collect()
}

fn byte_range(range: &std::ops::Range<usize>) -> TextRange {
    TextRange::new(
        TextSize::from(range.start as u32),
        TextSize::from(range.end as u32),
    )
}
