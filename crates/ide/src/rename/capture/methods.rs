//! 改名后不带限定的方法调用会找到别的类的方法的地方。
//!
//! 不带限定的调用只看从内到外第一个有同名方法的类（JLS 15.12.1），参数对不上也不再往外找：
//! 内部类里有 `go()` 时，把外层类的 `run(int)` 改名为 `go`，内部类里的 `run(1)` 就编译不过；
//! 签名一样时则悄悄换了调用的方法。静态导入的方法也一样：单个导入挡住按需导入。这些调用写成 `Outer.this.go(1)` 或 `Outer.go(1)`；写不出
//! 限定的（例如外层是匿名类）拒绝改名。

use super::*;
use hir::MethodId;
use ide_db::search::files_naming;

/// 把覆写族 `family` 改名为 `new_name` 时要加限定的调用：对族里方法的，以及会被它们截住的、
/// 对别的同名方法的。`references` 是要改成新名字的地方。有调用写不出限定时返回错误信息。
pub(in crate::rename) fn method_rename(
    db: &dyn Db,
    window: WindowScope,
    family: &[MethodId],
    references: &[(FileId, TextRange, String)],
    old_name: &str,
    new_name: &str,
) -> Result<Qualified, String> {
    let sema = Semantics::new(db);
    let family: FxHashSet<MethodId> = family.iter().copied().collect();
    // 对别的同名方法的调用只会被看得到族里方法的类体或静态导入截住
    let naming: Vec<SourceFile> = files_naming(db, &[Name::new(new_name)])
        .into_iter()
        .filter(|file| window.has_file(db, file.file_id(db)))
        .collect();
    let mut calls: Vec<(SourceFile, ast::NameRef, &str)> = Vec::new();
    if !naming.is_empty() {
        let seeing = files_seeing(db, window, &family);
        let is_static = family
            .iter()
            .any(|m| hir::method_flags(db, *m).is_some_and(|flags| flags.is_static()));
        for file in naming {
            let imports = || hir::file_scope(db, file).static_imports().next().is_some();
            if seeing.contains(&file) || is_static && imports() {
                let root = base_db::parse(db, file).syntax_node();
                calls.extend(
                    unqualified_calls(&root, new_name).map(|name_ref| (file, name_ref, new_name)),
                );
            }
        }
    }
    calls.extend(references.iter().filter_map(|(file_id, range, _)| {
        let file = base_db::source_file(db, *file_id)?;
        let name_ref = base_db::parse(db, file)
            .syntax_node()
            .covering_element(*range)
            .ancestors()
            .find_map(ast::NameRef::cast)
            .filter(|n| n.syntax().text_range() == *range && is_unqualified_call(n))?;
        Some((file, name_ref, old_name))
    }));

    let mut res = Vec::new();
    for (file, name_ref, name) in calls {
        let node = name_ref.syntax();
        let method = match sema.classify_name_ref(file, &name_ref) {
            Some(Definition::Method(method)) if name == new_name || family.contains(&method) => {
                Some(method)
            }
            // 菱形匿名类自己声明的方法
            Some(Definition::Local(_)) if name == new_name => None,
            _ => continue,
        };
        let mut captured = false;
        let mut owner = None;
        for body in enclosing_bodies(&sema, file, node) {
            if body.sees_method(db, file, name, |_| true) {
                owner = Some(body);
                break;
            }
            captured |= body.sees_method(db, file, new_name, |_| true)
                || body.sees_method(db, file, old_name, |m| {
                    m.is_some_and(|m| family.contains(&m))
                });
        }
        if let (None, Some(method)) = (&owner, method) {
            captured |=
                static_import_changes(db, file, method, &family, name, (old_name, new_name));
        }
        if captured {
            let text = method
                .and_then(|method| qualifier(&sema, file, node, method, owner.as_ref()))
                .map(|qualifier| format!("{qualifier}.{new_name}"))
                .ok_or_else(|| captured_error(new_name))?;
            res.push((file.file_id(db), node.text_range(), text));
        }
    }
    Ok(res)
}

/// 声明 `family` 里方法的类和它们的子类（含菱形匿名类）所在的文件。
fn files_seeing(
    db: &dyn Db,
    window: WindowScope,
    family: &FxHashSet<MethodId>,
) -> FxHashSet<SourceFile> {
    let classes: FxHashSet<ClassId> = family.iter().map(|m| m.class).collect();
    let diamonds = find_diamond_anonymous(db, window, &[], |sup| {
        classes.iter().any(|class| is_subclass_of(db, sup, *class))
    });
    classes
        .iter()
        .flat_map(|class| std::iter::once(*class).chain(all_subclasses(db, window, *class)))
        .filter_map(|class| Some(Definition::Class(class).source(db)?.file))
        .chain(diamonds.into_iter().map(|(file, _)| file))
        .collect()
}

/// 通过静态导入找到 `method` 的调用 `name(…)`，改名后按 `new_name` 找到的是不是还有别的类的
/// 方法，或者找不到 `method` 了。单个导入带进来的方法挡住按需导入的。
fn static_import_changes(
    db: &dyn Db,
    file: SourceFile,
    method: MethodId,
    family: &FxHashSet<MethodId>,
    name: &str,
    (old_name, new_name): (&str, &str),
) -> bool {
    let platform = Platform::of_file(db, file);
    let scope = hir::file_scope(db, file);
    let visible = |renamed: bool| {
        let (mut single, mut on_demand) = (FxHashSet::default(), FxHashSet::default());
        for import in scope.static_imports() {
            let class_path = match import.segments.split_last() {
                _ if import.is_on_demand => &import.segments[..],
                Some((last, prefix)) if *last == *name => prefix,
                Some((last, prefix)) if renamed && (*last == *old_name || *last == *new_name) => {
                    prefix
                }
                _ => continue,
            };
            let Some(class) = hir::resolve_qualified_class_visible(db, file, class_path)
                .or_else(|| hir::resolve_qualified_class(db, platform, class_path))
            else {
                continue;
            };
            let mut found: Vec<MethodId> = Vec::new();
            if renamed {
                let members = static_methods(db, file, class, old_name);
                found.extend(members.into_iter().filter(|m| family.contains(m)));
                let imports_new = import.is_on_demand
                    || !found.is_empty()
                    || import
                        .segments
                        .last()
                        .is_some_and(|last| *last == *new_name);
                if imports_new {
                    let members = static_methods(db, file, class, new_name);
                    found.extend(members);
                }
            } else {
                found = static_methods(db, file, class, name);
            }
            if import.is_on_demand {
                on_demand.extend(found);
            } else {
                single.extend(found);
            }
        }
        if single.is_empty() {
            on_demand
        } else {
            single
        }
    };
    let before = visible(false);
    let after = visible(true);
    !after.contains(&method)
        || after
            .iter()
            .any(|m| m.class != method.class && !before.contains(m))
}

/// `file` 里的静态导入能从 `imported` 带进来的方法 `name`。
fn static_methods(db: &dyn Db, file: SourceFile, imported: ClassId, name: &str) -> Vec<MethodId> {
    let scope = hir::file_scope(db, file);
    std::iter::once(imported)
        .chain(hir::all_supers(db, imported).iter().copied())
        .filter_map(|class| Some((class, class_data(db, class)?)))
        // 接口的静态方法不继承
        .filter(|(class, data)| *class == imported || data.kind != ClassKind::Interface)
        .flat_map(|(class, data)| {
            data.methods_named(name)
                .filter(|(_, m)| {
                    m.flags.is_static()
                        && match m.flags.visibility() {
                            Visibility::Private => false,
                            Visibility::Package => data.package() == scope.package(),
                            _ => true,
                        }
                })
                .map(|(idx, _)| MethodId { class, idx })
                .collect::<Vec<_>>()
        })
        .collect()
}

impl Body {
    /// 类体里不带限定的调用 `name(…)` 是否在这一层找得到 `accept` 的方法：自己声明的或继承来的。
    /// `outer.new Inner<>() { ... }` 自己声明的方法没有登记，对 `accept` 是 `None`。
    fn sees_method(
        &self,
        db: &dyn Db,
        file: SourceFile,
        name: &str,
        accept: impl Fn(Option<MethodId>) -> bool,
    ) -> bool {
        let declared = self.diamond
            && self
                .node
                .children()
                .filter_map(ast::MethodDecl::cast)
                .any(|m| m.name().is_some_and(|n| n.text() == name));
        if declared && accept(None) {
            return true;
        }
        let Some(class) = self.class else {
            return false;
        };
        std::iter::once(class)
            .chain(hir::all_supers(db, class).iter().copied())
            .any(|declaring| {
                class_data(db, declaring).is_some_and(|data| {
                    data.methods_named(name).any(|(idx, method)| {
                        !method.is_constructor
                            && accept(Some(MethodId {
                                class: declaring,
                                idx,
                            }))
                            && (declaring == class && !self.diamond
                                || self.inherits_method(db, file, declaring, method.flags))
                    })
                })
            })
    }

    /// 父类型 `declaring` 里修饰符为 `flags` 的方法能不能继承到这个类里。
    fn inherits_method(
        &self,
        db: &dyn Db,
        file: SourceFile,
        declaring: ClassId,
        flags: Modifiers,
    ) -> bool {
        let Some(data) = class_data(db, declaring) else {
            return false;
        };
        if flags.is_static() && data.kind == ClassKind::Interface {
            return false;
        }
        match flags.visibility() {
            Visibility::Private => false,
            // 中间隔了别的包的类就继承不下来
            Visibility::Package => {
                let same_package = |class: ClassId| {
                    class_data(db, class).is_some_and(|c| c.package() == data.package())
                };
                hir::file_scope(db, file).package() == data.package()
                    && self.class.is_some_and(|class| {
                        same_package(class)
                            && hir::all_supers(db, class)
                                .iter()
                                .all(|c| !is_subclass_of(db, *c, declaring) || same_package(*c))
                    })
            }
            _ => true,
        }
    }
}

/// 限定调用用的 `Outer.this`、`Outer`、`lib.Tools`。`owner`：调用原来在哪个类里找到 `method`，
/// 静态导入的为 `None`。写不出来时为 `None`。
fn qualifier(
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    method: MethodId,
    owner: Option<&Body>,
) -> Option<String> {
    let db = sema.db;
    let owner_name = owner
        .filter(|body| !body.diamond)
        .and_then(|body| simple_type_name(sema, file, node, body.class?));
    if !hir::method_flags(db, method).is_some_and(|flags| flags.is_static()) {
        return owner_name.map(|name| format!("{name}.this"));
    }
    // 公开的类可以把包私有父类的静态方法带进来，那个父类的名字在这里用不了
    let from = enclosing_bodies(sema, file, node)
        .filter(|body| !body.diamond)
        .find_map(|body| body.class);
    let accessible = class_data(db, method.class)
        .is_some_and(|data| hir::is_accessible(db, data.flags, method.class, from));
    let declaring = || {
        [
            simple_type_name(sema, file, node, method.class),
            full_name(sema, file, node, method.class),
        ]
    };
    owner_name
        .into_iter()
        .chain(accessible.then(declaring).into_iter().flatten().flatten())
        .find(|text| !is_obscured(sema, file, node, text.split('.').next().unwrap_or(text)))
}

/// `class` 的全限定名。第一段在 `node` 处指别的类时写不了（JLS 6.4.2：类型遮住同名的包）。
fn full_name(
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    class: ClassId,
) -> Option<String> {
    let db = sema.db;
    let full = full_type_name(db, class)?;
    let first = full.split('.').next()?;
    let in_package = !class_data(db, class)?.package().is_empty();
    match resolve_simple_type(db, &sema.type_scope(file, node), first) {
        None => true,
        Some(TypeNs::Class(found)) => !in_package && found.qualified_name(db) == first,
        Some(_) => false,
    }
    .then_some(full)
}

/// `node` 处的表达式里 `name` 是不是变量：它会遮住同名的类型和包（JLS 6.4.2）。
fn is_obscured(sema: &Semantics<'_>, file: SourceFile, node: &SyntaxNode, name: &str) -> bool {
    let db = sema.db;
    let is_imported = || {
        hir::file_scope(db, file).static_imports().any(|import| {
            !import.is_on_demand && import.segments.last().is_some_and(|last| *last == *name)
        })
    };
    enclosing_bodies(sema, file, node).any(|body| {
        body.diamond_declares(name) || !matches!(body.field(db, name), InheritedField::None)
    }) || local_scopes(sema, file, name)
        .iter()
        .any(|(_, scope)| scope.contains_range(node.text_range()))
        || is_imported()
}

fn unqualified_calls<'a>(
    node: &SyntaxNode,
    name: &'a str,
) -> impl Iterator<Item = ast::NameRef> + use<'a> {
    node.descendants()
        .filter_map(ast::NameRef::cast)
        .filter(move |name_ref| name_ref.text() == name && is_unqualified_call(name_ref))
}

fn is_unqualified_call(name_ref: &ast::NameRef) -> bool {
    name_ref
        .syntax()
        .parent()
        .and_then(ast::MethodCall::cast)
        .is_some_and(|call| call.receiver().is_none())
}
