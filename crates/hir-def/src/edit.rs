//! Edits of a source file that keep what depends on its declarations when only a method body changed.

use std::{
    hash::{Hash, Hasher},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
};

use base_db::{
    salsa::{Durability, Setter},
    Db, SourceFile,
};
use rustc_hash::FxHasher;
use syntax::{AstNode, NodeOrToken, SyntaxKind, SyntaxNode, WalkEvent};

use crate::{index::edited_tree_and_map, item_tree, ItemTree};

#[salsa::tracked]
fn declared_outline(db: &dyn Db, file: SourceFile) -> u64 {
    let cu = base_db::parse_declared(db, file).tree();
    outline_hash(&item_tree(db, file), cu.syntax())
}

/// Replaces the text of `file`. [`SourceFile::declared`] follows, with the durability `declared`, only when
/// other files can see a difference.
///
/// Files nobody parsed lately are not compared: switching branches replaces many of them at once, and what
/// is needed of them can be computed later and on several threads.
///
/// This runs on the main loop. A panic of the parser counts as a difference, and only the requests that
/// need the tree fail.
pub fn edit_text<D: Db>(db: &mut D, file: SourceFile, text: Arc<str>, declared: Durability) {
    let edited =
        matches!(db.parse_cache().get(file.file_id(db)), Some((text, _)) if text == *file.text(db));
    let before = edited
        .then(|| catch_unwind(AssertUnwindSafe(|| *declared_outline(&*db, file))).ok())
        .flatten();
    // The first write evicts what the queries since the last one left over the LRU capacities
    base_db::free_in_background(|| {
        file.set_text(db)
            .with_durability(Durability::LOW)
            .to(text.clone())
    });
    let after = before.and_then(|_| {
        catch_unwind(AssertUnwindSafe(|| {
            let (tree, _) = edited_tree_and_map(&*db, file);
            outline_hash(&tree, base_db::parse(&*db, file).tree().syntax())
        }))
        .ok()
    });
    if after.is_none() || after != before {
        file.set_declared(db).with_durability(declared).to(text);
    }
}

/// Lets [`SourceFile::declared`] follow the text again. What a part of the text means to other files can
/// depend on the Lombok settings, so texts that were compared under other settings may differ now.
pub fn declare_text<D: Db>(db: &mut D, file: SourceFile, declared: Durability) {
    let text = file.text(db).clone();
    if !Arc::ptr_eq(&text, file.declared(db)) {
        file.set_declared(db).with_durability(declared).to(text);
    }
}

/// Of all that other files can see: the item tree, with the local and anonymous classes in bodies, and
/// what is not in it, such as the initializers of constants and the arguments of annotations. For these
/// it takes the tokens outside the bodies of methods, constructors and initializer blocks, and those of
/// classes in these bodies.
fn outline_hash(tree: &ItemTree, root: &SyntaxNode) -> u64 {
    let mut hasher = FxHasher::default();
    tree.hash(&mut hasher);
    // Whether the tokens of each open node are left out
    let mut skipped = vec![false];
    for event in root.preorder_with_tokens() {
        match event {
            WalkEvent::Enter(NodeOrToken::Node(node)) => {
                let outer = skipped[skipped.len() - 1];
                skipped.push(is_body(&node) || (outer && node.kind() != SyntaxKind::CLASS_BODY));
            }
            WalkEvent::Leave(NodeOrToken::Node(_)) => {
                skipped.pop();
            }
            WalkEvent::Enter(NodeOrToken::Token(token)) => {
                if !skipped[skipped.len() - 1] && !token.kind().is_trivia() {
                    token.text().hash(&mut hasher);
                }
            }
            WalkEvent::Leave(NodeOrToken::Token(_)) => {}
        }
    }
    hasher.finish()
}

fn is_body(node: &SyntaxNode) -> bool {
    node.kind() == SyntaxKind::BLOCK
        && node.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::INITIALIZER_BLOCK
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use syntax::ast;

    fn outline(text: &str) -> u64 {
        let cu = ast::CompilationUnit::parse(text).tree();
        let config = crate::lombok::LombokConfig::default();
        let (tree, _) = crate::lower::lower_file_with(&cu, || "Main".into(), &config);
        outline_hash(&tree, cu.syntax())
    }

    #[test]
    fn outline_changes_with_what_other_files_can_see() {
        let text =
            "class Main { @A(1) static final int N = 1; { int i = 2; } Main() { int c = 3; } \
                    void run() { int b = 4; class Local { int f = 5; void g() { int d = 6; } } } }";
        for (from, to, same) in [
            ("i = 2", "i = 20 /* longer */", true),
            ("c = 3", "c = 30", true),
            ("b = 4", "b = 40; new Object()", true),
            ("d = 6", "d = 60", true),
            ("void run", "\n\n/* moved */ void run", true),
            ("@A(1)", "@A(2)", false),
            ("N = 1", "N = 2", false),
            ("f = 5", "f = 50", false),
            ("void g()", "int g()", false),
            ("b = 4", "b = 4; new Object() {}", false),
            ("run()", "run(int p)", false),
        ] {
            let edited = text.replace(from, to);
            assert_ne!(edited, text);
            assert_eq!(outline(&edited) == outline(text), same, "{from} -> {to}");
        }
    }
}
