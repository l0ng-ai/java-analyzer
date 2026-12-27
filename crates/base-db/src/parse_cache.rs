//! 最近解析结果的旁路缓存。
//!
//! salsa 的 tracked 函数拿不到自己上一次的返回值，而增量重解析需要"旧文本 + 旧语法树"。
//! 这里按文件记住最近一次的解析结果。它只是加速手段：命中与否不改变 `parse` 的返回值。

use std::sync::{Arc, Mutex};

use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use syntax::{ast, Parse, TextRange};
use vfs::FileId;

/// 最多记住这么多个文件；超过就整体清空（正在编辑的文件很快会重新进来）。
const CAPACITY: usize = 64;

type Entry = (Arc<str>, Parse<ast::CompilationUnit>);

/// Raw lexer identifier frequencies, before excluding the current prefix.
pub type IdentifierCounts = FxHashMap<SmolStr, i32>;
struct UsageEntry {
    text: Arc<str>,
    counts: Arc<IdentifierCounts>,
    /// The previous completion's proven plain ASCII identifier token.
    anchor: Option<TextRange>,
}
const USAGE_CAPACITY: usize = 16;

#[derive(Default)]
pub struct ParseCache {
    entries: Mutex<FxHashMap<FileId, Entry>>,
    usage_entries: Mutex<FxHashMap<FileId, UsageEntry>>,
}

impl ParseCache {
    pub fn get(&self, file_id: FileId) -> Option<Entry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&file_id)
            .cloned()
    }

    pub fn contains(&self, file_id: FileId) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&file_id)
    }

    pub fn put(&self, file_id: FileId, text: Arc<str>, parse: Parse<ast::CompilationUnit>) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= CAPACITY && !entries.contains_key(&file_id) {
            entries.clear();
        }
        entries.insert(file_id, (text, parse));
    }

    /// Cache the exact lexer counts on recently completed files. A typing edit
    /// confined to a single proven identifier can update two counts instead of
    /// lexing the entire document. Any uncertain edit falls back to a full count.
    /// The caller must supply an anchor only for a lexer-confirmed ASCII IDENT.
    pub fn identifier_counts(
        &self,
        file_id: FileId,
        text: Arc<str>,
        anchor: Option<TextRange>,
        full_count: impl FnOnce(&str) -> IdentifierCounts,
    ) -> Arc<IdentifierCounts> {
        // Do not retain unusually large documents or their frequency maps.
        if text.len() > 2 * 1024 * 1024 {
            return Arc::new(full_count(&text));
        }
        let old = self
            .usage_entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&file_id);
        let counts = old
            .and_then(|mut old| {
                if Arc::ptr_eq(&old.text, &text) || old.text == text {
                    return Some(old.counts);
                }
                let old_range = old.anchor?;
                let new_range = anchor?;
                let old_start = usize::from(old_range.start());
                let new_start = usize::from(new_range.start());
                let old_end = usize::from(old_range.end());
                let new_end = usize::from(new_range.end());
                // Unicode escape translation can change token boundaries before
                // lexing. For edited escaped files use the full lexer conservatively.
                if old.text.contains("\\u")
                    || text.contains("\\u")
                    || old_start != new_start
                    || old.text.get(..old_start)? != text.get(..new_start)?
                    || old.text.get(old_end..)? != text.get(new_end..)?
                {
                    return None;
                }
                let old_name = old.text.get(old_start..old_end)?;
                let new_name = text.get(new_start..new_end)?;
                if !plain_identifier(old_name) || !plain_identifier(new_name) {
                    return None;
                }
                if old_name == new_name {
                    return Some(old.counts);
                }
                let counts = Arc::make_mut(&mut old.counts);
                match counts.get_mut(old_name)? {
                    count if *count == 1 => {
                        counts.remove(old_name);
                    }
                    count if *count > 1 => {
                        *count -= 1;
                    }
                    _ => return None,
                }
                *counts.entry(SmolStr::new(new_name)).or_insert(0) += 1;
                Some(old.counts)
            })
            .unwrap_or_else(|| Arc::new(full_count(&text)));
        let mut entries = self.usage_entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= USAGE_CAPACITY && !entries.contains_key(&file_id) {
            entries.clear();
        }
        entries.insert(
            file_id,
            UsageEntry {
                text,
                counts: counts.clone(),
                anchor,
            },
        );
        counts
    }
}

fn plain_identifier(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'$'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
}
