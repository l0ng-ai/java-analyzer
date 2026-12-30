//! 依赖库 / JDK 的类在打开的库源码文件（解压出来的源码、生成的签名桩）里的声明。
//!
//! 库里的类以 class 文件为准：成员的顺序（也就是 `MethodId` / `FieldId`）不因为打开了源码而改变，
//! 工程代码里的引用因此不受影响。对应的库源码文件打开时：
//!
//! - class 文件里的成员按名字和形参对到源码里的声明上，记进 `decl`，于是方法体可以推断、
//!   声明处可以查引用；
//! - 源码里有、class 文件里没有的成员（`ct.sym` 只保留公开 API，私有方法都被去掉了）补在末尾；
//! - 只出现在库源码里的类（私有嵌套类、包私有的辅助类）也能按二进制名找到，但类路径已知的模块里的文件看不到它们：
//!   打开一个文件不能让类路径多出一个类（见 [`only_in_library_file`]）。
//!
//! 库源码只读：这些类的 `is_source` 始终为 `false`，不参与工作区的类索引和诊断。

use std::sync::Arc;

use base_db::{workspace, Db, FileKind, SourceFile};
use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::{
    data::{ClassData, CopyOrigin, FieldData, MethodData, Modifiers, TypeRef},
    index::{item_tree, source_class_index},
    keys::{ClassKey, ClassRef},
    ClassId, Platform,
};

/// 打开的库源码文件里的具名类。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LibrarySourceIndex {
    /// `(二进制名, 来源容器下标)` → `(文件, ItemTree::classes 的下标)`。
    /// `None` 容器表示宿主未记录来源，兜底匹配主二进制副本。
    by_container: FxHashMap<(SmolStr, Option<u32>), (SourceFile, u32)>,
    /// 按二进制名找到的任意一份打开的库源码（用于只出现在库源码、不在 class 文件里的类）。
    by_name: FxHashMap<SmolStr, (SourceFile, u32)>,
}

impl LibrarySourceIndex {
    pub fn get(&self, binary_name: &str) -> Option<(SourceFile, u32)> {
        self.by_name.get(binary_name).copied()
    }

    pub fn get_in_container(
        &self,
        binary_name: &str,
        container: u32,
        is_primary_binary: bool,
    ) -> Option<(SourceFile, u32)> {
        let name = SmolStr::new(binary_name);
        self.by_container
            .get(&(name.clone(), Some(container)))
            .copied()
            .or_else(|| {
                is_primary_binary
                    .then(|| self.by_container.get(&(name, None)).copied())
                    .flatten()
            })
    }
}

/// 平台 `platform` 的依赖库和 JDK 里打开着的源码文件。
pub fn library_source_index(db: &dyn Db, platform: Platform) -> Arc<LibrarySourceIndex> {
    library_source_index_tracked(db, workspace(db))[platform.index() as usize].clone()
}

/// 每个平台的 [`library_source_index`]，键里不带平台的理由同 `source_class_index_tracked`。
#[salsa::tracked(returns(ref))]
fn library_source_index_tracked(
    db: &dyn Db,
    _ws: base_db::Workspace,
) -> Vec<Arc<LibrarySourceIndex>> {
    let mut files: Vec<_> = workspace(db)
        .files(db)
        .iter()
        .filter_map(|(id, entry)| match entry.kind {
            FileKind::Library { container } => {
                let platform = Platform::of_kind(db, entry.source, entry.kind);
                Some((id, entry.source, container, platform))
            }
            FileKind::Workspace { .. } => None,
        })
        .collect();
    files.sort_by_key(|(id, _, _, _)| *id);
    let mut indexes: Vec<LibrarySourceIndex> = Vec::new();
    indexes.resize_with(Platform::all(db).len(), Default::default);
    for (_, file, container, platform) in files {
        let index = &mut indexes[platform.index() as usize];
        let tree = item_tree(db, file);
        for (idx, class) in tree.classes.iter().enumerate() {
            let loc = (file, idx as u32);
            index
                .by_container
                .entry((class.binary_name.clone(), container))
                .or_insert(loc);
            index
                .by_name
                .entry(class.binary_name.clone())
                .or_insert(loc);
        }
    }
    indexes.into_iter().map(Arc::new).collect()
}

/// 库源码文件 `file` 里的类归哪个文件：几个路径可以打开同一个库文件（平台合并之后，以前各平台的
/// 标签页都还开着），索引只认其中一个，别的文件里的方法体不属于任何类。内容相同，语义查询都用它。
pub fn library_file_owner(db: &dyn Db, file: SourceFile) -> SourceFile {
    let Some(FileKind::Library { container }) = crate::visibility::file_kind_of(db, file) else {
        return file;
    };
    let index = library_source_index(db, Platform::of_file(db, file));
    let owner = item_tree(db, file).classes.first().and_then(|class| {
        let key = (class.binary_name.clone(), container);
        index.by_container.get(&key).map(|(owner, _)| *owner)
    });
    owner
        .filter(|owner| owner.text(db) == file.text(db))
        .unwrap_or(file)
}

/// 类在打开的库源码文件里的位置：`(文件, ItemTree::classes 的下标)`。
///
/// 单独做成按类缓存的查询：打开另一个库文件时整张索引会变，但大多数类的结果不变，
/// 依赖它的 `class_data` 也就不必重算。
pub fn open_library_source(db: &dyn Db, class: ClassId) -> Option<(SourceFile, u32)> {
    match ClassKey::new(db, class) {
        ClassKey::Library(class) => open_library_source_tracked(db, class),
        ClassKey::Source(_) => None,
    }
}

#[salsa::tracked(returns(clone))]
fn open_library_source_tracked(db: &dyn Db, class: ClassRef) -> Option<(SourceFile, u32)> {
    let class = class.id(db);
    let name = class.binary_name(db);
    let platform = class.platform(db)?;
    let index = library_source_index(db, platform);
    let class_paths = workspace(db).class_paths(db);
    let first = class_paths.containers_of(platform.index(), &name).next();
    match class.copy_origin(db) {
        Some(CopyOrigin::Source(_)) => None,
        Some(CopyOrigin::Container(container)) => {
            index.get_in_container(&name, container, first == Some(container))
        }
        None => {
            if source_class_index(db, platform).get(&name).is_some() {
                return None;
            }
            match first {
                Some(container) => index.get_in_container(&name, container, true),
                // 只出现在打开的库源码文件里的类（不在类路径中）
                None => index.get(&name),
            }
        }
    }
}

/// 类型在签名比较时的简单形式：只看最后一段名字和数组维数，类型实参忽略。
fn type_key(ty: &TypeRef) -> Option<String> {
    Some(match ty {
        TypeRef::Primitive(p) => p.name().to_owned(),
        TypeRef::Void => "void".to_owned(),
        TypeRef::Path(segments) => segments.last()?.name.to_string(),
        TypeRef::Class { name, .. } => name.rsplit(['/', '$']).next()?.to_owned(),
        TypeRef::TypeVar(name) => name.to_string(),
        TypeRef::Array(element) => format!("{}[]", type_key(element)?),
        TypeRef::Wildcard(_) | TypeRef::Intersection(_) | TypeRef::Error => return None,
    })
}

/// 两组形参类型是否对得上。拿不准的类型（没有泛型签名时被擦除成 `Object` 的类型变量等）不算不同。
fn params_match(binary: &[crate::data::ParamData], source: &[crate::data::ParamData]) -> bool {
    binary.len() == source.len()
        && binary
            .iter()
            .zip(source)
            .all(|(b, s)| match (type_key(&b.ty), type_key(&s.ty)) {
                (Some(b), Some(s)) => b == s || b == "Object",
                _ => true,
            })
}

/// class 文件里的方法在源码里对应哪一个（`source` 的下标）。
fn match_method(binary: &MethodData, source: &[MethodData], taken: &[bool]) -> Option<usize> {
    let candidates: Vec<usize> = source
        .iter()
        .enumerate()
        .filter(|(idx, s)| {
            !taken[*idx]
                && s.is_constructor == binary.is_constructor
                && (binary.is_constructor || s.name == binary.name)
        })
        .map(|(idx, _)| idx)
        .collect();
    // 形参完全对得上的
    let exact: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&idx| params_match(&binary.params, &source[idx].params))
        .collect();
    if let Some(&first) = exact.first() {
        return Some(first);
    }
    // 内部类、枚举的构造器在 class 文件里多出前置的合成形参（外层实例、枚举常量名和序号）
    if binary.is_constructor {
        let suffix = candidates.iter().copied().find(|&idx| {
            let n = source[idx].params.len();
            n < binary.params.len()
                && params_match(
                    &binary.params[binary.params.len() - n..],
                    &source[idx].params,
                )
        });
        if suffix.is_some() {
            return suffix;
        }
    }
    // 名字唯一时直接对上
    (candidates.len() == 1).then(|| candidates[0])
}

/// 把打开的库源码里的声明位置合并进 class 文件得到的 `ClassData`。
pub(crate) fn merge_library_source(data: &mut ClassData, source: &ClassData) {
    data.decl = source.decl;

    let mut taken = vec![false; source.methods.len()];
    for method in &mut data.methods {
        if let Some(idx) = match_method(method, &source.methods, &taken) {
            taken[idx] = true;
            let matched = &source.methods[idx];
            method.decl = matched.decl;
            // 没有 `MethodParameters` 属性时 class 文件里没有形参名，用源码里的
            if method.params.len() == matched.params.len() {
                for (param, source_param) in method.params.iter_mut().zip(&matched.params) {
                    if param.name.is_none() {
                        param.name = source_param.name.clone();
                    }
                }
            }
        }
    }
    // 源码里有、class 文件里没有的方法（ct.sym 去掉的私有方法等）
    for (idx, method) in source.methods.iter().enumerate() {
        if !taken[idx] && method.decl.is_some() && !method.flags.contains(Modifiers::SYNTHETIC) {
            data.methods.push(method.clone());
        }
    }

    let mut extra_fields: Vec<FieldData> = Vec::new();
    for field in &source.fields {
        match data.fields.iter_mut().find(|f| f.name == field.name) {
            Some(existing) => existing.decl = field.decl,
            None if field.decl.is_some() && !field.flags.contains(Modifiers::SYNTHETIC) => {
                extra_fields.push(field.clone());
            }
            None => {}
        }
    }
    data.fields.extend(extra_fields);

    for nested in &source.nested {
        if !data.nested.contains(nested) {
            data.nested.push(nested.clone());
        }
    }
}

/// 只在库源码里出现的类：按源码的签名，但标记为非工作区源码。
pub(crate) fn library_only_class(source: &ClassData) -> ClassData {
    ClassData {
        is_source: false,
        ..source.clone()
    }
}

pub fn library_accessors(
    db: &dyn Db,
    class: ClassId,
) -> Vec<(crate::MethodId, crate::FieldId, crate::AccessorKind)> {
    let ClassKey::Library(class) = ClassKey::new(db, class) else {
        return Vec::new();
    };
    library_accessors_tracked(db, class)
}

#[salsa::tracked(returns(clone))]
fn library_accessors_tracked(
    db: &dyn Db,
    class: ClassRef,
) -> Vec<(crate::MethodId, crate::FieldId, crate::AccessorKind)> {
    let class = class.id(db);
    if !matches!(
        crate::class_origin(db, class),
        Some(crate::ClassOrigin::Binary { .. })
    ) {
        return Vec::new();
    }
    let Some(data) = crate::class_data(db, class) else {
        return Vec::new();
    };
    let Some((file, idx)) = open_library_source(db, class) else {
        return Vec::new();
    };
    let tree = item_tree(db, file);
    let Some(source) = tree.classes.get(idx as usize) else {
        return Vec::new();
    };
    binary_accessor_pairs(&data, source)
        .into_iter()
        .map(|(method, field, kind)| {
            (
                crate::MethodId { class, idx: method },
                crate::FieldId { class, idx: field },
                kind,
            )
        })
        .collect()
}

fn binary_accessor_pairs(
    data: &ClassData,
    source: &ClassData,
) -> Vec<(u32, u32, crate::AccessorKind)> {
    use crate::AccessorKind;

    let mut pairs = Vec::new();
    for (field_idx, field) in data.fields.iter().enumerate() {
        let Some(source_field) = source.fields.iter().find(|candidate| {
            candidate.name == field.name
                && candidate.decl.is_some()
                && !candidate.flags.contains(Modifiers::SYNTHETIC)
        }) else {
            continue;
        };
        let Some(source_type) = type_key(&source_field.ty) else {
            continue;
        };
        if type_key(&field.ty).as_ref() != Some(&source_type)
            || field.flags.is_static() != source_field.flags.is_static()
        {
            continue;
        }
        for (method_idx, method) in data.methods.iter().enumerate() {
            let Some(generated) = source.methods.iter().find(|candidate| {
                !candidate.is_constructor
                    && candidate.flags.contains(Modifiers::SYNTHETIC)
                    && candidate.decl == source_field.decl
                    && candidate.name == method.name
                    && params_match(&method.params, &candidate.params)
            }) else {
                continue;
            };
            if method.is_constructor
                || method.flags.is_static() != field.flags.is_static()
                || generated.flags.is_static() != source_field.flags.is_static()
            {
                continue;
            }
            let kind = if method.params.is_empty() && method.ret == field.ty {
                AccessorKind::Getter
            } else if method.params.len() == 1
                && method.params[0].ty == field.ty
                && !field.flags.is_final()
                && !source_field.flags.is_final()
                && (method.ret == TypeRef::Void
                    || matches!(&method.ret, TypeRef::Class { name, .. } if name == &data.binary_name))
            {
                if AccessorKind::of(source_field, generated) == Some(AccessorKind::Wither) {
                    AccessorKind::Wither
                } else if method.ret == TypeRef::Void
                    || generated.name.starts_with("set")
                    || source.methods.iter().any(|getter| {
                        getter.flags.contains(Modifiers::SYNTHETIC)
                            && getter.decl == generated.decl
                            && getter.name == generated.name
                            && getter.params.is_empty()
                    })
                {
                    AccessorKind::Setter
                } else {
                    continue;
                }
            } else {
                continue;
            };
            pairs.push((method_idx as u32, field_idx as u32, kind));
        }
    }
    pairs
}

/// Whether `from` cannot use `class` because only an open library file declares it: `from` is compiled
/// with a known class path, and the class is neither there nor in the sources of the workspace.
/// [`crate::lookup_class`] finds such a class whoever asks, so a diagnostic that asks whether a class
/// exists has to leave it out. A nested class goes with its outermost class, as it does in an import.
pub fn only_in_library_file(db: &dyn Db, from: SourceFile, class: ClassId) -> bool {
    let platform = Platform::of_class(db, class);
    let name = crate::outermost_class(db, class).binary_name(db);
    !workspace(db)
        .class_paths(db)
        .view(platform.index())
        .contains(&name)
        && source_class_index(db, platform)
            .get_with_kind(&name)
            .is_none()
        && library_source_index(db, platform)
            .get(name.as_str())
            .is_some()
        && crate::visibility::has_known_class_path(db, from)
}
