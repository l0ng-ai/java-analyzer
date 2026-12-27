//! 按类缓存的查询用的键。
//!
//! 追踪函数有多个参数时，salsa 自动驻留参数，但驻留的编号不知道声明还在不在：低耐久度的编号
//! 只要当前版本还没用到，就可能让给新的参数，以它为键的缓存、连同依赖这些缓存的方法体推断都要
//! 重算；耐久度高的又永远不回收，类改名之后旧的缓存一直留着。源码里的类因此用追踪结构体作键：
//! 声明还在，键就不变；声明没了，键和以它为键的缓存一起释放。

use base_db::{Db, FileKind, SourceFile};
use rustc_hash::FxHashSet;
use smol_str::SmolStr;

use crate::{
    data::CopyOrigin,
    index::{item_tree, source_class_index, source_declaration},
    visibility::file_kind_of,
    ClassId, Platform,
};

/// 工作区源码里声明的类。
#[salsa::tracked]
pub struct SourceClass<'db> {
    #[returns(copy)]
    file: SourceFile,
    #[returns(copy)]
    platform: Platform,
    #[returns(ref)]
    name: SmolStr,
}

impl SourceClass<'_> {
    /// 查到这个类时才登记它的名字。
    fn id(self, db: &dyn Db) -> ClassId {
        let (file, platform, name) = (self.file(db), self.platform(db), self.name(db));
        match source_class_index(db, platform).get(name) {
            Some((first, _)) if first != file => {
                let origin = CopyOrigin::Source(file.file_id(db).0);
                ClassId::copy(db, platform, name, origin)
            }
            _ => ClassId::primary(db, platform, name),
        }
    }
}

/// 查过的类名。不回收：源码类的旧名字只留下这一项和 [`class_key`] 的结果，不留类的缓存。
#[salsa::interned(unsafe(no_lifetime), revisions = usize::MAX)]
pub struct ClassRef {
    #[returns(copy)]
    pub id: ClassId,
}

/// 一个类。只在查询的参数里用，除了 [`class_key`] 不要放进查询的结果：
/// 声明没了以后不能再读它。
#[derive(Clone, Copy, PartialEq, Eq, Hash, salsa::Supertype, salsa::SalsaValue)]
pub enum ClassKey<'db> {
    Source(SourceClass<'db>),
    /// 类路径上的、或者打开的库源码文件里的类
    Library(ClassRef),
}

impl<'db> ClassKey<'db> {
    pub fn new(db: &'db dyn Db, id: ClassId) -> ClassKey<'db> {
        class_key(db, ClassRef::new(db, id))
    }

    pub fn id(self, db: &dyn Db) -> ClassId {
        match self {
            ClassKey::Source(class) => class.id(db),
            ClassKey::Library(class) => class.id(db),
        }
    }
}

#[salsa::tracked(returns(clone))]
fn class_key<'db>(db: &'db dyn Db, class: ClassRef) -> ClassKey<'db> {
    source_declaration(db, class.id(db))
        .and_then(|(file, idx)| *file_class_keys(db, file).get(idx as usize)?)
        .map_or(ClassKey::Library(class), ClassKey::Source)
}

/// 文件里各个类的键，顺序同 `ItemTree::classes`；同一个文件里重名的类只有第一个有键。
///
/// 按文件建，用到哪个文件才建哪个；不问类索引，也不登记类名：别的文件增减类时不必核对，
/// 没查过的类不留下名字。文件离开工作区之后要用 [`release_class_keys`] 释放。
#[salsa::tracked(returns(ref))]
pub(crate) fn file_class_keys<'db>(
    db: &'db dyn Db,
    file: SourceFile,
) -> Vec<Option<SourceClass<'db>>> {
    let Some(kind @ FileKind::Workspace { .. }) = file_kind_of(db, file) else {
        return Vec::new();
    };
    let platform = Platform::of_kind(db, file, kind);
    let tree = item_tree(db, file);
    // 从这里开始不再查询：建了一部分才被取消的话，已经建好的键没有查询认领，不会再释放
    db.keyed_files().lock().unwrap().insert(file);
    let mut seen = FxHashSet::default();
    let classes = tree.classes.iter().map(|class| &class.binary_name);
    classes
        .map(|name| {
            seen.insert(name)
                .then(|| SourceClass::new(db, file, platform, name.clone()))
        })
        .collect()
}

/// 释放离开了工作区的文件的键，以及以它们为键的缓存。没建过键的文件什么也不做。
pub fn release_class_keys(db: &dyn Db, file: SourceFile) {
    let keyed = db.keyed_files().lock().unwrap().remove(&file);
    if keyed {
        file_class_keys(db, file);
    }
}
