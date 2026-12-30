//! 注解写在什么位置：被注解的东西对应 `@Target` 里的哪些 `ElementType`（JLS 9.6.4.1、9.7.4）。

use base_db::Db;
use hir::{AnnotationTargets as T, ClassId, Modifiers, TypeNs, TypeScope};
use syntax::ast::{self, AstNode};
use syntax::{SyntaxKind, SyntaxNode};

/// 一个注解所在的位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnotationSite {
    /// 适用位置（`@Target`）里有这些位之一的注解才能写在这里
    pub accepts: u16,
    /// 被注解的是什么已经确定。不确定的情形：类体里、语句开头的 `@`，后面那个声明可能
    /// 只是碰巧跟在后面（正在它前面写一个新声明）
    pub certain: bool,
}

impl AnnotationSite {
    fn new(accepts: u16, certain: bool) -> Option<AnnotationSite> {
        Some(AnnotationSite { accepts, certain })
    }
}

/// 声明处的注解若也能当类型注解，就也接受 `TYPE_USE`（JLS 9.7.4：声明有类型、或是类型声明 / 类型参数时）。
const DECL_TYPE_USE: u16 = T::TYPE_USE;

/// `ANNOTATION` 节点所在的位置。认不出来时（注解的参数里、残缺的代码）返回 `None`。
///
/// 限定类型（`@A Outer.Inner f`）上的注解能不能当类型注解要看 `Inner` 是不是 `static`，所以需要解析类型名。
pub fn annotation_site(
    db: &dyn Db,
    scope: &TypeScope,
    annotation: &SyntaxNode,
) -> Option<AnnotationSite> {
    debug_assert_eq!(annotation.kind(), SyntaxKind::ANNOTATION);
    let parent = annotation.parent()?;
    match parent.kind() {
        SyntaxKind::MODIFIER_LIST => {
            let owner = parent.parent()?;
            // 中间隔着类型参数不影响：`@TU <T> String m()` 注解的是返回类型。
            let admissible = declared_type(&owner)
                .is_none_or(|ty| admits_type_annotation(db, scope, &leading_segment(ty)));
            declaration_type_site(&owner, admissible)
        }
        SyntaxKind::ENUM_CONSTANT => AnnotationSite::new(T::FIELD | DECL_TYPE_USE, true),
        SyntaxKind::TYPE_PARAM => AnnotationSite::new(T::TYPE_PARAMETER | DECL_TYPE_USE, true),
        // The parser keeps annotations on trailing declarator dimensions,
        // varargs ellipses and new-array dimensions directly on their owner.
        // They are not declaration annotations.
        SyntaxKind::VARIABLE_DECLARATOR
        | SyntaxKind::PARAM
        | SyntaxKind::METHOD_DECL
        | SyntaxKind::ARRAY_CREATION_EXPR
            if parent
                .children_with_tokens()
                .skip_while(|e| e.as_node() != Some(annotation))
                .skip(1)
                .find(|e| !e.kind().is_trivia() && e.kind() != SyntaxKind::ANNOTATION)
                .is_some_and(|e| {
                    matches!(
                        e.kind(),
                        SyntaxKind::L_BRACK | SyntaxKind::ELLIPSIS | SyntaxKind::DIM_EXPR
                    )
                }) =>
        {
            AnnotationSite::new(T::TYPE_USE, true)
        }
        // 类型里面的注解：`List<@A String>`、`new @A Foo()`、`String @A []`
        SyntaxKind::CLASS_TYPE
        | SyntaxKind::PRIMITIVE_TYPE
        | SyntaxKind::ARRAY_TYPE
        | SyntaxKind::WILDCARD_TYPE => type_annotation_site(db, scope, annotation, &parent),
        _ => None,
    }
}

/// 类型位置上的注解。紧挨着声明类型开头写的注解（`<T> @A java.lang.String m()`）也写在那个声明上。
fn type_annotation_site(
    db: &dyn Db,
    scope: &TypeScope,
    annotation: &SyntaxNode,
    ty: &SyntaxNode,
) -> Option<AnnotationSite> {
    // 数组维度（`int @A []`）和通配符上的注解只能是类型注解
    if matches!(
        ty.kind(),
        SyntaxKind::ARRAY_TYPE | SyntaxKind::WILDCARD_TYPE
    ) {
        return AnnotationSite::new(T::TYPE_USE, true);
    }
    let admissible = admits_type_annotation(db, scope, ty);
    match declared_type_owner(ty).filter(|_| is_leading_annotation(annotation, ty)) {
        Some(owner) => declaration_type_site(&owner, admissible),
        None => AnnotationSite::new(if admissible { T::TYPE_USE } else { 0 }, true),
    }
}

/// 声明类型前面的位置：可以写声明注解，`admissible` 时还可以写类型注解。
fn declaration_type_site(owner: &SyntaxNode, admissible: bool) -> Option<AnnotationSite> {
    let mut site = declaration_site(owner)?;
    if !admissible {
        site.accepts &= !DECL_TYPE_USE;
    }
    Some(site)
}

/// 限定类型的这一段前面能不能写类型注解（JLS 9.7.4）：这一段得是类型而不是包，并且后面有几段，
/// 整个类型就得带着几层外层类的实例。最后一段总是可以；不能确定时当作不可以。
fn admits_type_annotation(db: &dyn Db, scope: &TypeScope, segment: &SyntaxNode) -> bool {
    let resolve = |ty: &SyntaxNode| match hir::resolve_type_path(
        db,
        scope,
        &ast::ClassType::cast(ty.clone())?.segments(),
    )? {
        TypeNs::Class(class) => Some(class),
        TypeNs::TypeParam(_) => None,
    };
    let Some((later, whole)) = segment
        .ancestors()
        .skip(1)
        .take_while(|n| n.kind() == SyntaxKind::CLASS_TYPE)
        .enumerate()
        .last()
    else {
        return true;
    };
    let (Some(_), Some(class)) = (resolve(segment), resolve(&whole)) else {
        return false;
    };
    match nesting_check(&whole) {
        // 和 javac 一样沿声明的外层类往外数，继承来的成员类也从声明它的类算起
        NestingCheck::Always => {
            std::iter::successors(Some(class), |&c| {
                is_inner_member(db, c)
                    .then(|| hir::outer_class(db, c))
                    .flatten()
            })
            .count()
                > later + 1
        }
        NestingCheck::PackageOnly => true,
        NestingCheck::Forbidden => false,
    }
}

/// 非静态的成员类。局部类、匿名类有没有外层实例要看它声明在哪里，不算在内。
fn is_inner_member(db: &dyn Db, class: ClassId) -> bool {
    hir::class_header(db, class).is_some_and(|data| {
        data.outer.is_some()
            && !data.flags.is_static()
            && !data.flags.contains(Modifiers::LOCAL_CLASS)
    })
}

/// javac 对限定类型里靠前的注解查到什么程度，取决于类型写在哪里。
enum NestingCheck {
    /// 后面的段是静态成员类时报错
    Always,
    /// 只有写在包名上才报错
    PackageOnly,
    /// 这里的类型不能写注解：类字面量、`permits`、记录模式
    Forbidden,
}

fn nesting_check(ty: &SyntaxNode) -> NestingCheck {
    let root = ty.ancestors().find(|n| match n.kind() {
        SyntaxKind::CLASS_TYPE
        | SyntaxKind::ARRAY_TYPE
        | SyntaxKind::WILDCARD_TYPE
        | SyntaxKind::UNION_TYPE
        | SyntaxKind::INTERSECTION_TYPE => false,
        SyntaxKind::TYPE_ARG_LIST => n
            .parent()
            .is_none_or(|p| p.kind() != SyntaxKind::CLASS_TYPE),
        _ => true,
    });
    match root.map(|n| n.kind()) {
        Some(
            SyntaxKind::METHOD_DECL
            | SyntaxKind::FIELD_DECL
            | SyntaxKind::LOCAL_VAR_DECL
            | SyntaxKind::PARAM
            | SyntaxKind::RESOURCE
            | SyntaxKind::TYPE_PATTERN
            | SyntaxKind::CAST_EXPR
            | SyntaxKind::INSTANCEOF_EXPR
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::ARRAY_CREATION_EXPR,
        ) => NestingCheck::Always,
        // `TYPE_ARG_LIST`：方法、构造器调用的类型实参
        Some(
            SyntaxKind::EXTENDS_CLAUSE
            | SyntaxKind::IMPLEMENTS_CLAUSE
            | SyntaxKind::THROWS_CLAUSE
            | SyntaxKind::TYPE_PARAM
            | SyntaxKind::TYPE_ARG_LIST
            | SyntaxKind::METHOD_REF,
        ) => NestingCheck::PackageOnly,
        _ => NestingCheck::Forbidden,
    }
}

/// 声明里写明的类型（返回类型、字段类型、局部变量类型、形参类型等）。
fn declared_type(owner: &SyntaxNode) -> Option<SyntaxNode> {
    owner.children().find(|c| {
        matches!(
            c.kind(),
            SyntaxKind::CLASS_TYPE
                | SyntaxKind::PRIMITIVE_TYPE
                | SyntaxKind::ARRAY_TYPE
                | SyntaxKind::WILDCARD_TYPE
        )
    })
}

/// 声明类型最左边的一段：`java.lang.String[]` 的 `java`。
fn leading_segment(mut ty: SyntaxNode) -> SyntaxNode {
    while matches!(ty.kind(), SyntaxKind::ARRAY_TYPE | SyntaxKind::CLASS_TYPE) {
        let Some(inner) = ty.children().find(|c| ast::Type::can_cast(c.kind())) else {
            break;
        };
        ty = inner;
    }
    ty
}

/// 注解是不是写在类型的最前面（`@A String` 里的 `@A`，不是 `String @A []` 里的）。
fn is_leading_annotation(annotation: &SyntaxNode, ty: &SyntaxNode) -> bool {
    !ty.children().any(|c| {
        matches!(c.kind(), SyntaxKind::NAME_REF | SyntaxKind::CLASS_TYPE)
            && c.text_range().start() < annotation.text_range().start()
    })
}

/// 注解所在类型属于哪个声明（返回类型、字段类型、局部变量类型、形参 / 模式类型）。
fn declared_type_owner(ty: &SyntaxNode) -> Option<SyntaxNode> {
    let mut top = ty.clone();
    while top
        .parent()
        .is_some_and(|p| matches!(p.kind(), SyntaxKind::ARRAY_TYPE | SyntaxKind::CLASS_TYPE))
    {
        top = top.parent()?;
    }
    let parent = top.parent()?;
    matches!(
        parent.kind(),
        SyntaxKind::METHOD_DECL
            | SyntaxKind::FIELD_DECL
            | SyntaxKind::LOCAL_VAR_DECL
            | SyntaxKind::PARAM
            | SyntaxKind::RESOURCE
            | SyntaxKind::TYPE_PATTERN
            | SyntaxKind::RECORD_PATTERN
    )
    .then_some(parent)
}

fn declaration_site(owner: &SyntaxNode) -> Option<AnnotationSite> {
    let top_level = || {
        owner
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::COMPILATION_UNIT)
    };
    match owner.kind() {
        SyntaxKind::CLASS_DECL
        | SyntaxKind::INTERFACE_DECL
        | SyntaxKind::ENUM_DECL
        | SyntaxKind::RECORD_DECL => AnnotationSite::new(T::TYPE | DECL_TYPE_USE, top_level()),
        SyntaxKind::ANNOTATION_TYPE_DECL => {
            AnnotationSite::new(T::TYPE | T::ANNOTATION_TYPE | DECL_TYPE_USE, top_level())
        }
        SyntaxKind::METHOD_DECL => {
            // 第一个类型子节点是返回类型；返回 void 的方法上不能写类型注解
            let returns_void = owner
                .children()
                .find(|c| {
                    matches!(
                        c.kind(),
                        SyntaxKind::PRIMITIVE_TYPE
                            | SyntaxKind::CLASS_TYPE
                            | SyntaxKind::ARRAY_TYPE
                    )
                })
                .is_some_and(|ty| {
                    ty.children_with_tokens()
                        .any(|c| c.kind() == SyntaxKind::VOID_KW)
                });
            let type_use = if returns_void { 0 } else { DECL_TYPE_USE };
            AnnotationSite::new(T::METHOD | type_use, false)
        }
        SyntaxKind::CONSTRUCTOR_DECL => AnnotationSite::new(T::CONSTRUCTOR | DECL_TYPE_USE, false),
        SyntaxKind::FIELD_DECL => AnnotationSite::new(T::FIELD | DECL_TYPE_USE, false),
        SyntaxKind::PARAM => param_site(owner),
        SyntaxKind::LOCAL_VAR_DECL => {
            // 语句开头的 `@`：也可能是在写一个局部类
            let for_init = owner
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::FOR_INIT);
            if for_init {
                AnnotationSite::new(T::LOCAL_VARIABLE | DECL_TYPE_USE, true)
            } else if owner.children().any(|c| {
                matches!(
                    c.kind(),
                    SyntaxKind::PRIMITIVE_TYPE | SyntaxKind::CLASS_TYPE | SyntaxKind::ARRAY_TYPE
                )
            }) {
                // 已经写全了类型和声明符：就是局部变量声明，不能再按“可能在建局部类”放过
                AnnotationSite::new(T::LOCAL_VARIABLE | DECL_TYPE_USE, true)
            } else {
                // 只有注解、类型还没写：保留 `TYPE`，免得正在写局部类时误报
                AnnotationSite::new(T::LOCAL_VARIABLE | T::TYPE | DECL_TYPE_USE, false)
            }
        }
        SyntaxKind::RESOURCE | SyntaxKind::TYPE_PATTERN | SyntaxKind::RECORD_PATTERN => {
            AnnotationSite::new(T::LOCAL_VARIABLE | DECL_TYPE_USE, true)
        }
        SyntaxKind::PACKAGE_DECL => AnnotationSite::new(T::PACKAGE, true),
        SyntaxKind::MODULE_DECL => AnnotationSite::new(T::MODULE, true),
        // 只写了修饰符、后面还没有声明
        SyntaxKind::ERROR => match owner.parent()?.kind() {
            SyntaxKind::CLASS_BODY => AnnotationSite::new(
                T::TYPE
                    | T::ANNOTATION_TYPE
                    | T::FIELD
                    | T::METHOD
                    | T::CONSTRUCTOR
                    | DECL_TYPE_USE,
                false,
            ),
            SyntaxKind::COMPILATION_UNIT => AnnotationSite::new(
                T::TYPE
                    | T::ANNOTATION_TYPE
                    | T::PACKAGE
                    | T::MODULE
                    // 紧凑源文件里顶层可以写方法和字段
                    | T::FIELD
                    | T::METHOD
                    | DECL_TYPE_USE,
                false,
            ),
            SyntaxKind::PARAM_LIST => param_site(owner),
            _ => None,
        },
        _ => None,
    }
}

/// 形参（或记录组件，或 lambda / catch / 增强 for 的形参）。
fn param_site(param: &SyntaxNode) -> Option<AnnotationSite> {
    // An explicit receiver parameter is not a formal parameter declaration
    // (JLS 8.4.1). Both `Type this` and `Outer Outer.this` allow only TYPE_USE.
    if param
        .children_with_tokens()
        .any(|e| e.kind() == SyntaxKind::THIS_KW)
    {
        return AnnotationSite::new(T::TYPE_USE, true);
    }
    let list = param.parent()?;
    let record_component = list.kind() == SyntaxKind::PARAM_LIST
        && list
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::RECORD_DECL);
    if record_component {
        // 记录组件上的注解会传到对应的字段、访问器和规范构造器的形参上
        return AnnotationSite::new(
            T::RECORD_COMPONENT | T::FIELD | T::METHOD | T::PARAMETER | DECL_TYPE_USE,
            true,
        );
    }
    // 增强 for 的变量是局部变量
    if list.kind() == SyntaxKind::FOREACH_STMT {
        return AnnotationSite::new(T::LOCAL_VARIABLE | DECL_TYPE_USE, true);
    }
    // catch 的形参：javac 按 PARAMETER / TYPE_USE 处理，不接受 LOCAL_VARIABLE
    if list.kind() == SyntaxKind::CATCH_CLAUSE {
        return AnnotationSite::new(T::PARAMETER | DECL_TYPE_USE, true);
    }
    AnnotationSite::new(T::PARAMETER | DECL_TYPE_USE, true)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base_db::{
        salsa::Setter, workspace, FileEntry, FileId, FileKind, FileSet, SourceFile, SourceRootKind,
    };

    use super::*;
    use crate::RootDatabase;

    /// `text` 是默认包里的 `B.java`，旁边有一个 `p.C`。
    fn site_of(text: &str, name: &str) -> Option<AnnotationSite> {
        let mut db = RootDatabase::new();
        let mut set = FileSet::default();
        let sources = [
            ("/B.java", text),
            ("/p/C.java", "package p; public class C {}"),
        ];
        let files = sources.iter().enumerate().map(|(idx, (path, content))| {
            let source = SourceFile::new(
                &db,
                FileId(idx as u32),
                Arc::from(*content),
                base_db::file_stem(path),
                base_db::file_dir(path),
                Arc::from(*content),
            );
            let kind = FileKind::Workspace {
                module: None,
                root: SourceRootKind::Main,
            };
            set.insert(FileId(idx as u32), FileEntry { source, kind });
            source
        });
        let file = files.collect::<Vec<_>>()[0];
        workspace(&db).set_files(&mut db).to(Arc::new(set));
        let root = base_db::parse(&db, file).syntax_node();
        let annotation = root
            .descendants()
            .filter_map(ast::Annotation::cast)
            .find(|a| a.name().is_some_and(|n| n.text() == name))
            .expect("找不到注解");
        let scope = hir::Semantics::new(&db).type_scope(file, annotation.syntax());
        annotation_site(&db, &scope, annotation.syntax())
    }

    /// 类型开头可以写声明注解；能不能写类型注解取决于限定名的第一段。前面有没有类型参数不影响。
    #[test]
    fn sites_of_type_positions() {
        let text = r#"
class B {
    @Simple int simple;
    @Qualified p.C qualified;
    @Outer Mid.Inner outer;
    @Static Mid.Nested nested;
    @Unknown missing.Name unknown;
    p.@Late C late;
    static void local() {
        class L { class I {} class S extends L {} }
        @LocalMember L.I member;
        @LocalOuter L.S.I outer;
    }
    int @Dim [] dims;
    <X> @Generic X genericReturn() { return null; }
    @Leading <X> X leading() { return null; }
    @LeadingVoid <X> void leadingVoid() {}
    @EscapedVoid <X> v\u006fid escapedVoid() {}
    @LeadingQualified <X> p.C leadingQualified() { return null; }
    <X> @AfterQualified p.C[] afterQualified() { return null; }
    <X> @AfterOuter Mid.Inner afterOuter() { return null; }
    java.util.List<@ArgQualified p.C> arg;
    @GenericCtor <X> B(X x) {}
    @Plain String plainReturn() { return null; }
}
class Mid {
    class Inner {}
    static class Nested {}
}
"#;
        let site = |name| site_of(text, name).unwrap();
        assert_eq!(site("Simple").accepts, T::FIELD | T::TYPE_USE);
        assert_eq!(site("Qualified").accepts, T::FIELD);
        assert_eq!(site("Outer").accepts, T::FIELD | T::TYPE_USE);
        assert_eq!(site("Static").accepts, T::FIELD);
        assert_eq!(site("LocalMember").accepts, T::LOCAL_VARIABLE | T::TYPE_USE);
        assert_eq!(site("LocalOuter").accepts, T::LOCAL_VARIABLE);
        assert_eq!(site("Unknown").accepts, T::FIELD);
        assert_eq!(
            site("Late"),
            AnnotationSite {
                accepts: T::TYPE_USE,
                certain: true
            }
        );
        assert_eq!(
            site("Dim"),
            AnnotationSite {
                accepts: T::TYPE_USE,
                certain: true
            }
        );
        assert_eq!(site("Generic").accepts, T::METHOD | T::TYPE_USE);
        assert_eq!(site("Leading").accepts, T::METHOD | T::TYPE_USE);
        assert_eq!(site("LeadingVoid").accepts, T::METHOD);
        assert_eq!(site("EscapedVoid").accepts, T::METHOD);
        assert_eq!(site("LeadingQualified").accepts, T::METHOD);
        assert_eq!(site("AfterQualified").accepts, T::METHOD);
        assert_eq!(site("AfterOuter").accepts, T::METHOD | T::TYPE_USE);
        assert_eq!(site("ArgQualified").accepts, 0);
        assert_eq!(site("GenericCtor").accepts, T::CONSTRUCTOR | T::TYPE_USE);
        assert_eq!(site("Plain").accepts, T::METHOD | T::TYPE_USE);
    }

    #[test]
    fn sites_of_declarations() {
        let text = r#"
@Top class A<@Tp T> {
    @Field int x;
    @Ctor A() {}
    @Void void f(@Param String s) {
        @Local int y = 0;
        @LocalClass class L {}
        try {} catch (@Catch RuntimeException e) {}
        for (@Each String e : list) {}
        List<@Use String> l;
    }
    @Ret String g() { return null; }
    @Nested class B {}
    record R(@Comp int a) {}
    enum E { @Const ONE }
    @Dangling
}
"#;
        let site = |name| site_of(text, name).unwrap();
        assert_eq!(
            site("Top"),
            AnnotationSite {
                accepts: T::TYPE | T::TYPE_USE,
                certain: true
            }
        );
        assert_eq!(site("Tp").accepts, T::TYPE_PARAMETER | T::TYPE_USE);
        assert_eq!(site("Field").accepts, T::FIELD | T::TYPE_USE);
        assert_eq!(site("Ctor").accepts, T::CONSTRUCTOR | T::TYPE_USE);
        assert_eq!(site("Void").accepts, T::METHOD);
        assert_eq!(site("Ret").accepts, T::METHOD | T::TYPE_USE);
        assert_eq!(
            site("Param"),
            AnnotationSite {
                accepts: T::PARAMETER | T::TYPE_USE,
                certain: true
            }
        );
        assert_eq!(site("Local").accepts, T::LOCAL_VARIABLE | T::TYPE_USE);
        assert_eq!(site("LocalClass").accepts, T::TYPE | T::TYPE_USE);
        assert_eq!(site("Each").accepts, T::LOCAL_VARIABLE | T::TYPE_USE);
        assert_eq!(site("Catch").accepts, T::PARAMETER | T::TYPE_USE);
        assert_eq!(
            site("Use"),
            AnnotationSite {
                accepts: T::TYPE_USE,
                certain: true
            }
        );
        assert!(!site("Nested").certain);
        assert!(site("Comp").accepts & T::RECORD_COMPONENT != 0);
        assert_eq!(site("Const").accepts, T::FIELD | T::TYPE_USE);
        assert!(!site("Dangling").certain);
    }
}
