//! 给 `final` 字段赋值的位置是否合法。是否初始化、是否重复赋值由 [`crate::assignment`] 检查。

use base_db::{Db, SourceFile};
use hir::{BodyId, ClassId, FieldId, Semantics};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

fn has_modifier(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    node.children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|list| list.has(kind))
}

/// 被赋值的表达式里引用的名字，以及它是简单名或 `this.x`。
fn target_name(target: &SyntaxNode) -> Option<(ast::NameRef, bool)> {
    match ast::Expr::cast(target.clone())? {
        ast::Expr::NameExpr(name) => Some((name.name_ref()?, true)),
        ast::Expr::FieldAccess(access) => {
            let this = matches!(
                access.receiver(),
                Some(ast::Expr::ThisExpr(this)) if this.qualifier().is_none()
            );
            Some((access.name_ref()?, this))
        }
        _ => None,
    }
}

/// 字段在源码里写了初值。class 文件里的字段为 `None`。
///
/// 看字段自己的语法树（[`hir::body_tree`]）而不是文件的：单独检查一个体时，结果不该因为
/// 文件别处的编辑而失效。
pub(crate) fn has_initializer(db: &dyn Db, field: FieldId) -> Option<bool> {
    let tree = hir::body_tree(db, BodyId::Field(field))?;
    let node = tree.body_node(&tree.root())?;
    Some(ast::VariableDeclarator::cast(node)?.initializer().is_some())
}

/// 类体所属的具名类；匿名类、枚举常量的类体和局部类为 `None`。
fn class_of_body(sema: &Semantics<'_>, file: SourceFile, body: &SyntaxNode) -> Option<ClassId> {
    let decl = ast::TypeDecl::cast(body.parent()?)?;
    sema.class_of_decl(file, &decl)
}

/// 赋值所在的初始化上下文：`(所属的具名类, 是否静态)`。
enum Context {
    /// 构造器、初始化块或字段初值
    Initializer(Option<ClassId>, bool),
    /// 方法（包括其中的 lambda）
    Method,
    /// 构造器 / 初始化块里的 lambda，或者认不出来的位置
    Unknown,
}

fn context_of(sema: &Semantics<'_>, file: SourceFile, target: &SyntaxNode) -> Context {
    let mut inner = target.clone();
    for ancestor in target.ancestors().skip(1) {
        match ancestor.kind() {
            SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT => {
                let is_static = match inner.kind() {
                    SyntaxKind::METHOD_DECL => return Context::Method,
                    SyntaxKind::CONSTRUCTOR_DECL => false,
                    SyntaxKind::INITIALIZER_BLOCK => {
                        ast::InitializerBlock::cast(inner.clone()).is_some_and(|b| b.is_static())
                    }
                    SyntaxKind::FIELD_DECL => has_modifier(&inner, SyntaxKind::STATIC_KW),
                    _ => return Context::Unknown,
                };
                let class = (ancestor.kind() == SyntaxKind::CLASS_BODY)
                    .then(|| class_of_body(sema, file, &ancestor))
                    .flatten();
                return Context::Initializer(class, is_static);
            }
            _ => {}
        }
        inner = ancestor;
    }
    Context::Unknown
}

/// 在 `target` 处给 `final` 字段 `field` 赋值是否合法。拿不准时为 `None`。
///
/// 合法的只有：字段没有初值，赋值写在字段所在类自己的构造器、初始化块或字段初值里
/// （静态字段在静态初始化块 / 静态字段初值里），用简单名或 `this.x`。
pub(crate) fn may_assign_final_field(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    target: &SyntaxNode,
    field: FieldId,
) -> Option<bool> {
    let field_static = hir::field_flags(db, field)?.is_static();
    match context_of(sema, file, target) {
        Context::Method => Some(false),
        Context::Unknown => None,
        Context::Initializer(class, is_static) => {
            // 匿名类 / 局部类的构造器和初始化块：字段可能就是它自己的
            let class = class?;
            if class != field.class {
                return Some(false);
            }
            if is_static != field_static {
                // 静态字段不能在实例上下文里初始化；反过来是"静态上下文"错误，不在这里报
                return field_static.then_some(false);
            }
            if has_initializer(db, field)? {
                return Some(false);
            }
            // 只有简单名和 `this.x` 可以给本类的 blank final 字段赋值；`other.x`、`Foo.X`
            // 等限定形式一律非法（匿名类 / 局部类的构造器已经在上面的类比较里排除了）
            Some(target_name(target)?.1)
        }
    }
}
