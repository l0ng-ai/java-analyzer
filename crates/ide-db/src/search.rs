//! 查找引用。
//!
//! 先按名字做纯文本筛选（绝大多数文件根本不含这个标识符），
//! 只对命中的位置做语义确认，避免对整个工作区做类型推断。

use base_db::{workspace, Db, FileId, FileKind, SourceFile, WindowScope};
use hir::{
    class_data, class_decl_file, is_subclass_of, method_sig, ClassKind, Definition, MethodId,
    Modifiers, Semantics, Visibility,
};
use memchr::memmem::Finder;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

mod receiver;

use crate::overrides::overridden_methods;
use crate::{definition_flags, doc_links};

/// 库里的符号 `def` 在它的类的另一份 `class` 里的那一个（见 [`hir::classes_on`]）。成员按名字、
/// 是不是构造器和擦除后的形参对应。
fn definition_in(db: &dyn Db, def: &Definition, class: hir::ClassId) -> Option<Definition> {
    match def {
        Definition::Class(_) => Some(Definition::Class(class)),
        Definition::Field(field) => {
            let name = &hir::field_data(db, *field)?.name;
            let data = class_data(db, class)?;
            let idx = data.fields.iter().position(|f| f.name == *name)? as u32;
            Some(Definition::Field(hir::FieldId { class, idx }))
        }
        Definition::Method(method) => {
            let wanted = hir::method_data(db, *method)?;
            let params = erased_params(db, *method);
            let data = class_data(db, class)?;
            let mut candidates = data
                .methods
                .iter()
                .enumerate()
                .filter(|(_, m)| m.name == wanted.name && m.is_constructor == wanted.is_constructor)
                .map(|(idx, _)| MethodId {
                    class,
                    idx: idx as u32,
                });
            candidates
                .find(|candidate| {
                    let other = erased_params(db, *candidate);
                    params.len() == other.len()
                        && params
                            .iter()
                            .zip(&other)
                            .all(|(a, b)| same_erased_type(db, a, b))
                })
                .map(Definition::Method)
        }
        _ => None,
    }
}

fn erased_params(db: &dyn Db, method: MethodId) -> Vec<hir::Ty> {
    let platform = hir::Platform::of_class(db, method.class);
    method_sig(db, method)
        .params
        .iter()
        .map(|param| param.erasure(db, platform))
        .collect()
}

fn same_erased_type(db: &dyn Db, a: &hir::Ty, b: &hir::Ty) -> bool {
    match (a, b) {
        (hir::Ty::Class(a, _), hir::Ty::Class(b, _)) => a.binary_name(db) == b.binary_name(db),
        (hir::Ty::Array(a), hir::Ty::Array(b)) => same_erased_type(db, a, b),
        _ => a == b,
    }
}

/// `def` 和它在各个平台上的其他各份（见 [`definition_in`]），自己在最前。只有一个平台时就是它自己。
pub fn on_all_platforms(db: &dyn Db, def: &Definition) -> Vec<Definition> {
    let classes = own_class(def).map(|class| class_on_all_platforms(db, class));
    let others = classes.into_iter().flatten().skip(1);
    std::iter::once(def.clone())
        .chain(others.filter_map(|class| definition_in(db, def, class)))
        .collect()
}

/// 同 [`on_all_platforms`]，只看类。
pub fn class_on_all_platforms(db: &dyn Db, class: hir::ClassId) -> Vec<hir::ClassId> {
    let platforms = hir::Platform::all(db);
    if platforms.len() == 1 {
        return vec![class];
    }
    let copies = platforms.flat_map(|platform| hir::classes_on(db, class, platform));
    std::iter::once(class)
        .chain(copies.filter(|copy| *copy != class))
        .collect()
}

fn own_class(def: &Definition) -> Option<hir::ClassId> {
    match def {
        Definition::Class(class) => Some(*class),
        _ => def.container_class(),
    }
}

/// 在一个平台的文件里要找的定义。
struct Target {
    def: Definition,
    /// 只找 `def` 自己，不含和它在同一条覆写链上的方法
    exact: bool,
    /// The modules worth searching, see [`users_of`]; `None` for all of them
    users: Option<Vec<bool>>,
}

/// The modules whose code may call `def`, by index. A call through a supertype counts as well, so
/// the modules that use an overridden method are included; `None` when that one is in a library.
/// Only for methods: a qualified name in an annotation resolves to a class, a field or an
/// annotation element whatever the module depends on.
fn users_of(db: &dyn Db, def: &Definition) -> Option<Vec<bool>> {
    let Definition::Method(method) = def else {
        return None;
    };
    if hir::class_header(db, method.class)?.kind == ClassKind::Annotation {
        return None;
    }
    let mut res = (*hir::modules_using(db, method.class)?).clone();
    for overridden in overridden_methods(db, *method).methods {
        let users = hir::modules_using(db, overridden.method.class)?;
        for (known, user) in res.iter_mut().zip(users.iter()) {
            *known |= user;
        }
    }
    Some(res)
}

impl Target {
    /// Whether every match of the name `name` in `file` is something else, going by its module.
    fn is_out_of_reach(&self, db: &dyn Db, file: SourceFile, name: &str) -> bool {
        let Some(users) = &self.users else {
            return false;
        };
        let Some(FileKind::Workspace {
            module: Some(module),
            ..
        }) = base_db::file_entry(db, file.file_id(db)).map(|entry| entry.kind)
        else {
            return false;
        };
        users.get(module.0 as usize) == Some(&false) && !hir::imports_static_member(db, file, name)
    }

    fn matches(&self, db: &dyn Db, found: &Definition) -> bool {
        match self.exact {
            true => *found == self.def,
            false => refers_to(db, found, &self.def),
        }
    }
}

/// 查找 `def` 时各个平台上要找什么：库里的符号在每个平台上的那一份。方法在别的平台上没有那一份时，
/// 找它在那里覆写的方法：工作区里的方法覆写了库里的方法；JDK 9 才有的 `ByteBuffer.flip()`，
/// 在 JDK 8 上调用的是 `Buffer.flip()`。静态方法只会隐藏同名的方法，那是另一个方法。
fn targets(db: &dyn Db, def: &Definition, by_module: bool) -> Vec<Target> {
    let mut res: Vec<Target> = on_all_platforms(db, def)
        .into_iter()
        .map(|def| Target {
            users: by_module.then(|| users_of(db, &def)).flatten(),
            def,
            exact: false,
        })
        .collect();
    let Definition::Method(method) = def else {
        return res;
    };
    let own = hir::Platform::of_class(db, method.class);
    let is_source = class_data(db, method.class).is_some_and(|data| data.is_source);
    let missing: Vec<hir::Platform> = hir::Platform::all(db)
        .filter(|platform| {
            *platform != own
                && (is_source || {
                    let classes = hir::classes_on(db, method.class, *platform);
                    !classes.is_empty()
                        && classes
                            .iter()
                            .all(|class| definition_in(db, def, *class).is_none())
                })
        })
        .collect();
    let is_static = |method| {
        hir::method_data(db, method).is_none_or(|data| data.flags.contains(hir::Modifiers::STATIC))
    };
    if missing.is_empty() || is_static(*method) {
        return res;
    }
    for overridden in overridden_methods(db, *method).methods {
        if is_static(overridden.method) {
            continue;
        }
        let class = overridden.method.class;
        let overridden = Definition::Method(overridden.method);
        for &platform in &missing {
            for class in hir::classes_on(db, class, platform) {
                let Some(def) = definition_in(db, &overridden, class) else {
                    continue;
                };
                if !res.iter().any(|target| target.def == def) {
                    res.push(Target {
                        def,
                        exact: true,
                        users: None,
                    });
                }
            }
        }
    }
    res
}

/// 要搜索的文件和在里面找的 `targets` 的下标：每个目标只在它自己的平台的文件里找。
/// 工作区里的方法只在工作区的文件里找，它在别的平台上覆写的库方法也一样。
fn targeted_files(
    db: &dyn Db,
    targets: &[Target],
    only: Option<&[SourceFile]>,
) -> Vec<(SourceFile, usize)> {
    let one_platform = hir::Platform::all(db).len() == 1;
    let is_source = own_class(&targets[0].def)
        .is_some_and(|class| class_data(db, class).is_some_and(|data| data.is_source));
    let mut res = Vec::new();
    for (idx, target) in targets.iter().enumerate() {
        let platform = own_class(&target.def)
            .filter(|_| !one_platform)
            .map(|class| hir::Platform::of_class(db, class));
        res.extend(
            search_scope(db, &target.def, only)
                .into_iter()
                .filter(|(_, file)| {
                    platform.is_none_or(|platform| {
                        hir::Platform::of_file(db, *file) == platform
                            && !(is_source && is_library_file(db, *file))
                    })
                })
                .map(|(_, file)| (file, idx)),
        );
    }
    res
}

fn is_library_file(db: &dyn Db, file: SourceFile) -> bool {
    let entry = base_db::file_entry(db, file.file_id(db));
    entry.is_some_and(|entry| matches!(entry.kind, FileKind::Library { .. }))
}

/// 几个平台共用的 jar 的源码文件每个平台上各有一份，同一处用法只留第一份里的：
/// 要找的定义自己的平台排在最前。
fn dedup_library_copies(db: &dyn Db, references: &mut Vec<Reference>) {
    let mut seen = rustc_hash::FxHashSet::default();
    references.retain(|reference| {
        let Some(entry) = base_db::file_entry(db, reference.file_id) else {
            return true;
        };
        let FileKind::Library {
            container: Some(container),
        } = entry.kind
        else {
            return true;
        };
        let Some(library) = workspace(db).class_paths(db).library_of(container) else {
            return true;
        };
        let package = hir::item_tree(db, entry.source).package.clone();
        let name = entry.source.name(db).clone();
        seen.insert((library, package, name, reference.range))
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceKind {
    Read,
    Write,
    /// 既读又写：复合赋值（`+=` 等）、`++` / `--`。
    ReadWrite,
    /// 判断不了：方法引用（`Foo::setTitle`）取的是方法本身，读写由调用点决定。
    Unknown,
}

impl ReferenceKind {
    pub fn is_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Reference {
    pub file_id: FileId,
    pub range: TextRange,
    pub kind: ReferenceKind,
}

/// 形参类型在覆写比较里是否可能相同：快速排除明显不同的重载（数组按元素类型递归比较），
/// 真正的覆写关系再由 [`overridden_methods`] 按父类型实参代换后确认。
fn maybe_same_param(db: &dyn Db, a: &hir::Ty, b: &hir::Ty) -> bool {
    match (a, b) {
        (hir::Ty::Class(a, _), hir::Ty::Class(b, _)) => a.binary_name(db) == b.binary_name(db),
        (hir::Ty::Primitive(x), hir::Ty::Primitive(y)) => x == y,
        (hir::Ty::Array(a), hir::Ty::Array(b)) => maybe_same_param(db, a, b),
        (hir::Ty::TypeParam(_), _) | (_, hir::Ty::TypeParam(_)) => true,
        (hir::Ty::Unknown, _) | (_, hir::Ty::Unknown) => true,
        _ => false,
    }
}

/// 两个方法是否处于同一条覆写链上（同名、同参数个数与类型、所在类有继承关系）。
fn same_method_family(db: &dyn Db, a: MethodId, b: MethodId) -> bool {
    if a == b {
        return true;
    }
    let (Some(a_data), Some(b_data)) = (class_data(db, a.class), class_data(db, b.class)) else {
        return false;
    };
    let (Some(a_method), Some(b_method)) = (
        a_data.methods.get(a.idx as usize),
        b_data.methods.get(b.idx as usize),
    ) else {
        return false;
    };
    if a_method.is_constructor
        || b_method.is_constructor
        || a_method.name != b_method.name
        || a_method.params.len() != b_method.params.len()
        || a_method.flags.is_static()
        || b_method.flags.is_static()
    {
        return false;
    }
    // 同一个类里的两个方法只是重载，不可能互相覆写
    if a.class == b.class {
        return false;
    }
    if !is_subclass_of(db, a.class, b.class) && !is_subclass_of(db, b.class, a.class) {
        return false;
    }
    let a_sig = method_sig(db, a);
    let b_sig = method_sig(db, b);
    if !a_sig
        .params
        .iter()
        .zip(b_sig.params.iter())
        .all(|(pa, pb)| maybe_same_param(db, pa, pb))
    {
        return false;
    }
    // 签名要按父类型实参代换之后相同（泛型方法自己的类型参数按位置对应），
    // 数组元素类型也就递归比较了
    let overrides = |sub: MethodId, sup: MethodId| {
        let mut chain = vec![sub];
        let mut next = 0;
        while let Some(&method) = chain.get(next) {
            next += 1;
            for overridden in overridden_methods(db, method).methods {
                if overridden.method == sup {
                    return true;
                }
                // 经由原始类型继承时只直接覆写到中间的类，再往上要接着追
                if overridden.erase && !chain.contains(&overridden.method) {
                    chain.push(overridden.method);
                }
            }
        }
        false
    };
    overrides(a, b) || overrides(b, a)
}

/// `found`（某处名字解析到的定义）是否算作对 `target` 的引用。
pub fn refers_to(db: &dyn Db, found: &Definition, target: &Definition) -> bool {
    if found == target {
        return true;
    }
    match (found, target) {
        // `new Foo()` 解析到构造器，同时也是对类 Foo 的引用
        (Definition::Method(method), Definition::Class(class)) => {
            method.class == *class
                && class_data(db, method.class)
                    .and_then(|d| d.methods.get(method.idx as usize).map(|m| m.is_constructor))
                    .unwrap_or(false)
        }
        (Definition::Method(found), Definition::Method(target)) => {
            same_method_family(db, *found, *target)
        }
        // 记录的隐式访问器 `p.x()` 也是对组件 `x` 的引用
        (Definition::Method(method), Definition::Field(field)) => {
            method.class == field.class
                && class_data(db, method.class).is_some_and(|data| {
                    let accessor = data.methods.get(method.idx as usize);
                    let component = data.fields.get(field.idx as usize);
                    matches!((accessor, component), (Some(m), Some(f))
                        if data.kind == ClassKind::Record
                            && m.flags.contains(Modifiers::SYNTHETIC)
                            && m.params.is_empty()
                            && !f.flags.is_static()
                            && m.name == f.name)
                })
        }
        _ => false,
    }
}

/// 引用可能在工作区的任何文件里，而不是只在声明所在的文件里（局部的、私有的）。
pub fn searches_workspace(db: &dyn Db, def: &Definition) -> bool {
    own_class(def).is_some_and(|class| !in_local_class(db, class))
        && !matches!(def, Definition::Local(_) | Definition::TypeParam(_))
        && !is_private(db, def)
}

fn is_private(db: &dyn Db, def: &Definition) -> bool {
    matches!(def, Definition::Field(_) | Definition::Method(_))
        && definition_flags(db, def).visibility() == Visibility::Private
        && !is_record_component(db, def)
}

/// 需要搜索哪些文件。
fn search_scope(
    db: &dyn Db,
    def: &Definition,
    only: Option<&[SourceFile]>,
) -> Vec<(FileId, SourceFile)> {
    let single = |class| {
        class_decl_file(db, class)
            .filter(|file| only.is_none_or(|only| only.contains(file)))
            .map(|file| vec![(file.file_id(db), file)])
            .unwrap_or_default()
    };
    match def {
        Definition::Local(local) => single(local.body.class()),
        Definition::TypeParam(_) => def.container_class().map(single).unwrap_or_default(),
        _ if is_private(db, def) => def.container_class().map(single).unwrap_or_default(),
        // 局部类 / 匿名类（及其成员类）只在声明它的文件里可见
        Definition::Class(class) if in_local_class(db, *class) => single(*class),
        Definition::Field(field) if in_local_class(db, field.class) => single(field.class),
        // 覆写父类型方法的除外：通过父类型的调用也算引用
        Definition::Method(method)
            if in_local_class(db, method.class) && !overrides_something(db, *method) =>
        {
            single(method.class)
        }
        _ => {
            let files = workspace(db).files(db);
            // 依赖库里的符号：打开的库源码文件里的用法也算（库源码文件里的高亮、引用）
            let is_library = is_library(db, def);
            if let Some(only) = only {
                return restricted_workspace_scope(db, files, only, is_library);
            }
            let mut res = files.workspace_files();
            if is_library {
                let mut library: Vec<(FileId, SourceFile)> = files
                    .iter()
                    .filter(|(_, entry)| matches!(entry.kind, FileKind::Library { .. }))
                    .map(|(id, entry)| (id, entry.source))
                    .collect();
                library.sort_by_key(|(id, _)| *id);
                res.extend(library);
            }
            res
        }
    }
}

fn is_library(db: &dyn Db, def: &Definition) -> bool {
    let class = match def {
        Definition::Class(class) => Some(*class),
        _ => def.container_class(),
    };
    class.is_some_and(|class| class_data(db, class).is_some_and(|data| !data.is_source))
}

/// Whether the search for `def` looks at sources of libraries, where copies of a file count once.
pub fn searches_libraries(db: &dyn Db, def: &Definition) -> bool {
    let targets = targets(db, def, false);
    targets.iter().any(|target| is_library(db, &target.def))
}

// Incremental usage-cache queries usually request only one edited file.
// Looking up those files directly avoids enumerating and sorting the entire
// workspace once for each visible declaration's CodeLens count.
fn restricted_workspace_scope(
    db: &dyn Db,
    files: &base_db::FileSet,
    only: &[SourceFile],
    include_library: bool,
) -> Vec<(FileId, SourceFile)> {
    let mut workspace = Vec::new();
    let mut library = Vec::new();
    for &file in only {
        let id = file.file_id(db);
        let Some(entry) = files.get(id).filter(|entry| entry.source == file) else {
            continue;
        };
        match entry.kind {
            FileKind::Workspace { .. } => workspace.push((id, file)),
            FileKind::Library { .. } if include_library => library.push((id, file)),
            FileKind::Library { .. } => {}
        }
    }
    // The full scope is ordered by workspace FileId, then library FileId.
    // Preserve that order, and ignore duplicates in the requested subset.
    workspace.sort_unstable_by_key(|(id, _)| *id);
    workspace.dedup_by_key(|(id, _)| *id);
    library.sort_unstable_by_key(|(id, _)| *id);
    library.dedup_by_key(|(id, _)| *id);
    workspace.extend(library);
    workspace
}

/// 记录组件对应的私有字段：通过公开的访问器 `p.x()` 在别的文件里也会引用到它。
fn is_record_component(db: &dyn Db, def: &Definition) -> bool {
    let Definition::Field(field) = def else {
        return false;
    };
    class_data(db, field.class).is_some_and(|data| {
        data.kind == ClassKind::Record
            && data
                .fields
                .get(field.idx as usize)
                .is_some_and(|f| !f.flags.is_static())
    })
}

/// 构造器：`super(...)` / `this(...)` 里没有类名，按关键字找。
fn is_constructor(db: &dyn Db, def: &Definition) -> bool {
    let Definition::Method(method) = def else {
        return false;
    };
    class_data(db, method.class)
        .and_then(|data| {
            data.methods
                .get(method.idx as usize)
                .map(|m| m.is_constructor)
        })
        .unwrap_or(false)
}

/// 文件里调用 `def`（构造器）的 `super(...)` / `this(...)`。
fn explicit_constructor_calls(
    db: &dyn Db,
    file: SourceFile,
    root: &SyntaxNode,
    def: &Definition,
) -> Vec<Reference> {
    let text = file.text(db);
    let sema = Semantics::new(db);
    let mut res = Vec::new();
    for keyword in ["super", "this"] {
        for (offset, _) in text.match_indices(keyword) {
            let Some(token) = token_at_match(root, TextSize::from(offset as u32)) else {
                continue;
            };
            if !matches!(token.kind(), SyntaxKind::SUPER_KW | SyntaxKind::THIS_KW) {
                continue;
            }
            let Some(parent) = token.parent() else {
                continue;
            };
            if sema.explicit_constructor_target(file, &parent).as_ref() == Some(def) {
                res.push(Reference {
                    file_id: file.file_id(db),
                    range: token.text_range(),
                    kind: ReferenceKind::Read,
                });
            }
        }
    }
    res
}

/// 局部类、匿名类或者它们的成员类：二进制名里有以数字开头的一段（`Outer$1Local`、`Outer$1`）。
fn in_local_class(db: &dyn Db, class: hir::ClassId) -> bool {
    class
        .binary_name(db)
        .split('$')
        .skip(1)
        .any(|part| part.starts_with(|c: char| c.is_ascii_digit()))
        && class_data(db, class).is_some_and(|data| data.is_source)
}

/// 父类型里有同名、同参数个数的方法（可能被 `method` 覆写）。
fn overrides_something(db: &dyn Db, method: MethodId) -> bool {
    let Some(data) = class_data(db, method.class) else {
        return true;
    };
    let Some(m) = data.methods.get(method.idx as usize) else {
        return true;
    };
    hir::all_supers(db, method.class)
        .iter()
        .copied()
        .any(|sup| {
            class_data(db, sup).is_none_or(|sup_data| {
                sup_data
                    .methods_named(&m.name)
                    .any(|(_, other)| other.params.len() == m.params.len())
            })
        })
}

/// 名字引用所在的表达式属于哪种访问。
///
/// 方法引用（`Foo::setTitle`）只取方法，调用点才知道读写，记为 [`ReferenceKind::Unknown`]；
/// 简单赋值是写入，复合赋值和 `++` / `--` 是读写；其余是读取。
fn access_kind(name_ref: &SyntaxNode) -> ReferenceKind {
    // `Foo::setTitle` 里的方法名直接挂在 METHOD_REF 下；接收者 `Foo` 仍按普通读取处理
    if name_ref
        .parent()
        .is_some_and(|parent| parent.kind() == SyntaxKind::METHOD_REF)
    {
        return ReferenceKind::Unknown;
    }
    let Some(expr) = name_ref
        .parent()
        .filter(|p| matches!(p.kind(), SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS))
    else {
        return ReferenceKind::Read;
    };
    let Some(parent) = expr.parent() else {
        return ReferenceKind::Read;
    };
    match parent.kind() {
        SyntaxKind::ASSIGN_EXPR => {
            let Some(assign) = ast::AssignExpr::cast(parent) else {
                return ReferenceKind::Read;
            };
            // 只有赋值左侧的表达式本身是目标；`a[i] = 1` 里的 `a`、`i` 仍是读取
            if assign.lhs().is_none_or(|lhs| lhs.syntax() != &expr) {
                return ReferenceKind::Read;
            }
            match assign.op_token().map(|token| token.kind()) {
                // 简单赋值 `=`
                Some(SyntaxKind::EQ) => ReferenceKind::Write,
                // 复合赋值 `+=`、`>>>=` 等
                Some(_) => ReferenceKind::ReadWrite,
                None => ReferenceKind::Read,
            }
        }
        SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR => {
            let increments = parent
                .children_with_tokens()
                .filter_map(|it| it.into_token())
                .any(|t| matches!(t.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS));
            if increments {
                ReferenceKind::ReadWrite
            } else {
                ReferenceKind::Read
            }
        }
        _ => ReferenceKind::Read,
    }
}

/// 在一个文件里找对 `def` 的引用（不含声明本身）。
pub fn references_in_file(
    db: &dyn Db,
    file: SourceFile,
    def: &Definition,
    name: &str,
) -> Vec<Reference> {
    search_file(db, file, &itself(def), &Finder::new(name), SearchMode::Code)
}

/// 同时检查代码和文档注释里的引用。
pub fn references_with_docs_in_file(
    db: &dyn Db,
    file: SourceFile,
    def: &Definition,
    name: &str,
) -> Vec<Reference> {
    search_file(
        db,
        file,
        &itself(def),
        &Finder::new(name),
        SearchMode::WithDocs,
    )
}

/// 未使用成员检查只需要知道有没有引用，不必解析后面的同名位置。
pub fn has_reference_in_file(db: &dyn Db, file: SourceFile, def: &Definition, name: &str) -> bool {
    !search_file(
        db,
        file,
        &itself(def),
        &Finder::new(name),
        SearchMode::First,
    )
    .is_empty()
}

fn itself(def: &Definition) -> Target {
    Target {
        def: def.clone(),
        exact: false,
        users: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Code,
    WithDocs,
    First,
}

/// Decode a *potential* Java Unicode escape at a raw byte offset. Escape
/// eligibility and whether it is a real identifier are determined later by the
/// existing parser; admitting extra candidates here is harmless.
fn potential_escape(text: &[u8], offset: usize) -> Option<(char, usize)> {
    let (first, end) = potential_unit(text, offset)?;
    if let Some(ch) = char::from_u32(u32::from(first)) {
        return Some((ch, end));
    }
    // 翻译视图中一对代理项是一个字符；候选位置必须跨过两段原文。
    if !(0xd800..=0xdbff).contains(&first) {
        return None;
    }
    let (second, end) = potential_unit(text, end)?;
    Some((char::decode_utf16([first, second]).next()?.ok()?, end))
}

fn potential_unit(text: &[u8], offset: usize) -> Option<(u16, usize)> {
    if text.get(offset..offset + 2)? != b"\\u" {
        return None;
    }
    let mut hex = offset + 2;
    while text.get(hex) == Some(&b'u') {
        hex += 1;
    }
    let mut code = 0;
    for &byte in text.get(hex..hex + 4)? {
        code = code * 16
            + match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a' + 10),
                b'A'..=b'F' => u32::from(byte - b'A' + 10),
                _ => return None,
            };
    }
    Some((code as u16, hex + 4))
}

/// 普通转义只记录原文位置。若标识符还包含可忽略字符，原文不一定
/// 连续包含目标名字，另存其完整范围，避免只改写名字的一部分。
#[derive(Debug, PartialEq, Eq)]
struct SpecialNames {
    escapes: Vec<(char, u32, u32)>,
    ignored: Vec<(syntax::SmolStr, TextRange)>,
}

#[salsa::tracked(returns(clone))]
fn special_names(db: &dyn Db, file: SourceFile) -> Option<std::sync::Arc<SpecialNames>> {
    let source = file.text(db);
    let text = source.as_bytes();
    let finder = Finder::new("\\u");
    let mut escapes = Vec::new();
    for start in finder.find_iter(text) {
        if let Some((decoded, end)) = potential_escape(text, start) {
            escapes.push((decoded, start as u32, end as u32));
        }
    }
    let ignored = if escapes
        .iter()
        .any(|&(c, _, _)| syntax::is_identifier_ignorable(c))
        || source.chars().any(syntax::is_identifier_ignorable)
    {
        syntax::identifiers_with_ignorable(source)
    } else {
        Vec::new()
    };
    if escapes.is_empty() && ignored.is_empty() {
        return None;
    }
    escapes.sort_unstable_by_key(|&(decoded, _, _)| decoded);
    Some(std::sync::Arc::new(SpecialNames { escapes, ignored }))
}

/// Match the spelling of `name` around its first escaped character. All characters
/// before that escape must be literal bytes; the suffix may mix literal and escaped
/// characters. Search only escapes spelling a character of the name. The result is
/// a conservative raw range, not a semantic reference: callers must verify the
/// exact token, translated name and resolved definition using the syntax tree.
fn potential_escaped_names(
    text: &[u8],
    name: &str,
    escapes: &[(char, u32, u32)],
) -> Vec<TextRange> {
    let mut ranges = Vec::new();
    for (index, ch) in name.char_indices() {
        let low = escapes.partition_point(|&(c, _, _)| c < ch);
        let high = escapes.partition_point(|&(c, _, _)| c <= ch);
        for &(_, start, end) in &escapes[low..high] {
            let start = start as usize;
            let Some(begin) = start.checked_sub(index) else {
                continue;
            };
            if text.get(begin..start) != Some(&name.as_bytes()[..index]) {
                continue;
            }
            let mut cursor = end as usize;
            let matches = name[index + ch.len_utf8()..].chars().all(|next| {
                let mut encoded = [0; 4];
                let literal = next.encode_utf8(&mut encoded).as_bytes();
                if text
                    .get(cursor..)
                    .is_some_and(|suffix| suffix.starts_with(literal))
                {
                    cursor += literal.len();
                    true
                } else if let Some((decoded, end)) = potential_escape(text, cursor) {
                    if decoded == next {
                        cursor = end;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            });
            if matches {
                ranges.push(TextRange::new(
                    TextSize::from(begin as u32),
                    TextSize::from(cursor as u32),
                ));
            }
        }
    }
    ranges.sort_unstable_by_key(|range| (range.start(), range.end()));
    ranges.dedup();
    ranges
}

/// Workspace files in which one of the identifiers `names` may appear, escaped or not.
pub fn files_naming(db: &dyn Db, names: &[hir::Name]) -> Vec<SourceFile> {
    let finders: Vec<Finder> = names
        .iter()
        .map(|name| Finder::new(name.as_str()))
        .collect();
    let part_of_name = |byte: Option<&u8>| {
        byte.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
    };
    let files = workspace(db).files(db).workspace_files();
    files
        .into_iter()
        .map(|(_, file)| file)
        .filter(|file| {
            db.unwind_if_revision_cancelled();
            let text = file.text(db).as_bytes();
            let special = special_names(db, *file);
            finders.iter().any(|finder| {
                finder.find_iter(text).any(|start| {
                    let before = start.checked_sub(1).and_then(|at| text.get(at));
                    let after = text.get(start + finder.needle().len());
                    // The last digit of an escape is not part of the name
                    special.is_some() || !part_of_name(before) && !part_of_name(after)
                })
            }) || special.is_some_and(|index| {
                names.iter().any(|name| {
                    index.ignored.iter().any(|(key, _)| key == name)
                        || !potential_escaped_names(text, name, &index.escapes).is_empty()
                })
            })
        })
        .collect()
}

/// 每个候选至少占一个字节。用首字节的非空范围直接下降到右侧 token，
/// 不必沿途为前面的兄弟节点和边界左边的 token 分配游标。这里不切割字符串。
fn token_at_match(root: &SyntaxNode, offset: TextSize) -> Option<syntax::SyntaxToken> {
    root.covering_element(TextRange::at(offset, 1.into()))
        .into_token()
}

fn search_file(
    db: &dyn Db,
    file: SourceFile,
    target: &Target,
    finder: &Finder<'_>,
    mode: SearchMode,
) -> Vec<Reference> {
    let def = &target.def;
    let text = file.text(db);
    let name = finder.needle();
    if name.is_empty() {
        return Vec::new();
    }
    let mut offsets = finder.find_iter(text.as_bytes()).peekable();
    let escaped_matches = special_names(db, file).map_or_else(Vec::new, |index| {
        let spelling = std::str::from_utf8(name).expect("Java identifier is UTF-8");
        let mut matches = potential_escaped_names(text.as_bytes(), spelling, &index.escapes);
        matches.extend(
            index
                .ignored
                .iter()
                .filter_map(|(key, range)| (key == spelling).then_some(*range)),
        );
        matches
    });
    if offsets.peek().is_none() && escaped_matches.is_empty() {
        return Vec::new();
    }
    if std::str::from_utf8(name).is_ok_and(|name| target.is_out_of_reach(db, file, name)) {
        return Vec::new();
    }
    let mut res = Vec::new();
    let root = std::cell::LazyCell::new(|| base_db::parse(db, file).syntax_node());
    if is_constructor(db, def) {
        res.extend(explicit_constructor_calls(db, file, &root, def));
        if mode == SearchMode::First && !res.is_empty() {
            return res;
        }
    }

    let code_start = res.len();
    let sema = Semantics::new(db);
    let mut receivers = None;
    let file_id = file.file_id(db);
    let mut docs = Vec::new();
    let mut last_doc_end = TextSize::default();
    for offset in offsets {
        // 名字只是更长标识符的前缀时，不必取语法树。非 ASCII 字符仍交给词法器判断。
        if text
            .as_bytes()
            .get(offset + name.len())
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
        {
            continue;
        }
        let offset = TextSize::from(offset as u32);
        if offset < last_doc_end {
            continue;
        }
        let Some(token) = token_at_match(&root, offset) else {
            continue;
        };
        if token.kind() == SyntaxKind::DOC_COMMENT && mode == SearchMode::WithDocs {
            // 每条注释只解析一次，保留原来代码引用在前、文档引用在后的顺序。
            last_doc_end = token.text_range().end();
            for segment in doc_links::doc_segments(&token) {
                if text[segment.range].as_bytes() != name {
                    continue;
                }
                if let Some(found) = doc_links::resolve_segment(db, file, &token, &segment.target) {
                    if target.matches(db, &found) {
                        docs.push(Reference {
                            file_id,
                            range: segment.range,
                            kind: ReferenceKind::Read,
                        });
                    }
                }
            }
            continue;
        }
        if token.kind() != SyntaxKind::IDENT || token.text().as_bytes() != name {
            continue;
        }
        let Some(name_ref) = token.parent().and_then(ast::NameRef::cast) else {
            continue;
        };
        let called = name_ref.syntax().parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                SyntaxKind::METHOD_CALL | SyntaxKind::METHOD_REF
            )
        });
        if called {
            let receivers = receivers.get_or_insert_with(|| {
                let name = std::str::from_utf8(name).ok()?;
                receiver::ReceiverFilter::new(&sema, db, file, target, name)
            });
            if let Some(receivers) = receivers {
                if !receivers.may_refer(&sema, &name_ref) {
                    continue;
                }
            }
        }
        let Some(found) = sema.classify_name_ref(file, &name_ref) else {
            continue;
        };
        if target.matches(db, &found) {
            res.push(Reference {
                file_id,
                range: token.text_range(),
                kind: access_kind(name_ref.syntax()),
            });
            if mode == SearchMode::First {
                break;
            }
        }
    }
    if mode == SearchMode::First && !res.is_empty() {
        return res;
    }
    let before_escaped = res.len();
    for range in escaped_matches {
        let Some(token) = token_at_match(&root, range.start()) else {
            continue;
        };
        if token.kind() != SyntaxKind::IDENT || token.text_range() != range {
            continue;
        }
        let Some(name_ref) = token.parent().and_then(ast::NameRef::cast) else {
            continue;
        };
        if name_ref.text().as_bytes() != name {
            continue;
        }
        let Some(found) = sema.classify_name_ref(file, &name_ref) else {
            continue;
        };
        if target.matches(db, &found) {
            res.push(Reference {
                file_id,
                range,
                kind: access_kind(name_ref.syntax()),
            });
            if mode == SearchMode::First {
                return res;
            }
        }
    }
    if res.len() != before_escaped {
        // Preserve the original explicit-constructor prefix and docs suffix;
        // merge escaped and ordinary code references in source order.
        res[code_start..].sort_by_key(|reference| reference.range.start());
    }
    res.extend(docs);
    res
}

/// 在窗口的范围 `scope` 里找代码里对 `def` 的引用（不含声明本身，不含文档注释里的提及）。
/// 要按引用改写代码的重构用它。
pub fn find_references(db: &dyn Db, scope: WindowScope, def: &Definition) -> Vec<Reference> {
    search(db, scope, def, false, None, false)
}

/// 同 [`find_references`]，另外加上文档注释里的 `{@link}`、`@see`、`@param` 等。
/// 查找引用、重命名用它。
pub fn find_references_with_docs(
    db: &dyn Db,
    scope: WindowScope,
    def: &Definition,
) -> Vec<Reference> {
    search(db, scope, def, true, None, false)
}

/// The usages of `def` in `window`, as [`find_references_with_docs`]. With `by_module` without
/// parsing the files of modules that cannot use it, for a number that is shown: a call on a class that the module of the file
/// does not depend on, reached through the signature of a jar, is missing, so anything that lists
/// usages, or changes or removes code, has to pass `false`. `only` limits the search to these files.
pub fn find_usages(
    db: &dyn Db,
    window: WindowScope,
    def: &Definition,
    only: Option<&[SourceFile]>,
    by_module: bool,
) -> Vec<Reference> {
    search(db, window, def, true, only, by_module)
}

fn search(
    db: &dyn Db,
    window: WindowScope,
    def: &Definition,
    docs: bool,
    only: Option<&[SourceFile]>,
    by_module: bool,
) -> Vec<Reference> {
    let Some(name) = def.name(db) else {
        return Vec::new();
    };
    let finder = Finder::new(&name);
    let mode = if docs {
        SearchMode::WithDocs
    } else {
        SearchMode::Code
    };
    let targets = targets(db, def, by_module);
    let mut scope = targeted_files(db, &targets, only);
    if window != WindowScope::All {
        scope.retain(|(file, _)| window.has_usages_in(db, file.file_id(db)));
    }
    // 文件多时分块在多个线程上并行搜索（每块一个共享存储的数据库句柄）
    const PARALLEL_MIN_FILES: usize = 256;
    if scope.len() >= PARALLEL_MIN_FILES {
        let chunk_size = scope
            .len()
            .div_ceil(rayon::current_num_threads() * 4)
            .max(32);
        let forks: Option<Vec<Box<dyn Db + Send>>> = scope
            .chunks(chunk_size)
            .map(|_| db.fork_for_thread())
            .collect();
        if let Some(forks) = forks {
            use rayon::prelude::*;
            let chunks: Vec<Vec<Reference>> = scope
                .par_chunks(chunk_size)
                .zip(forks)
                .map(|(chunk, fork)| {
                    let db = &*fork;
                    let mut res = Vec::new();
                    for (file, target) in chunk {
                        // 被新的编辑取消时在这里展开，由调用方的取消处理接住
                        db.unwind_if_revision_cancelled();
                        res.extend(search_file(db, *file, &targets[*target], &finder, mode));
                    }
                    res
                })
                .collect();
            let mut res = chunks.into_iter().flatten().collect();
            if targets.len() > 1 {
                dedup_library_copies(db, &mut res);
            }
            return res;
        }
    }
    let mut res = Vec::new();
    for (file, target) in scope {
        // 引用搜索可能很久；每个文件检查一次是否已被新的编辑取消
        db.unwind_if_revision_cancelled();
        res.extend(search_file(db, file, &targets[target], &finder, mode));
    }
    if targets.len() > 1 {
        dedup_library_copies(db, &mut res);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_ranges_keep_right_biased_tokens() {
        let text = r"/** {@link Ω} */ class Ω { int x; void f(){ this.x=\u0078; x. } }";
        let root = ast::CompilationUnit::parse(text).syntax_node();
        for (byte, _) in text.char_indices() {
            let at = TextSize::from(byte as u32);
            assert_eq!(
                token_at_match(&root, at),
                root.token_at_offset(at).right_biased()
            );
        }
    }

    #[test]
    fn restricted_scope_matches_full_file_set_order_and_identity() {
        use crate::RootDatabase;
        use base_db::{FileEntry, FileSet, SourceRootKind};
        use std::sync::Arc;

        let db = RootDatabase::new();
        let source = |id| {
            SourceFile::new(
                &db,
                FileId(id),
                Arc::from(""),
                "C".into(),
                "/".into(),
                Arc::from(""),
            )
        };
        let mut files = FileSet::default();
        let values: Vec<_> = (0..16)
            .map(|id| {
                let source = source(id);
                let kind = if id % 3 == 0 {
                    FileKind::Library { container: None }
                } else {
                    FileKind::Workspace {
                        module: None,
                        root: if id % 2 == 0 {
                            SourceRootKind::Main
                        } else {
                            SourceRootKind::Test
                        },
                    }
                };
                files.insert(FileId(id), FileEntry { source, kind });
                source
            })
            .collect();
        let stale = source(1);
        let missing = source(99);
        let only = [
            values[12], values[7], stale, values[3], values[2], missing, values[7], values[0],
        ];
        for include_library in [false, true] {
            let mut full = files.workspace_files();
            if include_library {
                let mut library: Vec<_> = files
                    .iter()
                    .filter(|(_, entry)| matches!(entry.kind, FileKind::Library { .. }))
                    .map(|(id, entry)| (id, entry.source))
                    .collect();
                library.sort_by_key(|(id, _)| *id);
                full.extend(library);
            }
            for subset in [&only[..], &only[..0], &values[..], &[stale, missing][..]] {
                let mut expected = full.clone();
                expected.retain(|(_, file)| subset.contains(file));
                assert_eq!(
                    restricted_workspace_scope(&db, &files, subset, include_library),
                    expected
                );
            }
        }
    }

    #[test]
    fn escaped_pairs_in_search_candidates() {
        let raw = br"a\uuD801\uDC00b";
        assert_eq!(potential_escape(raw, 1), Some(('𐐀', 14)));
        assert_eq!(
            potential_escaped_names(raw, "a𐐀b", &[('𐐀', 1, 14)]),
            [TextRange::new(0.into(), 15.into())]
        );
        for raw in [
            r"\uD801",
            r"\uDC00\uD801",
            r"\uD801\u0041",
            r"\uD801\\uDC00",
        ] {
            assert_eq!(potential_escape(raw.as_bytes(), 0), None);
        }
    }

    #[test]
    fn escaped_name_prefilter_covers_every_escaped_position() {
        for name in ["value", "café", "中文名", "$field1", "äää"] {
            let chars: Vec<_> = name.chars().collect();
            for mask in 1..(1 << chars.len()) {
                let mut raw = String::from("int ");
                let start = raw.len();
                for (index, ch) in chars.iter().enumerate() {
                    if mask & (1 << index) != 0 {
                        let u = if index % 2 == 0 { "u" } else { "uuuu" };
                        raw.push_str(&format!("\\{u}{:04X}", u32::from(*ch)));
                    } else {
                        raw.push(*ch);
                    }
                }
                let end = raw.len();
                raw.push(';');
                let mut escapes: Vec<_> = Finder::new("\\u")
                    .find_iter(raw.as_bytes())
                    .filter_map(|offset| {
                        potential_escape(raw.as_bytes(), offset)
                            .map(|(c, end)| (c, offset as u32, end as u32))
                    })
                    .collect();
                escapes.sort_unstable_by_key(|&(decoded, _, _)| decoded);
                assert_eq!(
                    potential_escaped_names(raw.as_bytes(), name, &escapes),
                    [TextRange::new(
                        TextSize::from(start as u32),
                        TextSize::from(end as u32)
                    )],
                    "{raw}"
                );
            }
        }
    }
}
