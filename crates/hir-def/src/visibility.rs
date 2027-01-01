//! 类的可见性按工程图里的模块依赖来定，和 javac 编译一个模块时的类路径一致：
//!
//! - 主源码根里的代码看到：本模块的主代码（含生成代码）、以非 test / runtime scope 依赖的
//!   模块的主代码和依赖库、以 `test-jar` 依赖的模块的测试代码；
//! - 测试源码根里的代码另外看到本模块的测试代码和所有 scope 的依赖；
//! - JDK 和不属于任何依赖库的类路径容器谁都能看到。
//!
//! 导入器（Maven / Gradle）已经把传递依赖展开在 `ModuleData::dependencies` 里，这里只看直接列出的依赖。
//! 不在任何模块里的散落文件、库源码文件以及生成代码不受限制（生成代码分不清主 / 测试，宽松处理）。
//!
//! 同名的类出现在多个模块、源码和 jar 或多个 jar 里时，每一份是一个独立的 `ClassId`。
//! 从文件出发按名字解析时（[`lookup_class_from`]）按 javac 类路径的顺序挑看得到的那一份：
//! 本模块（测试代码先看本模块的测试代码）→ JDK → 依赖（按依赖列表的顺序，模块和依赖库交错）→
//! 散落文件 → 其他谁都能看到的类路径容器 → 模块列出的重新打包的 jar → 编译输出目录里别的语言的类。JDK 排在依赖前面：javac 先查启动类路径（JDK 9 起
//! JDK 模块里的包也不会从类路径上读），依赖 jar 里带的同名类（`xml-apis` 里旧版的
//! `org.w3c.dom`）遮不住 JDK 的。jar 里放错路径的类 javac 读不到，只有看不到别的时才用。

use std::{
    hash::BuildHasher,
    path::{Path, PathBuf},
    sync::Arc,
};

use base_db::{
    workspace, ClassPaths, Db, DependencyTarget, FileKind, ModuleData, ModuleId, Place, Scope,
    SourceFile, SourceRootKind, WindowGroup, Workspace,
};
use classfile::{ClassContainer, ClassRef};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use crate::{
    class_header, class_in_origin, class_origin, file_scope, has_copies, lookup_any_class,
    package_classes, package_exists, source_class_index, ClassId, ClassOrigin, Name, Platform,
    SourceClassIndex, Visibility,
};

/// 定长位集，下标是模块号或类路径容器号。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn with_len(len: usize) -> BitSet {
        BitSet {
            words: vec![0; len.div_ceil(64)],
        }
    }

    fn insert(&mut self, idx: usize) {
        if let Some(word) = self.words.get_mut(idx / 64) {
            *word |= 1 << (idx % 64);
        }
    }

    fn contains(&self, idx: usize) -> bool {
        self.words
            .get(idx / 64)
            .is_some_and(|word| word & (1 << (idx % 64)) != 0)
    }

    fn is_superset(&self, other: &BitSet) -> bool {
        self.words
            .iter()
            .zip(&other.words)
            .all(|(mine, theirs)| theirs & !mine == 0)
    }
}

/// 一个模块里的一种代码（主代码或测试代码）能看到的范围。
#[derive(Debug, Default, PartialEq, Eq)]
struct Sight {
    /// 能看到工作区和类路径上的全部类，不必逐个检查
    all: bool,
    /// 能看到主代码（含生成代码）的模块
    main: BitSet,
    /// 能看到测试代码的模块
    tests: BitSet,
    /// 能看到的类路径容器
    containers: BitSet,
    /// `(模块, 是否测试代码)` → 它在依赖列表里的位置（同名类挑副本时的先后）
    module_ranks: FxHashMap<(u32, bool), u32>,
    /// 依赖库的类路径容器 → 它在依赖列表里的位置
    container_ranks: FxHashMap<u32, u32>,
    /// [`base_db::ModuleData::replaced_jars`] 的（类路径容器，是不是另一个版本，版本不明时为 `None`），按依赖列表的顺序
    replaced: Vec<(u32, Option<bool>)>,
}

/// 同名类各副本的先后：本模块的测试代码、本模块的主代码、JDK、依赖（按列表顺序）、散落文件、
/// 其他公共容器。
const RANK_OWN_TESTS: u32 = 0;
const RANK_OWN_MAIN: u32 = 1;
const RANK_JDK: u32 = 2;
const RANK_DEPENDENCY: u32 = 1 << 23;
const RANK_UNRESTRICTED: u32 = 1 << 24;
const RANK_SHARED: u32 = 1 << 25;
/// The position of [`base_db::ModuleData::repackaged_jars`] among the dependencies: after every other copy
const REPACKAGED_POSITION: u32 = 1 << 26;
/// The position of the classes in the output directories that have no Java source: the last ones
const OUTPUT_POSITION: u32 = 1 << 27;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct VisibilityIndex {
    /// 每个模块两份：`[主代码, 测试代码]`
    modules: Vec<[Sight; 2]>,
    /// Containers with classes from the output directories, with the module they belong to and whether
    /// they are test code
    outputs: FxHashMap<u32, (ModuleId, bool)>,
}

/// 每个模块能看到什么。取决于工程图、类路径和哪些模块里有文件；文件增删后结果通常不变，
/// 依赖它的查询不会失效。
#[salsa::tracked(returns(clone))]
fn visibility_index(db: &dyn Db, ws: Workspace) -> Arc<VisibilityIndex> {
    let project = ws.project(db);
    let class_path = ws.class_paths(db);
    let module_count = project.modules.len();
    let container_count = class_path.container_count();

    // jar → 类路径容器；不属于任何依赖库的容器（JDK 等）谁都能看到
    let mut jar_containers: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    for idx in 0..container_count {
        if let Some(path) = class_path.container_path_at(idx as u32) {
            jar_containers.entry(path).or_default().push(idx);
        }
    }
    let repackaged = project.modules.iter().flat_map(|m| &m.repackaged_jars);
    let library_jars: FxHashSet<&Path> = (project.libraries.iter().map(|l| l.jar.as_path()))
        .chain(repackaged.map(|(jar, _)| jar.as_path()))
        .chain(project.modules.iter().filter_map(|m| m.artifact.as_deref()))
        .chain(
            (project.modules.iter()).flat_map(|m| m.output_dirs.iter().map(|d| d.path.as_path())),
        )
        .collect();
    let mut shared = BitSet::with_len(container_count);
    for idx in 0..container_count {
        let owned = class_path
            .container_path_at(idx as u32)
            .is_some_and(|path| library_jars.contains(path));
        if !owned {
            shared.insert(idx);
        }
    }
    // 实际有主代码 / 测试代码文件的模块：能看到它们全部的代码不必逐个检查
    let mut all_main = BitSet::with_len(module_count);
    let mut all_tests = BitSet::with_len(module_count);
    for (_, entry) in ws.files(db).iter() {
        if let FileKind::Workspace {
            module: Some(module),
            root,
        } = entry.kind
        {
            match root {
                SourceRootKind::Test | SourceRootKind::GeneratedTest => {
                    all_tests.insert(module.0 as usize)
                }
                SourceRootKind::Main | SourceRootKind::Generated => {
                    all_main.insert(module.0 as usize)
                }
            }
        }
    }
    // 每个平台自己的全部容器，和其中谁都能看到的
    let platforms: Vec<(BitSet, BitSet)> = (0..class_path.platform_count() as u32)
        .map(|platform| {
            let mut all = BitSet::with_len(container_count);
            let mut everyones = BitSet::with_len(container_count);
            let count = class_path.view(platform).container_count() as u32;
            for idx in (0..count).map(|local| class_path.global(platform, local) as usize) {
                all.insert(idx);
                if shared.contains(idx) {
                    everyones.insert(idx);
                }
            }
            (all, everyones)
        })
        .collect();

    let mut index = VisibilityIndex::default();
    for (idx, module) in project.modules.iter().enumerate() {
        for dir in &module.output_dirs {
            let owner = (ModuleId(idx as u32), dir.kind.is_test());
            for container in jar_containers.get(dir.path.as_path()).into_iter().flatten() {
                if class_path.is_repackaged_container(*container as u32) {
                    index.outputs.entry(*container as u32).or_insert(owner);
                }
            }
        }
        let platform = class_path.plan().module_platform(ModuleId(idx as u32));
        let (all_containers, shared) = &platforms[platform as usize];
        let sight = |test: bool| {
            let mut sight = Sight {
                all: false,
                main: BitSet::with_len(module_count),
                tests: BitSet::with_len(module_count),
                containers: shared.clone(),
                module_ranks: FxHashMap::default(),
                container_ranks: FxHashMap::default(),
                replaced: Vec::new(),
            };
            let containers_at = |jar: &Path| {
                let containers = jar_containers.get(jar).into_iter().flatten().copied();
                containers.filter(|container| all_containers.contains(*container))
            };
            let library_containers = |id: base_db::LibraryId| {
                let library = project.libraries.get(id.0 as usize);
                library.into_iter().flat_map(|lib| containers_at(&lib.jar))
            };
            for replaced in &module.replaced_jars {
                let dep = replaced.jar;
                if !test && matches!(dep.scope, Scope::Test | Scope::Runtime) {
                    continue;
                }
                if let DependencyTarget::Library(id) = dep.target {
                    let containers = library_containers(id);
                    sight
                        .replaced
                        .extend(containers.map(|c| (c as u32, replaced.other_version)));
                }
            }
            sight.main.insert(idx);
            if test {
                sight.tests.insert(idx);
            }
            let mut bundled: Vec<(usize, u32)> = Vec::new();
            for (pos, dep) in module.dependencies.iter().enumerate() {
                // 主代码的编译类路径不含 test / runtime scope 的依赖
                if !test && matches!(dep.scope, Scope::Test | Scope::Runtime) {
                    continue;
                }
                let pos = pos as u32;
                match dep.target {
                    DependencyTarget::Module(id) => {
                        sight.main.insert(id.0 as usize);
                        sight.module_ranks.entry((id.0, false)).or_insert(pos);
                        let artifact = project.artifact_for(module, id);
                        for container in artifact.into_iter().flat_map(containers_at) {
                            // Listed as a library elsewhere: it has the classes of the module too
                            if !class_path.is_repackaged_container(container as u32) {
                                continue;
                            }
                            let pos = REPACKAGED_POSITION + pos;
                            bundled.push((container, pos));
                            let libraries = class_path.bundled_libraries(container as u32);
                            let libraries = libraries.iter().flat_map(|jar| containers_at(jar));
                            bundled.extend(libraries.map(|c| (c, pos)));
                        }
                    }
                    DependencyTarget::ModuleTests(id) => {
                        sight.tests.insert(id.0 as usize);
                        sight.module_ranks.entry((id.0, true)).or_insert(pos);
                    }
                    DependencyTarget::Library(id) => {
                        for container in library_containers(id) {
                            sight.containers.insert(container);
                            sight.container_ranks.entry(container as u32).or_insert(pos);
                        }
                    }
                }
            }
            // After the libraries that the module itself depends on
            for (container, pos) in bundled {
                sight.containers.insert(container);
                sight.container_ranks.entry(container as u32).or_insert(pos);
            }
            for (pos, (jar, scope)) in module.repackaged_jars.iter().enumerate() {
                if !test && matches!(scope, Scope::Test | Scope::Runtime) {
                    continue;
                }
                for container in containers_at(jar) {
                    sight.containers.insert(container);
                    let pos = REPACKAGED_POSITION + pos as u32;
                    sight.container_ranks.entry(container as u32).or_insert(pos);
                }
            }
            let outputs = project.outputs_seen_by(ModuleId(idx as u32), test);
            for (pos, dir) in outputs.enumerate() {
                for container in containers_at(dir) {
                    // Listed as a library elsewhere: it has the classes of the module too
                    if !class_path.is_repackaged_container(container as u32) {
                        continue;
                    }
                    sight.containers.insert(container);
                    let pos = OUTPUT_POSITION + pos as u32;
                    sight.container_ranks.entry(container as u32).or_insert(pos);
                }
            }
            sight.all = sight.main.is_superset(&all_main)
                && sight.tests.is_superset(&all_tests)
                && sight.containers.is_superset(all_containers);
            sight
        };
        index.modules.push([sight(false), sight(true)]);
    }
    Arc::new(index)
}

/// 文件在工程里的角色。单独做成查询：文件集合变化时只要这个文件的角色没变，依赖它的结果就不失效。
#[salsa::tracked(returns(clone))]
pub(crate) fn file_kind_of(db: &dyn Db, file: SourceFile) -> Option<FileKind> {
    workspace(db)
        .files(db)
        .get(file.file_id(db))
        .map(|e| e.kind)
}

/// 决定文件属于哪一组窗口的位置，见 [`Place`]。
pub fn place_of(db: &dyn Db, file: SourceFile) -> Place {
    file_kind_of(db, file).map_or(Place::Library, |kind| Place::new(db, file, kind))
}

/// 打开文件 `file` 的那些窗口。
pub fn window_group(db: &dyn Db, file: SourceFile) -> WindowGroup {
    WindowGroup::of(db, &place_of(db, file))
}

/// 文件能看到的范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileSight {
    /// 模块号和是不是测试代码
    Module(ModuleId, bool),
    /// 散落文件：打开它所在的根的那些窗口
    Loose(WindowGroup),
}

/// 库源码文件，以及能看到全部类的文件为 `None`。
/// 按文件缓存：最常见的"什么都看得到"只要一次查询就能确定。
#[salsa::tracked(returns(clone))]
fn file_sight(db: &dyn Db, file: SourceFile) -> Option<FileSight> {
    let (module, test) = match file_kind_of(db, file)? {
        FileKind::Workspace {
            module: Some(module),
            root,
        } => (module, root.is_test()),
        FileKind::Workspace { module: None, .. } => {
            let group = window_group(db, file);
            return (!group.is_all(db)).then_some(FileSight::Loose(group));
        }
        FileKind::Library { .. } => return None,
    };
    let index = visibility_index(db, workspace(db));
    let sight = index.modules.get(module.0 as usize)?;
    (!sight[test as usize].all).then_some(FileSight::Module(module, test))
}

/// 文件所在的模块和是不是测试代码。散落文件、库源码文件为 `None`。
fn file_place(db: &dyn Db, file: SourceFile) -> Option<(ModuleId, bool)> {
    match file_kind_of(db, file)? {
        FileKind::Workspace {
            module: Some(module),
            root,
        } => Some((module, root.is_test())),
        _ => None,
    }
}

/// Whether a build file says what `file` is compiled with. It does not see what only an open library file
/// declares then; other files, which have no such list, do.
pub(crate) fn has_known_class_path(db: &dyn Db, file: SourceFile) -> bool {
    file_place(db, file).is_some_and(|(module, test)| {
        let project = workspace(db).project(db);
        let module = project.modules.get(module.0 as usize);
        // The classes of the class directories are not in the index of the class path
        module.is_none_or(|module| {
            let compilation = &module.compilations[test as usize];
            !compilation.without_build && compilation.class_dirs.is_empty()
        })
    })
}

fn with_sight<R>(db: &dyn Db, from: SourceFile, f: impl FnOnce(&Sight) -> R) -> Option<R> {
    let FileSight::Module(module, test) = file_sight(db, from)? else {
        return None;
    };
    let index = visibility_index(db, workspace(db));
    let sight = index.modules.get(module.0 as usize)?;
    Some(f(&sight[test as usize]))
}

/// `class` 在文件 `from` 里是否可见。`from` 未知（库里的签名等）时不做限制。
pub fn is_visible_from(db: &dyn Db, from: Option<SourceFile>, class: ClassId) -> bool {
    let Some(from) = from else {
        return true;
    };
    match file_sight(db, from) {
        None => true,
        Some(FileSight::Module(module, test)) => {
            let index = visibility_index(db, workspace(db));
            let sight = index.modules.get(module.0 as usize);
            sight.is_none_or(|sight| sight[test as usize].sees(db, class))
                || class_origin(db, class).is_some_and(|origin| uses_test_code(db, from, origin))
        }
        Some(FileSight::Loose(group)) => {
            class_origin(db, class).is_none_or(|origin| group_has(db, group, origin))
        }
    }
}

/// 类的这一份在不在窗口组 `group` 里。
fn group_has(db: &dyn Db, group: WindowGroup, origin: ClassOrigin) -> bool {
    match origin {
        ClassOrigin::Source { file, .. } => {
            file_kind_of(db, file).is_none_or(|kind| group.has_kind(db, file, kind))
        }
        ClassOrigin::Binary { container } => group.has_container(db, container),
    }
}

/// 包 `package`（斜杠形式）在文件 `from` 里是否存在：包里至少有一个这个文件看得到的顶层类。
/// 包里没有类（只有子包）时只看包是否存在。
pub fn package_visible_from(db: &dyn Db, from: SourceFile, package: &str) -> bool {
    let platform = Platform::of_file(db, from);
    if !package_exists(db, platform, package) {
        return false;
    }
    if file_sight(db, from).is_none() {
        return true;
    }
    let names = package_classes(db, platform, package);
    names.is_empty()
        || names.iter().any(|name| {
            let binary = format!("{package}/{name}");
            lookup_any_class(db, platform, &binary)
                .is_none_or(|_| lookup_class_from(db, Some(from), &binary).is_some())
        })
}

/// 在文件 `from` 里，二进制名 `binary_name` 指向哪一份类：只考虑这个文件看得到的副本，
/// 有多份时按类路径的先后挑（见模块文档）。看不到任何一份时返回 `None`。
/// `from` 未知（库里的签名等）时就是主副本。
pub fn lookup_class_from(
    db: &dyn Db,
    from: Option<SourceFile>,
    binary_name: &str,
) -> Option<ClassId> {
    // 这里在名字解析的热路径上：索引只取一次，副本的判断和 `has_copies` 相同
    let class_paths = workspace(db).class_paths(db);
    let platform = match from {
        Some(file) => Platform::of_file_in(db, class_paths.platform_count() as u32, file),
        None => Platform::of_workspace(db),
    };
    let index = source_class_index(db, platform);
    let class_path = class_paths.view(platform.index());
    let source = index.get_with_kind(binary_name);
    let library = class_path.class(binary_name);
    if source.is_none() && library.is_none() {
        // Only an open library file can declare it
        return crate::library_decls::library_source_index(db, platform)
            .get(binary_name)
            .filter(|_| !from.is_some_and(|from| has_known_class_path(db, from)))
            .map(|_| ClassId::primary(db, platform, binary_name));
    }
    let primary = ClassId::primary(db, platform, binary_name);
    let Some(from) = from else {
        return Some(primary);
    };
    let copies = match source {
        Some(_) => library.is_some() || index.is_shadowed(binary_name),
        None => library.is_some_and(ClassRef::is_shadowed),
    };
    if !copies {
        return is_visible_from(db, Some(from), primary).then_some(primary);
    }
    let Some((module, test)) = file_place(db, from) else {
        // 散落文件、库源码文件：自己声明的那份优先；库源码文件里引用的是类路径上的类；否则主副本
        let declared = class_in_origin(db, binary_name, ClassOrigin::Source { file: from, idx: 0 });
        let library = || match file_kind_of(db, from) {
            Some(FileKind::Library { container }) => container
                .and_then(|c| {
                    class_in_origin(db, binary_name, ClassOrigin::Binary { container: c })
                        .or_else(|| lookup_class_from_output(db, c, platform, binary_name))
                })
                .or_else(|| crate::binary_class(db, platform, binary_name)),
            _ => None,
        };
        if let Some(class) = declared.or_else(library) {
            return Some(class);
        }
        let Some(FileSight::Loose(group)) = file_sight(db, from) else {
            return Some(primary);
        };
        let mut origins = origins(&index, class_paths, platform, binary_name)
            .filter(|origin| group_has(db, group, *origin));
        let first = origins.next()?;
        let mut all = std::iter::once(first).chain(origins);
        let best = all
            .find(|origin| !is_misplaced(class_paths, *origin, binary_name))
            .unwrap_or(first);
        return class_in_origin(db, binary_name, best);
    };
    // 最常见的情况：主副本就在本模块里，而且没有更靠前的副本
    if let Some((
        _,
        _,
        FileKind::Workspace {
            module: Some(owner),
            root,
        },
    )) = source
    {
        let own_tests = root.is_test();
        if owner == module && own_tests == test {
            return Some(primary);
        }
    }
    first_copy_seen_by(db, module, test, platform, binary_name).or_else(|| {
        let index = source_class_index(db, platform);
        let origin = origins(&index, workspace(db).class_paths(db), platform, binary_name)
            .find(|origin| uses_test_code(db, from, *origin))?;
        class_in_origin(db, binary_name, origin)
    })
}

/// The copy of a class that comes first for the main or test code of `module`.
fn first_copy_seen_by(
    db: &dyn Db,
    module: ModuleId,
    test: bool,
    platform: Platform,
    binary_name: &str,
) -> Option<ClassId> {
    let class_paths = workspace(db).class_paths(db);
    let index = source_class_index(db, platform);
    let visibility = visibility_index(db, workspace(db));
    let sight = &visibility.modules.get(module.0 as usize)?[test as usize];
    let (_, best) = origins(&index, class_paths, platform, binary_name)
        .filter_map(|origin| Some((sight.rank(db, module, test, origin)?, origin)))
        .min_by_key(|(rank, origin)| (is_misplaced(class_paths, *origin, binary_name), *rank))?;
    class_in_origin(db, binary_name, best)
}

/// The indices in [`base_db::ModuleData::source_sets`] of those that compile `file`.
#[salsa::tracked(returns(ref))]
fn source_sets_of(db: &dyn Db, file: SourceFile) -> Vec<u32> {
    let module = module_with_source_sets(db, file);
    module.map_or(Vec::new(), |module| {
        module.source_sets_of(Path::new(file.dir(db)))
    })
}

fn module_with_source_sets(db: &dyn Db, file: SourceFile) -> Option<&ModuleData> {
    let modules = &workspace(db).project(db).modules;
    let (module, _) = file_place(db, file)?;
    let module = modules.get(module.0 as usize)?;
    (!module.source_sets.is_empty()).then_some(module)
}

/// Whether two files of a module are never compiled together, because they are in different source sets.
pub fn in_other_source_set(db: &dyn Db, file: SourceFile, other: SourceFile) -> bool {
    if module_with_source_sets(db, file).is_none() {
        return false;
    }
    let (sets, others) = (source_sets_of(db, file), source_sets_of(db, other));
    !sets.is_empty() && !others.is_empty() && !others.iter().any(|set| sets.contains(set))
}

/// Whether `origin` is test code of the module that is on the class path of `from`, which is no test code:
/// benchmarks can use the tests, for example. The module only shows its test code to its test code.
fn uses_test_code(db: &dyn Db, from: SourceFile, origin: ClassOrigin) -> bool {
    let ClassOrigin::Source { file, .. } = origin else {
        return false;
    };
    let Some(module) = module_with_source_sets(db, from) else {
        return false;
    };
    let place = file_place(db, from);
    let test_code =
        place.is_some_and(|(owner, test)| !test && file_place(db, file) == Some((owner, true)));
    let sets = source_sets_of(db, from);
    test_code && !sets.is_empty() && {
        let others = source_sets_of(db, file);
        let uses = |set: &u32| &module.source_sets[*set as usize].uses;
        sets.iter()
            .all(|set| uses(set).iter().any(|used| others.contains(used)))
    }
}

/// The module that `container` is an output directory of, and whether that is for test code, when the
/// container has only the classes compiled from other languages than Java.
pub fn module_of_output(db: &dyn Db, container: u32) -> Option<(ModuleId, bool)> {
    let visibility = visibility_index(db, workspace(db));
    visibility.outputs.get(&container).copied()
}

/// What a class in the container `container` means by the name `binary_name`, when the container is an
/// [output directory](module_of_output): what the module sees.
pub(crate) fn lookup_class_from_output(
    db: &dyn Db,
    container: u32,
    platform: Platform,
    binary_name: &str,
) -> Option<ClassId> {
    let (module, test) = module_of_output(db, container)?;
    first_copy_seen_by(db, module, test, platform, binary_name)
}

/// 名为 `binary_name` 的类在平台 `platform` 上的各份：先源码，再按类路径的顺序。
fn origins<'a>(
    index: &'a SourceClassIndex,
    class_paths: &'a ClassPaths,
    platform: Platform,
    binary_name: &'a str,
) -> impl Iterator<Item = ClassOrigin> + 'a {
    index
        .declarations(binary_name)
        .map(|(file, idx)| ClassOrigin::Source { file, idx })
        .chain(
            class_paths
                .containers_of(platform.index(), binary_name)
                .map(|container| ClassOrigin::Binary { container }),
        )
}

/// 编译器读不到放错路径的，只有这样的一份时才用它。
fn is_misplaced(class_paths: &ClassPaths, origin: ClassOrigin, binary_name: &str) -> bool {
    match origin {
        ClassOrigin::Binary { container } => !class_paths.is_at_own_path(container, binary_name),
        ClassOrigin::Source { .. } => false,
    }
}

/// 二进制名为 `binary_name` 的顶层类和 `from` 一起编译，或者由它依赖的模块编译（见
/// [`base_db::Compilation`]），却归一个 `from` 看不到的模块：返回归属模块的那一份。`from` 已经看得到
/// 同名的类、同一处有不止一份、或者 `from` 不由 main / test 编译时返回 `None`。
///
/// 编译时名字存在，但那一份是按归属模块的依赖解析的，不能拿来推断类型，只能用来不报"不存在"。
pub fn borrowed_class(db: &dyn Db, from: SourceFile, binary_name: &str) -> Option<ClassId> {
    if !borrows_sources(db, workspace(db)) {
        return None;
    }
    let index = source_class_index(db, Platform::of_file(db, from));
    let declared: Vec<SourceFile> = index.declarations(binary_name).map(|(f, _)| f).collect();
    if declared.is_empty() {
        return None;
    }
    let (module, test) = file_place(db, from)?;
    let modules = &workspace(db).project(db).modules;
    let data = modules.get(module.0 as usize)?;
    // 哪个目录带进编译的、在那个目录里的路径：两份都相同时是经链接加载了两次的同一个文件
    let compiled = |compilation: &base_db::Compilation, file: SourceFile| {
        let name = format!("{}.java", file.name(db));
        let mut dirs = compilation.sources.iter().enumerate();
        dirs.find_map(|(idx, dir)| Some((idx, dir.compiled_as(file.dir(db), &name)?)))
    };
    compiled(&data.compilations[test as usize], from)?;
    // 和 javac 一样：先看一起编译的源码，再看类路径上第一个有它的地方
    let own = data.compilations[..=test as usize].iter().rev();
    let mut places = own.chain(
        dependencies(data, test).filter_map(|target| dependency_compilation(modules, target)),
    );
    let file = places.find_map(|compilation| {
        let mut here = declared
            .iter()
            .filter_map(|file| Some((*file, compiled(compilation, *file)?)));
        let (first, place) = here.next()?;
        Some(here.all(|(_, other)| other == place).then_some(first))
    })??;
    let class = crate::class_in_file(db, file, binary_name);
    // `A$B` 是 `A.B` 的二进制名，源码里不能这样写
    let top_level =
        crate::signatures::class_header(db, class)?.name == *binary_name.rsplit('/').next()?;
    // 最后才查：要读 jar 和文件系统
    (top_level && !is_named_module(db, module) && !sees_class(db, from, binary_name))
        .then_some(class)
}

/// 编译 `from` 时，除了 [`borrowed_class`] 以外有没有二进制名为 `binary_name` 的类。比
/// [`lookup_class_from`] 多看索引里没有的地方：类路径上的目录、[`classfile::unlisted_classes`]。
pub(crate) fn sees_class(db: &dyn Db, from: SourceFile, binary_name: &str) -> bool {
    if lookup_class_from(db, Some(from), binary_name).is_some() {
        return true;
    }
    let Some((module, test)) = file_place(db, from) else {
        return false;
    };
    let ws = workspace(db);
    let modules = &ws.project(db).modules;
    let Some(data) = modules.get(module.0 as usize) else {
        return false;
    };
    let entry = format!("{binary_name}.class");
    let in_dirs = |dirs: &[std::path::PathBuf]| dirs.iter().any(|dir| dir.join(&entry).is_file());
    in_dirs(&data.compilations[test as usize].class_dirs)
        || dependencies(data, test).any(|target| {
            let DependencyTarget::Library(library) = target else {
                return false;
            };
            let (classes, dirs) = &*unlisted_library_classes(db, ws, library.0);
            classes.contains(binary_name) || in_dirs(dirs)
        })
}

/// 有没有模块编译别的模块的目录。大多数工程没有，不必为解析不了的名字再找一遍。
#[salsa::tracked(returns(clone))]
pub fn borrows_sources(db: &dyn Db, ws: Workspace) -> bool {
    let modules = &ws.project(db).modules;
    let mut compilations = modules.iter().flat_map(|module| &module.compilations);
    if compilations.any(|c| c.sources.iter().any(|dir| !dir.links.is_empty())) {
        return true;
    }
    let mut roots: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    let mut compiled: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    for (idx, module) in modules.iter().enumerate() {
        for root in &module.source_roots {
            roots.entry(&root.path).or_default().push(idx);
        }
        for dir in module.compilations.iter().flat_map(|c| &c.sources) {
            compiled.entry(&dir.path).or_default().push(idx);
        }
    }
    let shared = |a: &FxHashMap<&Path, Vec<usize>>, b: &FxHashMap<&Path, Vec<usize>>| {
        a.iter().any(|(path, users)| {
            path.ancestors().filter_map(|dir| b.get(dir)).any(|others| {
                others
                    .iter()
                    .any(|other| users.iter().any(|user| user != other))
            })
        })
    };
    shared(&compiled, &roots) || shared(&roots, &compiled)
}

type UnlistedClasses = (FxHashSet<String>, Vec<std::path::PathBuf>);

#[salsa::tracked(returns(clone))]
fn unlisted_library_classes(db: &dyn Db, ws: Workspace, library: u32) -> Arc<UnlistedClasses> {
    let libraries = &ws.project(db).libraries;
    let library = libraries.get(library as usize);
    Arc::new(library.map_or_else(Default::default, |library| {
        classfile::unlisted_classes(&library.jar)
    }))
}

/// 模块的主代码（`test`：测试代码）编译时类路径上的依赖，按顺序。
fn dependencies(
    module: &base_db::ModuleData,
    test: bool,
) -> impl Iterator<Item = DependencyTarget> + '_ {
    let deps = module.dependencies.iter();
    deps.filter(move |dep| test || !matches!(dep.scope, Scope::Test | Scope::Runtime))
        .map(|dep| dep.target)
}

fn dependency_compilation(
    modules: &[base_db::ModuleData],
    target: DependencyTarget,
) -> Option<&base_db::Compilation> {
    let (module, set) = match target {
        DependencyTarget::Module(module) => (module, 0),
        DependencyTarget::ModuleTests(module) => (module, 1),
        DependencyTarget::Library(_) => return None,
    };
    Some(&modules.get(module.0 as usize)?.compilations[set])
}

/// 模块里有 `module-info.java`：类还要可读、所在的包要导出才看得到。
fn is_named_module(db: &dyn Db, module: ModuleId) -> bool {
    named_modules(db, workspace(db)).contains(&module)
}

#[salsa::tracked(returns(ref))]
fn named_modules(db: &dyn Db, _ws: Workspace) -> Vec<ModuleId> {
    base_db::rely_on_edited_sources(db);
    let chunks = crate::index::workspace_class_names(db);
    let files = chunks.iter().flat_map(|chunk| chunk.files.iter());
    files
        .filter(|(_, _, names)| names.module.is_some())
        .filter_map(|(_, kind, _)| match kind {
            FileKind::Workspace { module, .. } => *module,
            _ => None,
        })
        .collect()
}

/// 全限定名 `segments` 在编译 `from` 时能不能指向 [`base_db::ModuleData::replaced_jars`] 里的一个顶层类。
/// 嵌套类、所在工程模块有 `module-info.java` 的文件说不准，返回 `false`。
///
/// 工作区里的模块版本相同时，源码比 jar 新，jar 里多出来的类多半是刚删掉的，要报；只有同一个窗口里
/// 除 `from` 所在的模块之外还有模块有这个类的源码时才算。
///
/// 只能用来不报"不存在"，不能拿来推断类型：它的签名里的类在工作区里是另一个版本。
pub fn class_in_replaced_jar(db: &dyn Db, from: SourceFile, segments: &[Name]) -> bool {
    replaced_jar_top_level(db, from, segments, false).is_some()
}

/// For the additional explicit-import fallback, only use the first actual
/// classpath copy, and only when its open checkout is a different version.
/// Same-version source deletions must continue to be diagnosed.
fn replaced_jar_top_level(
    db: &dyn Db,
    from: SourceFile,
    segments: &[Name],
    different_version_only: bool,
) -> Option<(ClassId, u32)> {
    let (module, test) = file_place(db, from)?;
    let visibility = visibility_index(db, workspace(db));
    let sights = visibility.modules.get(module.0 as usize)?;
    let replaced = &sights[test as usize].replaced;
    if replaced.is_empty() {
        return None;
    }
    let name = segments.join("/");
    let platform = Platform::of_file(db, from).index();
    let class_paths = workspace(db).class_paths(db);
    let containers: Vec<u32> = class_paths.containers_of(platform, &name).collect();
    let copies: Vec<(u32, bool)> = replaced
        .iter()
        .filter(|(container, _)| containers.contains(container))
        .filter_map(|(container, other_version)| Some((*container, (*other_version)?)))
        .collect();
    let accessible = |container| {
        let class = class_in_origin(db, &name, ClassOrigin::Binary { container })?;
        let data = class_header(db, class)?;
        // A nested class binary name is not a canonical source-level name.
        (data.outer.is_none()
            && segments.last() == Some(&data.name)
            && (data.flags.visibility() == Visibility::Public
                || data.package() == file_scope(db, from).package()))
        .then_some((class, container))
    };
    let chosen = if different_version_only {
        let (container, other_version) = copies.first().copied()?;
        other_version.then(|| accessible(container)).flatten()
    } else {
        // Preserve the original top-level-only selection policy.
        copies
            .iter()
            .find(|(_, other_version)| *other_version)
            .and_then(|(container, _)| accessible(*container))
            .or_else(|| {
                let (container, _) = copies.first()?;
                has_source_in_another_module(db, module, &name)
                    .then(|| accessible(*container))
                    .flatten()
            })
    };
    chosen.filter(|_| !is_named_module(db, module))
}

/// Look for an accessible, directly declared nested type in the *same jar*
/// as its owner. Never use member_type(): it would follow a mixed source and
/// binary hierarchy and could pick another version or a test-only copy.
fn replaced_jar_nested_type(
    db: &dyn Db,
    file: SourceFile,
    owner: ClassId,
    container: u32,
    member: &Name,
) -> Option<ClassId> {
    let parent = class_header(db, owner)?;
    if !parent.nested.contains(member) {
        return None;
    }
    let binary = format!("{}${member}", parent.binary_name);
    let class = class_in_origin(db, &binary, ClassOrigin::Binary { container })?;
    let data = class_header(db, class)?;
    let accessible = match data.flags.visibility() {
        Visibility::Public => true,
        Visibility::Private => false,
        _ => data.package() == file_scope(db, file).package(),
    };
    (data.outer.as_ref() == Some(&parent.binary_name) && &data.name == member && accessible)
        .then_some(class)
}

/// Return the direct accessible class denoted by a canonical import path in
/// a replaced jar of a different version. A visible outer class fixes normal
/// source resolution; do not supplement its members from an installed jar.
fn replaced_jar_qualified_type(
    db: &dyn Db,
    file: SourceFile,
    segments: &[Name],
) -> Option<(ClassId, u32)> {
    for pos in 1..segments.len() {
        let prefix = &segments[..=pos];
        if lookup_class_from(db, Some(file), &prefix.join("/")).is_some() {
            return None;
        }
        if let Some((mut class, container)) = replaced_jar_top_level(db, file, prefix, true) {
            for member in &segments[pos + 1..] {
                class = replaced_jar_nested_type(db, file, class, container, member)?;
            }
            return Some((class, container));
        }
    }
    None
}

/// Existence-only diagnostic fallback for a single nested type import or a
/// single static member import from a replaced Maven jar. Some(true) means
/// the imported name denotes a type, Some(false) a field/method only. None
/// means the import cannot be proven. No signature from this jar is used
/// for inference or navigation.
pub fn explicit_import_in_replaced_jar(
    db: &dyn Db,
    file: SourceFile,
    segments: &[Name],
    is_static: bool,
) -> Option<bool> {
    // Almost all ordinary workspaces have no replaced dependency jars.
    // Avoid probing qualified paths (and their visibility dependencies) there.
    let has_replaced = with_sight(db, file, |sight| {
        sight
            .replaced
            .iter()
            .any(|(_, other_version)| *other_version == Some(true))
    });
    if has_replaced != Some(true) {
        return None;
    }
    if !is_static {
        // Top-level imports already use class_in_replaced_jar's existing
        // same-version and different-version policy.
        if segments.len() < 3 {
            return None;
        }
        return replaced_jar_qualified_type(db, file, segments).map(|_| true);
    }
    let (member, qualifier) = segments.split_last()?;
    let (owner, container) = replaced_jar_qualified_type(db, file, qualifier)?;
    if replaced_jar_nested_type(db, file, owner, container, member)
        .and_then(|class| class_header(db, class))
        .is_some_and(|data| data.flags.is_static())
    {
        return Some(true);
    }
    let data = crate::class_data(db, owner)?;
    // A field/method named X may coexist with an inherited member type X.
    // Only prove value-only names in an owner with no non-Object ancestors.
    if !data.interfaces.is_empty()
        || data.superclass.as_ref().is_some_and(|ty| {
            !matches!(ty, crate::TypeRef::Class { name, args }
                if name == "java/lang/Object" && args.is_empty())
        })
        || data.nested.contains(member)
    {
        return None;
    }
    let usable = |flags: crate::Modifiers| {
        flags.is_static()
            && match flags.visibility() {
                Visibility::Public => true,
                Visibility::Private => false,
                _ => data.package() == file_scope(db, file).package(),
            }
    };
    let found =
        data.fields
            .iter()
            .any(|field| &field.name == member && usable(field.flags))
            || data.methods.iter().any(|method| {
                !method.is_constructor && &method.name == member && usable(method.flags)
            });
    found.then_some(false)
}

fn has_source_in_another_module(db: &dyn Db, module: ModuleId, binary_name: &str) -> bool {
    let replaced = &workspace(db).project(db).modules[module.0 as usize].replaced_jars;
    let window = replaced.iter().find_map(|jar| jar.window.as_deref());
    // 同一个窗口里的模块可能用不同的 JDK
    Platform::all(db).any(|platform| {
        source_class_index(db, platform)
            .declarations(binary_name)
            .filter_map(|(file, _)| file_place(db, file))
            .any(|(owner, _)| owner != module && window.is_none_or(|ids| ids.contains(&owner)))
    })
}

impl Sight {
    /// 类的这一份（按 `ClassId` 区分副本）是否看得到。
    fn sees(&self, db: &dyn Db, class: ClassId) -> bool {
        match crate::class_origin(db, class) {
            Some(ClassOrigin::Source { file, .. }) => match file_kind_of(db, file) {
                Some(FileKind::Workspace {
                    module: Some(ModuleId(owner)),
                    root,
                }) => {
                    let visible = match root {
                        SourceRootKind::Test | SourceRootKind::GeneratedTest => &self.tests,
                        SourceRootKind::Main | SourceRootKind::Generated => &self.main,
                    };
                    visible.contains(owner as usize)
                }
                // 散落文件和库源码里的类不受限制
                _ => true,
            },
            Some(ClassOrigin::Binary { container }) => self.containers.contains(container as usize),
            None => true,
        }
    }

    /// 同名类的某一份对模块 `module`（`test`：测试代码）的先后，越小越靠前；看不到时为 `None`。
    fn rank(&self, db: &dyn Db, module: ModuleId, test: bool, origin: ClassOrigin) -> Option<u32> {
        match origin {
            ClassOrigin::Source { file, .. } => match file_kind_of(db, file) {
                Some(FileKind::Workspace {
                    module: Some(owner),
                    root,
                }) => {
                    let test_code = root.is_test();
                    if owner == module {
                        return match (test_code, test) {
                            (true, true) => Some(RANK_OWN_TESTS),
                            (true, false) => None,
                            (false, _) => Some(RANK_OWN_MAIN),
                        };
                    }
                    self.module_ranks
                        .get(&(owner.0, test_code))
                        .map(|pos| RANK_DEPENDENCY + pos)
                }
                _ => Some(RANK_UNRESTRICTED),
            },
            ClassOrigin::Binary { container } => match self.container_ranks.get(&container) {
                Some(pos) => Some(RANK_DEPENDENCY + pos),
                None if !self.containers.contains(container as usize) => None,
                None if workspace(db).class_paths(db).is_jdk_container(container) => {
                    Some(RANK_JDK + container)
                }
                None => Some(RANK_SHARED + container),
            },
        }
    }
}

/// `class` 是不是文件 `from` 里按它的名字会解析到的那一份：看得到，并且同名的类有多份时
/// 正好是被挑中的那一份。补全、导入建议用它避免同一个名字出现多次。
pub fn is_preferred_from(db: &dyn Db, from: SourceFile, class: ClassId) -> bool {
    let name = class.binary_name(db);
    if !class.is_copy() && !has_copies(db, Platform::of_class(db, class), &name) {
        return is_visible_from(db, Some(from), class);
    }
    lookup_class_from(db, Some(from), &name) == Some(class)
}

/// What [`modules_using`] looks up for every class, by the index of the module.
#[derive(Debug, Default, PartialEq, Eq)]
struct ModuleLinks {
    /// The modules that depend on each module, in any scope
    dependents: Vec<Vec<usize>>,
    /// The directories with the sources of the modules, without links
    source_dirs: Vec<(PathBuf, usize)>,
    /// The class directories, which are not indexed
    class_dirs: FxHashMap<PathBuf, Vec<usize>>,
    /// The hashes of the class names in each of the [`base_db::ModuleData::repackaged_jars`]. The
    /// index leaves out those with a source in the workspace
    repackaged: Vec<(FxHashSet<u64>, Vec<usize>)>,
}

#[salsa::tracked(returns(ref))]
fn module_links(db: &dyn Db, ws: Workspace) -> ModuleLinks {
    // They are set again when a build rewrites a repackaged jar
    ws.class_paths(db);
    let modules = &ws.project(db).modules;
    let mut links = ModuleLinks {
        dependents: vec![Vec::new(); modules.len()],
        ..Default::default()
    };
    let mut repackaged: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    for (idx, module) in modules.iter().enumerate() {
        for dep in &module.dependencies {
            if let DependencyTarget::Module(id) | DependencyTarget::ModuleTests(id) = dep.target {
                if let Some(dependents) = links.dependents.get_mut(id.0 as usize) {
                    dependents.push(idx);
                }
            }
        }
        let compiled = module.compilations.iter().flat_map(|c| &c.sources);
        let roots = module.source_roots.iter().map(|root| &root.path);
        let dirs = roots.chain(compiled.map(|dir| &dir.path));
        links
            .source_dirs
            .extend(dirs.map(|dir| (real_path(dir), idx)));
        for dir in module.compilations.iter().flat_map(|c| &c.class_dirs) {
            links.class_dirs.entry(dir.clone()).or_default().push(idx);
        }
        for (jar, _) in &module.repackaged_jars {
            repackaged.entry(jar).or_default().push(idx);
        }
    }
    links.source_dirs.sort();
    links.source_dirs.dedup();
    links.repackaged = repackaged
        .into_iter()
        .map(|(jar, users)| {
            let listed = classfile::JarContainer::new(jar.to_owned()).class_names();
            let (unlisted, _) = classfile::unlisted_classes(jar);
            let names = listed.iter().chain(&unlisted);
            (names.map(|name| name_hash(name)).collect(), users)
        })
        .collect();
    links
}

fn real_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

fn name_hash(name: &str) -> u64 {
    FxBuildHasher.hash_one(name)
}

/// Which workspace modules (by index) may contain code that uses a member of `class`: the ones that
/// depend on its module, directly or not and in any scope, and the ones that see another copy of it.
/// `None` when any file may use it: it is not a source class of a module, or a jar has it for some
/// Java versions only.
pub fn modules_using(db: &dyn Db, class: ClassId) -> Option<Arc<Vec<bool>>> {
    let Some(ClassOrigin::Source { file, .. }) = crate::class_origin(db, class) else {
        return None;
    };
    let name = class.binary_name(db).to_string();
    modules_using_tracked(db, workspace(db), file, name)
}

#[salsa::tracked(returns(clone))]
fn modules_using_tracked(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    name: String,
) -> Option<Arc<Vec<bool>>> {
    file_place(db, file)?;
    let class_paths = ws.class_paths(db);
    let platforms = || 0..class_paths.platform_count() as u32;
    let is_versioned = |platform| class_paths.view(platform).has_versioned_class(&name);
    if platforms().any(is_versioned) {
        return None;
    }
    let links = module_links(db, ws);
    // A signature in a jar that names a copy of the class resolves to this one, so every module
    // that compiles some copy, or against one, counts
    let mut pending: Vec<usize> = Vec::new();
    let copies: Vec<u32> = platforms()
        .flat_map(|platform| class_paths.containers_of(platform, &name))
        .collect();
    if !copies.is_empty() {
        // Test code sees the dependencies of every scope
        for (idx, [_, tests]) in visibility_index(db, ws).modules.iter().enumerate() {
            let replaced = |c| tests.replaced.iter().any(|(jar, _)| *jar == c);
            let sees = |c: &u32| tests.containers.contains(*c as usize) || replaced(*c);
            if tests.all || copies.iter().any(sees) {
                pending.push(idx);
            }
        }
    }
    let hash = name_hash(&name);
    let jars = links.repackaged.iter();
    pending.extend(
        jars.filter(|(names, _)| names.contains(&hash))
            .flat_map(|(_, users)| users),
    );
    let entry = format!("{name}.class");
    let class_dirs = links.class_dirs.iter();
    pending.extend(
        class_dirs
            .filter(|(dir, _)| dir.join(&entry).is_file())
            .flat_map(|(_, users)| users),
    );
    let modules = &ws.project(db).modules;
    for platform in Platform::all(db) {
        for (source, _) in source_class_index(db, platform).declarations(&name) {
            pending.extend(file_place(db, source).map(|(owner, _)| owner.0 as usize));
            let (dir, file_name) = (source.dir(db), format!("{}.java", source.name(db)));
            let real_dir = real_path(Path::new(dir));
            for (root, idx) in &links.source_dirs {
                if real_dir.starts_with(root) {
                    pending.push(*idx);
                }
            }
            for (idx, module) in modules.iter().enumerate() {
                let mut sources = module.compilations.iter().flat_map(|c| &c.sources);
                if sources.any(|source| source.compiled_as(dir, &file_name).is_some()) {
                    pending.push(idx);
                }
            }
        }
    }
    let mut res = vec![false; links.dependents.len()];
    while let Some(idx) = pending.pop() {
        if !std::mem::replace(res.get_mut(idx)?, true) {
            pending.extend(&links.dependents[idx]);
        }
    }
    Some(Arc::new(res))
}

/// Whether `file` has an `import static a.B.name;`, which names the member even when the module
/// of `file` does not depend on the one of `a.B`.
pub fn imports_static_member(db: &dyn Db, file: SourceFile, name: &str) -> bool {
    crate::item_tree(db, file).imports.iter().any(|import| {
        import.is_static
            && !import.is_on_demand
            && import
                .segments
                .last()
                .is_some_and(|last| last.as_str() == name)
    })
}

/// The copy of `class` that the module of `platform` compiles against. `class` itself when it sees none, and
/// on a platform without a module.
pub fn class_seen_from(db: &dyn Db, platform: Platform, class: ClassId) -> ClassId {
    let Some(place) = platform.seat().checked_sub(1) else {
        return class;
    };
    let name = class.binary_name(db);
    if !class.is_copy() && !has_copies(db, platform, &name) {
        return class;
    }
    let (module, test) = (ModuleId(place / 2), place % 2 == 1);
    let visibility = visibility_index(db, workspace(db));
    let Some(sights) = visibility.modules.get(module.0 as usize) else {
        return class;
    };
    let sight = &sights[usize::from(test)];
    let index = source_class_index(db, platform);
    let class_paths = workspace(db).class_paths(db);
    origins(&index, class_paths, platform, &name)
        .filter_map(|origin| Some((sight.rank(db, module, test, origin)?, origin)))
        .min_by_key(|(rank, origin)| (is_misplaced(class_paths, *origin, &name), *rank))
        .and_then(|(_, origin)| class_in_origin(db, &name, origin))
        .unwrap_or(class)
}

/// [`crate::direct_supers`] as the code of `platform` compiles against them.
pub fn direct_supers_from(db: &dyn Db, platform: Platform, class: ClassId) -> Arc<Vec<ClassId>> {
    let supers = crate::direct_supers(db, class);
    if !platform.has_seat() {
        return supers;
    }
    Arc::new((supers.iter().map(|sup| class_seen_from(db, platform, *sup))).collect())
}

/// [`crate::all_supers`] as the code of `platform` compiles against them.
pub fn all_supers_from(db: &dyn Db, platform: Platform, class: ClassId) -> Arc<Vec<ClassId>> {
    let supers = crate::all_supers(db, class);
    if !platform.has_seat()
        || (supers.iter()).all(|sup| class_seen_from(db, platform, *sup) == *sup)
    {
        return supers;
    }
    let mut seen = FxHashSet::from_iter([class]);
    let mut queue = std::collections::VecDeque::from([class]);
    let mut res = Vec::new();
    while let Some(current) = queue.pop_front() {
        for sup in direct_supers_from(db, platform, current).iter() {
            if seen.insert(*sup) {
                res.push(*sup);
                queue.push_back(*sup);
            }
        }
    }
    // As in [`crate::all_supers`]
    let object = crate::lookup_class(db, platform, "java/lang/Object");
    res.extend(object.filter(|object| seen.insert(*object)));
    Arc::new(res)
}

/// [`crate::is_subclass_of`] as the code of `platform` compiles against them.
pub fn is_subclass_from(db: &dyn Db, platform: Platform, sub: ClassId, sup: ClassId) -> bool {
    sub == sup || all_supers_from(db, platform, sub).contains(&sup)
}
