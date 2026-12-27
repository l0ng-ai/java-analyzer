//! 语义高亮：给每个标识符标出它是什么（类、字段、局部变量 …）以及修饰信息。
//!
//! 普通关键字、字面量、注释由编辑器自带的语法高亮负责；这里只补充需要语义才能区分的部分，
//! 以及词法上是标识符的上下文关键字（`var`、`record`、`sealed` …）。

use base_db::{Db, SourceFile};
use hir::{Definition, Semantics};
use ide_db::{definition_flags, SymbolKind};
use syntax::{
    ast::{self, AstNode},
    NodeOrToken, SyntaxKind, TextRange, WalkEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlTag {
    Symbol(SymbolKind),
    Keyword,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HlMods(pub u8);

impl HlMods {
    pub const DECLARATION: u8 = 1 << 0;
    pub const STATIC: u8 = 1 << 1;
    pub const READONLY: u8 = 1 << 2;
    pub const DEPRECATED: u8 = 1 << 3;
    pub const ABSTRACT: u8 = 1 << 4;
    /// JDK 的类和成员（LSP 的 `defaultLibrary`：标准库）
    pub const LIBRARY: u8 = 1 << 5;

    pub fn contains(self, flag: u8) -> bool {
        self.0 & flag != 0
    }

    fn set(&mut self, flag: u8, on: bool) {
        if on {
            self.0 |= flag;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HlRange {
    pub range: TextRange,
    pub tag: HlTag,
    pub mods: HlMods,
}

fn mods_of(db: &dyn Db, def: &Definition, is_declaration: bool) -> HlMods {
    let flags = definition_flags(db, def);
    let mut mods = HlMods::default();
    mods.set(HlMods::DECLARATION, is_declaration);
    mods.set(HlMods::STATIC, flags.is_static());
    mods.set(HlMods::DEPRECATED, flags.is_deprecated());
    match def {
        Definition::Field(_) => mods.set(HlMods::READONLY, flags.is_final()),
        Definition::Class(_) | Definition::Method(_) => {
            mods.set(HlMods::ABSTRACT, flags.is_abstract())
        }
        _ => {}
    }
    // 只标引用：局部变量、参数、类型参数不算；声明处（包括打开库源码时文件自己声明的成员）不算
    let class = match def {
        _ if is_declaration => None,
        Definition::Class(class) => Some(*class),
        Definition::Field(_) | Definition::Method(_) => def.container_class(),
        _ => None,
    };
    if let Some(class) = class {
        mods.set(HlMods::LIBRARY, is_jdk_class(db, class));
    }
    mods
}

/// 类来自 JDK（而不是工作区或第三方依赖库）。
fn is_jdk_class(db: &dyn Db, class: hir::ClassId) -> bool {
    match hir::class_origin(db, class) {
        Some(hir::ClassOrigin::Binary { container }) => base_db::workspace(db)
            .class_paths(db)
            .is_jdk_container(container),
        _ => false,
    }
}

pub(crate) fn highlight(db: &dyn Db, file: SourceFile, range: Option<TextRange>) -> Vec<HlRange> {
    highlight_impl(db, file, range, None)
}

fn highlight_impl(
    db: &dyn Db,
    file: SourceFile,
    range: Option<TextRange>,
    force_sequential: Option<bool>,
) -> Vec<HlRange> {
    let root = base_db::parse(db, file).syntax_node();
    // Full-file highlighting visits names in syntax order. Track the
    // declaration boundaries once rather than walking ancestors from every
    // identifier. Range highlighting's subtree skips use the old path.
    let sequential = range.is_none()
        && force_sequential.unwrap_or_else(|| usize::from(root.text_range().len()) >= 16 * 1024);
    let sema = if sequential {
        Semantics::for_sequential_classification(db)
    } else {
        Semantics::new(db)
    };
    let mut bodies = Vec::new();
    let mut res = Vec::new();

    // 范围请求只走可见区域的子树，越过右边界后就不必再看后面的兄弟节点。
    let mut walk = root.preorder_with_tokens();
    let mut count = 0usize;
    while let Some(event) = walk.next() {
        let element = match event {
            WalkEvent::Enter(element) => element,
            WalkEvent::Leave(NodeOrToken::Node(node))
                if sequential && Semantics::is_body_candidate(node.kind()) =>
            {
                bodies.pop();
                continue;
            }
            WalkEvent::Leave(_) => continue,
        };
        count += 1;
        if count.is_multiple_of(1024) {
            db.unwind_if_revision_cancelled();
        }
        if let Some(range) = range {
            let span = element.text_range();
            if span.start() > range.end() {
                break;
            }
            if span.end() < range.start() {
                if element.as_node().is_some() {
                    walk.skip_subtree();
                }
                continue;
            }
        }
        if sequential {
            if let NodeOrToken::Node(node) = &element {
                if Semantics::is_body_candidate(node.kind()) {
                    bodies.push(sema.body_of(file, node));
                }
            }
        }
        let NodeOrToken::Token(token) = element else {
            continue;
        };
        let body = bodies.last().copied().flatten();
        let kind = token.kind();
        if kind.is_contextual_keyword() {
            res.push(HlRange {
                range: token.text_range(),
                tag: HlTag::Keyword,
                mods: HlMods::default(),
            });
            continue;
        }
        if kind != SyntaxKind::IDENT {
            continue;
        }
        let Some(parent) = token.parent() else {
            continue;
        };
        let (def, is_declaration) = if let Some(name) = ast::Name::cast(parent.clone()) {
            (
                if sequential {
                    sema.classify_name_in_body(file, &name, body)
                } else {
                    sema.classify_name(file, &name)
                },
                true,
            )
        } else if let Some(name_ref) = ast::NameRef::cast(parent.clone()) {
            // `var` 在词法上是普通标识符
            let is_var = token.text() == "var"
                && parent
                    .parent()
                    .is_some_and(|p| p.kind() == SyntaxKind::CLASS_TYPE);
            if is_var {
                res.push(HlRange {
                    range: token.text_range(),
                    tag: HlTag::Keyword,
                    mods: HlMods::default(),
                });
                continue;
            }
            (
                if sequential {
                    sema.classify_name_ref_in_body(file, &name_ref, body)
                } else {
                    sema.classify_name_ref(file, &name_ref)
                },
                false,
            )
        } else {
            continue;
        };
        let Some(def) = def else { continue };
        res.push(HlRange {
            range: token.text_range(),
            tag: HlTag::Symbol(SymbolKind::of_definition(db, &def)),
            mods: mods_of(db, &def, is_declaration),
        });
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_highlighting_matches_ancestor_classification() {
        let mut src = String::from(
            r#"class Main {
                static final String LABEL = "x";
                int value = LABEL.length();
                { value += 1; }
                static { int x = LABEL.length(); }
                Main() { this(1); }
                Main(int n) { value = n; }
                @Deprecated void old() {}
                Object nested(int x) {
                    class Local {
                        int f = x;
                        Local() { f += value; }
                        int method(int p) { return p + f + x; }
                    }
                    return new Local() {
                        @Override int method(int p) { return p + super.method(x); }
                    };
                }
                enum E { A(1), B(2); E(int n) { int v = n; } }
            "#,
        );
        for i in 0..250 {
            src.push_str(&format!(
                "int method{i}(int p) {{ var local = value + p; old(); old(); return local + p + value + LABEL.length(); }}"
            ));
        }
        src.push('}');
        let fx = test_fixture::fixture(&src);
        let file = fx.file().source;
        let direct = highlight_impl(&fx.db, file, None, Some(false));
        assert!(!direct.is_empty());
        assert_eq!(highlight_impl(&fx.db, file, None, Some(true)), direct);
        assert_eq!(highlight(&fx.db, file, None), direct);
        let range = TextRange::new(100u32.into(), 500u32.into());
        assert_eq!(
            highlight_impl(&fx.db, file, Some(range), Some(true)),
            highlight_impl(&fx.db, file, Some(range), Some(false))
        );
    }
}
