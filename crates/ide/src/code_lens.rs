//! Code lens：类和方法声明上方的"N 处引用""N 个实现"。
//!
//! 列出 lens 只看语法（便宜）；数量在 resolve 阶段才算，客户端只会为可见的 lens 请求。

use base_db::{Db, SourceFile, WindowScope};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{navigation, references, usage_cache::UsageCache, FilePosition};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeLensKind {
    References,
    Implementations,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodeLens {
    /// 声明的名字
    pub range: TextRange,
    pub kind: CodeLensKind,
}

fn name_range(node: &SyntaxNode) -> Option<TextRange> {
    node.children()
        .find_map(ast::Name::cast)
        .map(|n| n.syntax().text_range())
}

// The lens list intentionally excludes declarations inside blocks, new
// expressions and lambdas. Prune exactly those subtrees instead of walking
// every method body and then checking the ancestry of excluded declarations.
fn lens_declarations(root: &SyntaxNode) -> impl Iterator<Item = SyntaxNode> + '_ {
    let mut walk = root.preorder();
    std::iter::from_fn(move || {
        while let Some(event) = walk.next() {
            let syntax::WalkEvent::Enter(node) = event else {
                continue;
            };
            let kind = node.kind();
            if matches!(
                kind,
                SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR | SyntaxKind::LAMBDA_EXPR
            ) {
                walk.skip_subtree();
            } else if ast::TypeDecl::can_cast(kind)
                || matches!(kind, SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL)
            {
                return Some(node);
            }
        }
        None
    })
}

pub(crate) fn code_lenses(db: &dyn Db, file: SourceFile) -> Vec<CodeLens> {
    let root = base_db::parse(db, file).syntax_node();
    let mut res = Vec::new();
    for node in lens_declarations(&root) {
        let kind = node.kind();
        let Some(range) = name_range(&node) else {
            continue;
        };
        res.push(CodeLens {
            range,
            kind: CodeLensKind::References,
        });

        // 可以被继承 / 实现的声明再给一个"实现"
        let has = |token: SyntaxKind| {
            node.children()
                .find_map(ast::ModifierList::cast)
                .is_some_and(|mods| mods.has(token))
        };
        let overridable = match kind {
            SyntaxKind::INTERFACE_DECL => true,
            SyntaxKind::CLASS_DECL => has(SyntaxKind::ABSTRACT_KW),
            SyntaxKind::METHOD_DECL => {
                let in_interface = node
                    .ancestors()
                    .skip(1)
                    .find(|a| ast::TypeDecl::can_cast(a.kind()))
                    .is_some_and(|decl| decl.kind() == SyntaxKind::INTERFACE_DECL);
                let has_body = node.children().any(|c| c.kind() == SyntaxKind::BLOCK);
                (in_interface && !has_body && !has(SyntaxKind::STATIC_KW))
                    || has(SyntaxKind::ABSTRACT_KW)
            }
            _ => false,
        };
        if overridable {
            res.push(CodeLens {
                range,
                kind: CodeLensKind::Implementations,
            });
        }
    }
    res
}

/// lens 上显示的数量。`position` 是声明名字里的任意位置。
pub(crate) fn code_lens_count(
    db: &dyn Db,
    scope: WindowScope,
    cache: &UsageCache,
    position: FilePosition,
    kind: CodeLensKind,
) -> usize {
    match kind {
        CodeLensKind::References => {
            references::find_all_refs_cached(db, scope, cache, position, false, true)
                .map_or(0, |refs| refs.len())
        }
        CodeLensKind::Implementations => {
            navigation::goto_implementation(db, scope, position).map_or(0, |found| found.info.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruned_lens_declarations_match_legacy_ancestor_filter() {
        // Preserve the precise old syntactic policy even in enum constant
        // bodies, compact constructors and parser recovery.
        for source in [
            "abstract class A { abstract void m(); A() {} class B { void g() { class L {} } } }",
            "enum E { A { void hook() {} }, B; abstract void hook(); }",
            "record R(int x) { R { class L {} } static record S() {} }",
            "class C { Object o = new Object() { class N {} void x() {} }; Runnable r = () -> { class L {} }; }",
            "class A { void m() { class L { void n() {} } class B {",
            "interface I { void m(); default void d() { class L {} } interface J { void n(); } }",
            "class C { { class L {} } static { class S {} } void later() {} }",
        ] {
            let root = ast::CompilationUnit::parse(source).syntax_node();
            let expected: Vec<_> = root.descendants()
                .filter(|node| {
                    let kind = node.kind();
                    (ast::TypeDecl::can_cast(kind)
                        || matches!(kind, SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL))
                    && !node.ancestors().skip(1).any(|ancestor| {
                        matches!(ancestor.kind(), SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR | SyntaxKind::LAMBDA_EXPR)
                    })
                })
                .collect();
            assert_eq!(lens_declarations(&root).collect::<Vec<_>>(), expected, "{source}");
        }
    }
}
