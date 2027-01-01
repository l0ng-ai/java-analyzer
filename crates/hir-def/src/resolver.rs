//! 类型名字解析（JLS §6.4.1、§6.5）。
//!
//! 简单名的查找顺序：
//! 1. 方法的类型参数；
//! 2. 由内到外每一层类的类型参数、成员类型（含继承来的）；
//! 3. 单类型 import；
//! 4. 同一文件的顶层类型、同包类型；
//! 5. 按需 import（`import a.b.*`，含隐式的 `java.lang.*`）；
//! 6. 模块导入。

use std::sync::Arc;

use base_db::{workspace, Db, SourceFile};
use rustc_hash::FxHashSet;
use smol_str::SmolStr;

use crate::{
    data::{ClassId, DeclIdx, GenericOwner, MethodId, Name, TypeParamId, TypeRef},
    index::{
        class_decl_file, class_in_file, class_in_origin, class_origin, direct_supers, item_tree,
        lookup_any_class, lookup_class, nested_class, nested_class_or_stray, sibling_class,
        ClassOrigin,
    },
    platform::Platform,
    signatures::{class_header, file_scope, method_type_param, ClassHeader, FileScope},
    visibility::{
        borrowed_class, borrows_sources, lookup_class_from, lookup_class_from_output,
        module_of_output, sees_class,
    },
};

/// 解析类型名时所处的位置。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TypeScope {
    pub file: Option<SourceFile>,
    pub class: Option<ClassId>,
    pub method: Option<MethodId>,
    /// 正在解析 `class` 自己的头部（extends / implements / 类型参数约束）。
    /// 此时 `class` 自身的成员类型不在作用域内，否则会循环依赖。
    pub in_class_header: bool,
    /// 名字出现的位置对应到声明下标的界限（不含）：局部类的声明下标小于它、声明它的块又还没有
    /// 结束时可见（JLS §6.3，局部类只在声明之后、块结束之前可见）。`None` 表示名字不在体里
    /// （成员的签名），看不到这个体里的局部类。
    pub decl_limit: Option<DeclIdx>,
    /// 解析的是注解的名字：看不到 Lombok 生成的成员类型。Lombok 处理注解时它们还不存在，
    /// 构建器叫 `Builder` 时类体里的 `@Builder.Default` 仍然是 import 进来的注解。
    pub annotation_name: bool,
}

impl TypeScope {
    pub fn file(file: SourceFile) -> TypeScope {
        TypeScope {
            file: Some(file),
            class: None,
            method: None,
            in_class_header: false,
            decl_limit: None,
            annotation_name: false,
        }
    }

    pub fn class(db: &dyn Db, class: ClassId) -> TypeScope {
        TypeScope {
            file: class_decl_file(db, class),
            class: Some(class),
            method: None,
            in_class_header: false,
            decl_limit: None,
            annotation_name: false,
        }
    }

    pub fn class_header(db: &dyn Db, class: ClassId) -> TypeScope {
        match class_header(db, class) {
            Some(header) => TypeScope::header_of(db, class, &header),
            None => TypeScope {
                in_class_header: true,
                ..TypeScope::class(db, class)
            },
        }
    }

    /// 同 [`Self::class_header`]，已经取到类的头部时用。
    pub(crate) fn header_of(db: &dyn Db, class: ClassId, header: &ClassHeader) -> TypeScope {
        // 局部类的头部只能看到在它之前声明的局部类（以及它自己）：拿类声明自己的下标当界限，
        // `class A extends B { } class B { }` 里的 B 就不可见（javac: cannot find symbol）。
        TypeScope {
            decl_limit: header.decl.map(|decl| decl + 1),
            in_class_header: true,
            ..TypeScope::class(db, class)
        }
    }

    pub fn method(db: &dyn Db, method: MethodId) -> TypeScope {
        TypeScope {
            method: Some(method),
            ..TypeScope::class(db, method.class)
        }
    }

    /// 这个位置上的代码的平台：所在的文件，没有文件时是所在类的声明。
    pub fn platform(&self, db: &dyn Db) -> Platform {
        match (self.file, self.class) {
            (Some(file), _) => Platform::of_file(db, file),
            (None, Some(class)) => Platform::of_class(db, class),
            (None, None) => Platform::of_workspace(db),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TypeNs {
    Class(ClassId),
    TypeParam(TypeParamId),
}

/// `class` 的成员类型 `name`：先看自己声明的，再看继承来的。
///
/// 名字在这里找不到还能去别处找时用 [`own_member_type`]。
pub fn member_type(db: &dyn Db, class: ClassId, name: &str) -> Option<ClassId> {
    let found = find_member_type(db, class, name);
    found.own.or(found.stray)
}

/// 和 [`member_type`] 相同，但不要别的版本的库里的：那一份要等名字在别处都找不到时才用。
pub fn own_member_type(db: &dyn Db, class: ClassId, name: &str) -> Option<ClassId> {
    find_member_type(db, class, name).own
}

#[derive(Default)]
struct MemberType {
    own: Option<ClassId>,
    /// 沿途遇到的第一个别的版本的库里的成员类型（见 [`nested_class_or_stray`]）
    stray: Option<ClassId>,
}

fn find_member_type(db: &dyn Db, class: ClassId, name: &str) -> MemberType {
    let mut result = MemberType::default();
    match nested_class_or_stray(db, class, name) {
        Some((found, false)) => {
            result.own = Some(found);
            return result;
        }
        Some((found, true)) => result.stray = Some(found),
        None => {}
    }
    let mut seen = FxHashSet::default();
    seen.insert(class);
    let package = class_header(db, class).map(|data| SmolStr::new(data.package()));
    result.own = direct_supers(db, class).iter().find_map(|sup| {
        let stray = &mut result.stray;
        inherited_member_type(db, *sup, name, package.as_deref(), true, &mut seen, stray)
    });
    result
}

/// 包 `package` 里的子类能从 `class` 继承到的成员类型 `name`。`same_package`：子类和 `class` 之间的
/// 父类型都在这个包里；中间隔着别的包的类时，包私有的成员类型传不下来。
///
/// 父类型自己声明了同名的成员类型时，它隐藏更上层的同名类型：如果这个声明继承不到（私有的，
/// 或者包私有而子类在别的包），沿这条路径就什么也继承不到（`WeakHashMap` 的私有 `Entry`
/// 挡住了 `Map.Entry`）。
fn inherited_member_type(
    db: &dyn Db,
    class: ClassId,
    name: &str,
    package: Option<&str>,
    same_package: bool,
    seen: &mut FxHashSet<ClassId>,
    stray: &mut Option<ClassId>,
) -> Option<ClassId> {
    if !seen.insert(class) {
        return None;
    }
    let same_package = same_package
        && package.is_none_or(|package| {
            class_header(db, class).is_none_or(|data| data.package() == package)
        });
    if let Some((found, other_version)) = nested_class_or_stray(db, class, name) {
        let hidden = class_header(db, found).is_some_and(|data| match data.flags.visibility() {
            crate::Visibility::Private => true,
            crate::Visibility::Package => !same_package,
            _ => false,
        });
        if !other_version {
            return (!hidden).then_some(found);
        }
        if !hidden {
            stray.get_or_insert(found);
        }
    }
    direct_supers(db, class)
        .iter()
        .find_map(|sup| inherited_member_type(db, *sup, name, package, same_package, seen, stray))
}

/// 只在类型参数里找（方法的 → 各层类的）。
pub fn resolve_type_param(db: &dyn Db, scope: &TypeScope, name: &str) -> Option<TypeParamId> {
    if let Some(method) = scope.method {
        if let Some(idx) = method_type_param(db, method, name) {
            return Some(TypeParamId {
                owner: GenericOwner::Method(method),
                idx,
            });
        }
    }
    let mut current = scope.class;
    while let Some(class) = current {
        let data = class_header(db, class)?;
        if let Some(idx) = data.type_params.iter().position(|p| p.name == name) {
            return Some(TypeParamId {
                owner: GenericOwner::Class(class),
                idx: idx as u32,
            });
        }
        if data.flags.contains(crate::Modifiers::LOCAL_CLASS) {
            let found = local_class_owner(db, class)
                .and_then(|(outer, owner)| owner_method_type_param(db, outer, owner, name));
            if found.is_some() {
                return found;
            }
        }
        current = data
            .outer
            .as_deref()
            .and_then(|outer| sibling_class(db, class, outer));
    }
    None
}

/// 文件里的局部类和匿名类。声明下标用来判断声明顺序，不存位置。
#[derive(Clone, PartialEq, Eq, Debug)]
struct LocalClassInfo {
    name: Name,
    binary_name: SmolStr,
    outer: SmolStr,
    owner: Option<u32>,
    /// 类型声明节点
    decl: DeclIdx,
    scope_end: DeclIdx,
}

#[salsa::tracked(returns(clone))]
fn file_local_classes(db: &dyn Db, file: SourceFile) -> Arc<Vec<LocalClassInfo>> {
    Arc::new(
        item_tree(db, file)
            .local_classes
            .iter()
            .map(|l| LocalClassInfo {
                name: l.name.clone(),
                binary_name: l.binary_name.clone(),
                outer: l.outer.clone(),
                owner: l.owner,
                decl: l.decl,
                scope_end: l.scope_end,
            })
            .collect(),
    )
}

/// `outer` 的成员 `owner`（方法下标；`None` 是字段初始化式和初始化块）里声明的局部类 `name`。
///
/// `limit` 是名字出现的位置对应的声明下标界限：只找声明在名字之前、块又包着名字的局部类。
/// 不可见的局部类不挡外层同名的类型，所以这里只是跳过、继续往外找。
fn local_class_in(
    db: &dyn Db,
    outer: ClassId,
    owner: Option<u32>,
    name: &str,
    limit: DeclIdx,
) -> Option<ClassId> {
    let file = class_decl_file(db, outer)?;
    let locals = file_local_classes(db, file);
    if locals.is_empty() {
        return None;
    }
    let outer_name = outer.binary_name(db);
    locals
        .iter()
        .filter(|l| l.decl < limit && limit <= l.scope_end)
        .find(|l| l.outer == outer_name && l.owner == owner && l.name == name)
        .map(|l| class_in_file(db, file, &l.binary_name))
}

/// 文件里是否有同名的局部类声明在 `scope` 的位置之后：名字解析不到时用它区分
/// "前向引用局部类"和真正不存在的名字。所在的体里前面已经声明过一个（它的块已经结束）时不下
/// 结论：这个名字也可能是作用域里没有的成员类型（记录头部、没有登记成类的匿名类）。
pub fn local_class_declared_later(db: &dyn Db, scope: &TypeScope, name: &str) -> bool {
    let (Some(file), Some(limit)) = (scope.file, scope.decl_limit) else {
        return false;
    };
    let locals = file_local_classes(db, file);
    if !locals.iter().any(|l| l.name == name && l.decl >= limit) {
        return false;
    }
    let declared_before = |outer: ClassId, owner: Option<u32>| {
        locals.iter().any(|l| {
            l.name == name && l.decl < limit && l.owner == owner && l.outer == outer.binary_name(db)
        })
    };
    let owner = |class| scope.method.filter(|m| m.class == class).map(|m| m.idx);
    let mut bodies = scope
        .class
        .map(|class| (class, owner(class)))
        .into_iter()
        .chain(
            std::iter::successors(scope.class, |class| crate::outer_class(db, *class))
                .filter_map(|class| local_class_owner(db, class)),
        );
    !bodies.any(|(outer, owner)| declared_before(outer, owner))
}

/// 局部类（含匿名类）声明在哪里：`(直接外层的类, 所在方法的下标)`；在字段初始化式、
/// 初始化块里时方法下标为 `None`。
pub fn local_class_owner(db: &dyn Db, class: ClassId) -> Option<(ClassId, Option<u32>)> {
    let file = class_decl_file(db, class)?;
    let binary = class.binary_name(db);
    let locals = file_local_classes(db, file);
    let info = locals.iter().find(|l| l.binary_name == binary)?;
    Some((class_in_file(db, file, &info.outer), info.owner))
}

/// 局部类 `class` 所在的方法的类型参数 `name`（`<T> void m() { class L { T t; } }`）。
fn owner_method_type_param(
    db: &dyn Db,
    outer: ClassId,
    owner: Option<u32>,
    name: &str,
) -> Option<TypeParamId> {
    let method = MethodId {
        class: outer,
        idx: owner?,
    };
    let idx = method_type_param(db, method, name)?;
    Some(TypeParamId {
        owner: GenericOwner::Method(method),
        idx,
    })
}

/// 解析一个简单类型名。
pub fn resolve_simple_type(db: &dyn Db, scope: &TypeScope, name: &str) -> Option<TypeNs> {
    resolve_simple_type_with(db, scope, None, name)
}

/// `own`：已经取到的 `scope.class` 的头部，不必再查。
fn resolve_simple_type_with(
    db: &dyn Db,
    scope: &TypeScope,
    mut own: Option<&ClassHeader>,
    name: &str,
) -> Option<TypeNs> {
    if let Some(method) = scope.method {
        if let Some(idx) = method_type_param(db, method, name) {
            return Some(TypeNs::TypeParam(TypeParamId {
                owner: GenericOwner::Method(method),
                idx,
            }));
        }
    }

    // 当前体里声明的局部类遮蔽外层的同名类型
    if let (Some(class), Some(limit)) = (scope.class, scope.decl_limit) {
        let owner = scope.method.filter(|m| m.class == class).map(|m| m.idx);
        if let Some(found) = local_class_in(db, class, owner, name, limit) {
            return Some(TypeNs::Class(found));
        }
    }

    // 别的版本的库里的同名成员类型，或者静态导入指名、这里却访问不到的：每一步都找不到时才用
    let mut stray = None;
    let mut current = scope.class;
    let mut depth = 0;
    while let Some(class) = current {
        let Some(data) = own.take().cloned().or_else(|| class_header(db, class)) else {
            break;
        };
        let hidden = |found: ClassId| {
            scope.annotation_name
                && class_header(db, found)
                    .is_some_and(|data| data.flags.contains(crate::Modifiers::SYNTHETIC))
        };
        let param = data.type_params.iter().position(|p| p.name == name);
        // 同名的成员类型和类型参数谁优先（JLS §6.4.1，类头里按 javac 的查找顺序）：
        // 类体里，直接声明的成员类型 > 类型参数 > 继承来的成员类型；
        // 类头里，类自己的成员类型看不到，直接外层类的成员类型（含继承来的）> 类型参数，再往外反过来
        let found = match (scope.in_class_header, depth) {
            (true, 0) => MemberType::default(),
            (true, 1) => find_member_type(db, class, name),
            (true, _) if param.is_some() => MemberType::default(),
            (false, _) if param.is_some() => MemberType {
                own: nested_class_or_stray(db, class, name)
                    .and_then(|(found, stray)| (!stray).then_some(found)),
                stray: None,
            },
            _ => find_member_type(db, class, name),
        };
        if let Some(found) = found.own.filter(|found| !hidden(*found)) {
            return Some(TypeNs::Class(found));
        }
        if let Some(idx) = param {
            return Some(TypeNs::TypeParam(TypeParamId {
                owner: GenericOwner::Class(class),
                idx: idx as u32,
            }));
        }
        stray = stray.or(found.stray.filter(|found| !hidden(*found)));
        // 局部类：和它声明在同一个体里的局部类（包括它自己），然后是所在方法的类型参数
        if data.flags.contains(crate::Modifiers::LOCAL_CLASS) {
            if let Some((outer, owner)) = local_class_owner(db, class) {
                // 类体里的任何位置看到的都是声明这个类的地方可见的局部类
                let found = data
                    .decl
                    .and_then(|decl| local_class_in(db, outer, owner, name, decl + 1));
                if let Some(found) = found {
                    return Some(TypeNs::Class(found));
                }
                if let Some(param) = owner_method_type_param(db, outer, owner, name) {
                    return Some(TypeNs::TypeParam(param));
                }
            }
        }
        current = data
            .outer
            .as_deref()
            .and_then(|outer| sibling_class(db, class, outer));
        depth += 1;
    }

    if let Some(file) = scope.file {
        if let Some(found) = resolve_in_file(db, file, name, &mut stray) {
            return Some(TypeNs::Class(found));
        }
    } else if scope.class.is_none() {
        return lookup_class(db, scope.platform(db), &format!("java/lang/{name}"))
            .map(TypeNs::Class);
    }
    stray.map(TypeNs::Class)
}

/// 按文件的 import、所在的包、`java.lang` 和模块导入解析简单类名。
/// 每一步只接受这个文件看得到的类（模块依赖之外的类、主代码里的测试类都看不到），看不到时继续往后找；
/// 同名的类有多份时取这个文件看得到的、按类路径顺序最靠前的那一份。
///
/// 只读文件的 [`file_scope`]：改成员的签名、新增成员都不影响这里的结果。
fn resolve_in_file(
    db: &dyn Db,
    file: SourceFile,
    name: &str,
    stray: &mut Option<ClassId>,
) -> Option<ClassId> {
    let scope = file_scope(db, file);

    for import in scope.imports().iter().filter(|i| !i.is_on_demand) {
        if import.segments.last().is_some_and(|last| last == name) {
            let found = if import.is_static {
                let (_, qualifier) = import.segments.split_last()?;
                resolve_import_class_visible(db, file, qualifier).and_then(|class| {
                    let found = find_member_type(db, class, name);
                    let imported =
                        (found.own).filter(|found| is_importable(db, &scope, *found, true));
                    if imported.is_none() {
                        // 访问不到的没有被带进来，但别处都没有时名字指的就是它
                        *stray = stray.or(found.own.or(found.stray).filter(|found| {
                            class_header(db, *found).is_none_or(|data| data.flags.is_static())
                        }));
                    }
                    imported
                })
            } else {
                resolve_import_class_visible(db, file, &import.segments)
            };
            if found.is_some() {
                return found;
            }
        }
    }

    // 紧凑源文件的隐式类不能按名字引用
    let implicit = |flags: crate::Modifiers| flags.contains(crate::Modifiers::IMPLICIT_CLASS);
    if let Some((_, binary_name)) = scope.top_level().find(|(n, _)| *n == name) {
        return Some(class_in_file(db, file, binary_name));
    }

    let in_package = if scope.package().is_empty() {
        name.to_owned()
    } else {
        format!("{}/{}", scope.package(), name)
    };
    if let Some(found) = lookup_class_from(db, Some(file), &in_package)
        .filter(|found| class_header(db, *found).is_none_or(|data| !implicit(data.flags)))
    {
        return Some(found);
    }

    let (candidates, strays) = on_demand_imports(db, file, name);
    match candidates.as_slice() {
        [single] => return Some(*single),
        [] => {}
        _ => return None,
    }
    if let [single] = strays.as_slice() {
        stray.get_or_insert(*single);
    }

    // 模块导入的优先级最低；两个模块导入带进同名的类时有歧义，不选
    match crate::modules::module_import_candidates(db, file, name).as_slice() {
        [single] => Some(*single),
        _ => None,
    }
}

/// 导入能不能带进成员类型 `found`：要能从这个文件访问；静态导入只带进静态的，非静态的要靠外层实例。
/// 类路径已登记的类可能读不到 class 文件；没有头部时保留候选，避免误报类型不存在。
fn is_importable(db: &dyn Db, scope: &FileScope, found: ClassId, is_static: bool) -> bool {
    class_header(db, found).is_none_or(|data| {
        (!is_static || data.flags.is_static())
            && match data.flags.visibility() {
                crate::Visibility::Public => true,
                crate::Visibility::Private => false,
                _ => data.package() == scope.package(),
            }
    })
}

/// 按需导入（含隐式的 java.lang.*）带进的可访问类型；重复导入同一个类型不产生歧义。
pub fn on_demand_import_candidates(db: &dyn Db, file: SourceFile, name: &str) -> Vec<ClassId> {
    let (candidates, strays) = on_demand_imports(db, file, name);
    if candidates.is_empty() {
        strays
    } else {
        candidates
    }
}

/// [`on_demand_import_candidates`] 和别的版本的库里的同名成员类型。
fn on_demand_imports(db: &dyn Db, file: SourceFile, name: &str) -> (Vec<ClassId>, Vec<ClassId>) {
    let scope = file_scope(db, file);
    let mut candidates = Vec::new();
    let mut strays = Vec::new();
    for import in scope.imports().iter().filter(|i| i.is_on_demand) {
        let found = if !import.is_static {
            let package = import.segments.join("/");
            // 按需 import 只带进别的包里的 public 类（`java.io.*` 不会带进包私有的 `java.io.FileSystem`）
            lookup_class_from(db, Some(file), &format!("{package}/{name}"))
        } else {
            None
        };
        // `import a.b.Outer.*` / `import static a.b.Outer.*` 都能带进成员类型。
        // 和 javac 一致：非静态的只带进 `Outer` 自己声明的，静态的还包括继承来的。
        let found = match found {
            Some(_) => MemberType {
                own: found,
                stray: None,
            },
            None => match resolve_import_class_visible(db, file, &import.segments) {
                Some(outer) if import.is_static => find_member_type(db, outer, name),
                Some(outer) => match nested_class_or_stray(db, outer, name) {
                    Some((found, true)) => MemberType {
                        own: None,
                        stray: Some(found),
                    },
                    found => MemberType {
                        own: found.map(|(found, _)| found),
                        stray: None,
                    },
                },
                None => MemberType::default(),
            },
        };
        for (found, list) in [(found.own, &mut candidates), (found.stray, &mut strays)] {
            if let Some(found) = found {
                if is_importable(db, &scope, found, import.is_static) && !list.contains(&found) {
                    list.push(found);
                }
            }
        }
    }
    if let Some(found) =
        lookup_class_from(db, Some(file), &format!("java/lang/{name}")).filter(|found| {
            class_header(db, *found)
                .is_none_or(|data| data.flags.visibility() == crate::Visibility::Public)
        })
    {
        if !candidates.contains(&found) {
            candidates.push(found);
        }
    }
    (candidates, strays)
}

/// 在文件 `file` 里解析完全限定名：最外层的类要对这个文件可见（有多份时取这个文件看得到的那一份），
/// 成员类型跟随外层类（继承来的成员类型可能声明在别的依赖里，不再单独检查）。
pub fn resolve_qualified_class_visible(
    db: &dyn Db,
    file: SourceFile,
    segments: &[Name],
) -> Option<ClassId> {
    resolve_qualified_class_with(db, segments, false, |binary_name| {
        lookup_class_from(db, Some(file), binary_name)
    })
}

/// 按包路径解析一条 import 里的完全限定名：前面的段落是包名，最后一段才是类型名。
/// javac 解析 import 时只看包，不管无名包里有没有和首段同名的类（JLS 7.5）；类型名遮住包名
/// 的规则只适用于表达式，这里不适用。
pub fn resolve_import_class_visible(
    db: &dyn Db,
    file: SourceFile,
    segments: &[Name],
) -> Option<ClassId> {
    resolve_qualified_class_with(db, segments, true, |binary_name| {
        lookup_class_from(db, Some(file), binary_name)
    })
}

/// 解析完全限定名 `a.b.Outer.Inner`：最短的包前缀优先（类型遮蔽包）。不看上下文，同名的类取主副本。
pub fn resolve_qualified_class(
    db: &dyn Db,
    platform: Platform,
    segments: &[Name],
) -> Option<ClassId> {
    resolve_qualified_class_with(db, segments, false, |binary_name| {
        lookup_class(db, platform, binary_name)
    })
}

/// 从文件 `from` 出发解析完全限定名；`from` 未知时同 [`resolve_qualified_class`]。
pub fn resolve_qualified_class_from(
    db: &dyn Db,
    platform: Platform,
    from: Option<SourceFile>,
    segments: &[Name],
) -> Option<ClassId> {
    match from {
        Some(file) => resolve_qualified_class_visible(db, file, segments),
        None => resolve_qualified_class(db, platform, segments),
    }
}

/// 同 [`resolve_qualified_class`]，只是最外层的类用 `lookup` 按二进制名查找：
/// 找不到时把更长的前缀当包名继续找。
///
/// `import_path`：某个前缀解析成类、但后面的段落不是它的成员类型时，`true` 继续把更长的前缀
/// 当包名找（import 的解析和 javac 一致，无名包里的同名类不挡住包路径）；`false` 直接失败
/// （表达式里类型遮住包，第一段定了类型就不再看包）。
fn resolve_qualified_class_with(
    db: &dyn Db,
    segments: &[Name],
    import_path: bool,
    lookup: impl Fn(&str) -> Option<ClassId>,
) -> Option<ClassId> {
    for class_pos in 0..segments.len() {
        let mut binary_name = segments[..class_pos].join("/");
        if !binary_name.is_empty() {
            binary_name.push('/');
        }
        binary_name.push_str(&segments[class_pos]);
        if let Some(mut class) = lookup(&binary_name) {
            let mut resolved = true;
            for nested in &segments[class_pos + 1..] {
                match member_type(db, class, nested) {
                    Some(member) => class = member,
                    None => {
                        resolved = false;
                        break;
                    }
                }
            }
            if resolved {
                return Some(class);
            }
            if !import_path {
                return None;
            }
        }
    }
    None
}

/// 完全限定名 `segments` 指向的 [`borrowed_class`] 或它的成员类型，每一段都要存在、可访问。
pub fn borrowed_qualified_type(
    db: &dyn Db,
    file: SourceFile,
    segments: &[Name],
) -> Option<ClassId> {
    let binary_name = |class_pos: usize| segments[..=class_pos].join("/");
    let (class_pos, class) = (1..segments.len())
        .find_map(|pos| Some((pos, borrowed_class(db, file, &binary_name(pos))?)))?;
    // 前缀是类时，后面的是它的成员，不是包里的类
    if (1..class_pos).any(|pos| sees_class(db, file, &binary_name(pos))) {
        return None;
    }
    borrowed_member_type(db, file, class, &segments[class_pos + 1..])
}

/// 从 [`borrowed_class`] `class` 出发逐段找成员类型 `rest`；`class` 和每一段都要能从 `file` 访问。
///
/// 只找直接声明的：父类型在归属模块里和在借用它的模块里可以不是同一个，继承来的成员不能确定。`file` 已经
/// 看得到同名的成员类型（另一份 `Outer$Inner`）时也不能确定。
pub fn borrowed_member_type(
    db: &dyn Db,
    file: SourceFile,
    class: ClassId,
    rest: &[Name],
) -> Option<ClassId> {
    let accessible = |class: &ClassId| {
        class_header(db, *class).is_some_and(|data| match data.flags.visibility() {
            crate::Visibility::Public => true,
            crate::Visibility::Private => false,
            _ => {
                data.package() == file_scope(db, file).package()
                    && !data.flags.contains(crate::Modifiers::IMPLICIT_CLASS)
            }
        })
    };
    rest.iter()
        .try_fold(Some(class).filter(accessible)?, |class, name| {
            nested_class(db, class, name)
                .filter(|member| class_header(db, *member).is_some_and(|data| data.name == *name))
                .filter(|member| !sees_class(db, file, &member.binary_name(db)))
                .filter(accessible)
        })
}

/// 解析不了的简单类型名 `name` 经 import 或同一个包指向的 [`borrowed_class`] 或它的成员类型。
/// 顺序同 [`resolve_simple_type`]；按需导入带进不止一个候选时名字有歧义，返回 `None`。
pub fn borrowed_simple_type(db: &dyn Db, file: SourceFile, name: &str) -> Option<ClassId> {
    if !borrows_sources(db, base_db::workspace(db)) {
        return None;
    }
    let scope = file_scope(db, file);
    let name = Name::new(name);
    let member = std::slice::from_ref(&name);
    let is_static =
        |class: &ClassId| class_header(db, *class).is_some_and(|data| data.flags.is_static());

    for import in scope.imports().iter().filter(|i| !i.is_on_demand) {
        let Some((last, qualifier)) = import.segments.split_last() else {
            continue;
        };
        if *last != name {
            continue;
        }
        if !import.is_static {
            return borrowed_qualified_type(db, file, &import.segments);
        }
        let found = borrowed_qualified_type(db, file, qualifier)
            .and_then(|class| borrowed_member_type(db, file, class, member))
            .filter(is_static);
        if found.is_some() {
            return found;
        }
    }

    let in_package = if scope.package().is_empty() {
        name.to_string()
    } else {
        format!("{}/{name}", scope.package())
    };
    if let Some(class) = borrowed_class(db, file, &in_package) {
        return borrowed_member_type(db, file, class, &[]);
    }

    let mut candidates = on_demand_import_candidates(db, file, &name);
    for import in scope.imports().iter().filter(|i| i.is_on_demand) {
        let found = if import.is_static {
            borrowed_qualified_type(db, file, &import.segments)
                .and_then(|class| borrowed_member_type(db, file, class, member))
                .filter(is_static)
        } else {
            let segments = import.segments.iter().chain(member);
            borrowed_qualified_type(db, file, &segments.cloned().collect::<Vec<_>>())
        };
        candidates.extend(found.filter(|class| !candidates.contains(class)));
    }
    match candidates.as_slice() {
        // 同一个包里的类挡住按需导入的
        [single] if !sees_class(db, file, &in_package) => Some(*single),
        _ => None,
    }
}

/// 解析一条类型路径：第一段按简单名解析，失败则把前缀当包名；后续各段是成员类型。
pub fn resolve_type_path<S: AsRef<str>>(
    db: &dyn Db,
    scope: &TypeScope,
    segments: &[S],
) -> Option<TypeNs> {
    resolve_type_path_with(db, scope, None, segments)
}

fn resolve_type_path_with<S: AsRef<str>>(
    db: &dyn Db,
    scope: &TypeScope,
    own: Option<&ClassHeader>,
    segments: &[S],
) -> Option<TypeNs> {
    let (first, rest) = segments.split_first()?;
    if let Some(found) = resolve_simple_type_with(db, scope, own, first.as_ref()) {
        return match found {
            TypeNs::Class(mut class) => {
                for nested in rest {
                    class = member_type(db, class, nested.as_ref())?;
                }
                Some(TypeNs::Class(class))
            }
            TypeNs::TypeParam(_) if rest.is_empty() => Some(found),
            TypeNs::TypeParam(_) => None,
        };
    }
    let names: Vec<Name> = segments.iter().map(|s| Name::new(s.as_ref())).collect();
    resolve_qualified_class_from(db, scope.platform(db), scope.file, &names).map(TypeNs::Class)
}

/// 在作用域里按二进制名查找类（class 文件签名、Lombok 生成的成员里已经确定的类名）。
/// 同名的类有多份时：先找和当前类同一来源的那一份，再找这个文件看得到的；都没有时取主副本。
pub fn lookup_class_in_scope(db: &dyn Db, scope: &TypeScope, binary_name: &str) -> Option<ClassId> {
    // 所有类都按来源找，不只副本：主副本也可能和它的外层类不在同一个文件里（见 `sibling_class`）
    let origin = scope.class.and_then(|class| class_origin(db, class));
    if let Some(found) = origin.and_then(|origin| class_in_origin(db, binary_name, origin)) {
        return Some(found);
    }
    let platform = scope.platform(db);
    // A repackaged jar can need another one
    let lookup_class = match origin {
        Some(ClassOrigin::Binary { container })
            if workspace(db)
                .class_paths(db)
                .is_repackaged_container(container) =>
        {
            if module_of_output(db, container).is_some() {
                return lookup_class_from_output(db, container, platform, binary_name);
            }
            lookup_any_class
        }
        _ => lookup_class,
    };
    match scope.file {
        Some(file) => lookup_class_from(db, Some(file), binary_name)
            .or_else(|| lookup_class(db, platform, binary_name)),
        None => lookup_class(db, platform, binary_name),
    }
}

/// 把签名里的类型引用解析到它的（擦除后的）类。类型变量、基本类型、数组返回 `None`。
pub fn resolve_type_ref_to_class(db: &dyn Db, scope: &TypeScope, ty: &TypeRef) -> Option<ClassId> {
    resolve_type_ref_with(db, scope, None, ty)
}

/// 同 [`resolve_type_ref_to_class`]，已经取到 `scope.class` 的头部时用：子类型索引每次编辑后
/// 都要核对每个类的父类型，少一次查询就少核对一轮。
pub(crate) fn resolve_type_ref_with(
    db: &dyn Db,
    scope: &TypeScope,
    own: Option<&ClassHeader>,
    ty: &TypeRef,
) -> Option<ClassId> {
    match ty {
        TypeRef::Path(segments) => {
            let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
            match resolve_type_path_with(db, scope, own, &names)? {
                TypeNs::Class(class) => Some(class),
                TypeNs::TypeParam(_) => None,
            }
        }
        TypeRef::Class { name, .. } => lookup_class_in_scope(db, scope, name),
        _ => None,
    }
}
