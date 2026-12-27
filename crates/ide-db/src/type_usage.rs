//! Bounded type-position name counts for completion ranking.

use base_db::{Db, SourceFile};
use rustc_hash::FxHashMap;
use syntax::{SyntaxNode, TextSize};

pub const MAX_BYTES: usize = 512 * 1024;
const LRU_ENTRIES: usize = 32;

pub fn count_type_positions(root: &SyntaxNode, offset: TextSize) -> FxHashMap<String, i32> {
    let mut counts = FxHashMap::default();
    syntax::algo::visit_class_type_names(root, |text, range| {
        if !range.contains_inclusive(offset) {
            if let Some(count) = counts.get_mut(text) {
                *count += 1;
            } else {
                counts.insert(text.to_owned(), 1);
            }
        }
    });
    counts
}

pub fn suspend_type_position_counts_lru(db: &mut dyn Db, suspend: bool) {
    type_position_counts::set_lru_capacity(db, if suspend { usize::MAX } else { LRU_ENTRIES });
}

/// The cursor is part of the key because its type token must not contribute
/// to ranking. Returning a borrowed map avoids copying the counts on hits.
#[salsa::tracked(returns(ref), lru = 32)]
pub fn type_position_counts(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<FxHashMap<String, i32>> {
    if file.text(db).len() > MAX_BYTES {
        return None;
    }
    let root = base_db::parse(db, file).syntax_node();
    let counts = count_type_positions(&root, offset);
    (counts.len() <= 4096).then_some(counts)
}
