//! Results of all workspace files, collected in groups: an edit only checks the group of its file again.

use std::sync::Arc;

use base_db::{Db, FileId, WindowGroup, Workspace};

pub(crate) type Found<T> = Arc<Vec<(FileId, T)>>;

/// Declares the query `$chunk` for the results of `$of_file` that are not empty in one group
/// of files, as far as the windows of `group` see them.
macro_rules! chunk_query {
    ($chunk:ident, $of_file:ident, $ty:ty) => {
        #[salsa::tracked(returns(clone))]
        fn $chunk(
            db: &dyn Db,
            ws: base_db::Workspace,
            group: base_db::WindowGroup,
            chunk: u32,
        ) -> crate::chunks::Found<$ty> {
            let mut res = Vec::new();
            for file in hir::workspace_file_chunk(db, ws, chunk) {
                db.unwind_if_revision_cancelled();
                if !group.has_file(db, file) {
                    continue;
                }
                let found = $of_file(db, file);
                if !found.is_empty() {
                    res.push((file.file_id(db), found));
                }
            }
            Arc::new(res)
        }
    };
}
pub(crate) use chunk_query;

/// What the `query` of a [`chunk_query`] finds in the workspace files that `group` sees, in their order.
pub(crate) fn by_chunk<T: Clone>(
    db: &dyn Db,
    group: WindowGroup,
    query: fn(&dyn Db, Workspace, WindowGroup, u32) -> Found<T>,
) -> Vec<(FileId, T)> {
    let ws = base_db::workspace(db);
    (0..hir::workspace_chunk_count(db))
        .flat_map(|chunk| query(db, ws, group, chunk).as_ref().clone())
        .collect()
}
