//! 模块图：类路径上的模块（JDK 的各个模块、模块化 jar、自动模块）和工作区里的 `module-info.java`。
//!
//! 用于 `import module M;`（JEP 511）的解析，以及 `module-info.java` 里的诊断和补全。

use std::sync::Arc;

use base_db::{workspace, Db, Place, SourceFile, WindowGroup};
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;

use crate::{place_of, window_group, ClassId, Platform};

/// 一个模块。包名是斜杠形式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    pub name: SmolStr,
    pub requires: Vec<(SmolStr, bool)>,
    /// `(包, 限定导出的目标模块)`；目标为空表示对所有模块导出
    pub exports: Vec<(SmolStr, Vec<SmolStr>)>,
    pub opens: Vec<(SmolStr, Vec<SmolStr>)>,
    /// 声明在工作区的哪个 `module-info.java` 里
    pub source: Option<SourceFile>,
    /// 类路径上的模块所在的 jar / JDK 镜像
    pub container: Option<std::path::PathBuf>,
    /// 没有模块描述的普通 jar 对应的自动模块（名字由文件名或清单推出来）
    pub automatic: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ModuleGraph {
    modules: FxHashMap<SmolStr, ModuleInfo>,
}

impl ModuleGraph {
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&ModuleInfo> {
        self.modules.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ModuleInfo> {
        self.modules.values()
    }

    /// 所有模块名（已排序）。
    pub fn names(&self) -> Vec<SmolStr> {
        let mut names: Vec<SmolStr> = self.modules.keys().cloned().collect();
        names.sort();
        names
    }

    /// `import module name;` 带进来的包：`name` 无条件导出的包，以及它经由 `requires transitive`
    /// （递归地）带来的模块无条件导出的包。模块不存在时返回 `None`。
    pub fn imported_packages(&self, name: &str) -> Option<Vec<SmolStr>> {
        self.modules.get(name)?;
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        let mut stack = vec![name];
        let mut packages: Vec<SmolStr> = Vec::new();
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            let Some(module) = self.modules.get(current) else {
                continue;
            };
            for (package, targets) in &module.exports {
                if targets.is_empty() && !packages.contains(package) {
                    packages.push(package.clone());
                }
            }
            for (required, transitive) in &module.requires {
                if *transitive {
                    stack.push(required);
                }
            }
        }
        Some(packages)
    }
}

/// 文件 `from` 看得到的源码里有没有模块声明。只查源码声明：普通类路径工程不需要为可见性检查
/// 读取每个 jar 的模块描述。
pub fn has_source_modules(db: &dyn Db, from: SourceFile) -> bool {
    !source_modules(db, workspace(db)).is_empty()
        && sees_source_modules(db, workspace(db), place_of(db, from))
}

#[salsa::tracked(returns(clone))]
fn sees_source_modules(db: &dyn Db, _ws: base_db::Workspace, place: Place) -> bool {
    let group = WindowGroup::of(db, &place);
    let mut files = source_modules(db, workspace(db)).iter();
    files.any(|file| group.has_file(db, *file))
}

/// 工作区里声明了模块的文件。
#[salsa::tracked(returns(ref))]
fn source_modules(db: &dyn Db, _ws: base_db::Workspace) -> Vec<SourceFile> {
    base_db::rely_on_edited_sources(db);
    let chunks = crate::index::workspace_class_names(db);
    let files = chunks.iter().flat_map(|chunk| chunk.files.iter());
    files
        .filter(|(_, _, names)| names.module.is_some())
        .map(|(file, ..)| *file)
        .collect()
}

/// 文件 `from` 看得到的源码里有没有 `module-info.java`。只看文件名：空的、没写完的也算
/// （[`has_source_modules`] 不算）。
pub fn has_module_info_file(db: &dyn Db, from: SourceFile) -> bool {
    let files = module_info_files(db, workspace(db));
    !files.is_empty() && {
        let group = window_group(db, from);
        files.iter().any(|file| group.has_file(db, *file))
    }
}

#[salsa::tracked(returns(ref))]
fn module_info_files(db: &dyn Db, ws: base_db::Workspace) -> Vec<SourceFile> {
    crate::index::sorted_workspace_files(db, ws)
        .iter()
        .map(|(file, _)| *file)
        .filter(|file| file.name(db) == "module-info")
        .collect()
}

/// 文件 `from` 看得到的模块。
pub fn module_graph(db: &dyn Db, from: SourceFile) -> Arc<ModuleGraph> {
    module_graph_at(db, Platform::of_file(db, from).index(), place_of(db, from))
}

#[salsa::tracked(returns(clone))]
fn module_graph_at(db: &dyn Db, platform: u32, place: Place) -> Arc<ModuleGraph> {
    module_graph_tracked(db, platform, WindowGroup::of(db, &place))
}

/// 平台 `platform` 的全部模块，不分窗口。
pub fn platform_module_graph(db: &dyn Db, platform: Platform) -> Arc<ModuleGraph> {
    module_graph_tracked(db, platform.index(), WindowGroup::ALL)
}

#[salsa::tracked(returns(clone))]
fn module_graph_tracked(db: &dyn Db, platform: u32, group: WindowGroup) -> Arc<ModuleGraph> {
    base_db::rely_on_edited_sources(db);
    let mut graph = ModuleGraph::default();
    // 工作区里的模块声明优先
    let chunks = crate::index::workspace_class_names(db);
    for (file, kind, names) in chunks.iter().flat_map(|chunk| chunk.files.iter()) {
        let file = *file;
        let Some(module) = &names.module else {
            continue;
        };
        if Platform::of_kind(db, file, *kind).index() != platform
            || !group.has_kind(db, file, *kind)
        {
            continue;
        }
        graph
            .modules
            .entry(module.name.clone())
            .or_insert_with(|| ModuleInfo {
                name: module.name.clone(),
                requires: module.requires.clone(),
                exports: module.exports.clone(),
                opens: module.opens.clone(),
                source: Some(file),
                container: None,
                automatic: false,
            });
    }
    let class_paths = workspace(db).class_paths(db);
    let class_path = class_paths.view(platform);
    let seen = |container| group.has_container(db, class_paths.global(platform, container));
    for (module, container) in class_path.modules(seen) {
        let name = SmolStr::new(&module.name);
        graph
            .modules
            .entry(name.clone())
            .or_insert_with(|| ModuleInfo {
                name,
                requires: module
                    .requires
                    .iter()
                    .map(|(name, transitive)| (SmolStr::new(name), *transitive))
                    .collect(),
                exports: module
                    .exports
                    .iter()
                    .map(|(package, targets)| {
                        (
                            SmolStr::new(package),
                            targets.iter().map(SmolStr::new).collect(),
                        )
                    })
                    .collect(),
                opens: module
                    .opens
                    .iter()
                    .map(|(package, targets)| {
                        (
                            SmolStr::new(package),
                            targets.iter().map(SmolStr::new).collect(),
                        )
                    })
                    .collect(),
                source: None,
                container: class_path
                    .container_path_at(container as usize)
                    .map(Into::into),
                automatic: module.automatic,
            });
    }
    Arc::new(graph)
}

/// 文件里的模块导入（显式的 `import module M;`）。
pub fn module_imports(db: &dyn Db, file: SourceFile) -> Vec<SmolStr> {
    crate::signatures::file_scope(db, file)
        .module_imports()
        .to_vec()
}

/// 经由文件里的模块导入能看到的、简单名为 `name` 的公开顶层类（去重）。
/// 多于一个时这个名字有歧义。
pub fn module_import_candidates(db: &dyn Db, file: SourceFile, name: &str) -> Vec<ClassId> {
    let scope = crate::signatures::file_scope(db, file);
    if scope.module_imports().is_empty() {
        return Vec::new();
    }
    let graph = module_graph(db, file);
    let mut res: Vec<ClassId> = Vec::new();
    for module in scope.module_imports() {
        let Some(packages) = graph.imported_packages(module) else {
            continue;
        };
        for package in packages {
            let Some(class) =
                crate::lookup_class_from(db, Some(file), &format!("{package}/{name}"))
            else {
                continue;
            };
            let public = crate::class_header(db, class)
                .is_some_and(|data| data.flags.visibility() == crate::Visibility::Public);
            if public && !res.contains(&class) {
                res.push(class);
            }
        }
    }
    res
}
