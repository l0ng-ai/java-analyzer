//! 工程模型的导入：把 Maven / Gradle / 手动配置统一成 `base_db::ProjectGraph`。

mod eclipse;
mod gradle;
mod inputs;
mod jdk;
mod maven;
mod maven_output;
mod maven_settings;
mod runtime;
mod sources;
mod xml;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use base_db::{
    ClassPaths, Dependency, DependencyTarget, JdkInfo, LibraryData, LibraryId, ModuleData,
    PlatformPlan, ProjectGraph, Rules, Scope, SourceRoot, SourceRootKind,
};
use classfile::{ClassContainer, ClassPath, DirContainer, JarContainer};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;

pub use crate::{
    gradle::cache_file as gradle_cache_file,
    jdk::{discover_jdk, jdk_containers, parse_feature_version, select_jdk},
    maven::{DeferredMaven, MavenOutcome},
    maven_settings::{set_client_setup as set_maven_setup, MavenCancel, MavenSetup},
    runtime::{runtime_class_path, RuntimeClassPath},
    sources::{
        coordinates_of, download_sources, local_sources, maven_repository, sources_path,
        Coordinates,
    },
};

pub const CONFIG_FILE_NAME: &str = "java-analyzer.toml";

/// 客户端显式要求刷新 `root` 的 Gradle 模型：按导入时的规则发现 JDK，重新运行 Gradle 并用
/// 新结果覆盖磁盘缓存。Gradle 失败或输出无法解析时保留原模型，返回错误消息。
pub fn gradle_reload(root: &Path) -> Result<(), String> {
    let config = read_manual_config(root, &mut Vec::new());
    let jdk_home = config.jdk.as_ref().map(|j| j.home.clone());
    let jdk = discover_jdk(jdk_home.as_deref());
    let configured = jdk_home
        .as_deref()
        .is_some_and(|home| jdk.as_ref().is_some_and(|jdk| jdk.home == home));
    gradle::reload(root, jdk.as_ref(), configured)
}

/// 工作区根目录下 `java-analyzer.toml` 的内容。
///
/// ```toml
/// [jdk]
/// home = "/path/to/jdk"
///
/// # Maven 的设置文件（相当于 `mvn -s`）和本地仓库；相对路径相对工作区根目录
/// [maven]
/// # Maven 的安装目录，运行其中的 bin/mvn
/// home = "/opt/maven"
/// settings = "/opt/maven/conf/settings.xml"
/// local_repository = "/data/m2/repository"
///
/// # Optional assumed Spring application profiles (not inferred from runtime configuration).
/// [spring]
/// active_profiles = ["dev", "metrics"]
///
/// [[module]]
/// name = "app"
/// root = "."
/// sources = ["src/main/java"]
/// test_sources = ["src/test/java"]
/// classpath = ["lib/*.jar", "/abs/path/dep.jar"]
/// # 编译输出目录（调试时拼运行时类路径用）；不写时按 target/classes、build/classes/java/main、bin 等约定找
/// output = "out/classes"
/// test_output = "out/test-classes"
/// language_level = 17
/// preview = false
/// # 依赖的其他模块（按名字）；不写时能看到所有其他模块
/// dependencies = ["core"]
///
/// # Severity of diagnostics by code: error, warning or off
/// [rules]
/// raw-type = "off"
/// ```
#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default)]
pub struct ManualConfig {
    pub jdk: Option<JdkConfig>,
    pub maven: Option<MavenSetup>,
    /// Kept as a TOML value so an invalid optional assumption does not discard the import config.
    pub spring: Option<toml::Value>,
    /// A TOML value for the same reason
    pub rules: Option<toml::Value>,
    #[serde(rename = "module")]
    pub modules: Vec<ManualModule>,
}

impl ManualConfig {
    fn spring_active_profiles(&self) -> Option<Vec<String>> {
        let values = self.spring.as_ref()?.get("active_profiles")?.as_array()?;
        let mut profiles: Vec<String> = values
            .iter()
            .map(|value| {
                let name = value.as_str()?;
                (!name.is_empty()
                    && name.bytes().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'+' | b'@')
                    }))
                .then(|| name.to_owned())
            })
            .collect::<Option<_>>()?;
        profiles.sort();
        profiles.dedup();
        Some(profiles)
    }

    fn rules(&self, root: &Path) -> Rules {
        let text = |value: &toml::Value| value.as_str().map_or(value.to_string(), str::to_owned);
        let table = self.rules.as_ref().and_then(toml::Value::as_table);
        let levels = table.into_iter().flatten();
        Rules {
            config: root.join(CONFIG_FILE_NAME),
            levels: levels
                .map(|(code, level)| (code.clone(), text(level)))
                .collect(),
            malformed: self.rules.is_some() && table.is_none(),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct JdkConfig {
    pub home: PathBuf,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default)]
pub struct ManualModule {
    pub name: Option<String>,
    pub root: Option<PathBuf>,
    pub sources: Vec<PathBuf>,
    pub test_sources: Vec<PathBuf>,
    pub classpath: Vec<String>,
    /// 主代码的编译输出目录
    pub output: Option<PathBuf>,
    /// 测试代码的编译输出目录
    pub test_output: Option<PathBuf>,
    pub language_level: Option<u32>,
    /// 开启预览特性（相当于 `javac --enable-preview`）
    pub preview: bool,
    /// 依赖的其他模块的名字（传递）。`None`（没写）表示依赖所有其他模块
    pub dependencies: Option<Vec<String>>,
}

/// 来自编辑器配置的导入选项。
#[derive(Debug, Clone)]
pub struct LoadOptions {
    pub jdk_home: Option<PathBuf>,
    /// 本地仓库缺件时是否调用 `mvn` 兜底
    pub maven_use_cli: bool,
    /// 不等 `mvn`：先用静态解析的结果，要运行的留在 [`LoadedProject::deferred_maven`]
    pub maven_in_background: bool,
    /// 是否允许调用 Gradle（关闭后只使用缓存的导入结果）
    pub gradle_allow_run: bool,
    /// 查找工程时跳过的目录（连同下面的一切），相对路径相对于各个工作区根。
    /// 工作区根自己不受影响
    pub excluded_folders: Vec<PathBuf>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        LoadOptions {
            jdk_home: None,
            maven_use_cli: true,
            maven_in_background: false,
            gradle_allow_run: true,
            excluded_folders: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProjectKind {
    Manual,
    Maven,
    Gradle,
    /// 没有识别出构建系统，按目录约定猜的源码根
    #[default]
    Plain,
}

#[derive(Debug)]
pub struct LoadedProject {
    pub kind: ProjectKind,
    pub graph: ProjectGraph,
    /// 导入过程中需要告诉用户的问题（缺失的依赖、失败的命令 …）。一个窗口自己的见
    /// [`RootModules::warnings`]
    pub messages: Vec<String>,
    /// 没有导入的工程和依赖不完整的模块，是空的才能相信解析不到的名字真的有错。`messages` 里还有
    /// 不影响这一点的提醒。没有找到 JDK 时 `graph.jdk` 是 `None`，不在这里
    pub problems: Vec<ImportProblem>,
    /// 合并完所有的根之后才写进 `messages`
    maven_notes: maven::MavenNotes,
    /// `LoadOptions::maven_in_background` 时要在后台运行的 Maven
    pub deferred_maven: Option<DeferredMaven>,
    /// 这些文件变化后需要重新导入
    pub build_files: Vec<PathBuf>,
    /// 解析不到的依赖构件，合并多个工作区根时用来链接另一个根里的模块
    unresolved: Vec<UnresolvedDep>,
    /// 各模块缺的东西，包括 `unresolved`。链接之后用来找出别的根里也缺它们的模块
    missing: Vec<Missing>,
    /// 导入器报告的模块坐标（Gradle 的 `group` 和 `name`）；Maven 模块的坐标合并时从 pom 读
    coordinates: Vec<(base_db::ModuleId, String, String)>,
    /// 见 [`gradle::GradleImport::task_roots`]，合并时用掉
    task_roots: Vec<(base_db::ModuleId, SourceRoot)>,
    /// Maven 模块的目录 → 版本
    versions: FxHashMap<PathBuf, String>,
    /// 没有显式配置 JDK 时工程要求的 JDK 版本（见 [`requested_jdk_version`]）；显式配置了时为 `None`
    requested_jdk: Option<u32>,
    /// 各组工作区根用的 JDK（见 [`assign_platforms`]）
    pub platforms: PlatformPlan,
    /// 各个打开的根带来的模块
    pub root_modules: RootModules,
}

/// 见 [`LoadedProject::problems`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportProblem {
    /// `path` 处的工程、模块或者配置没有导入
    NotImported {
        path: PathBuf,
        /// 导入的是哪个工程，同 [`ImportedProject::root`]
        root: PathBuf,
        /// 因此按别的方式导入了的模块：依赖不对
        modules: Vec<base_db::ModuleId>,
        reason: String,
    },
    /// 模块有依赖没有解析成功
    Unresolved {
        module: base_db::ModuleId,
        dependencies: Vec<String>,
        /// 构建工具说的原因
        reason: Option<String>,
    },
}

impl ImportProblem {
    /// 类路径不完整的模块。
    pub fn modules(&self) -> &[base_db::ModuleId] {
        match self {
            ImportProblem::NotImported { modules, .. } => modules,
            ImportProblem::Unresolved { module, .. } => std::slice::from_ref(module),
        }
    }
}

/// 模块缺的一样东西。
#[derive(Debug, Clone)]
pub(crate) struct Missing {
    pub(crate) module: base_db::ModuleId,
    /// 写成给用户看的样子
    pub(crate) name: String,
    /// 不是依赖的（父 POM、源码集的 classpath）没有坐标
    pub(crate) coord: maven::Coord,
    pub(crate) scope: Scope,
    /// 依赖这个模块的模块编译时也要用它：不是 optional 的依赖，也不是没有 reexport 的插件
    pub(crate) transitive: bool,
}

impl Missing {
    /// 模块编号由调用方填。
    pub(crate) fn new(name: String) -> Missing {
        Missing {
            module: base_db::ModuleId(0),
            name,
            coord: maven::Coord::default(),
            scope: Scope::Compile,
            transitive: true,
        }
    }
}

/// `user` 依赖 `target`，而且导入器没有替它展开 `target` 的依赖。
pub(crate) struct ModuleLink {
    pub(crate) user: base_db::ModuleId,
    pub(crate) target: base_db::ModuleId,
    pub(crate) scope: Scope,
    pub(crate) exclusions: Arc<Vec<maven::Coord>>,
    /// 依赖 `user` 的模块也看得到 `target`
    pub(crate) transitive: bool,
    /// `target` 不传递的也看得到
    pub(crate) sees_all: bool,
}

/// `missing` 里因为 `links` 而别的模块也缺的，规则和 [`inherit_module_dependencies`] 一样，再加上
/// optional 和排除项。`has(模块, 缺的东西)`：那个模块自己有。
pub(crate) fn inherit_missing(
    missing: &[Missing],
    links: &[ModuleLink],
    has: impl Fn(base_db::ModuleId, &Missing) -> bool,
) -> Vec<Missing> {
    let mut inherited: Vec<Missing> = Vec::new();
    if missing.is_empty() || links.is_empty() {
        return inherited;
    }
    let mut modules: FxHashMap<base_db::ModuleId, Vec<Missing>> = FxHashMap::default();
    for item in missing {
        modules.entry(item.module).or_default().push(item.clone());
    }
    loop {
        let before = inherited.len();
        for link in links.iter().filter(|link| link.user != link.target) {
            let Some(theirs) = modules.get(&link.target) else {
                continue;
            };
            let own = modules.get(&link.user).map_or(&[][..], Vec::as_slice);
            let known = |new: &Missing| {
                own.iter().any(|old| {
                    old.name == new.name
                        && old.transitive >= new.transitive
                        && maven::scope_rank(old.scope) >= maven::scope_rank(new.scope)
                })
            };
            let new: Vec<Missing> = theirs
                .iter()
                .filter(|item| item.transitive || link.sees_all)
                .filter(|item| !maven::is_excluded(&link.exclusions, &item.coord))
                .filter_map(|item| {
                    Some(Missing {
                        module: link.user,
                        scope: maven::combine_scope(link.scope, item.scope)?,
                        transitive: item.transitive && link.transitive,
                        ..item.clone()
                    })
                })
                .filter(|item| !known(item) && !has(link.user, item))
                .collect();
            inherited.extend(new.iter().cloned());
            modules.entry(link.user).or_default().extend(new);
        }
        if inherited.len() == before {
            return inherited;
        }
    }
}

/// 每个缺东西的模块一项。
fn unresolved_problems(missing: &[Missing], reason: Option<&String>) -> Vec<ImportProblem> {
    let mut modules: BTreeMap<base_db::ModuleId, Vec<String>> = BTreeMap::new();
    for item in missing {
        let names = modules.entry(item.module).or_default();
        names.push(item.name.clone());
    }
    let problem = |(module, dependencies)| ImportProblem::Unresolved {
        module,
        dependencies: maven::distinct(dependencies),
        reason: reason.cloned(),
    };
    modules.into_iter().map(problem).collect()
}

/// 每个打开的根带来哪些模块。由导入的结果决定，不看目录：聚合的模块可以在根外面，根里面也可以有
/// 只在别的窗口打开的工程。
#[derive(Debug, Clone, Default)]
pub struct RootModules {
    /// 打开的根 → 在它下面找到的各个工程（导入的下标）
    projects: FxHashMap<PathBuf, Vec<usize>>,
    /// 工程 → 只打开它一个时补进来的兄弟模块（都是导入的下标）
    siblings: FxHashMap<usize, Vec<usize>>,
    imports: Vec<ImportedProject>,
    /// 等后台运行的 Maven 结果的工程
    awaiting_maven: FxHashSet<PathBuf>,
    /// 导入时的 [`LoadOptions::excluded_folders`]
    excluded: Vec<PathBuf>,
}

/// 一次导入单独的结果。合并、链接之后的图里分不出来：重复的模块只留第一份，依赖的 jar 可能换成了
/// 别的窗口打开的模块。
#[derive(Debug, Clone, Default)]
pub struct ImportedProject {
    pub root: PathBuf,
    pub kind: ProjectKind,
    /// 合并后的编号，包括因为重复没有留下的那些（记的是留下的那个）
    pub modules: Vec<base_db::ModuleId>,
    pub libraries: Vec<LibraryId>,
    messages: Vec<String>,
    notes: maven::MavenNotes,
    /// 别的工程先导入了的模块：那个工程和模块的名字。Maven 在那里运行，失败也记在那里
    imported_by: Vec<(usize, String)>,
    /// 它的源码根里、文件可能归了别的导入的那个模块的目录
    pub shared_roots: Vec<(base_db::ModuleId, PathBuf)>,
}

/// 导入时要告诉用户的一条提示。
pub struct Warning {
    pub text: String,
    /// 说的是哪些工程的什么问题：不同工程的提示，文字可以一样
    pub about: Vec<(PathBuf, String)>,
}

impl RootModules {
    /// 打开了 `roots` 的窗口自己的工程的提示。Maven 还在后台运行时没有它的，见 [`Self::add_maven`]。
    pub fn warnings(&self, roots: &[PathBuf]) -> Vec<Warning> {
        let mut warnings: Vec<Warning> = Vec::new();
        let mut same_text: FxHashMap<&str, usize> = FxHashMap::default();
        let (mut missing, mut failed) =
            (maven::MavenNotes::default(), maven::MavenNotes::default());
        let (mut about_missing, mut about_failed) = (Vec::new(), Vec::new());
        for project in self.projects_of(roots) {
            let about = |item: &String| (project.root.clone(), item.clone());
            for text in &project.messages {
                let index = *same_text.entry(text).or_insert(warnings.len());
                if index == warnings.len() {
                    let (text, about) = (text.clone(), Vec::new());
                    warnings.push(Warning { text, about });
                }
                warnings[index].about.push(about(text));
            }
            about_missing.extend(project.notes.missing.iter().map(about));
            missing.missing.extend_from_slice(&project.notes.missing);
            let elsewhere = project.imported_by.iter();
            let elsewhere = elsewhere.map(|(import, name)| (&self.imports[*import].notes, name));
            let elsewhere = elsewhere.filter(|(notes, name)| notes.failed.contains(name));
            let own = project
                .notes
                .failed
                .iter()
                .map(|name| (&project.notes, name));
            for (notes, name) in own.chain(elsewhere) {
                about_failed.push(about(name));
                failed.failed.push(name.clone());
                failed.reasons.extend_from_slice(&notes.reasons);
            }
        }
        for (notes, about) in [(missing, about_missing), (failed, about_failed)] {
            let texts = notes.into_messages().into_iter();
            warnings.extend(texts.map(|text| Warning {
                text,
                about: about.clone(),
            }));
        }
        warnings
    }

    pub fn awaits_maven(&self, project: &Path) -> bool {
        self.awaiting_maven.contains(project)
    }

    /// 后台运行的 Maven 结束了：补上它的提示。
    pub fn add_maven(&mut self, outcome: MavenOutcome) {
        self.awaiting_maven.clear();
        let mut outcome: FxHashMap<PathBuf, _> = outcome.messages.into_iter().collect();
        for project in &mut self.imports {
            if let Some((messages, notes)) = outcome.remove(&project.root) {
                project.messages.extend(messages);
                project.notes = notes;
            }
        }
    }

    /// 打开了 `roots` 的窗口的各次导入。
    fn imports_of(&self, roots: &[PathBuf]) -> Vec<usize> {
        let mut imports = self.own_imports(roots);
        if let [only] = imports[..] {
            imports.extend(self.siblings.get(&only).into_iter().flatten());
        }
        imports
    }

    /// 打开了 `roots` 的窗口只有一个工程，它有兄弟模块还没有导入。兄弟模块都导入过时记下来就行。
    pub fn lacks_siblings(&mut self, roots: &[PathBuf]) -> bool {
        let [only] = self.imports_of(roots)[..] else {
            return false;
        };
        if self.siblings.contains_key(&only) {
            return false;
        }
        let siblings =
            sibling_projects(&self.imports[only].root, roots, &self.excluded).into_iter();
        let imported = |root| self.imports.iter().position(|import| import.root == root);
        let siblings: Option<Vec<usize>> = siblings.map(imported).collect();
        let lacks = siblings.is_none();
        if let Some(mut siblings) = siblings {
            siblings.retain(|sibling| *sibling != only);
            self.siblings.insert(only, siblings);
        }
        lacks
    }

    /// 在 `roots` 下面找到的工程，不含补进来的兄弟模块。
    pub fn own_projects(&self, roots: &[PathBuf]) -> Vec<&ImportedProject> {
        let imports = self.own_imports(roots).into_iter();
        imports.map(|import| &self.imports[import]).collect()
    }

    fn own_imports(&self, roots: &[PathBuf]) -> Vec<usize> {
        let mut imports: Vec<usize> = roots
            .iter()
            .filter_map(|root| self.projects.get(root))
            .flatten()
            .copied()
            .collect();
        imports.sort_unstable();
        imports.dedup();
        imports
    }

    /// 打开了 `roots` 的窗口自己的工程。还没有导入的根没有工程。
    pub fn projects_of<'a>(
        &'a self,
        roots: &[PathBuf],
    ) -> impl Iterator<Item = &'a ImportedProject> + 'a {
        let imports = self.imports_of(roots).into_iter();
        imports.map(|import| &self.imports[import])
    }
}

/// 没有显式配置 JDK 时按什么版本挑：Maven toolchain 写了版本就用它，否则取各模块语言级别
/// （含测试代码的）里最高的。取最高的是因为低于某个模块语言级别的 JDK 编译不了、也运行不了
/// 它的类，而高版本的 JDK 可以按低语言级别编译和运行。
fn requested_jdk_version(graph: &ProjectGraph, toolchain: Option<u32>) -> Option<u32> {
    toolchain.or_else(|| {
        graph
            .modules
            .iter()
            .flat_map(|m| [m.language_level, m.test_language_level])
            .flatten()
            .max()
    })
}

/// JDK 版本低于某个模块的语言级别时记一条警告：这样的模块编译不了，运行时也加载不了它的类。
fn warn_if_jdk_too_old(graph: &ProjectGraph, plan: &PlatformPlan) {
    for (idx, module) in graph.modules.iter().enumerate() {
        let jdk = match plan.module_platform(base_db::ModuleId(idx as u32)) {
            0 => graph.jdk.as_ref(),
            platform => plan.jdks.get(platform as usize - 1),
        };
        let Some(jdk) = jdk else {
            continue;
        };
        let level = module.language_level.max(module.test_language_level);
        if let Some(level) = level.filter(|level| *level > jdk.version) {
            tracing::warn!(
                "模块 {} 的语言级别是 {level}，但 JDK 是 {}（{}）；请安装合适的 JDK，或者在 java-analyzer.toml 的 [jdk] home 里指定",
                module.name,
                jdk.version,
                jdk.home.display()
            );
        }
    }
}

/// 解析不到的依赖（Maven 本地仓库里没有的构件、Gradle 解析失败的依赖）：
/// 哪个模块、什么坐标、什么 scope。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedDep {
    pub module: base_db::ModuleId,
    pub group: String,
    pub artifact: String,
    /// `exe`、`zip` 这类只给插件用，缺了不影响编译
    pub on_class_path: bool,
    pub scope: Scope,
    pub(crate) exclusions: Arc<Vec<maven::Coord>>,
    /// 依赖这个模块的模块也用得到：不是 optional
    pub(crate) transitive: bool,
}

impl UnresolvedDep {
    fn name(&self) -> String {
        format!("{}:{}", self.group, self.artifact)
    }

    fn missing(&self) -> Option<Missing> {
        self.on_class_path.then(|| Missing {
            module: self.module,
            coord: maven::Coord {
                group: self.group.clone(),
                artifact: self.artifact.clone(),
            },
            scope: self.scope,
            transitive: self.transitive,
            ..Missing::new(self.name())
        })
    }
}

/// 从编译主代码的参数里读出 `--add-reads` 和 `--add-exports`（`--x=值`，或者值是下一个参数）。
fn read_module_args(main: &mut base_db::Compilation, args: &[String]) {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        let list = match name {
            "--add-reads" => &mut main.add_reads,
            "--add-exports" => &mut main.add_exports,
            _ => continue,
        };
        let value = value.or_else(|| args.next().map(String::as_str));
        if let Some((from, targets)) = value.and_then(|value| value.split_once('=')) {
            let targets = targets
                .split([',', ' '])
                .filter(|target| !target.is_empty());
            list.extend(targets.map(|target| (from.to_owned(), target.to_owned())));
        }
    }
}

/// 让 `modules` 里列出的模块继承它们所依赖的模块的依赖（scope 按 Maven 的传递规则合成），
/// 一直到不再变化。用在导入器没有展开传递依赖的地方：手动配置的模块依赖、Eclipse 插件之间的依赖、
/// 跨工作区根的模块链接。
pub(crate) fn inherit_module_dependencies(all: &mut [ModuleData], modules: &[base_db::ModuleId]) {
    for _ in 0..=all.len() {
        let mut changed = false;
        for &id in modules {
            let idx = id.0 as usize;
            let Some(module) = all.get(idx) else { continue };
            let mut inherited: Vec<Dependency> = Vec::new();
            for dep in &module.dependencies {
                let DependencyTarget::Module(target) = dep.target else {
                    continue;
                };
                let Some(target_module) = all.get(target.0 as usize) else {
                    continue;
                };
                if target == id {
                    continue;
                }
                for child in &target_module.dependencies {
                    let Some(scope) = maven::combine_scope(dep.scope, child.scope) else {
                        continue;
                    };
                    let is_self = matches!(child.target,
                        DependencyTarget::Module(m) | DependencyTarget::ModuleTests(m) if m == id);
                    if !is_self {
                        inherited.push(Dependency {
                            target: child.target,
                            scope,
                        });
                    }
                }
            }
            let module = &mut all[idx];
            for dep in inherited {
                match module
                    .dependencies
                    .iter_mut()
                    .find(|d| d.target == dep.target)
                {
                    Some(existing) => {
                        if maven::scope_rank(dep.scope) > maven::scope_rank(existing.scope) {
                            existing.scope = dep.scope;
                            changed = true;
                        }
                    }
                    None => {
                        module.dependencies.push(dep);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
}

fn absolutize(base: &Path, path: &Path) -> PathBuf {
    without_cur_dirs(&base.join(path))
}

/// 去掉路径里的 `.`。`Path` 比较时本来就不看它，但按目录生效的配置和 `lombok.config` 的 `import` 比的
/// 是字符串，文件事件里的路径也不带它。
pub(crate) fn without_cur_dirs(path: &Path) -> PathBuf {
    path.components().collect()
}

/// 构建文件里写的源码目录 `dir`（相对于 `base`），写成编辑器和文件监听报告它的样子：没有 `.` 和 `..`。否则打开的
/// 文件和导入时加载的是两个文件，改了也看不到；按目录生效的配置比的也是字符串。
///
/// `..` 按磁盘上的来：链接的上级是链接目标的上级，经过的链接换成目标。结果还在 `base` 的某个上级里面时沿用
/// `base` 的写法：经链接打开的工程里，编辑器报告的路径也经过那个链接。还不存在的部分按字面化简。
pub(crate) fn source_dir(base: &Path, dir: impl AsRef<Path>) -> PathBuf {
    let path = base.join(dir);
    let has_parent = |path: &&Path| path.components().any(|part| part == Component::ParentDir);
    if !has_parent(&path.as_path()) {
        return path.components().collect();
    }
    let real = |dir: &Path| inputs::canonicalize(dir).ok();
    let existing = |dir: &Path| Some((real(dir)?, path.strip_prefix(dir).ok()?));
    let Some((mut res, missing)) = path.ancestors().find_map(existing) else {
        return path;
    };
    for part in missing.components() {
        match part {
            Component::ParentDir => drop(res.pop()),
            part => res.push(part),
        }
    }
    let as_opened = |dir: &Path| Some(dir.join(res.strip_prefix(real(dir)?).ok()?));
    let mut bases = base.ancestors().skip_while(has_parent);
    let opened = bases.find_map(as_opened).unwrap_or(res);
    opened.components().collect()
}

/// 展开 classpath 条目：jar 文件、目录（取其中的 jar）、`dir/*` 或 `dir/*.jar`。
fn expand_classpath_entry(base: &Path, entry: &str) -> Vec<PathBuf> {
    let (dir, wildcard) = match entry
        .strip_suffix("/*.jar")
        .or_else(|| entry.strip_suffix("/*"))
    {
        Some(dir) => (absolutize(base, Path::new(dir)), true),
        None => (absolutize(base, Path::new(entry)), false),
    };
    if wildcard || dir.is_dir() {
        let mut jars: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|ext| ext == "jar"))
                    .collect()
            })
            .unwrap_or_default();
        jars.sort();
        jars
    } else if dir.is_file() {
        vec![dir]
    } else {
        Vec::new()
    }
}

/// `dir` has a configuration of its own. A file with just `[rules]` is none: it says nothing about the
/// import, so the projects that are found stay the same.
fn has_import_config(dir: &Path) -> bool {
    let path = dir.join(CONFIG_FILE_NAME);
    let only_rules = |text: String| {
        let config = text.parse::<toml::Table>();
        config.is_ok_and(|config| config.len() == 1 && config.contains_key("rules"))
    };
    path.is_file() && !std::fs::read_to_string(&path).is_ok_and(only_rules)
}

fn read_manual_config(root: &Path, messages: &mut Vec<String>) -> ManualConfig {
    let path = root.join(CONFIG_FILE_NAME);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return ManualConfig::default();
    };
    match toml::from_str(&content) {
        Ok(config) => config,
        Err(err) => {
            messages.push(base_db::tr!(
                "{} 解析失败: {err}",
                "Failed to parse {}: {err}",
                path.display()
            ));
            ManualConfig::default()
        }
    }
}

/// `incomplete` 记下各模块缺的依赖。
fn manual_graph(
    root: &Path,
    config: &ManualConfig,
    messages: &mut Vec<String>,
    incomplete: &mut Vec<Missing>,
) -> ProjectGraph {
    let mut graph = ProjectGraph::default();
    for (idx, module) in config.modules.iter().enumerate() {
        let module_root = absolutize(root, module.root.as_deref().unwrap_or(Path::new(".")));
        let mut source_roots = Vec::new();
        for (dirs, kind) in [
            (&module.sources, SourceRootKind::Main),
            (&module.test_sources, SourceRootKind::Test),
        ] {
            for dir in dirs {
                let path = source_dir(&module_root, dir);
                if path.is_dir() {
                    source_roots.push(SourceRoot { path, kind });
                } else {
                    messages.push(base_db::tr!(
                        "源码目录不存在: {}",
                        "Source directory does not exist: {}",
                        path.display()
                    ));
                }
            }
        }
        let mut dependencies = Vec::new();
        for entry in &module.classpath {
            let jars = expand_classpath_entry(&module_root, entry);
            if jars.is_empty() {
                messages.push(base_db::tr!(
                    "classpath 条目没有匹配到任何 jar: {entry}",
                    "Classpath entry matches no jar: {entry}"
                ));
                incomplete.push(Missing {
                    module: base_db::ModuleId(idx as u32),
                    ..Missing::new(entry.clone())
                });
            }
            for jar in jars {
                let id = match graph.libraries.iter().position(|lib| lib.jar == jar) {
                    Some(i) => LibraryId(i as u32),
                    None => {
                        let name = jar
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let sources = jar
                            .to_str()
                            .and_then(|s| s.strip_suffix(".jar"))
                            .map(|stem| PathBuf::from(format!("{stem}-sources.jar")))
                            .filter(|p| p.is_file());
                        graph.libraries.push(LibraryData { name, jar, sources });
                        LibraryId((graph.libraries.len() - 1) as u32)
                    }
                };
                dependencies.push(Dependency {
                    target: DependencyTarget::Library(id),
                    scope: Scope::Compile,
                });
            }
        }
        let output_dirs = if module.output.is_some() || module.test_output.is_some() {
            [
                (&module.output, SourceRootKind::Main),
                (&module.test_output, SourceRootKind::Test),
            ]
            .into_iter()
            .filter_map(|(dir, kind)| {
                dir.as_ref().map(|dir| SourceRoot {
                    path: absolutize(&module_root, dir),
                    kind,
                })
            })
            .collect()
        } else {
            conventional_output_dirs(&module_root)
        };
        graph.modules.push(ModuleData {
            name: module
                .name
                .clone()
                .unwrap_or_else(|| format!("module{idx}")),
            root: module_root,
            source_roots,
            compilations: Default::default(),
            language_level: module.language_level,
            api_release: module.language_level,
            test_language_level: None,
            preview: module.preview,
            dependencies,
            output_dirs,
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        });
    }
    // 模块之间的依赖：没写 `dependencies` 的模块能看到所有其他模块
    let ids: Vec<base_db::ModuleId> = (0..graph.modules.len())
        .map(|i| base_db::ModuleId(i as u32))
        .collect();
    for (idx, module) in config.modules.iter().enumerate() {
        let targets: Vec<base_db::ModuleId> = match &module.dependencies {
            None => ids
                .iter()
                .copied()
                .filter(|id| id.0 as usize != idx)
                .collect(),
            Some(names) => names
                .iter()
                .filter_map(|name| {
                    let found = graph.modules.iter().position(|m| &m.name == name);
                    if found.is_none() {
                        messages.push(base_db::tr!(
                            "模块 {} 依赖的模块 {name} 不存在",
                            "Module {} depends on unknown module {name}",
                            graph.modules[idx].name
                        ));
                        incomplete.push(Missing {
                            module: base_db::ModuleId(idx as u32),
                            ..Missing::new(name.clone())
                        });
                    }
                    found.map(|i| base_db::ModuleId(i as u32))
                })
                .filter(|id| id.0 as usize != idx)
                .collect(),
        };
        for target in targets {
            graph.modules[idx].dependencies.push(Dependency {
                target: DependencyTarget::Module(target),
                scope: Scope::Compile,
            });
        }
    }
    let links = graph.modules.iter().zip(&ids).flat_map(|(module, &user)| {
        let targets = module.dependencies.iter();
        targets.filter_map(move |dependency| match dependency.target {
            DependencyTarget::Module(target) => Some(ModuleLink {
                user,
                target,
                scope: dependency.scope,
                exclusions: Arc::default(),
                transitive: true,
                sees_all: false,
            }),
            _ => None,
        })
    });
    let inherited = inherit_missing(incomplete, &links.collect::<Vec<_>>(), |_, _| false);
    incomplete.extend(inherited);
    inherit_module_dependencies(&mut graph.modules, &ids);
    graph
}

/// 没有构建系统给出输出目录时，按常见约定找已经存在的编译输出目录。
pub(crate) fn conventional_output_dirs(root: &Path) -> Vec<SourceRoot> {
    let candidates = [
        ("target/classes", SourceRootKind::Main),
        ("target/test-classes", SourceRootKind::Test),
        ("build/classes/java/main", SourceRootKind::Main),
        ("build/classes/java/test", SourceRootKind::Test),
        ("out/production/classes", SourceRootKind::Main),
        ("out/test/classes", SourceRootKind::Test),
        ("bin", SourceRootKind::Main),
        ("classes", SourceRootKind::Main),
        ("out", SourceRootKind::Main),
    ];
    let mut dirs: Vec<SourceRoot> = candidates
        .iter()
        .map(|(dir, kind)| SourceRoot {
            path: root.join(dir),
            kind: *kind,
        })
        .filter(|dir| dir.path.is_dir())
        .collect();
    // `out` 只在没有更具体的约定目录时才算，而且它下面得直接是类文件或包目录
    if dirs.len() > 1 {
        dirs.retain(|dir| !dir.path.ends_with("out"));
    }
    dirs
}

/// 没有构建文件时按目录约定猜源码根。
fn plain_graph(root: &Path) -> ProjectGraph {
    let conventional = [
        ("src/main/java", SourceRootKind::Main),
        ("src/test/java", SourceRootKind::Test),
    ];
    let mut source_roots: Vec<SourceRoot> = conventional
        .iter()
        .map(|(dir, kind)| SourceRoot {
            path: root.join(dir),
            kind: *kind,
        })
        .filter(|r| r.path.is_dir())
        .collect();
    if source_roots.is_empty() {
        let src = root.join("src");
        let path = if src.is_dir() {
            src
        } else {
            root.to_path_buf()
        };
        source_roots.push(SourceRoot {
            path,
            kind: SourceRootKind::Main,
        });
    }
    ProjectGraph {
        rules: Default::default(),
        modules: vec![ModuleData {
            name: root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "root".to_owned()),
            root: root.to_path_buf(),
            source_roots,
            compilations: [(); 2].map(|()| base_db::Compilation {
                without_build: true,
                ..Default::default()
            }),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: conventional_output_dirs(root),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        }],
        libraries: Vec::new(),
        jdk: None,
    }
}

/// `root` 的 `java-analyzer.toml` 里的 `[maven]`，路径换成绝对的。
fn configured_maven_setup(root: &Path) -> Option<MavenSetup> {
    let mut ignored = Vec::new();
    let setup = read_manual_config(root, &mut ignored).maven?;
    let absolute = |path: Option<PathBuf>| {
        path.map(|p| {
            // `${user.home}` 这样的占位符开头的路径留给后面展开
            if p.to_string_lossy().starts_with("${") {
                p
            } else {
                absolutize(root, &p)
            }
        })
    };
    Some(MavenSetup {
        home: absolute(setup.home),
        settings: absolute(setup.settings),
        local_repository: absolute(setup.local_repository),
        profiles: setup.profiles,
    })
}

/// 和 [`std::fs::canonicalize`] 一样解析出规范的绝对路径，但在 Windows 上不带 `\\?\` 前缀：
/// 带前缀的路径和客户端（URI）、构建工具给出的 `C:\...` 路径比较时对不上，
/// 前缀后面的 `/` 也不再算分隔符，`java` 也不认这种类路径。
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let path = std::fs::canonicalize(path)?;
    Ok(if cfg!(windows) {
        strip_verbatim_prefix(path)
    } else {
        path
    })
}

/// `\\?\C:\dir` → `C:\dir`，`\\?\UNC\server\share` → `\\server\share`。其他形式（卷 GUID 等）和
/// 去掉前缀后超出 `MAX_PATH` 的路径没有等价的普通写法，原样返回。
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    const MAX_PATH: usize = 260;
    let Some(text) = path.to_str() else {
        return path;
    };
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        match text.strip_prefix(r"\\?\") {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
            _ => return path,
        }
    };
    if plain.len() >= MAX_PATH {
        return path;
    }
    PathBuf::from(plain)
}

/// 导入 `root` 处的工程。优先级：手动配置里的模块 → Maven → Gradle → 目录约定。
pub fn load_project(root: &Path, options: &LoadOptions) -> LoadedProject {
    load_projects(&[root.to_path_buf()], options)
}

/// 一个工作区根自己的配置和导入时用的 JDK。
struct RootSetup {
    config: ManualConfig,
    messages: Vec<String>,
    jdk: Option<JdkInfo>,
    /// `jdk` 是显式配置的
    configured: bool,
}

impl RootSetup {
    fn read(root: &Path, options: &LoadOptions) -> RootSetup {
        let mut messages = Vec::new();
        let config = read_manual_config(root, &mut messages);
        let jdk_home = config
            .jdk
            .as_ref()
            .map(|j| j.home.clone())
            .or_else(|| options.jdk_home.clone());
        // 导入时先用默认的 JDK（显式配置 → `JAVA_HOME` 或 `PATH` → 最高版本）：Maven 按运行它的 JDK
        // 激活 `<activation><jdk>`，而运行 Maven 的通常就是 `JAVA_HOME`
        let jdk = discover_jdk(jdk_home.as_deref());
        let configured = jdk_home
            .as_deref()
            .is_some_and(|home| jdk.as_ref().is_some_and(|jdk| jdk.home == home));
        RootSetup {
            config,
            messages,
            jdk,
            configured,
        }
    }

    /// 由 Maven 导入器导入时是它的 POM。
    fn maven_root(
        &self,
        root: &Path,
        options: &LoadOptions,
        windows: &WindowRoots,
    ) -> Option<maven::MavenRoot> {
        let pom = root.join("pom.xml");
        (self.config.modules.is_empty() && pom.is_file()).then(|| maven::MavenRoot {
            pom,
            jdk_version: self.jdk.as_ref().map(|jdk| jdk.java_version.clone()),
            use_cli: options.maven_use_cli,
            windows: windows.homes(root),
        })
    }
}

fn cannot_parse(pom: &Path) -> String {
    base_db::tr!("无法解析 {}", "Cannot parse {}", pom.display())
}

/// `maven` 是 Maven 工程的导入结果，读不了它的 POM 时是 `None`。
fn load_root(
    root: &Path,
    options: &LoadOptions,
    setup: RootSetup,
    maven: Option<maven::MavenImport>,
) -> LoadedProject {
    let RootSetup {
        config,
        mut messages,
        jdk,
        configured,
    } = setup;
    let mut build_files = vec![root.join(CONFIG_FILE_NAME)];
    // 到这里为止只有解析不了配置的错误；读不了的（权限、编码）不提示用户
    let config_error = messages.first().cloned().or_else(|| {
        let error = std::fs::read_to_string(&build_files[0]).err()?;
        (error.kind() != std::io::ErrorKind::NotFound).then(|| error.to_string())
    });
    let mut incomplete = Vec::new();
    let mut failure = None;
    // 工程没有导入的原因
    let mut fallback: Option<String> = None;
    let mut problems = Vec::new();

    let pom = root.join("pom.xml");
    let mut unresolved = Vec::new();
    let mut coordinates = Vec::new();
    let mut task_roots = Vec::new();
    let mut versions = FxHashMap::default();
    let mut toolchain_jdk = None;
    let mut maven_notes = maven::MavenNotes::default();
    let (kind, mut graph) = if !config.modules.is_empty() {
        (
            ProjectKind::Manual,
            manual_graph(root, &config, &mut messages, &mut incomplete),
        )
    } else if pom.is_file() {
        match maven {
            Some(import) => {
                messages.extend(import.messages);
                maven_notes = import.notes;
                incomplete = import.incomplete;
                failure = import.failure;
                let unread = import.unread_modules.into_iter();
                problems.extend(unread.map(|(module, pom)| ImportProblem::NotImported {
                    reason: match pom.is_file() {
                        true => cannot_parse(&pom),
                        false => base_db::trs!("找不到 POM", "the POM does not exist").to_owned(),
                    },
                    path: pom,
                    root: root.to_path_buf(),
                    modules: Vec::from_iter(module),
                }));
                for module in &import.modules {
                    build_files.push(module.root.join("pom.xml"));
                }
                unresolved = import.unresolved;
                toolchain_jdk = import.toolchain_jdk;
                versions = import.versions;
                let graph = ProjectGraph {
                    rules: Default::default(),
                    modules: import.modules,
                    libraries: import.libraries,
                    jdk: None,
                };
                (ProjectKind::Maven, graph)
            }
            None => {
                let message = cannot_parse(&pom);
                fallback = Some(message.clone());
                messages.push(message);
                build_files.push(pom);
                (ProjectKind::Plain, plain_graph(root))
            }
        }
    } else if gradle::is_gradle_root(root) {
        build_files.extend(gradle::build_files(root));
        match gradle::import(root, options.gradle_allow_run, jdk.as_ref(), configured) {
            Some(import) if !import.modules.is_empty() => {
                messages.extend(import.messages);
                unresolved = import.unresolved;
                incomplete = import.incomplete;
                coordinates = import.coordinates;
                task_roots = import.task_roots;
                let graph = ProjectGraph {
                    rules: Default::default(),
                    modules: import.modules,
                    libraries: import.libraries,
                    jdk: None,
                };
                (ProjectKind::Gradle, graph)
            }
            Some(import) => {
                fallback = Some(import.messages.first().cloned().unwrap_or_else(|| {
                    base_db::trs!(
                        "Gradle 没有报告任何 Java 工程",
                        "Gradle reported no Java project"
                    )
                    .to_owned()
                }));
                messages.extend(import.messages);
                (ProjectKind::Plain, plain_graph(root))
            }
            None => {
                let message = base_db::trs!("Gradle 导入已被禁用且没有可用的缓存，按目录约定加载源码", "Gradle import is disabled and no cache is available; loading sources by directory convention").to_owned();
                fallback = Some(message.clone());
                messages.push(message);
                (ProjectKind::Plain, plain_graph(root))
            }
        }
    } else {
        (ProjectKind::Plain, plain_graph(root))
    };

    let modules = (0..graph.modules.len() as u32).map(base_db::ModuleId);
    let modules: Vec<base_db::ModuleId> = modules.collect();
    for (path, reason) in [
        (root.join(CONFIG_FILE_NAME), config_error),
        (root.to_path_buf(), fallback),
    ] {
        problems.extend(reason.map(|reason| ImportProblem::NotImported {
            path,
            root: root.to_path_buf(),
            modules: modules.clone(),
            reason,
        }));
    }
    let mut missing: Vec<Missing> = unresolved
        .iter()
        .filter_map(UnresolvedDep::missing)
        .collect();
    missing.append(&mut incomplete);
    problems.extend(unresolved_problems(&missing, failure.as_ref()));

    let profiles = config.spring_active_profiles();
    for module in &mut graph.modules {
        module.spring_active_profiles = profiles.clone();
    }

    // 没有显式配置时按工程要求的版本重新挑
    let requested_jdk = if configured {
        None
    } else {
        requested_jdk_version(&graph, toolchain_jdk)
    };
    graph.jdk = match requested_jdk {
        Some(wanted) if jdk.as_ref().is_none_or(|jdk| jdk.version != wanted) => {
            select_jdk(None, Some(wanted)).or(jdk)
        }
        _ => jdk,
    };
    if graph.jdk.is_none() {
        messages.push(
            base_db::tr!("没有找到 JDK：标准库的类型将无法解析。请设置 JAVA_HOME，或在 java-analyzer.toml 里配置 [jdk] home", "No JDK found: standard library types cannot be resolved. Set JAVA_HOME, or configure [jdk] home in java-analyzer.toml"),
        );
    }

    build_files.sort();
    build_files.dedup();
    LoadedProject {
        kind,
        graph,
        messages,
        problems,
        maven_notes,
        deferred_maven: None,
        build_files,
        unresolved,
        missing,
        coordinates,
        task_roots,
        versions,
        requested_jdk,
        platforms: PlatformPlan::default(),
        root_modules: RootModules::default(),
    }
}

/// 找工程时往下看几层目录，从打开的目录和每个 Maven 工程的根各自算起。
const SCAN_DEPTH: usize = 4;

/// 在 `dir` 下 `depth` 层以内查找工程根；找到的根交给它自己的导入器处理。
///
/// 找到根就不再往下找：下层的工程由它自己的导入器负责。例外是 Maven 工程：根 POM 只聚合一部分
/// 目录、旁边还放着几个独立工程（各自一个 `pom.xml`）的仓库很常见，不把它们也当成根，那些目录里的
/// 源码就不属于任何模块，跨文件跳转、查找引用全都没有结果。这时接着往下找，见
/// [`discover_beside_reactor`]。打开的是仓库自己还是放着几个仓库的目录，找到的工程一样。
fn discover_build_roots(dir: &Path, depth: usize, excluded: &[PathBuf], roots: &mut Vec<PathBuf>) {
    if is_project_dir(dir) {
        roots.push(dir.to_path_buf());
        if !has_import_config(dir) && !gradle::is_gradle_root(dir) {
            let reactor = maven::reactor_module_dirs(dir);
            for sub in subdirs_to_scan(dir, excluded) {
                discover_beside_reactor(&sub, SCAN_DEPTH - 1, &reactor, excluded, roots);
            }
        }
        return;
    }
    if depth == 0 {
        return;
    }
    for sub in subdirs_to_scan(dir, excluded) {
        discover_build_roots(&sub, depth - 1, excluded, roots);
    }
}

/// 一个 Maven 工程的根下面，没有跟着 reactor 导入的独立 Maven 工程和手动配置。
///
/// - `reactor`：根 POM 的 reactor 里（含嵌套的）各模块目录，整棵子树跳过，不会重复导入；
/// - 不找 Gradle 工程：示例、工具目录里的 Gradle 构建不该在打开 Maven 工程时就自动运行 Gradle；
/// - 跳过 `src`：里面的 `pom.xml` 是测试夹具、archetype 模板之类，不是工程。
fn discover_beside_reactor(
    dir: &Path,
    depth: usize,
    reactor: &[PathBuf],
    excluded: &[PathBuf],
    roots: &mut Vec<PathBuf>,
) {
    if dir.file_name().is_some_and(|name| name == "src") {
        return;
    }
    let canonical = canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if reactor.contains(&canonical) || gradle::is_gradle_root(dir) {
        return;
    }
    if has_import_config(dir) || dir.join("pom.xml").is_file() {
        roots.push(dir.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    for sub in subdirs_to_scan(dir, excluded) {
        discover_beside_reactor(&sub, depth - 1, reactor, excluded, roots);
    }
}

/// 查找工程时要看的子目录：跳过隐藏目录、`target`、`build`、`node_modules`、符号链接
/// （避免扫描工作区之外的目录）和 `excluded`（见 [`excluded_folders`]）。
fn subdirs_to_scan(dir: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && !matches!(name.as_ref(), "target" | "build" | "node_modules")
        })
        .map(|entry| entry.path())
        .filter(|path| excluded.is_empty() || !excluded.contains(&real_path(path)))
        .collect()
}

/// 工作区根的 [`LoadOptions::excluded_folders`]，原样的和规范化过的写法都有。
pub fn excluded_folders(roots: &[PathBuf], options: &LoadOptions) -> Vec<PathBuf> {
    excluded_dirs(roots, &options.excluded_folders)
}

fn excluded_dirs(roots: &[PathBuf], excluded: &[PathBuf]) -> Vec<PathBuf> {
    let folders = excluded.iter();
    let mut folders: Vec<PathBuf> = folders
        .flat_map(|dir| roots.iter().map(move |root| root.join(dir)))
        .flat_map(|dir| [real_path(&dir), dir])
        .collect();
    folders.sort();
    folders.dedup();
    folders
}

/// 目录自己是一个工程（手动配置、Gradle、Maven）。
pub fn is_project_dir(dir: &Path) -> bool {
    has_build_file(dir) || has_import_config(dir)
}

fn has_build_file(dir: &Path) -> bool {
    dir.join("pom.xml").is_file() || gradle::is_gradle_root(dir)
}

/// 一个路径（文件或目录）可能属于哪些构建。
pub struct PathBuilds {
    /// 依次导入这些目录，看哪个有 `builds`，最外层的在前。构建文件不运行就看不出来一个构建包含哪些目录
    pub candidates: Vec<PathBuf>,
    /// 离路径最近的构建；路径是放着几个构建的目录时，是里面的各个构建
    pub builds: Vec<PathBuf>,
    /// `builds` 在路径里面
    pub is_container: bool,
}

/// 往上找到放着 `.git` 的目录为止。不在仓库里的只找到 `current_dir` 为止：再往上（例如 `/tmp`）可以是
/// 别人的构建，导入会运行它。
pub fn builds_around(paths: &[PathBuf], current_dir: &Path) -> Vec<PathBuilds> {
    let limits = [current_dir.to_path_buf(), real_path(current_dir)];
    let mut aggregators = FxHashMap::default();
    let configured = RefCell::new(FxHashMap::default());
    let has_import_config = |dir: &Path| -> bool {
        let mut configured = configured.borrow_mut();
        *configured
            .entry(dir.to_path_buf())
            .or_insert_with(|| has_import_config(dir))
    };
    let around = |path: &PathBuf| path_builds(path, &limits, &mut aggregators, &has_import_config);
    paths.iter().map(around).collect()
}

/// `aggregators`：见 [`maven::aggregators_in`]，几个路径共用。`has_import_config` 也是，配置文件只读一次。
fn path_builds(
    path: &Path,
    limits: &[PathBuf],
    aggregators: &mut FxHashMap<PathBuf, Vec<(PathBuf, Vec<PathBuf>)>>,
    has_import_config: &dyn Fn(&Path) -> bool,
) -> PathBuilds {
    let is_project_dir = |dir: &Path| has_build_file(dir) || has_import_config(dir);
    let is_fixture = |dir: &Path| is_fixture(dir, &is_project_dir);
    let mut dirs = Vec::new();
    for dir in path.ancestors().skip(usize::from(!path.is_dir())) {
        dirs.push(dir);
        if dir.join(".git").exists() {
            break;
        }
    }
    if !dirs.last().is_some_and(|dir| dir.join(".git").exists()) {
        let is_below = |dir: &&&Path| limits.iter().any(|limit| dir.starts_with(limit));
        let below = dirs.iter().take_while(is_below).count();
        dirs.truncate(below.max(1));
    }
    let boundary = dirs.last().map(|dir| real_path(dir)).unwrap_or_default();
    let has_settings = |dir: &Path| {
        let names = ["settings.gradle", "settings.gradle.kts"];
        names.iter().any(|name| dir.join(name).is_file())
    };
    let has_pom = |dir: &Path| dir.join("pom.xml").is_file();
    let mut above: Vec<&Path> = dirs
        .into_iter()
        .filter(|dir| is_project_dir(dir) && (*dir == path || !is_fixture(dir)))
        .collect();
    // 有 settings 文件的是单独的构建；同时是 Maven 模块的除外
    let own_build = above
        .iter()
        .position(|dir| has_settings(dir) && !has_pom(dir));
    above.truncate(own_build.map_or(above.len(), |index| index + 1));
    // 聚合旁边目录的 POM：模块不在这个目录下面，它自己就是要导入的构建
    let aggregates_beside = |dir: &Path| {
        let real = real_path(dir);
        let mut modules = maven::reactor_module_dirs(dir).into_iter();
        has_pom(dir) && modules.any(|module| !module.starts_with(&real))
    };
    if above.len() > 1 && above[0] == path && aggregates_beside(path) {
        above.truncate(1);
    }
    // Gradle 自己往上找 settings 文件，没有 settings 的目录是那个构建的一部分；buildSrc 总是单独的构建
    let is_part = |dir: &Path| {
        let is_configured = has_pom(dir) || has_import_config(dir);
        let mut above = above.iter();
        !is_configured
            && !dir.ends_with("buildSrc")
            && !has_settings(dir)
            && above.any(|outer| *outer != dir && dir.starts_with(outer) && has_settings(outer))
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    let nearest = above.iter().find(|dir| **dir == path || !is_part(dir));
    for dir in above
        .iter()
        .rev()
        .filter(|dir| **dir == path || !is_part(dir))
    {
        let real = real_path(dir);
        // 平铺的模块，聚合它的 POM 在旁边
        if let Some(parent) = real
            .parent()
            .filter(|parent| has_pom(dir) && parent.starts_with(&boundary))
        {
            let beside = aggregators.entry(parent.to_path_buf());
            let beside = beside.or_insert_with(|| maven::aggregators_in(parent));
            let beside = beside
                .iter()
                .filter(|(dir, modules)| real_path(dir) != real && modules.contains(&real));
            candidates.extend(beside.map(|(dir, _)| real_path(dir)));
        }
        candidates.push(real);
    }
    let mut seen = FxHashSet::default();
    candidates.retain(|dir| seen.insert(dir.clone()));
    let mut inside = Vec::new();
    if path.is_dir() && !is_project_dir(path) {
        inside = discover_opened_root(path, &[]);
        inside.retain(|dir| is_project_dir(dir) && !is_part(dir) && !is_fixture(dir));
    }
    let is_container = !inside.is_empty();
    let builds = match is_container {
        true => inside.iter().map(|dir| real_path(dir)).collect(),
        false => nearest.map(|dir| real_path(dir)).into_iter().collect(),
    };
    PathBuilds {
        candidates,
        builds,
        is_container,
    }
}

/// 工程的源码目录里的构建是测试夹具、模板之类，同 [`discover_beside_reactor`]；`src` 本身也可以是放模块的目录。
fn is_fixture(dir: &Path, is_project_dir: &dyn Fn(&Path) -> bool) -> bool {
    let source_sets = ["src/main", "src/test", "src/it"];
    dir.ancestors().any(|set| {
        let project = set.parent().and_then(Path::parent);
        source_sets.iter().any(|name| set.ends_with(name)) && project.is_some_and(is_project_dir)
    })
}

/// 导入多个工作区根并合并成一张工程图。
///
/// 每个根各自按 [`load_project`] 的规则导入；合并时模块编号顺延，同一个 jar 只保留一份。
/// JDK 取第一个在 `java-analyzer.toml` 里配置了 `[jdk]` 的根，都没有配置时取第一个找到的。
/// 一个根的模块以 Maven 坐标依赖另一个根里的模块时（本地仓库里的 jar，或者解析不到的依赖），
/// 改成直接依赖那个模块的源码。模块的坐标：Maven 取 pom 里的 groupId:artifactId，
/// Gradle 取工程的 group 和 name。
pub fn load_projects(roots: &[PathBuf], options: &LoadOptions) -> LoadedProject {
    load_window_projects(std::slice::from_ref(&roots.to_vec()), options)
}

/// 打开的目录 `root` 里的各个工程。
fn discover_opened_root(root: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    let mut discovered = Vec::new();
    // shortcut: 只找 `SCAN_DEPTH` 层目录以内的工程，更深的工程需要显式打开。
    discover_build_roots(root, SCAN_DEPTH, excluded, &mut discovered);
    if discovered.is_empty() {
        discovered.push(root.to_path_buf());
    }
    discovered.sort();
    discovered
}

/// 打开了 `opened` 的窗口只有 `project` 一个工程时补进来的兄弟模块。
fn sibling_projects(project: &Path, opened: &[PathBuf], excluded: &[PathBuf]) -> Vec<PathBuf> {
    let mut excluded = excluded_dirs(opened, excluded);
    if !excluded.is_empty() {
        let real = real_path(project);
        excluded.retain(|dir| !real.starts_with(dir));
    }
    maven::sibling_reactor_roots(project, &excluded)
}

/// 各个窗口打开的目录和里面的工程（包括补进来的兄弟模块）。
struct WindowRoots {
    projects: Vec<Vec<PathBuf>>,
    /// The folders opened in each window
    folders: Vec<Vec<PathBuf>>,
}

impl WindowRoots {
    /// The windows that have `root` as a project, each with the innermost folder opened there that
    /// contains it.
    fn homes(&self, root: &Path) -> Vec<(usize, PathBuf)> {
        let is_root = |project: &PathBuf| project == root;
        let windows = (0..self.projects.len()).filter(|&w| self.projects[w].iter().any(is_root));
        let folder = |window: usize| {
            let folders = self.folders[window].iter().filter(|f| root.starts_with(f));
            let innermost = folders.max_by_key(|folder| folder.as_os_str().len());
            innermost.map_or(root, PathBuf::as_path).to_path_buf()
        };
        windows.map(|window| (window, folder(window))).collect()
    }
}

fn share_window(a: &[usize], b: &[usize]) -> bool {
    a.iter().any(|window| b.contains(window))
}

/// 同 [`load_projects`]，但根来自几个互不相关的编辑器窗口（`windows` 的每一项是一个窗口打开的根）。
///
/// 只有同一个窗口打开的工程才按坐标链接：另一个窗口里的可能是别的版本，链接过去会对正确的代码
/// 报错。每个窗口的工程和它单独打开时一样。
pub fn load_window_projects(windows: &[Vec<PathBuf>], options: &LoadOptions) -> LoadedProject {
    fn position(expanded: &mut Vec<PathBuf>, project: PathBuf) -> usize {
        let known = expanded.iter().position(|root| *root == project);
        known.unwrap_or_else(|| {
            expanded.push(project);
            expanded.len() - 1
        })
    }
    let mut root_modules = RootModules {
        excluded: options.excluded_folders.clone(),
        ..RootModules::default()
    };
    let mut expanded: Vec<PathBuf> = Vec::new();
    for root in windows.iter().flatten() {
        if !root_modules.projects.contains_key(root) {
            let opened: Vec<PathBuf> = windows
                .iter()
                .filter(|window| window.contains(root))
                .flatten()
                .cloned()
                .collect();
            let excluded = excluded_folders(&opened, options);
            let discovered = discover_opened_root(root, &excluded).into_iter();
            let projects = discovered.map(|project| position(&mut expanded, project));
            let projects = projects.collect();
            root_modules.projects.insert(root.clone(), projects);
        }
    }
    let opened = expanded.len();
    // 单根打开一个 Maven 模块时，把本地父 POM 聚合的其他模块、或同一父目录下共享同一 parent 坐标的
    // 兄弟模块也补成根：
    // 工程没有根 pom（模块平铺）时兄弟模块全成了依赖库，单根又不会触发坐标链接，
    // 跨模块跳转就落不到源码上。多根打开时各自已经链接，不需要再扫。
    for window in windows {
        let [only] = root_modules.imports_of(window)[..] else {
            continue;
        };
        if root_modules.siblings.contains_key(&only) {
            continue;
        }
        let siblings = sibling_projects(&expanded[only], window, &options.excluded_folders);
        let siblings = siblings.into_iter();
        let siblings = siblings.map(|sibling| position(&mut expanded, sibling));
        let siblings = siblings.filter(|sibling| *sibling != only).collect();
        root_modules.siblings.insert(only, siblings);
    }
    let window_roots = WindowRoots {
        projects: windows
            .iter()
            .map(|window| {
                let imports = root_modules.imports_of(window).into_iter();
                let own: Vec<PathBuf> = imports.map(|i| expanded[i].clone()).collect();
                // 两个窗口可以用不同的写法打开同一个目录
                let real: Vec<PathBuf> = own.iter().map(|root| real_path(root)).collect();
                own.into_iter().chain(real).collect()
            })
            .collect(),
        folders: windows.to_vec(),
    };
    let roots = &expanded;
    // Maven 的设置和 JDK 一样整个工作区共用：取第一个在 `java-analyzer.toml` 里写了 `[maven]` 的根
    maven_settings::set_project_setup(
        roots
            .iter()
            .find_map(|root| configured_maven_setup(root))
            .unwrap_or_default(),
    );
    let (mut merged, imports) = load_and_merge(roots, options, &window_roots);
    root_modules.imports = imported_projects(&imports);
    if let Some(deferred) = &merged.deferred_maven {
        root_modules.awaiting_maven = deferred.projects().map(Path::to_path_buf).collect();
    }
    let mut first: FxHashMap<base_db::ModuleId, usize> = FxHashMap::default();
    for (import, project) in root_modules.imports.iter_mut().enumerate() {
        for module in &project.modules {
            let owner = *first.entry(*module).or_insert(import);
            if owner != import {
                let name = merged.graph.module(*module).name.clone();
                project.imported_by.push((owner, name));
            }
        }
    }
    if roots.len() > 1 {
        let configured_jdk = roots.iter().find_map(|root| {
            let mut ignored = Vec::new();
            read_manual_config(root, &mut ignored).jdk.map(|j| j.home)
        });
        let configured = configured_jdk.is_some();
        if let Some(jdk) = configured_jdk.and_then(|home| discover_jdk(Some(&home))) {
            merged.graph.jdk = Some(jdk);
        } else if let Some(wanted) = merged.requested_jdk {
            // 各个根要求的版本里取最高的
            if merged
                .graph
                .jdk
                .as_ref()
                .is_none_or(|jdk| jdk.version != wanted)
            {
                if let Some(jdk) = select_jdk(None, Some(wanted)) {
                    merged.graph.jdk = Some(jdk);
                }
            }
        }
        let mut coordinates: Vec<(base_db::ModuleId, String, String)> = merged
            .graph
            .modules
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                !merged
                    .coordinates
                    .iter()
                    .any(|(id, _, _)| id.0 as usize == *i)
            })
            .filter_map(|(i, module)| {
                let (group, artifact) = maven::pom_coordinates(&module.root.join("pom.xml"))?;
                Some((base_db::ModuleId(i as u32), group, artifact))
            })
            .collect();
        coordinates.extend(merged.coordinates.iter().cloned());
        let mut module_windows = vec![Vec::new(); merged.graph.modules.len()];
        let mut root_windows = vec![Vec::new(); roots.len()];
        for (window, own) in windows.iter().enumerate() {
            for module in root_modules.projects_of(own).flat_map(|p| &p.modules) {
                module_windows[module.0 as usize].push(window);
            }
            for import in root_modules.imports_of(own) {
                root_windows[import].push(window);
            }
        }
        let (resolved, links) = link_modules_by_coordinates(
            &mut merged.graph,
            &coordinates,
            &merged.unresolved,
            &merged.versions,
            &module_windows,
        );
        merged.problems.retain_mut(|problem| match problem {
            ImportProblem::Unresolved {
                module,
                dependencies,
                ..
            } => {
                dependencies.retain(|name| !resolved.contains(&(*module, name.clone())));
                !dependencies.is_empty()
            }
            ImportProblem::NotImported { .. } => true,
        });
        // 链接上的模块自己缺的，用它的模块也缺
        let is_resolved = |module: base_db::ModuleId, name: &String| {
            !resolved.is_empty() && resolved.contains(&(module, name.clone()))
        };
        merged
            .missing
            .retain(|item| !is_resolved(item.module, &item.name));
        let graph = &merged.graph;
        let inherited = inherit_missing(&merged.missing, &links, |user, item| {
            let name = format!("{}:{}", item.coord.group, item.coord.artifact);
            let module = graph.module(user);
            let replaced = module.replaced_jars.iter().map(|replaced| &replaced.jar);
            let has_library = |dependency: &Dependency| match dependency.target {
                DependencyTarget::Library(id) => graph.libraries[id.0 as usize]
                    .name
                    .strip_prefix(&name)
                    .is_some_and(|rest| rest.starts_with(':')),
                _ => false,
            };
            is_resolved(user, &name) || module.dependencies.iter().chain(replaced).any(has_library)
        });
        for item in inherited {
            let own = merged
                .problems
                .iter_mut()
                .find_map(|problem| match problem {
                    ImportProblem::Unresolved {
                        module,
                        dependencies,
                        ..
                    } if *module == item.module => Some(dependencies),
                    _ => None,
                });
            match own {
                Some(dependencies) if dependencies.contains(&item.name) => {}
                Some(dependencies) => dependencies.push(item.name),
                None => merged.problems.push(ImportProblem::Unresolved {
                    module: item.module,
                    dependencies: vec![item.name],
                    reason: None,
                }),
            }
        }
        // 补进来的兄弟模块是打开的那个工程的一部分，不分组
        if !configured && opened > 1 {
            merged.platforms = assign_platforms(&merged.graph, &imports, &root_windows);
        }
    }
    warn_if_jdk_too_old(&merged.graph, &merged.platforms);
    let notes = std::mem::take(&mut merged.maven_notes);
    merged.messages.extend(notes.into_messages());
    merged.messages = maven::distinct(merged.messages);
    merged.root_modules = root_modules;
    merged
}

/// 一个工作区根单独导入的结果里分组要用的部分，合并之前记下来：合并会丢掉重复的模块和库。
struct RootImport {
    /// 单独打开这个根时用的 JDK，和它要求的版本
    jdk: Option<JdkInfo>,
    requested_jdk: Option<u32>,
    /// 单独打开时的 `ProjectGraph::api_release`；没有模块时为 `None`
    api_release: Option<Option<u32>>,
    /// 合并后的模块编号
    modules: Range<usize>,
    /// 还没有算 `shared_roots`
    project: ImportedProject,
    /// `project.modules` 的下标和那个模块的源码根
    source_roots: Vec<(usize, PathBuf)>,
    /// 各模块的根目录和源码根
    dirs: Vec<PathBuf>,
    /// 模块的坐标；导入器没有报告坐标的模块只有目录，坐标在它的 pom 里
    coordinates: Vec<(String, String)>,
    pom_modules: Vec<PathBuf>,
    /// 解析不到的依赖的坐标
    unresolved: Vec<(String, String)>,
    /// 依赖库的 jar 和坐标（手动配置的只有 jar）
    libraries: Vec<(PathBuf, Option<(String, String)>)>,
}

impl RootImport {
    fn new(root: &Path, project: &LoadedProject) -> RootImport {
        let graph = &project.graph;
        RootImport {
            jdk: graph.jdk.clone(),
            requested_jdk: project.requested_jdk,
            api_release: graph.modules.first().map(|_| graph.api_release()),
            modules: 0..graph.modules.len(),
            project: ImportedProject {
                root: root.to_path_buf(),
                kind: project.kind,
                modules: (0..graph.modules.len() as u32)
                    .map(base_db::ModuleId)
                    .collect(),
                libraries: (0..graph.libraries.len() as u32).map(LibraryId).collect(),
                messages: project.messages.clone(),
                notes: project.maven_notes.clone(),
                imported_by: Vec::new(),
                shared_roots: Vec::new(),
            },
            source_roots: graph
                .modules
                .iter()
                .enumerate()
                .flat_map(|(i, m)| {
                    m.source_roots
                        .iter()
                        .map(move |root| (i, root.path.clone()))
                })
                .collect(),
            dirs: graph
                .modules
                .iter()
                .flat_map(|m| {
                    std::iter::once(&m.root).chain(m.source_roots.iter().map(|root| &root.path))
                })
                .cloned()
                .collect(),
            coordinates: project
                .coordinates
                .iter()
                .map(|(_, group, artifact)| (group.clone(), artifact.clone()))
                .collect(),
            pom_modules: graph
                .modules
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    !project
                        .coordinates
                        .iter()
                        .any(|(id, _, _)| id.0 as usize == *i)
                })
                .map(|(_, module)| module.root.clone())
                .collect(),
            unresolved: project
                .unresolved
                .iter()
                .map(|dep| (dep.group.clone(), dep.artifact.clone()))
                .collect(),
            libraries: graph
                .libraries
                .iter()
                .map(|lib| {
                    let mut parts = lib.name.split(':').map(str::to_owned);
                    (lib.jar.clone(), parts.next().zip(parts.next()))
                })
                .collect(),
        }
    }
}

fn imported_projects(imports: &[RootImport]) -> Vec<ImportedProject> {
    let mut projects: Vec<_> = imports
        .iter()
        .map(|import| import.project.clone())
        .collect();
    if let [_] = imports {
        return projects;
    }
    // 同一个目录只读一次，文件归最深的那个源码根的模块：按规范路径找相同的、一个在另一个里面的
    let source_roots: Vec<(usize, base_db::ModuleId, &PathBuf, PathBuf)> = imports
        .iter()
        .enumerate()
        .flat_map(|(import, setup)| {
            let roots = setup.source_roots.iter();
            roots.map(move |(module, dir)| {
                (import, setup.project.modules[*module], dir, real_path(dir))
            })
        })
        .collect();
    let mut by_path: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    for (i, (.., real)) in source_roots.iter().enumerate() {
        by_path.entry(real).or_default().push(i);
    }
    for (import, module, dir, real) in &source_roots {
        for ancestor in real.ancestors() {
            for outer in by_path.get(ancestor).into_iter().flatten() {
                let (outer_import, outer_module, outer_dir, _) = &source_roots[*outer];
                if outer_import == import || outer_module == module {
                    continue;
                }
                // 文件的路径可能是从任何一个源码根走进去的
                let inside = real.strip_prefix(ancestor).unwrap_or(Path::new(""));
                let dirs = [dir.to_path_buf(), outer_dir.join(inside)];
                let shared = &mut projects[*import].shared_roots;
                shared.extend(dirs.map(|dir| (*outer_module, dir)));
                let shared = &mut projects[*outer_import].shared_roots;
                shared.push((*module, dir.to_path_buf()));
            }
        }
    }
    projects
}

/// 没有显式配置 JDK 的多根工作区：互不相关的根各用各的 JDK。
///
/// 一个根依赖另一个根里的模块（见 [`link_modules_by_coordinates`]），或者两个根导入了同一个模块、
/// 同一个源码目录时是一组。这些从各个根自己的导入结果里看，不看合并后的图：合并时重复的模块和库
/// 只留第一个根的那份，依赖连不连得上、连到哪个模块都随根的顺序变。
/// 只有一个根的组用这个根单独打开时的 JDK；几个根的组和整个工作区以前一样，取组里要求的最高版本。
/// 用工作区的 JDK（`ProjectGraph::jdk`）的组是平台 0，其余每个不同的 JDK 一个平台。
///
/// `root_windows` 是打开各个根的窗口：不在同一个窗口里的根不会链接，也就不因为依赖归为一组。
fn assign_platforms(
    graph: &ProjectGraph,
    imports: &[RootImport],
    root_windows: &[Vec<usize>],
) -> PlatformPlan {
    let home = |jdk: &Option<JdkInfo>| jdk.as_ref().map(|jdk| jdk.home.clone());
    if imports
        .windows(2)
        .all(|pair| home(&pair[0].jdk) == home(&pair[1].jdk))
    {
        return PlatformPlan::default();
    }

    let mut group: Vec<usize> = (0..imports.len()).collect();
    let mut union = |a: usize, b: usize| {
        let (from, to) = (group[a].max(group[b]), group[a].min(group[b]));
        for leader in &mut group {
            if *leader == from {
                *leader = to;
            }
        }
    };
    let mut dir_owner: FxHashMap<PathBuf, usize> = FxHashMap::default();
    let mut coordinate_owners: FxHashMap<(String, String), Vec<usize>> = FxHashMap::default();
    for (root, import) in imports.iter().enumerate() {
        for dir in &import.dirs {
            union(root, *dir_owner.entry(real_path(dir)).or_insert(root));
        }
        let poms = import
            .pom_modules
            .iter()
            .filter_map(|module| maven::pom_coordinates(&module.join("pom.xml")));
        for coordinate in import.coordinates.iter().cloned().chain(poms) {
            coordinate_owners.entry(coordinate).or_default().push(root);
        }
    }
    // 手动配置的 jar 没有坐标，另一个根的构建系统可能知道它是哪个构件
    let real_jars: Vec<Vec<PathBuf>> = imports
        .iter()
        .map(|import| {
            import
                .libraries
                .iter()
                .map(|(jar, _)| real_path(jar))
                .collect()
        })
        .collect();
    let mut jar_coordinates: FxHashMap<&PathBuf, Vec<&(String, String)>> = FxHashMap::default();
    for (import, jars) in imports.iter().zip(&real_jars) {
        for (jar, (_, coordinate)) in jars.iter().zip(&import.libraries) {
            jar_coordinates.entry(jar).or_default().extend(coordinate);
        }
    }
    for (root, import) in imports.iter().enumerate() {
        let libraries = real_jars[root]
            .iter()
            .flat_map(|jar| &jar_coordinates[jar])
            .copied();
        for dependency in libraries.chain(&import.unresolved) {
            for &owner in coordinate_owners.get(dependency).into_iter().flatten() {
                if share_window(&root_windows[root], &root_windows[owner]) {
                    union(root, owner);
                }
            }
        }
    }

    // 每个根的 JDK：`None` 是工作区的
    let jdks: Vec<Option<JdkInfo>> = (0..imports.len())
        .map(|root| {
            let members = || {
                imports
                    .iter()
                    .zip(&group)
                    .filter(|(_, leader)| **leader == group[root])
                    .map(|(import, _)| import)
            };
            let first = members().find_map(|import| import.jdk.clone());
            let requested = members().filter_map(|import| import.requested_jdk).max();
            let jdk = match requested {
                Some(wanted)
                    if members().count() > 1
                        && first.as_ref().is_none_or(|jdk| jdk.version != wanted) =>
                {
                    select_jdk(None, Some(wanted)).or(first)
                }
                _ => first,
            };
            jdk.filter(|jdk| graph.jdk.as_ref().is_none_or(|ws| ws.home != jdk.home))
        })
        .collect();
    let mut extra: Vec<JdkInfo> = jdks.iter().flatten().cloned().collect();
    extra.sort_by(|a, b| b.version.cmp(&a.version).then_with(|| a.home.cmp(&b.home)));
    extra.dedup_by(|a, b| a.home == b.home);
    if extra.is_empty() {
        return PlatformPlan::default();
    }
    let mut module_platforms = vec![0; graph.modules.len()];
    let mut releases: Vec<Vec<Option<u32>>> = vec![Vec::new(); extra.len() + 1];
    let mut libraries: Vec<(PathBuf, u32)> = Vec::new();
    for (import, jdk) in imports.iter().zip(&jdks) {
        let platform = jdk
            .as_ref()
            .and_then(|jdk| extra.iter().position(|e| e.home == jdk.home))
            .map_or(0, |idx| idx + 1);
        module_platforms[import.modules.clone()].fill(platform as u32);
        releases[platform].extend(import.api_release);
        let jars = import.libraries.iter().map(|(jar, _)| jar.clone());
        libraries.extend(jars.map(|jar| (jar, platform as u32)));
    }
    libraries.sort();
    libraries.dedup();
    // 有一个根不限制就不限制，否则取最高的
    let highest = |releases: Vec<Option<u32>>| {
        let releases: Option<Vec<u32>> = releases.into_iter().collect();
        releases?.into_iter().max()
    };
    PlatformPlan {
        jdks: extra,
        module_platforms,
        api_releases: releases.into_iter().map(highest).collect(),
        libraries,
    }
}

/// 规范化的路径；不存在的文件保持原样。
fn real_path(path: &Path) -> PathBuf {
    canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 把"依赖名为 `group:artifact:version` 的库"改成依赖坐标相同的工作区模块；
/// 本地仓库里没有、但坐标和另一个根里的模块相同的依赖，补上对那个模块的依赖。
/// 被链接的模块自己的依赖跟着传递过来（它的 jar 可能没装进本地仓库，传递依赖没有展开）。
/// 换掉的 jar 和是不是另一个版本（`versions`：模块目录 → 版本）记在 [`ModuleData::replaced_jars`]。
/// 只链接同一个窗口里的模块（`module_windows`：打开各个模块的窗口）。
/// 返回 `unresolved` 里链接上了的（模块，[`UnresolvedDep::name`]），和有依赖换成了模块的模块。
fn link_modules_by_coordinates(
    graph: &mut ProjectGraph,
    coordinates: &[(base_db::ModuleId, String, String)],
    unresolved: &[UnresolvedDep],
    versions: &FxHashMap<PathBuf, String>,
    module_windows: &[Vec<usize>],
) -> (FxHashSet<(base_db::ModuleId, String)>, Vec<ModuleLink>) {
    let mut resolved = FxHashSet::default();
    if coordinates.is_empty() {
        return (resolved, Vec::new());
    }
    let mut linked: Vec<base_db::ModuleId> = Vec::new();
    // 只有解析不到的：仓库里有的，导入器已经按它的 POM 展开过
    let mut links: Vec<ModuleLink> = Vec::new();
    // 不同窗口可以各打开一个坐标相同的模块，所以每个库对应的可能不止一个
    let library_modules: Vec<Vec<base_db::ModuleId>> = graph
        .libraries
        .iter()
        .map(|lib| {
            let mut parts = lib.name.split(':');
            let Some((group, artifact)) = parts.next().zip(parts.next()) else {
                return Vec::new();
            };
            coordinates
                .iter()
                .filter(|(_, g, a)| g == group && a == artifact)
                .map(|(id, _, _)| *id)
                .collect()
        })
        .collect();
    let in_same_window = |a: base_db::ModuleId, b: base_db::ModuleId| {
        share_window(&module_windows[a.0 as usize], &module_windows[b.0 as usize])
    };
    let base =
        |version: &str| maven::snapshot_base_version(version).unwrap_or_else(|| version.to_owned());
    let library_versions: Vec<Option<String>> = graph
        .libraries
        .iter()
        .map(|lib| lib.name.split(':').nth(2).map(base))
        .collect();
    let module_versions: Vec<Option<String>> = graph
        .modules
        .iter()
        .map(|module| {
            versions
                .get(&module.root)
                .filter(|version| !version.is_empty() && !version.contains("${"))
                .map(|version| base(version))
        })
        .collect();
    // `xxx-tests.jar`：依赖的是那个模块的测试代码
    let library_is_tests: Vec<bool> = graph
        .libraries
        .iter()
        .map(|lib| lib.jar.to_string_lossy().ends_with("-tests.jar"))
        .collect();
    let several_windows = module_windows.iter().flatten().any(|window| *window != 0);
    // 窗口相同的模块共用一份
    let mut windows: FxHashMap<&[usize], Arc<[base_db::ModuleId]>> = FxHashMap::default();
    let mut window_of = |own: base_db::ModuleId| {
        several_windows.then(|| {
            let shared = windows
                .entry(&module_windows[own.0 as usize])
                .or_insert_with(|| {
                    let ids = (0..module_windows.len() as u32).map(base_db::ModuleId);
                    let own = &module_windows[own.0 as usize];
                    ids.filter(|id| {
                        own.iter()
                            .all(|w| module_windows[id.0 as usize].contains(w))
                    })
                    .collect()
                });
            Arc::clone(shared)
        })
    };
    for (i, module) in graph.modules.iter_mut().enumerate() {
        for dependency in &mut module.dependencies {
            if let DependencyTarget::Library(lib) = dependency.target {
                let module_id = base_db::ModuleId(i as u32);
                let target = library_modules.get(lib.0 as usize).and_then(|targets| {
                    let candidates = || targets.iter().filter(|t| in_same_window(module_id, **t));
                    let wanted = &library_versions[lib.0 as usize];
                    // A known exact (including normalized SNAPSHOT) version wins before
                    // the existing coordinate-only source overlay. Keep its fallback
                    // and tie-breaking unchanged when no exact version is available.
                    wanted
                        .as_ref()
                        .and_then(|wanted| {
                            candidates()
                                .find(|t| module_versions[t.0 as usize].as_ref() == Some(wanted))
                        })
                        .or_else(|| candidates().next())
                });
                if let Some(target) = target {
                    if *target != module_id {
                        let own = &module_versions[target.0 as usize];
                        let wanted = &library_versions[lib.0 as usize];
                        let versions = own.as_ref().zip(wanted.as_ref());
                        module.replaced_jars.push(base_db::ReplacedJar {
                            jar: *dependency,
                            module: *target,
                            other_version: versions.map(|(own, wanted)| own != wanted),
                            window: window_of(module_id),
                        });
                        dependency.target = if library_is_tests[lib.0 as usize] {
                            DependencyTarget::ModuleTests(*target)
                        } else {
                            DependencyTarget::Module(*target)
                        };
                        linked.push(module_id);
                    }
                }
            }
        }
    }
    for dep in unresolved {
        let Some((target, _, _)) = coordinates.iter().find(|(id, g, a)| {
            *g == dep.group && *a == dep.artifact && in_same_window(dep.module, *id)
        }) else {
            continue;
        };
        if *target == dep.module {
            continue;
        }
        let Some(module) = graph.modules.get_mut(dep.module.0 as usize) else {
            continue;
        };
        links.push(ModuleLink {
            user: dep.module,
            target: *target,
            scope: dep.scope,
            exclusions: dep.exclusions.clone(),
            transitive: dep.transitive,
            sees_all: false,
        });
        let target = DependencyTarget::Module(*target);
        if !module.dependencies.iter().any(|d| d.target == target) {
            module.dependencies.push(Dependency {
                target,
                scope: dep.scope,
            });
        }
        linked.push(dep.module);
        resolved.insert((dep.module, dep.name()));
    }
    linked.sort();
    linked.dedup();
    inherit_module_dependencies(&mut graph.modules, &linked);
    (resolved, links)
}

fn load_and_merge(
    roots: &[PathBuf],
    options: &LoadOptions,
    windows: &WindowRoots,
) -> (LoadedProject, Vec<RootImport>) {
    let mut modules = FxHashSet::default();
    let mut maven_roots = Vec::new();
    let mut setups = Vec::new();
    let mut rules = Vec::new();
    for root in roots {
        let setup = RootSetup::read(root, options);
        rules.push(Arc::new(setup.config.rules(root)));
        let mut maven_root = setup.maven_root(root, options, windows);
        if let Some(maven_root) = maven_root.as_mut().filter(|_| roots.len() > 1) {
            maven_root.use_cli &= !is_imported(root, maven_root, &mut modules);
        }
        setups.push((root, setup, maven_root.is_some()));
        maven_roots.extend(maven_root);
    }
    let (imports, deferred_maven) = if options.maven_in_background {
        maven::import_deferring(maven_roots)
    } else {
        (maven::import(&maven_roots), None)
    };
    let mut imports = imports.into_iter();
    let mut loaded = setups.into_iter().map(|(root, setup, is_maven)| {
        let maven = is_maven.then(|| imports.next().flatten()).flatten();
        load_root(root, options, setup, maven)
    });
    let Some(mut merged) = loaded.next() else {
        let empty = LoadedProject {
            kind: ProjectKind::Plain,
            graph: ProjectGraph::default(),
            messages: Vec::new(),
            problems: Vec::new(),
            maven_notes: maven::MavenNotes::default(),
            deferred_maven: None,
            build_files: Vec::new(),
            unresolved: Vec::new(),
            missing: Vec::new(),
            coordinates: Vec::new(),
            task_roots: Vec::new(),
            versions: FxHashMap::default(),
            requested_jdk: None,
            platforms: PlatformPlan::default(),
            root_modules: RootModules::default(),
        };
        return (empty, Vec::new());
    };
    merged.deferred_maven = deferred_maven;
    let mut imports = vec![RootImport::new(&roots[0], &merged)];
    // 只有一个根时不用建
    let mut paths = None;
    for (root, project) in roots[1..].iter().zip(loaded) {
        let mut import = RootImport::new(root, &project);
        let module_offset = merged.graph.modules.len();
        let module_roots: Vec<PathBuf> = project
            .graph
            .modules
            .iter()
            .map(|m| m.root.clone())
            .collect();
        let paths = paths.get_or_insert_with(|| MergedPaths::new(&merged.graph));
        let merged_ids = merge_graph(&mut merged.graph, paths, project.graph);
        (import.project.modules, import.project.libraries) = merged_ids;
        import.modules = module_offset..merged.graph.modules.len();
        imports.push(import);
        // 模块编号顺延；嵌套的根里被跳过的重复模块不再记
        let renumber = |module: base_db::ModuleId, graph: &ProjectGraph| {
            let root = module_roots.get(module.0 as usize)?;
            let idx = graph.modules[module_offset..]
                .iter()
                .position(|m| &m.root == root)?;
            Some(base_db::ModuleId((module_offset + idx) as u32))
        };
        for mut dep in project.unresolved {
            if let Some(module) = renumber(dep.module, &merged.graph) {
                dep.module = module;
                merged.unresolved.push(dep);
            }
        }
        for (module, group, artifact) in project.coordinates {
            if let Some(module) = renumber(module, &merged.graph) {
                merged.coordinates.push((module, group, artifact));
            }
        }
        for (module, root) in project.task_roots {
            if let Some(module) = renumber(module, &merged.graph) {
                merged.task_roots.push((module, root));
            }
        }
        merged.messages.extend(project.messages);
        let modules = &imports[imports.len() - 1].project.modules;
        for mut item in project.missing {
            item.module = modules[item.module.0 as usize];
            if item.module.0 as usize >= module_offset {
                merged.missing.push(item);
            }
        }
        for mut problem in project.problems {
            // 重复的模块留下的是先导入的那份
            let is_own = |module: &base_db::ModuleId| module.0 as usize >= module_offset;
            match &mut problem {
                ImportProblem::Unresolved { module, .. } => {
                    *module = modules[module.0 as usize];
                    if !is_own(module) {
                        continue;
                    }
                }
                ImportProblem::NotImported { modules: own, .. } => {
                    for module in own.iter_mut() {
                        *module = modules[module.0 as usize];
                    }
                    own.retain(is_own);
                }
            }
            merged.problems.push(problem);
        }
        merged.maven_notes.merge(project.maven_notes);
        merged.versions.extend(project.versions);
        merged.build_files.extend(project.build_files);
        merged.requested_jdk = merged.requested_jdk.max(project.requested_jdk);
    }
    let task_roots = std::mem::take(&mut merged.task_roots);
    if !task_roots.is_empty() {
        // 已有的源码根加载的目录不换模块，经链接到达的也一样
        let loaded = vfs::source_dirs(&merged.graph.all_source_roots());
        for (module, root) in task_roots {
            if vfs::source_dirs(std::slice::from_ref(&root.path)).is_disjoint(&loaded) {
                merged.graph.modules[module.0 as usize]
                    .source_roots
                    .push(root);
            }
        }
    }
    merged.graph.rules = rule_dirs(&imports, &rules);
    merged.build_files.sort();
    merged.build_files.dedup();
    (merged, imports)
}

/// The `[rules]` that the files in each directory follow: those of all projects that import the directory,
/// without the projects that are only a part of another one.
fn rule_dirs(imports: &[RootImport], rules: &[Arc<Rules>]) -> BTreeMap<PathBuf, Vec<Arc<Rules>>> {
    let is_empty = |rules: &Arc<Rules>| rules.levels.is_empty() && !rules.malformed;
    if rules.iter().all(is_empty) {
        return BTreeMap::new();
    }
    let real = |import: &RootImport| import.dirs.iter().map(|dir| real_path(dir)).collect();
    let dirs: Vec<FxHashSet<PathBuf>> = imports.iter().map(real).collect();
    let mut importers: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    for (import, dirs) in dirs.iter().enumerate() {
        for dir in dirs {
            importers.entry(dir).or_default().push(import);
        }
    }
    // A module of another project that was also found by itself. With the other one alone its file is not read
    let is_part = |inner: usize| {
        let outer = importers.get(real_path(&imports[inner].project.root).as_path());
        outer.into_iter().flatten().any(|outer| {
            dirs[inner].len() < dirs[*outer].len() && dirs[inner].is_subset(&dirs[*outer])
        })
    };
    let parts: Vec<bool> = (0..imports.len()).map(is_part).collect();
    let mut found = BTreeMap::new();
    for (dir, importers) in &importers {
        let own = importers.iter().filter(|import| !parts[**import]);
        let own: Vec<Arc<Rules>> = own.map(|import| rules[*import].clone()).collect();
        found.insert(dir.to_path_buf(), own);
    }
    for dir in imports.iter().flat_map(|import| &import.dirs) {
        if !found.contains_key(dir) {
            // Gone when the directory changes during the import
            let own = found.get(&real_path(dir)).cloned();
            found.insert(dir.clone(), own.unwrap_or_default());
        }
    }
    found
}

/// 前面的根已经导入了 `root` 这个 Maven 工程的所有模块，不用再为它运行 Maven：合并时重复的模块只留
/// 先导入的。找工程根时不激活 `<jdk>` profile（见 [`discover_build_roots`]），这种 profile 里的模块会
/// 再当成一个根。
///
/// `modules` 是前面的根的模块，把 `root` 的加进去。
fn is_imported(
    root: &Path,
    maven_root: &maven::MavenRoot,
    modules: &mut FxHashSet<PathBuf>,
) -> bool {
    maven::set_activation_jdk(maven_root.jdk_version.as_deref());
    let own = maven::reactor_modules(root);
    let imported = !own.is_empty() && own.iter().all(|dir| modules.contains(dir));
    modules.extend(own);
    imported
}

/// 合并后的图里每个库、每个模块的编号，按路径查。逐个比较路径的话，次数是库数的平方
struct MergedPaths {
    libraries: FxHashMap<PathBuf, u32>,
    /// 手动配置的几个模块可以共用一个根目录
    modules: FxHashMap<PathBuf, Vec<u32>>,
}

impl MergedPaths {
    fn new(graph: &ProjectGraph) -> Self {
        let mut paths = Self {
            libraries: FxHashMap::default(),
            modules: FxHashMap::default(),
        };
        // 路径重复时取第一个
        for (idx, lib) in graph.libraries.iter().enumerate() {
            paths.libraries.entry(lib.jar.clone()).or_insert(idx as u32);
        }
        for (idx, module) in graph.modules.iter().enumerate() {
            let same_root = paths.modules.entry(module.root.clone()).or_default();
            same_root.push(idx as u32);
        }
        paths
    }
}

/// `paths` 是 `into` 的编号，合并时一起更新。返回 `other` 的各个模块、各个库合并后的编号。
fn merge_graph(
    into: &mut ProjectGraph,
    paths: &mut MergedPaths,
    other: ProjectGraph,
) -> (Vec<base_db::ModuleId>, Vec<LibraryId>) {
    let module_offset = into.modules.len();
    // 另一张图里的库编号 → 合并后的编号
    let library_map: Vec<LibraryId> = other
        .libraries
        .into_iter()
        .map(|lib| {
            if let Some(&idx) = paths.libraries.get(&lib.jar) {
                return LibraryId(idx);
            }
            let idx = into.libraries.len() as u32;
            paths.libraries.insert(lib.jar.clone(), idx);
            into.libraries.push(lib);
            LibraryId(idx)
        })
        .collect();
    // 另一张图里的模块编号 → 合并后的编号。嵌套的工作区根（一个根在另一个根里面）会把同一个模块
    // 导入两次，只留先导入的
    let module_map: Vec<base_db::ModuleId> = other
        .modules
        .into_iter()
        .map(|module| {
            // 这张图自己的几个模块可以共用一个根目录，不算重复；有几个可选时取同名的
            let same_root = paths.modules.entry(module.root.clone()).or_default();
            let earlier = || same_root.iter().filter(|idx| **idx < module_offset as u32);
            let same_name = earlier().find(|idx| into.modules[**idx as usize].name == module.name);
            if let Some(&idx) = same_name.or_else(|| earlier().next()) {
                let existing = &mut into.modules[idx as usize];
                if existing.spring_active_profiles != module.spring_active_profiles {
                    existing.spring_active_profiles = None;
                }
                return base_db::ModuleId(idx);
            }
            let idx = into.modules.len() as u32;
            same_root.push(idx);
            into.modules.push(module);
            base_db::ModuleId(idx)
        })
        .collect();
    for module in &mut into.modules[module_offset..] {
        for dependency in &mut module.dependencies {
            dependency.target = match dependency.target {
                DependencyTarget::Module(id) => DependencyTarget::Module(module_map[id.0 as usize]),
                DependencyTarget::ModuleTests(id) => {
                    DependencyTarget::ModuleTests(module_map[id.0 as usize])
                }
                DependencyTarget::Library(id) => {
                    DependencyTarget::Library(library_map[id.0 as usize])
                }
            };
        }
    }
    if into.jdk.is_none() {
        into.jdk = other.jdk;
    }
    (module_map, library_map)
}

/// 各平台的类路径。只有一个平台时就是 [`build_class_path`]。
///
/// 有多个平台时每个平台都按 `graph.libraries` 的顺序放库槽：这个平台的根导入的、模块用到的库是
/// 真的容器（几个平台共用一个容器对象），其余的是空的占位；哪里都用不到的库放在平台 0。
pub fn build_class_paths(graph: &ProjectGraph, plan: &PlatformPlan) -> ClassPaths {
    rebuild_class_paths(None, graph, plan)
}

/// [`build_class_paths`], or `previous` when it has the same containers and none of their files changed.
pub fn rebuild_class_paths(
    previous: Option<&ClassPaths>,
    graph: &ProjectGraph,
    plan: &PlatformPlan,
) -> ClassPaths {
    let (containers, same_file) = platform_containers(graph, plan);
    let jdk = graph.jdk.as_ref();
    if let Some(previous) = previous {
        if previous.is_built_from(&containers, jdk, plan, &same_file) {
            return previous.clone();
        }
    }
    let class_paths = containers.into_iter().map(ClassPath::build).collect();
    ClassPaths::new(class_paths, jdk, plan.clone(), same_file)
}

type Containers = Vec<Arc<dyn ClassContainer>>;

/// The containers of each platform, and the `same_file` of [`ClassPaths::new`].
fn platform_containers(graph: &ProjectGraph, plan: &PlatformPlan) -> (Vec<Containers>, Vec<u32>) {
    if plan.jdks.is_empty() {
        return (vec![class_path_containers(graph)], Vec::new());
    }
    let platforms = plan.jdks.len() + 1;
    let mut used = vec![vec![false; platforms]; graph.libraries.len()];
    for (idx, module) in graph.modules.iter().enumerate() {
        let platform = plan.module_platform(base_db::ModuleId(idx as u32));
        for dependency in &module.dependencies {
            if let DependencyTarget::Library(lib) = dependency.target {
                used[lib.0 as usize][platform as usize] = true;
            }
        }
    }
    let slots: FxHashMap<&Path, usize> = graph
        .libraries
        .iter()
        .enumerate()
        .map(|(slot, lib)| (lib.jar.as_path(), slot))
        .collect();
    for (jar, platform) in &plan.libraries {
        if let Some(&slot) = slots.get(jar.as_path()) {
            used[slot][*platform as usize] = true;
        }
    }
    for on in &mut used {
        on[0] |= !on.contains(&true);
    }
    let mut repackaged: FxHashMap<&Path, _> = repackaged_jars(graph).into_iter().collect();
    repackaged.extend(artifacts(graph));
    repackaged.extend(other_languages(graph));
    // The slots after the libraries: jars that are no library anywhere
    let mut jars: Vec<&Path> = graph
        .libraries
        .iter()
        .map(|lib| lib.jar.as_path())
        .collect();
    jars.extend(repackaged.keys().filter(|jar| !slots.contains_key(*jar)));
    jars[graph.libraries.len()..].sort();
    let mut first_slots: FxHashMap<PathBuf, u32> = FxHashMap::default();
    let same_file = jars
        .iter()
        .enumerate()
        .map(|(slot, jar)| *first_slots.entry(real_path(jar)).or_insert(slot as u32))
        .collect();
    let libraries: Vec<Arc<dyn ClassContainer>> =
        graph.libraries.iter().map(library_container).collect();
    let unused: Arc<dyn ClassContainer> = Arc::new(UnusedLibrary);
    let platforms = std::iter::once(graph.jdk.as_ref())
        .chain(plan.jdks.iter().map(Some))
        .enumerate()
        .map(|(platform, jdk)| {
            let modules = graph.modules.iter().enumerate();
            let listed: FxHashSet<&Path> = modules
                .filter(|(idx, _)| {
                    plan.module_platform(base_db::ModuleId(*idx as u32)) == platform as u32
                })
                .flat_map(|(idx, module)| {
                    let jars = module.repackaged_jars.iter().map(|(jar, _)| jar.as_path());
                    jars.chain(graph.artifacts_used_by(module))
                        .chain(graph.outputs_seen_by(base_db::ModuleId(idx as u32), true))
                })
                .collect();
            let container = |(slot, jar): (usize, &&Path)| {
                let library = libraries.get(slot).filter(|_| used[slot][platform]);
                let repackaged = || repackaged.get(jar).filter(|_| listed.contains(jar));
                library.or_else(repackaged).unwrap_or(&unused).clone()
            };
            let mut containers: Vec<_> = jars.iter().enumerate().map(container).collect();
            if let Some(jdk) = jdk {
                containers.extend(jdk_containers(jdk, plan.api_releases[platform]));
            }
            containers
        })
        .collect();
    (platforms, same_file)
}

/// 一个平台用不到的库占的槽：没有类，也没有路径。
struct UnusedLibrary;

impl ClassContainer for UnusedLibrary {
    fn display_name(&self) -> String {
        String::new()
    }
    fn path(&self) -> &Path {
        Path::new("")
    }
    fn class_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn read_class(&self, _binary_name: &str) -> Option<Vec<u8>> {
        None
    }
}

fn library_container(lib: &LibraryData) -> Arc<dyn ClassContainer> {
    // 依赖也可以是 class 文件目录（编译好的 Kotlin、注解处理器输出等）
    if lib.jar.is_dir() {
        Arc::new(DirContainer::new(lib.jar.clone()))
    } else {
        Arc::new(JarContainer::new(lib.jar.clone()))
    }
}

/// 为工程图建立二进制类路径索引：依赖库在前，JDK 在后。
pub fn build_class_path(graph: &ProjectGraph) -> ClassPath {
    ClassPath::build(class_path_containers(graph))
}

fn class_path_containers(graph: &ProjectGraph) -> Containers {
    let mut containers: Vec<Arc<dyn ClassContainer>> =
        graph.libraries.iter().map(library_container).collect();
    let libraries: FxHashSet<&Path> = graph
        .libraries
        .iter()
        .map(|lib| lib.jar.as_path())
        .collect();
    let mut repackaged = repackaged_jars(graph);
    repackaged.extend(artifacts(graph));
    repackaged.extend(other_languages(graph));
    repackaged.retain(|(jar, _)| !libraries.contains(jar));
    containers.extend(repackaged.into_iter().map(|(_, container)| container));
    if let Some(jdk) = &graph.jdk {
        containers.extend(jdk_containers(jdk, graph.api_release()));
    }
    containers
}

/// The [`ModuleData::repackaged_jars`] that hold a class no module compiles, with only those classes.
/// They follow the libraries: the index of a library is its [`LibraryId`], and other copies of a class win
fn repackaged_jars(graph: &ProjectGraph) -> Vec<(&Path, Arc<dyn ClassContainer>)> {
    let mut seen = FxHashSet::default();
    let listed = graph.modules.iter().flat_map(|m| &m.repackaged_jars);
    let jars: Vec<&Path> = listed
        .map(|(jar, _)| jar.as_path())
        .filter(|jar| seen.insert(*jar))
        .collect();
    if jars.is_empty() {
        return Vec::new();
    }
    let roots: FxHashSet<&PathBuf> = graph
        .modules
        .iter()
        .flat_map(|m| m.output_dirs.iter().chain(&m.source_roots))
        .map(|root| &root.path)
        .filter(|dir| dir.is_dir())
        .collect();
    let roots = roots.into_iter().cloned().collect();
    let mut compiled = PackageClasses::new(roots);
    jars.into_iter()
        .filter_map(|jar| {
            let mut classes = JarContainer::new(jar.to_owned()).class_names();
            classes.retain(|name| !compiled.has(name));
            if classes.is_empty() {
                return None;
            }
            let container = JarContainer::repackaged(jar.to_owned(), classes.into_iter().collect());
            Some((jar, Arc::new(container) as Arc<dyn ClassContainer>))
        })
        .collect()
}

/// The [`ModuleData::artifact`] jars that give the modules using them more than the sources and
/// libraries they already see, with only those classes.
fn artifacts(graph: &ProjectGraph) -> Vec<(&Path, Arc<dyn ClassContainer>)> {
    let library_set = |module: &ModuleData, without: &[Scope]| {
        let mut set = vec![0u64; graph.libraries.len() / 64 + 1];
        for dependency in &module.dependencies {
            if let (DependencyTarget::Library(id), false) =
                (dependency.target, without.contains(&dependency.scope))
            {
                set[id.0 as usize / 64] |= 1 << (id.0 % 64);
            }
        }
        set
    };
    // Module -> the libraries that some user of it lacks
    let mut lacking: std::collections::BTreeMap<usize, Vec<u64>> =
        std::collections::BTreeMap::new();
    for module in &graph.modules {
        let seen = library_set(module, &[Scope::Test, Scope::Runtime]);
        for dependency in &module.dependencies {
            let DependencyTarget::Module(id) = dependency.target else {
                continue;
            };
            if graph.artifact_for(module, id).is_some() {
                let set = lacking.entry(id.0 as usize);
                let set = set.or_insert_with(|| vec![0; seen.len()]);
                for (word, seen) in set.iter_mut().zip(&seen) {
                    *word |= !seen;
                }
            }
        }
    }
    let modules: Vec<&ModuleData> = lacking.keys().map(|id| &graph.modules[*id]).collect();
    let jars: Vec<(&ModuleData, classfile::PackagedJar)> = modules
        .into_iter()
        .zip(lacking.values())
        .filter_map(|(module, lacking)| {
            let path = module.artifact.as_deref().filter(|jar| jar.is_file())?;
            let libraries = module.dependencies.iter().filter_map(|d| match d.target {
                DependencyTarget::Library(id) if d.scope != Scope::Test => {
                    let lacking = lacking[id.0 as usize / 64] & (1 << (id.0 % 64)) != 0;
                    Some((graph.library(id).jar.as_path(), lacking))
                }
                _ => None,
            });
            let libraries = libraries.collect();
            Some((module, classfile::PackagedJar { path, libraries }))
        })
        .collect();
    if jars.is_empty() {
        return Vec::new();
    }
    let (modules, jars): (Vec<_>, Vec<_>) = jars.into_iter().unzip();

    // What can be in the jar and has a source: the module and the ones that it depends on
    let sources = |module: &&ModuleData| {
        let packaged = module.dependencies.iter().filter_map(|d| match d.target {
            DependencyTarget::Module(id) if d.scope != Scope::Test => Some(graph.module(id)),
            _ => None,
        });
        let roots = packaged.chain([*module]).flat_map(|m| &m.source_roots);
        let roots = roots.filter(|root| root.kind != SourceRootKind::Test && root.path.is_dir());
        PackageClasses::new(roots.map(|root| root.path.clone()).collect())
    };
    let mut sources: Vec<PackageClasses> = modules.iter().map(sources).collect();
    let bundled = classfile::bundled(&jars, |jar, name| sources[jar].has(name));
    let mut containers: Vec<(&Path, Arc<dyn ClassContainer>)> = Vec::new();
    let jars = modules.into_iter().zip(jars).zip(&mut sources);
    for (((module, jar), sources), bundled) in jars.zip(bundled) {
        // A package that the module compiles itself: the class was deleted since, or its source has
        // another name
        let mut own: FxHashMap<String, bool> = FxHashMap::default();
        let mut is_own = |name: &str| {
            let package = name.rsplit_once('/').map_or("", |(package, _)| package);
            if let Some(own) = own.get(package) {
                return *own;
            }
            let mut dirs = module.output_dirs.iter().chain(&module.source_roots);
            let is_own = dirs
                .any(|dir| !file_classes(&dir.path.join(package), &CLASS_EXTENSIONS).is_empty());
            own.insert(package.to_owned(), is_own);
            is_own
        };
        let mut classes: FxHashSet<String> = FxHashSet::default();
        for name in bundled.added {
            if !is_own(&name) && !sources.has(&name) {
                classes.insert(name);
            }
        }
        classes.extend(bundled.copied);
        let libraries = bundled.libraries.iter();
        let libraries: Vec<PathBuf> = libraries
            .filter_map(|idx| Some(jar.libraries.get(*idx as usize)?.0.to_owned()))
            .collect();
        if classes.is_empty() && libraries.is_empty() {
            continue;
        }
        let container = JarContainer::repackaged(jar.path.to_owned(), classes);
        let container = container.with_bundled(libraries, bundled.contents);
        containers.push((jar.path, Arc::new(container)));
    }
    containers
}

/// The [`ModuleData::output_dirs`] with classes compiled from other languages than Java, with only the
/// ones that no module has in Java source.
fn other_languages(graph: &ProjectGraph) -> Vec<(&Path, Arc<dyn ClassContainer>)> {
    let sources = |modules: &[ModuleData]| {
        let roots = modules.iter().flat_map(|m| &m.source_roots);
        let roots = roots.map(|root| root.path.clone()).collect();
        PackageClasses::with_extensions(roots, &["java"])
    };
    let mut seen = FxHashSet::default();
    let outputs = graph.modules.iter().map(|module| {
        let dirs = module.output_dirs.iter().map(|dir| dir.path.as_path());
        let dirs: Vec<&Path> = dirs.filter(|dir| seen.insert(*dir)).collect();
        (module, dirs)
    });
    let outputs: Vec<_> = outputs.collect();
    let all_sources = Mutex::new(None);
    let containers = outputs.par_iter().flat_map_iter(|(module, dirs)| {
        // Nearly every class has its source here, which saves looking in all the other modules
        let mut own = sources(std::slice::from_ref(*module));
        let all_sources = &all_sources;
        dirs.iter().filter_map(move |dir| {
            let is_source = |name: &str| {
                let mut all_sources = all_sources.lock().unwrap();
                all_sources
                    .get_or_insert_with(|| sources(&graph.modules))
                    .has(name)
            };
            let container = DirContainer::other_languages(dir, |name| own.has(name), is_source)?;
            Some((*dir, Arc::new(container) as Arc<dyn ClassContainer>))
        })
    });
    containers.collect()
}

/// The classes that files below some directories declare, read a package at a time.
struct PackageClasses {
    /// Of the files that count
    extensions: &'static [&'static str],
    dirs: FxHashMap<String, Vec<PathBuf>>,
    classes: FxHashMap<String, FxHashSet<String>>,
}

impl PackageClasses {
    fn new(roots: Vec<PathBuf>) -> PackageClasses {
        PackageClasses::with_extensions(roots, &CLASS_EXTENSIONS)
    }

    fn with_extensions(roots: Vec<PathBuf>, extensions: &'static [&'static str]) -> PackageClasses {
        PackageClasses {
            extensions,
            dirs: FxHashMap::from_iter([(String::new(), roots)]),
            classes: FxHashMap::default(),
        }
    }

    /// A nested class goes with its top level class. That may have a `$` in its own name
    fn has(&mut self, name: &str) -> bool {
        let (package, class) = name.rsplit_once('/').unwrap_or(("", name));
        if !self.classes.contains_key(package) {
            find_package(&mut self.dirs, package);
            let dirs = self.dirs[package].iter();
            let names = dirs.flat_map(|dir| file_classes(dir, self.extensions));
            self.classes.insert(package.to_owned(), names.collect());
        }
        let classes = &self.classes[package];
        let mut ends = class.match_indices('$').map(|(end, _)| end);
        classes.contains(class) || ends.any(|end| classes.contains(&class[..end]))
    }
}

/// Fills `dirs[package]` with the directories of `package` below the roots, `dirs[""]`. Goes down from
/// the parent package, so a package that is in few roots does not stat all of them
fn find_package(dirs: &mut FxHashMap<String, Vec<PathBuf>>, package: &str) {
    if dirs.contains_key(package) {
        return;
    }
    let (parent, name) = package.rsplit_once('/').unwrap_or(("", package));
    find_package(dirs, parent);
    let found = dirs[parent].iter().map(|dir| dir.join(name));
    let found = found.filter(|dir| dir.is_dir()).collect();
    dirs.insert(package.to_owned(), found);
}

/// Class and source files
const CLASS_EXTENSIONS: [&str; 4] = ["class", "java", "kt", "groovy"];

/// Names of the files in `dir` with one of the `extensions`, without the extension
fn file_classes(dir: &Path, extensions: &[&str]) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (class, extension) = name.rsplit_once('.')?;
            extensions.contains(&extension).then(|| class.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A class file without members.
    fn class_bytes(name: &str) -> Vec<u8> {
        let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52, 0, 5];
        for (index, name) in [(1, name), (3, "java/lang/Object")] {
            bytes.push(1);
            bytes.extend((name.len() as u16).to_be_bytes());
            bytes.extend(name.as_bytes());
            bytes.extend([7, 0, index]);
        }
        // public, this_class, super_class, and no members
        bytes.extend([0, 1, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn write_jar(path: PathBuf, classes: &[&str]) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut jar = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for class in classes {
            let options = zip::write::SimpleFileOptions::default();
            jar.start_file(format!("{class}.class"), options).unwrap();
            std::io::Write::write_all(&mut jar, &class_bytes(class)).unwrap();
        }
        jar.finish().unwrap();
        path
    }

    /// Repackaged jars follow the libraries with only the classes that no module compiles, on the platforms
    /// of the modules that list them, and never twice when a library is the same jar.
    #[test]
    fn repackaged_jars_follow_the_libraries_with_the_classes_no_module_compiles() {
        let dir = std::env::temp_dir().join(format!("ja-repackaged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let jar = |name: &str, classes: &[&str]| write_jar(dir.join(name), classes);
        let compiled = class_bytes("own/Compiled");
        for (file, bytes) in [
            ("src/own/Source.java", &[][..]),
            ("out/own/Compiled.class", &compiled),
        ] {
            std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
            std::fs::write(dir.join(file), bytes).unwrap();
        }
        let own = ["own/Source", "own/Source$In", "own/Compiled"];
        let mixed = [&own[..], &["own/Other", "shaded/Dep", "shaded/Dep$In"]].concat();
        let mixed = jar("mixed.jar", &mixed);
        let own = jar("own.jar", &own);
        let library = jar("library.jar", &["shaded/Dep", "own/Source"]);
        let root = |name: &str| SourceRoot {
            path: dir.join(name),
            kind: SourceRootKind::Main,
        };
        let module = |jars: &[&PathBuf]| ModuleData {
            name: String::new(),
            root: PathBuf::new(),
            source_roots: vec![root("src")],
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies: vec![Dependency {
                target: DependencyTarget::Library(LibraryId(0)),
                scope: Scope::Compile,
            }],
            artifact: None,
            output_dirs: vec![root("out")],
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: jars
                .iter()
                .map(|jar| ((*jar).clone(), Scope::Compile))
                .collect(),
            spring_active_profiles: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let missing = dir.join("missing.jar");
        let graph = ProjectGraph {
            modules: vec![
                module(&[]),
                module(&[&own, &library, &missing, &mixed, &mixed]),
            ],
            libraries: vec![LibraryData {
                name: String::new(),
                jar: library.clone(),
                sources: None,
            }],
            ..ProjectGraph::default()
        };
        let class_path = build_class_path(&graph);
        assert_eq!(class_path.container_count(), 2);
        assert_eq!(class_path.container_path_at(0), Some(library.as_path()));
        assert_eq!(class_path.container_path_at(1), Some(mixed.as_path()));
        let containers = |class: &str| class_path.containers_of(class).collect::<Vec<_>>();
        assert_eq!(containers("shaded/Dep"), [0, 1]);
        assert_eq!(containers("shaded/Dep$In"), [1]);
        assert_eq!(containers("own/Other"), [1]);
        assert_eq!(containers("own/Source"), [0]);
        assert_eq!(containers("own/Source$In"), [0; 0]);
        assert_eq!(containers("own/Compiled"), [0; 0]);

        // The second module has another JDK
        let plan = PlatformPlan {
            jdks: vec![JdkInfo {
                home: PathBuf::from("/nonexistent/jdk"),
                version: 17,
                java_version: "17".to_owned(),
                src_zip: None,
            }],
            module_platforms: vec![0, 1],
            api_releases: vec![None, None],
            libraries: Vec::new(),
        };
        build_class_paths(&graph, &plan);
        let class_paths = build_class_paths(&graph, &plan);
        // The same archives, but the module now compiles one more of the classes itself
        let kept = |rebuilt: ClassPaths| Arc::ptr_eq(class_paths.view(1), rebuilt.view(1));
        assert!(kept(rebuild_class_paths(Some(&class_paths), &graph, &plan)));
        std::fs::write(dir.join("src/own/Other.java"), "").unwrap();
        let rebuilt = rebuild_class_paths(Some(&class_paths), &graph, &plan);
        assert_eq!(rebuilt.view(1).containers_of("own/Other").count(), 0);
        assert!(!kept(rebuilt));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(class_paths.view(0).container_index(&mixed), None);
        assert!(class_paths.view(1).container_index(&mixed).is_some());
        // The library of the first module is a repackaged jar for the second: the same slot. The other
        // slots are the same on both platforms, behind the libraries
        let slot = |platform: u32, jar: &PathBuf| {
            let container = class_paths.container_index_on(platform, jar)?;
            class_paths.library_of(container)
        };
        assert_eq!(slot(0, &library), Some(0));
        assert_eq!(slot(1, &mixed), Some(1));

        let mut outputs = graph.clone();
        let of_first = |name: &str, kind| SourceRoot {
            path: dir.join(name),
            kind,
        };
        outputs.modules[0].output_dirs = vec![
            of_first("main", SourceRootKind::Main),
            of_first("tests", SourceRootKind::Test),
        ];
        let first = base_db::ModuleId(0);
        let targets = [
            DependencyTarget::Module(first),
            DependencyTarget::ModuleTests(first),
        ];
        let dependency = |target| Dependency {
            target,
            scope: Scope::Compile,
        };
        outputs.modules[1].dependencies = targets.map(dependency).to_vec();
        let seen = |graph: &ProjectGraph, module: u32, test: bool| -> Vec<PathBuf> {
            let seen = graph.outputs_seen_by(base_db::ModuleId(module), test);
            seen.map(Path::to_owned).collect()
        };
        let [main, tests, out] = ["main", "tests", "out"].map(|name| dir.join(name));
        assert_eq!(seen(&outputs, 0, true), [tests.clone(), main.clone()]);
        assert_eq!(seen(&outputs, 1, true), [out.clone(), main.clone(), tests]);
        assert_eq!(seen(&outputs, 1, false), [out.clone(), main]);
        // It is built with a jar of another version of the first module
        outputs.modules[1].replaced_jars = vec![base_db::ReplacedJar {
            jar: dependency(DependencyTarget::Library(LibraryId(0))),
            module: first,
            window: None,
            other_version: Some(true),
        }];
        for test in [false, true] {
            assert_eq!(seen(&outputs, 1, test), std::slice::from_ref(&out));
        }

        let mut without = graph.clone();
        without.modules[1].repackaged_jars.clear();
        assert_eq!(
            runtime_class_path(&graph, base_db::ModuleId(1), false).entries,
            runtime_class_path(&without, base_db::ModuleId(1), false).entries
        );
    }

    /// Class paths are kept exactly when building them again gives the same files, and what is built instead
    /// has the new classes.
    #[test]
    fn class_paths_are_rebuilt_when_a_container_changes() {
        let dir = std::env::temp_dir().join(format!("ja-rebuild-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let jar = |name: &str, classes: &[&str]| write_jar(dir.join(name), classes);
        let library = |jar: &Path| LibraryData {
            name: String::new(),
            jar: jar.to_owned(),
            sources: None,
        };
        let jdk = |name: &str| JdkInfo {
            home: dir.join(name),
            version: 17,
            java_version: "17".to_owned(),
            src_zip: None,
        };
        let a = jar("a.jar", &["p/A"]);
        let b = jar("b.jar", &["p/B"]);
        let classes = dir.join("classes");
        std::fs::create_dir_all(&classes).unwrap();
        let one = ProjectGraph {
            libraries: vec![library(&a)],
            ..ProjectGraph::default()
        };
        let two = ProjectGraph {
            libraries: vec![library(&a), library(&b)],
            ..ProjectGraph::default()
        };
        let swapped = ProjectGraph {
            libraries: vec![library(&b), library(&a)],
            ..ProjectGraph::default()
        };
        let with_dir = ProjectGraph {
            libraries: vec![library(&a), library(&classes)],
            ..ProjectGraph::default()
        };
        let with_jdk = ProjectGraph {
            jdk: Some(jdk("jdk-a")),
            ..two.clone()
        };
        let plain = PlatformPlan::default();
        let platforms = |name: &str| PlatformPlan {
            jdks: vec![jdk(name)],
            api_releases: vec![None, None],
            libraries: vec![(b.clone(), 1)],
            ..PlatformPlan::default()
        };
        let (x, y) = (platforms("jdk-x"), platforms("jdk-y"));
        let cases = [
            (&one, &plain),
            (&two, &plain),
            (&swapped, &plain),
            (&with_dir, &plain),
            (&with_jdk, &plain),
            (&two, &x),
            (&two, &y),
        ];
        // The second build reads the index cache that the first one wrote, see `ClassPath::same_files`
        let build = |(graph, plan)| {
            build_class_paths(graph, plan);
            build_class_paths(graph, plan)
        };
        let kept = |previous: &ClassPaths, rebuilt: &ClassPaths| {
            (0..previous.platform_count().min(rebuilt.platform_count()) as u32)
                .all(|p| Arc::ptr_eq(previous.view(p), rebuilt.view(p)))
        };
        let check = |previous: &ClassPaths, (graph, plan)| {
            let rebuilt = rebuild_class_paths(Some(previous), graph, plan);
            let built = build_class_paths(graph, plan);
            assert_eq!(kept(previous, &rebuilt), previous.same_files(&built));
            assert_eq!(rebuilt.platform_count(), built.platform_count());
            for platform in 0..built.platform_count() as u32 {
                let (rebuilt, built) = (rebuilt.view(platform), built.view(platform));
                assert_eq!(rebuilt.summaries(), built.summaries());
            }
            kept(previous, &rebuilt)
        };
        for (i, from) in cases.into_iter().enumerate() {
            let previous = build(from);
            for (j, to) in cases.into_iter().enumerate() {
                // A directory of classes never counts as unchanged
                assert_eq!(check(&previous, to), i == j && i != 3, "{i} -> {j}");
            }
        }

        // The build tool writes another jar to the same path, or removes it
        for (graph, plan) in [(&two, &plain), (&two, &x)] {
            jar("b.jar", &["p/B"]);
            let previous = build((graph, plan));
            jar("b.jar", &["p/C", "p/D"]);
            assert!(!check(&previous, (graph, plan)));
            std::fs::remove_file(&b).unwrap();
            assert!(!check(&previous, (graph, plan)));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The time does not grow with the square or cube of the number of projects.
    #[test]
    fn rules_of_many_projects_are_found_fast() {
        let count = 3000;
        let import = |i: usize| {
            let root = PathBuf::from(format!("/nonexistent/{i}"));
            RootImport {
                jdk: None,
                requested_jdk: None,
                api_release: None,
                modules: i..i + 1,
                project: ImportedProject {
                    root: root.clone(),
                    ..ImportedProject::default()
                },
                source_roots: Vec::new(),
                dirs: vec![root.join("src"), root],
                coordinates: Vec::new(),
                pom_modules: Vec::new(),
                unresolved: Vec::new(),
                libraries: Vec::new(),
            }
        };
        let imports: Vec<RootImport> = (0..count).map(import).collect();
        let none = Arc::new(Rules::default());
        let mut rules = vec![none; count];
        rules[0] = Arc::new(Rules {
            malformed: true,
            ..Rules::default()
        });
        let start = std::time::Instant::now();
        let found = rule_dirs(&imports, &rules);
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(found.len(), 2 * count);
        assert!(found[Path::new("/nonexistent/0/src")][0].malformed);
    }

    /// 一组里的几个根导入同一个模块时，合并只留第一份：能用的 JDK API 仍按组里最高的 `--release`，
    /// 和根的顺序无关。用不到的库在平台上只占位，按路径找不到；根导入了、没有模块用的库在它的平台上。
    #[test]
    fn platforms_follow_the_groups_of_roots() {
        let import = |module: usize, dir: &str, version: u32, release: u32| RootImport {
            jdk: Some(JdkInfo {
                home: PathBuf::from(format!("/nonexistent/jdk-{version}")),
                version,
                java_version: version.to_string(),
                src_zip: None,
            }),
            requested_jdk: Some(release),
            api_release: Some(Some(release)),
            modules: module..module + 1,
            project: ImportedProject::default(),
            source_roots: Vec::new(),
            dirs: vec![PathBuf::from(dir)],
            coordinates: Vec::new(),
            pom_modules: Vec::new(),
            unresolved: Vec::new(),
            libraries: Vec::new(),
        };
        let module = |library: u32| ModuleData {
            name: String::new(),
            root: PathBuf::new(),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies: vec![Dependency {
                target: DependencyTarget::Library(LibraryId(library)),
                scope: Scope::Compile,
            }],
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let jar = |name: &str| LibraryData {
            name: name.to_owned(),
            jar: PathBuf::from(format!("/nonexistent/{name}")),
            sources: None,
        };
        let app = import(0, "/app", 21, 21);
        let graph = ProjectGraph {
            rules: Default::default(),
            jdk: app.jdk.clone(),
            modules: vec![module(0), module(1)],
            libraries: vec![jar("new.jar"), jar("old.jar"), jar("unused.jar")],
        };
        // 重复的模块不进合并后的图，第二个导入它的根没有自己的模块
        let shared = |first: u32, second: u32| {
            let mut duplicate = import(2, "/shared", 17, second);
            duplicate.modules = 2..2;
            [import(1, "/shared", 17, first), duplicate]
        };
        for (first, second) in [(8, 17), (17, 8)] {
            let [a, mut b] = shared(first, second);
            b.libraries = vec![(PathBuf::from("/nonexistent/unused.jar"), None)];
            let plan = assign_platforms(
                &graph,
                &[import(0, "/app", 21, 21), a, b],
                &vec![vec![0]; 3],
            );
            assert_eq!(plan.jdks.len(), 1);
            assert_eq!(plan.jdks[0].version, 17);
            assert_eq!(plan.module_platforms, [0, 1]);
            assert_eq!(plan.api_releases, [Some(21), Some(17)]);

            let class_paths = build_class_paths(&graph, &plan);
            let on = |platform, name: &str| {
                class_paths
                    .container_index_on(platform, Path::new("/nonexistent").join(name).as_path())
            };
            assert_eq!([on(0, "new.jar"), on(0, "old.jar")], [Some(0), None]);
            assert_eq!(on(1, "new.jar"), None);
            assert_eq!(
                [on(0, "unused.jar").is_some(), on(1, "unused.jar").is_some()],
                [false, true]
            );
            assert_eq!(class_paths.locate(on(1, "old.jar").unwrap()), Some((1, 1)));
        }
        // 都用同一个 JDK 时只有一个平台
        let one = assign_platforms(
            &graph,
            &[app, import(1, "/other", 21, 8)],
            &vec![vec![0]; 2],
        );
        assert_eq!(one, PlatformPlan::default());
    }

    #[test]
    fn verbatim_prefix_is_stripped() {
        let strip = |s: &str| strip_verbatim_prefix(PathBuf::from(s));
        assert_eq!(strip(r"\\?\C:\work\app"), PathBuf::from(r"C:\work\app"));
        assert_eq!(
            strip(r"\\?\UNC\server\share\app"),
            PathBuf::from(r"\\server\share\app")
        );
        assert_eq!(strip("/home/me/app"), PathBuf::from("/home/me/app"));
        let volume = r"\\?\Volume{0a1b}\app";
        assert_eq!(strip(volume), PathBuf::from(volume));
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(strip(&long), PathBuf::from(&long));
        // 真实路径：Windows 上不带前缀，其他系统和 std 的一样
        let dir = std::env::temp_dir();
        let canonical = canonicalize(&dir).unwrap();
        assert!(
            !canonical.to_string_lossy().starts_with(r"\\?\"),
            "{canonical:?}"
        );
        assert_eq!(
            canonical.canonicalize().unwrap(),
            dir.canonicalize().unwrap()
        );
    }

    #[test]
    fn parses_manual_config() {
        let config: ManualConfig = toml::from_str(
            r#"
            [jdk]
            home = "/opt/jdk"

            [[module]]
            name = "app"
            sources = ["src"]
            classpath = ["lib/*.jar"]
            language_level = 17
            preview = true
            "#,
        )
        .unwrap();
        assert_eq!(config.jdk.unwrap().home, PathBuf::from("/opt/jdk"));
        assert_eq!(config.modules.len(), 1);
        assert_eq!(config.modules[0].language_level, Some(17));
        assert!(config.modules[0].preview);
        assert!(config.modules[0].test_sources.is_empty());
    }

    /// `java-analyzer.toml` 手动配置的工程：显式的输出目录、classpath 里的 jar、模块之间的依赖。
    #[test]
    fn spring_profile_assumptions_are_opt_in_and_invalid_values_do_not_break_import() {
        let dir = std::env::temp_dir().join(format!("ja-spring-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let module = "
[[module]]
name = \"app\"
sources = [\"src\"]
";
        let options = LoadOptions {
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        for (spring, expected) in [
            ("", None),
            (
                "[spring]
active_profiles = [\"prod\", \"dev\", \"prod\"]",
                Some(vec!["dev".to_owned(), "prod".to_owned()]),
            ),
            (
                "[spring]
active_profiles = []",
                Some(Vec::new()),
            ),
            (
                "[spring]
active_profiles = [\"dev\", 1]",
                None,
            ),
            (
                "[spring]
active_profiles = [\"!dev\"]",
                None,
            ),
            (
                "[spring]
active_profiles = \"dev\"",
                None,
            ),
            ("spring = 42", None),
        ] {
            std::fs::write(dir.join(CONFIG_FILE_NAME), format!("{spring}{module}")).unwrap();
            let loaded = load_project(&dir, &options);
            assert_eq!(loaded.kind, ProjectKind::Manual);
            assert_eq!(loaded.graph.modules.len(), 1);
            assert_eq!(loaded.graph.modules[0].spring_active_profiles, expected);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn conflicting_spring_profiles_for_duplicate_modules_are_unknown() {
        let config = |profile: &str| ModuleData {
            name: "app".into(),
            root: PathBuf::from("/project/app"),
            source_roots: vec![],
            compilations: Default::default(),
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies: vec![],
            replaced_jars: vec![],
            repackaged_jars: vec![],
            output_dirs: vec![],
            encoding: None,
            spring_active_profiles: Some(vec![profile.into()]),
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let graph = |profile: &str| ProjectGraph {
            modules: vec![config(profile)],
            ..ProjectGraph::default()
        };
        let mut first = graph("dev");
        let mut paths = MergedPaths::new(&first);
        merge_graph(&mut first, &mut paths, graph("dev"));
        assert_eq!(
            first.modules[0].spring_active_profiles,
            Some(vec!["dev".into()])
        );
        merge_graph(&mut first, &mut paths, graph("prod"));
        assert_eq!(first.modules[0].spring_active_profiles, None);
        merge_graph(&mut first, &mut paths, graph("dev"));
        assert_eq!(first.modules[0].spring_active_profiles, None);
    }

    /// 两个模块编译同一个目录时，文件归目录所在的工程，不管先打开哪个：只有它有这些文件的依赖。
    #[test]
    fn a_borrowed_directory_belongs_to_the_project_around_it() {
        let dir = std::env::temp_dir().join(format!("ja-borrowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
                   <artifactId>home</artifactId><version>1</version></project>";
        for path in ["home/src/main/java", "user"] {
            std::fs::create_dir_all(dir.join(path)).unwrap();
        }
        std::fs::write(dir.join("home/pom.xml"), pom).unwrap();
        let options = LoadOptions {
            maven_use_cli: false,
            ..LoadOptions::default()
        };
        let file = dir.join("home/src/main/java/A.java");
        for borrowed in [
            "root = '../home'\nsources = ['src/main/java']",
            "sources = ['../home/src/main/java']",
        ] {
            let config = format!("[[module]]\nname = 'user'\n{borrowed}\n");
            std::fs::write(dir.join("user").join(CONFIG_FILE_NAME), config).unwrap();
            for roots in [["home", "user"], ["user", "home"]] {
                let graph = load_projects(&roots.map(|root| dir.join(root)), &options).graph;
                let (owner, _) = graph.source_root_of(&file).unwrap();
                assert_eq!(graph.module(owner).name, "home", "{roots:?}: {borrowed}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 比较文本：`Path` 的比较不看 `.`。
    #[test]
    fn source_directories_have_one_spelling() {
        let dir = std::env::temp_dir().join(format!("ja-source-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for path in ["w/app/src", "w/lib/src", "away/app", "away/lib/src"] {
            std::fs::create_dir_all(dir.join(path)).unwrap();
        }
        let dir = canonicalize(&dir).unwrap();
        let at = |path: &str| {
            path.split('/')
                .fold(dir.clone(), |dir, part| dir.join(part))
        };
        let check = |base: &str, path: &str, expected: &str| {
            let found = source_dir(&at(base), path);
            assert_eq!(
                found.as_os_str(),
                at(expected).as_os_str(),
                "{base}: {path}"
            );
        };
        check("w/app", ".", "w/app");
        check("w/app/.", "./src", "w/app/src");
        check("w/app", "src//", "w/app/src");
        check("w/app", "../lib/src", "w/lib/src");
        check("w/app/src", "../../lib/./src/..", "w/lib");
        // 稍后才创建的目录
        check("w/app", "../late/src", "w/late/src");
        check("w/app", "../late/../lib/src", "w/lib/src");
        // 工程目录自己写了 `..`
        check("w/lib/../app", "src", "w/app/src");
        check("w/lib/../app", "../lib/src", "w/lib/src");
        let absolute = at("w/lib");
        assert_eq!(source_dir(&at("w/app"), &absolute), absolute);
        let root = dir.ancestors().last().unwrap();
        assert_eq!(source_dir(root, "../.."), root);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(at("w"), at("link")).unwrap();
            symlink(at("away/app"), at("w/elsewhere")).unwrap();
            // 经链接打开的工程保留链接的写法
            check("link/app", "../lib/src", "link/lib/src");
            // `..` 离开链接自己：上级是链接目标的上级
            check("w/elsewhere", "../lib/src", "away/lib/src");
            check("link/app", "../elsewhere/../lib/src", "away/lib/src");
            // 模块目录、源码目录本身是链接时照旧
            check("w", "elsewhere", "w/elsewhere");
            // 写了 `..` 的换成目标：那里的文件多半属于另一个模块，编辑器按目标的路径打开
            symlink(at("w/lib"), at("w/borrowed")).unwrap();
            check("w/app", "../borrowed/src", "w/lib/src");
            check("link/app", "../borrowed/src", "link/lib/src");
            check("link/app", "../borrowed/late", "link/lib/late");
            check("w/app", "../app", "w/app");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_class_path_of_manual_modules() {
        let dir = std::env::temp_dir().join(format!("ja-manual-runtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let touch = |relative: &str| crate::runtime::tests::touch(&dir, relative);
        touch("app/src/");
        touch("core/src/");
        let app_out = touch("app/out/classes/");
        let app_test_out = touch("app/out/test-classes/");
        let core_out = touch("core/target/classes/");
        let lib = touch("lib/dep.jar");
        let config = r#"
            [[module]]
            name = "app"
            root = "app"
            sources = ["src"]
            output = "out/classes"
            test_output = "out/test-classes"
            dependencies = ["core"]
            language_level = 21

            [[module]]
            name = "core"
            root = "core"
            sources = ["src"]
            classpath = ["LIB/*.jar"]
            dependencies = []
            "#;
        // TOML 的基本字符串里 `\` 是转义符：Windows 路径换成 `/`
        let lib_dir = lib
            .parent()
            .unwrap()
            .display()
            .to_string()
            .replace('\\', "/");
        std::fs::write(dir.join(CONFIG_FILE_NAME), config.replace("LIB", &lib_dir)).unwrap();
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let graph = load_projects(std::slice::from_ref(&dir), &options).graph;
        let app =
            base_db::ModuleId(graph.modules.iter().position(|m| m.name == "app").unwrap() as u32);
        assert_eq!(
            crate::runtime_class_path(&graph, app, false).entries,
            [app_out.clone(), core_out.clone(), lib.clone()]
        );
        assert_eq!(
            crate::runtime_class_path(&graph, app, true).entries,
            [app_test_out, app_out, core_out, lib]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn module_args_forms() {
        let args = [
            "-Xlint:all",
            "--add-reads",
            "app=lib,java.sql",
            "--add-reads=app=ALL-UNNAMED",
            "--add-exports",
            "java.base/sun.security.x509=other, app",
            "-Akey=--add-reads",
            "--add-exports java.base/sun.nio.ch=app",
            "--add-exports",
        ];
        let mut main = base_db::Compilation::default();
        read_module_args(&mut main, &args.map(str::to_owned));
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            let owned = list.iter().map(|(a, b)| (a.to_string(), b.to_string()));
            owned.collect()
        };
        assert_eq!(
            main.add_reads,
            pairs(&[("app", "lib"), ("app", "java.sql"), ("app", "ALL-UNNAMED")])
        );
        let x509 = "java.base/sun.security.x509";
        assert_eq!(main.add_exports, pairs(&[(x509, "other"), (x509, "app")]));
    }

    #[test]
    fn requested_jdk_is_the_highest_level_or_the_toolchain() {
        let module = |level: Option<u32>, test_level: Option<u32>| ModuleData {
            name: "m".into(),
            root: PathBuf::from("/m"),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: level,
            test_language_level: test_level,
            api_release: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let graph = |modules| ProjectGraph {
            rules: Default::default(),
            modules,
            libraries: Vec::new(),
            jdk: None,
        };
        let mixed = graph(vec![
            module(Some(8), None),
            module(None, None),
            module(Some(11), Some(17)),
        ]);
        assert_eq!(requested_jdk_version(&mixed, None), Some(17));
        assert_eq!(requested_jdk_version(&mixed, Some(21)), Some(21));
        assert_eq!(
            requested_jdk_version(&graph(vec![module(None, None)]), None),
            None
        );
    }

    #[test]
    fn empty_config_is_valid() {
        let config: ManualConfig = toml::from_str("").unwrap();
        assert!(config.jdk.is_none());
        assert!(config.maven.is_none());
        assert!(config.modules.is_empty());
    }

    #[test]
    fn maven_section_paths_are_relative_to_the_root() {
        let dir = std::env::temp_dir().join(format!("ja-manual-maven-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(configured_maven_setup(&dir), None);
        std::fs::write(
            dir.join(CONFIG_FILE_NAME),
            r#"
            [maven]
            home = "tools/maven"
            settings = "build/settings.xml"
            local_repository = "${user.home}/m2"
            profiles = ["dev", "!ci"]
            "#,
        )
        .unwrap();
        assert_eq!(
            configured_maven_setup(&dir),
            Some(MavenSetup {
                home: Some(dir.join("tools/maven")),
                settings: Some(dir.join("build/settings.xml")),
                local_repository: Some(PathBuf::from("${user.home}/m2")),
                profiles: vec!["dev".to_owned(), "!ci".to_owned()],
            })
        );
        let absolute = if cfg!(windows) {
            r"C:\abs\repo"
        } else {
            "/abs/repo"
        };
        std::fs::write(
            dir.join(CONFIG_FILE_NAME),
            format!("[maven]\nlocal_repository = '{absolute}'\n"),
        )
        .unwrap();
        assert_eq!(
            configured_maven_setup(&dir),
            Some(MavenSetup {
                home: None,
                settings: None,
                local_repository: Some(PathBuf::from(absolute)),
                profiles: Vec::new(),
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_graph_renumbers_modules_and_dedups_libraries() {
        let lib = |jar: &str| LibraryData {
            name: jar.to_owned(),
            jar: PathBuf::from(jar),
            sources: None,
        };
        let module = |root: &str, dependencies: Vec<Dependency>| ModuleData {
            name: root.to_owned(),
            root: PathBuf::from(root),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies,
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let dep = |target| Dependency {
            target,
            scope: Scope::Compile,
        };

        let mut first = ProjectGraph {
            rules: Default::default(),
            modules: vec![module(
                "/a",
                vec![dep(DependencyTarget::Library(LibraryId(0)))],
            )],
            libraries: vec![lib("/m2/guava.jar")],
            jdk: None,
        };
        let second = ProjectGraph {
            rules: Default::default(),
            modules: vec![
                module(
                    "/b/core",
                    vec![dep(DependencyTarget::Library(LibraryId(1)))],
                ),
                module(
                    "/b/app",
                    vec![
                        dep(DependencyTarget::Module(base_db::ModuleId(0))),
                        dep(DependencyTarget::Library(LibraryId(0))),
                    ],
                ),
            ],
            libraries: vec![lib("/m2/slf4j.jar"), lib("/m2/guava.jar")],
            jdk: None,
        };
        let mut paths = MergedPaths::new(&first);
        merge_graph(&mut first, &mut paths, second);

        assert_eq!(first.modules.len(), 3);
        assert_eq!(first.libraries.len(), 2, "guava 只保留一份");
        // /b/core 依赖 guava：合并后是 0 号库
        assert_eq!(
            first.modules[1].dependencies[0].target,
            DependencyTarget::Library(LibraryId(0))
        );
        // /b/app 依赖 /b/core（顺延为 1 号模块）和 slf4j（1 号库）
        assert_eq!(
            first.modules[2].dependencies[0].target,
            DependencyTarget::Module(base_db::ModuleId(1))
        );
        assert_eq!(
            first.modules[2].dependencies[1].target,
            DependencyTarget::Library(LibraryId(1))
        );

        // 嵌套的根又导入了一次 /b/core：依赖它的模块指向已有的那份，后面的模块编号跟着少一位
        let nested = ProjectGraph {
            rules: Default::default(),
            modules: vec![
                module("/b/core", Vec::new()),
                module(
                    "/b/web",
                    vec![
                        dep(DependencyTarget::Module(base_db::ModuleId(0))),
                        dep(DependencyTarget::ModuleTests(base_db::ModuleId(2))),
                    ],
                ),
                module("/b/util", Vec::new()),
            ],
            libraries: Vec::new(),
            jdk: None,
        };
        merge_graph(&mut first, &mut paths, nested);

        assert_eq!(first.modules.len(), 5);
        assert_eq!(
            first.modules[3].dependencies,
            [
                dep(DependencyTarget::Module(base_db::ModuleId(1))),
                dep(DependencyTarget::ModuleTests(base_db::ModuleId(4))),
            ]
        );

        // 共用一个根目录的两个模块都留着；再导入一次时各自对上同名的那个
        let shared = || {
            let named = |name: &str| ModuleData {
                name: name.to_owned(),
                ..module("/c", Vec::new())
            };
            ProjectGraph {
                rules: Default::default(),
                modules: vec![named("lib"), named("app")],
                libraries: Vec::new(),
                jdk: None,
            }
        };
        let ids = [5, 6].map(base_db::ModuleId);
        assert_eq!(merge_graph(&mut first, &mut paths, shared()).0, ids);
        assert_eq!(merge_graph(&mut first, &mut paths, shared()).0, ids);
        assert_eq!(first.modules.len(), 7);
    }

    #[test]
    fn library_dependencies_become_module_dependencies_across_roots() {
        let module = |root: &str, dependencies: Vec<Dependency>| ModuleData {
            name: root.to_owned(),
            root: PathBuf::from(root),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies,
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let dep = |target| Dependency {
            target,
            scope: Scope::Compile,
        };
        let mut graph = ProjectGraph {
            rules: Default::default(),
            modules: vec![
                module("/lib", Vec::new()),
                module(
                    "/app",
                    vec![
                        dep(DependencyTarget::Library(LibraryId(0))),
                        dep(DependencyTarget::Library(LibraryId(1))),
                    ],
                ),
            ],
            libraries: vec![
                LibraryData {
                    name: "com.acme:lib:1.0-SNAPSHOT".to_owned(),
                    jar: PathBuf::from("/m2/lib.jar"),
                    sources: None,
                },
                LibraryData {
                    name: "com.google:guava:33".to_owned(),
                    jar: PathBuf::from("/m2/guava.jar"),
                    sources: None,
                },
            ],
            jdk: None,
        };
        let coordinates = vec![(
            base_db::ModuleId(0),
            "com.acme".to_owned(),
            "lib".to_owned(),
        )];
        let windows = vec![vec![0], vec![0]];
        for (version, other_version) in [
            (None, None),
            (Some("${revision}"), None),
            (Some("1.0-SNAPSHOT"), Some(false)),
            (Some("1.0-20240101.120000-3"), Some(false)),
            (Some("1.1-SNAPSHOT"), Some(true)),
        ] {
            let mut graph = graph.clone();
            let versions = version.map(|version| (PathBuf::from("/lib"), version.to_owned()));
            let versions = versions.into_iter().collect();
            link_modules_by_coordinates(&mut graph, &coordinates, &[], &versions, &windows);
            let jar = dep(DependencyTarget::Library(LibraryId(0)));
            let expected = base_db::ReplacedJar {
                jar,
                module: base_db::ModuleId(0),
                other_version,
                window: None,
            };
            assert_eq!(graph.modules[1].replaced_jars, [expected], "{version:?}");
            // The jar of another version is not what the module is built with
            graph.modules[0].artifact = Some(PathBuf::from("/lib/target/lib.jar"));
            let artifact = graph.artifact_for(&graph.modules[1], base_db::ModuleId(0));
            assert_eq!(
                artifact.is_none(),
                other_version == Some(true),
                "{version:?}"
            );
        }
        link_modules_by_coordinates(
            &mut graph,
            &coordinates,
            &[],
            &FxHashMap::default(),
            &windows,
        );
        assert_eq!(
            graph.modules[1].dependencies[0].target,
            DependencyTarget::Module(base_db::ModuleId(0))
        );
        assert_eq!(
            graph.modules[1].dependencies[1].target,
            DependencyTarget::Library(LibraryId(1))
        );

        // A matching checkout must win over an earlier different/unknown version.
        graph.modules[1].replaced_jars.clear();
        graph.modules[1].dependencies[0].target = DependencyTarget::Library(LibraryId(0));
        graph.modules.push(module("/lib-exact", Vec::new()));
        graph.modules.push(module("/lib-unknown", Vec::new()));
        let mut coordinates = coordinates;
        coordinates.insert(0, (base_db::ModuleId(3), "com.acme".into(), "lib".into()));
        coordinates.push((base_db::ModuleId(2), "com.acme".into(), "lib".into()));
        let versions = [
            (PathBuf::from("/lib"), "1.1-SNAPSHOT".into()),
            (PathBuf::from("/lib-exact"), "1.0-20240101.120000-3".into()),
        ]
        .into_iter()
        .collect();
        for order in [false, true] {
            let mut coordinates = coordinates.clone();
            if order {
                coordinates.reverse();
            }
            for tests in [false, true] {
                let mut graph = graph.clone();
                if tests {
                    graph.libraries[0].jar = PathBuf::from("/m2/lib-1.0-SNAPSHOT-tests.jar");
                    graph.modules[1].dependencies[0].scope = Scope::Test;
                }
                let windows = vec![vec![0]; 4];
                link_modules_by_coordinates(&mut graph, &coordinates, &[], &versions, &windows);
                let expected = if tests {
                    DependencyTarget::ModuleTests(base_db::ModuleId(2))
                } else {
                    DependencyTarget::Module(base_db::ModuleId(2))
                };
                assert_eq!(graph.modules[1].dependencies[0].target, expected);
                assert_eq!(
                    graph.modules[1].dependencies[0].scope,
                    if tests { Scope::Test } else { Scope::Compile }
                );
                assert!(!graph.modules[1]
                    .replaced_jars
                    .iter()
                    .any(|jar| jar.other_version == Some(true)));
            }
        }
        // An exact checkout outside this window cannot affect legacy fallback.
        let mut outside = graph.clone();
        let windows = vec![vec![0], vec![0], vec![1], vec![1]];
        link_modules_by_coordinates(&mut outside, &coordinates, &[], &versions, &windows);
        assert_eq!(
            outside.modules[1].dependencies[0].target,
            DependencyTarget::Module(base_db::ModuleId(0))
        );
        assert_eq!(
            outside.modules[1].replaced_jars,
            [base_db::ReplacedJar {
                jar: dep(DependencyTarget::Library(LibraryId(0))),
                module: base_db::ModuleId(0),
                other_version: Some(true),
                window: Some([base_db::ModuleId(0), base_db::ModuleId(1)].into()),
            }]
        );
        // Both unknown and same-version ties still follow original coordinate order.
        let mut unknown = graph.clone();
        let windows = vec![vec![0]; 4];
        link_modules_by_coordinates(
            &mut unknown,
            &coordinates,
            &[],
            &FxHashMap::default(),
            &windows,
        );
        assert_eq!(
            unknown.modules[1].dependencies[0].target,
            DependencyTarget::Module(base_db::ModuleId(3))
        );
        let equal = [
            (PathBuf::from("/lib"), "1.0-SNAPSHOT".into()),
            (PathBuf::from("/lib-exact"), "1.0-SNAPSHOT".into()),
        ]
        .into_iter()
        .collect();
        graph.libraries[0].name = "com.acme:lib:1.0-20240202.235959-7".into();
        link_modules_by_coordinates(&mut graph, &coordinates, &[], &equal, &windows);
        assert_eq!(
            graph.modules[1].dependencies[0].target,
            DependencyTarget::Module(base_db::ModuleId(0))
        );
        assert!(!graph.modules[1]
            .replaced_jars
            .iter()
            .any(|jar| jar.other_version == Some(true)));
    }

    fn module_deps(graph: &ProjectGraph, name: &str) -> Vec<String> {
        let module = graph.modules.iter().find(|m| m.name == name).unwrap();
        let mut deps: Vec<String> = module
            .dependencies
            .iter()
            .map(|dep| match dep.target {
                DependencyTarget::Module(id) => graph.module(id).name.clone(),
                DependencyTarget::ModuleTests(id) => format!("{}/tests", graph.module(id).name),
                DependencyTarget::Library(id) => graph.library(id).name.clone(),
            })
            .collect();
        deps.sort();
        deps
    }

    #[test]
    fn manual_modules_depend_on_listed_modules_transitively() {
        let dir = std::env::temp_dir().join(format!("ja-manual-deps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for module in ["base", "core", "app", "other"] {
            std::fs::create_dir_all(dir.join(module).join("src")).unwrap();
        }
        let config: ManualConfig = toml::from_str(
            r#"
            [[module]]
            name = "base"
            root = "base"
            sources = ["src"]
            dependencies = []

            [[module]]
            name = "core"
            root = "core"
            sources = ["src"]
            dependencies = ["base"]

            [[module]]
            name = "app"
            root = "app"
            sources = ["src"]
            dependencies = ["core"]

            [[module]]
            name = "other"
            root = "other"
            sources = ["src"]
            "#,
        )
        .unwrap();
        let mut messages = Vec::new();
        let graph = manual_graph(&dir, &config, &mut messages, &mut Vec::new());
        assert!(messages.is_empty(), "{messages:?}");
        assert!(module_deps(&graph, "base").is_empty());
        // 模块依赖是传递的
        assert_eq!(module_deps(&graph, "app"), ["base", "core"]);
        // 没写 dependencies 的模块能看到所有其他模块
        assert_eq!(module_deps(&graph, "other"), ["app", "base", "core"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modules_link_across_roots_even_when_not_installed() {
        let dir = std::env::temp_dir().join(format!("ja-cross-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: String| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let group = "ja.test.crossroot";
        let pom = |artifact: &str, body: &str| {
            format!(
                "<project><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version>{body}</project>"
            )
        };
        let dep = |artifact: &str| {
            format!(
                "<dependencies><dependency><groupId>{group}</groupId>\
                 <artifactId>{artifact}</artifactId><version>1</version>\
                 </dependency></dependencies>"
            )
        };
        // 根 a 依赖根 b 里的模块 lib（没有装进本地仓库），lib 又依赖同一个根里的 util
        write("a/pom.xml", pom("app", &dep("lib")));
        write(
            "b/pom.xml",
            pom(
                "parent",
                "<packaging>pom</packaging><modules><module>lib</module><module>util</module></modules>",
            ),
        );
        write("b/lib/pom.xml", pom("lib", &dep("util")));
        write("b/util/pom.xml", pom("util", ""));
        // 根 c 和它们无关
        write("c/pom.xml", pom("unrelated", ""));
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(&[dir.join("a"), dir.join("b"), dir.join("c")], &options);
        let graph = &loaded.graph;
        assert_eq!(module_deps(graph, "app"), ["lib", "util"]);
        assert_eq!(module_deps(graph, "lib"), ["util"]);
        assert!(module_deps(graph, "unrelated").is_empty());
        assert_eq!(loaded.problems, []);
        // 两个窗口分别打开 a 和 b：和各开一个进程一样，不链接；其中一个窗口两个都打开了才链接
        let [a, b] = ["a", "b"].map(|root| dir.join(root));
        let separate = load_window_projects(&[vec![a.clone()], vec![b.clone()]], &options);
        assert!(module_deps(&separate.graph, "app").is_empty());
        let [ImportProblem::Unresolved {
            module,
            dependencies,
            ..
        }] = &separate.problems[..]
        else {
            panic!("{:?}", separate.problems);
        };
        assert_eq!(separate.graph.modules[module.0 as usize].name, "app");
        assert_eq!(dependencies[..], [format!("{group}:lib")]);
        assert_eq!(module_deps(&separate.graph, "lib"), ["util"]);
        let both = load_window_projects(&[vec![b.clone()], vec![a, b]], &options);
        assert_eq!(module_deps(&both.graph, "app"), ["lib", "util"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 模块属于导入它的根，不看目录：打开在别人目录里的工程，外层单独打开时不会带进来，就不链接
    #[test]
    fn nested_projects_link_only_in_the_window_that_imported_them() {
        let dir = std::env::temp_dir().join(format!("ja-nested-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, body: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = format!(
                "<project><groupId>ja.test.nested</groupId><version>1</version>{body}</project>"
            );
            std::fs::write(path, text).unwrap();
        };
        write(
            "pom.xml",
            "<artifactId>outer</artifactId><dependencies><dependency>\
             <groupId>ja.test.nested</groupId><artifactId>inner</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        // 找工程根时跳过 `src`
        write("src/it/inner/pom.xml", "<artifactId>inner</artifactId>");
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let inner = dir.join("src/it/inner");
        let separate = load_window_projects(&[vec![dir.clone()], vec![inner.clone()]], &options);
        assert!(module_deps(&separate.graph, "outer").is_empty());
        let together = load_window_projects(&[vec![dir.clone(), inner]], &options);
        assert_eq!(module_deps(&together.graph, "outer"), ["inner"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<activeProfiles>` 跟着各个根自己的 `java-analyzer.toml`，不像本地仓库那样整个工作区共用
    #[test]
    fn settings_profiles_follow_each_root() {
        let dir = std::env::temp_dir().join(format!("ja-root-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let active = "<settings><activeProfiles><activeProfile>p</activeProfile></activeProfiles></settings>";
        for root in ["a", "b"] {
            write(
                &format!("{root}/pom.xml"),
                &format!(
                    "<project><groupId>ja.test.profiles</groupId><artifactId>{root}</artifactId>\
                     <version>1</version><properties><maven.compiler.release>11</maven.compiler.release>\
                     </properties><profiles><profile><id>p</id><properties>\
                     <maven.compiler.release>17</maven.compiler.release></properties></profile></profiles></project>"
                ),
            );
        }
        write(
            "a/java-analyzer.toml",
            "[maven]\nsettings = \"settings.xml\"\n",
        );
        maven_settings::PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        for (own, home, expected) in [
            ("<settings/>", active, [("a", 11), ("b", 17)]),
            (active, "<settings/>", [("a", 17), ("b", 11)]),
        ] {
            write("a/settings.xml", own);
            write("home/.m2/settings.xml", home);
            for roots in [["a", "b"], ["b", "a"]] {
                let loaded = load_projects(&roots.map(|root| dir.join(root)), &options);
                let mut levels: Vec<_> = loaded
                    .graph
                    .modules
                    .iter()
                    .map(|m| (m.name.as_str(), m.language_level.unwrap()))
                    .collect();
                levels.sort();
                assert_eq!(levels, expected, "{roots:?}");
            }
        }
        maven_settings::PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_module_root_discovers_siblings_sharing_its_parent() {
        let dir = std::env::temp_dir().join(format!("ja-sibling-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: String| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let group = "ja.test.siblings";
        // 平铺的模块：没有根 pom，模块目录互相平行，共享同一个 parent 坐标。
        // IDE 的 root-marker 停在打开的模块上，单根时兄弟模块全成了依赖库。
        let pom = |artifact: &str, body: &str| {
            format!(
                "<project><parent><groupId>{group}</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent><groupId>{group}</groupId>\
                 <artifactId>{artifact}</artifactId><version>1</version>{body}</project>"
            )
        };
        let dep = |artifact: &str| {
            format!(
                "<dependencies><dependency><groupId>{group}</groupId>\
                 <artifactId>{artifact}</artifactId><version>1</version>\
                 </dependency></dependencies>"
            )
        };
        write("modules/module-a/pom.xml", pom("app", &dep("lib")));
        write("modules/module-b/pom.xml", pom("lib", &dep("util")));
        write("modules/module-c/pom.xml", pom("util", ""));
        // parent 坐标不同、或没有 parent 的邻居：不拉进来
        write(
            "modules/module-x/pom.xml",
            "<project><parent><groupId>other</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><groupId>other</groupId>\
             <artifactId>unrelated</artifactId><version>1</version></project>"
                .to_owned(),
        );
        write(
            "modules/module-y/pom.xml",
            format!(
                "<project><groupId>{group}</groupId><artifactId>solo</artifactId><version>1</version></project>"
            ),
        );
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(&[dir.join("modules/module-a")], &options);
        let graph = &loaded.graph;
        let mut names: Vec<String> = graph.modules.iter().map(|m| m.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["app", "lib", "util"]);
        assert_eq!(module_deps(graph, "app"), ["lib", "util"]);
        assert_eq!(module_deps(graph, "lib"), ["util"]);

        // 第三方 parent（groupId 和模块不相干）：同目录下继承它的别的工程不是兄弟模块
        let third_party = |artifact: &str| {
            format!(
                "<project><parent><groupId>org.springframework.boot</groupId>\
                 <artifactId>spring-boot-starter-parent</artifactId><version>3</version></parent>\
                 <groupId>com.example</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version></project>"
            )
        };
        write("apps/one/pom.xml", third_party("one"));
        write("apps/two/pom.xml", third_party("two"));
        let loaded = load_projects(&[dir.join("apps/one")], &options);
        let names: Vec<&str> = loaded
            .graph
            .modules
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(names, ["one"]);

        // 模块自己的 groupId 用连字符接在 parent 的 groupId 后面（`acme` 和 `acme-foo`）也算工程自己的
        // parent；只是字符串前缀的（`acme` 和 `acmecorp`）不算
        let hyphen = |module_group: &str, artifact: &str| {
            format!(
                "<project><parent><groupId>acme</groupId><artifactId>acme-parent</artifactId>\
                 <version>1</version></parent><groupId>{module_group}</groupId>\
                 <artifactId>{artifact}</artifactId><version>1</version></project>"
            )
        };
        write("hyphen/foo/pom.xml", hyphen("acme-foo", "foo"));
        write("hyphen/bar/pom.xml", hyphen("acme_bar", "bar"));
        write("glued/one/pom.xml", hyphen("acmecorp", "one"));
        write("glued/two/pom.xml", hyphen("acmecorp", "two"));
        let names = |root: &str| {
            let mut names: Vec<String> = load_projects(&[dir.join(root)], &options)
                .graph
                .modules
                .iter()
                .map(|m| m.name.clone())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names("hyphen/foo"), ["bar", "foo"]);
        assert_eq!(names("glued/one"), ["one"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 放在同级目录、用 `<modules>` 聚合 `../app`、`../common`，坐标互不相关：只打开 `app`
    /// 也能把 `common` 补成根，跳转落到它的源码上。
    #[test]
    fn single_module_root_discovers_modules_of_its_aggregating_parent() {
        let dir = std::env::temp_dir().join(format!("ja-aggregated-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let parent = "<parent><groupId>legacy-parent</groupId><artifactId>platform-parent</artifactId>\
                      <version>1.0.0</version><relativePath>../parent/pom.xml</relativePath></parent>";
        write(
            "parent/pom.xml",
            "<project><groupId>legacy-parent</groupId><artifactId>platform-parent</artifactId>\
             <version>1.0.0</version><packaging>pom</packaging>\
             <modules><module>../app</module><module>../common/pom.xml</module></modules></project>",
        );
        write(
            "app/pom.xml",
            &format!(
                "<project>{parent}<groupId>com.example.app</groupId><artifactId>app</artifactId>\
                 <dependencies><dependency><groupId>com.example.common</groupId>\
                 <artifactId>common</artifactId><version>1.0.0</version></dependency></dependencies>\
                 </project>"
            ),
        );
        write(
            "common/pom.xml",
            &format!(
                "<project>{parent}<groupId>com.example.common</groupId>\
                 <artifactId>common</artifactId></project>"
            ),
        );
        // 不在父 POM 的 `<modules>` 里的同级目录不拉进来
        write(
            "other/pom.xml",
            &format!("<project>{parent}<groupId>com.example.other</groupId><artifactId>other</artifactId></project>"),
        );
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(&[dir.join("app")], &options);
        let mut names: Vec<String> = loaded
            .graph
            .modules
            .iter()
            .map(|m| m.name.clone())
            .collect();
        names.sort();
        assert_eq!(names, ["app", "common"]);
        assert_eq!(module_deps(&loaded.graph, "app"), ["common"]);

        // 父 POM 没有聚合这个模块：仍按坐标判断，坐标不相关就不补
        let loaded = load_projects(&[dir.join("other")], &options);
        let names: Vec<&str> = loaded
            .graph
            .modules
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(names, ["other"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// reactor 里的父 POM 即使写了 `<relativePath/>` 也要能从同一个 reactor 解析，不然子模块的
    /// 继承属性和依赖管理全丢了（JDT/m2e 在 workspace 里也是按坐标解析父工程）。
    #[test]
    fn reactor_child_resolves_parent_with_empty_relative_path() {
        let dir =
            std::env::temp_dir().join(format!("ja-reactor-empty-relative-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "pom.xml",
            "<project><groupId>ja.test.parent</groupId><artifactId>parent</artifactId>\
             <version>1</version><packaging>pom</packaging>\
             <modules><module>common-utils</module></modules>\
             <properties><maven.compiler.release>17</maven.compiler.release></properties></project>",
        );
        write(
            "common-utils/pom.xml",
            "<project><parent><groupId>ja.test.parent</groupId><artifactId>parent</artifactId>\
             <version>1</version><relativePath/></parent>\
             <artifactId>common-utils</artifactId><version>0.0.1-SNAPSHOT</version></project>",
        );
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(std::slice::from_ref(&dir), &options);
        assert!(loaded.messages.is_empty(), "{:?}", loaded.messages);
        let module = loaded
            .graph
            .modules
            .iter()
            .find(|module| module.name == "common-utils")
            .unwrap();
        assert_eq!(module.language_level, Some(17));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A parent POM that isn't installed is taken from another project of the same window: the only
    /// one in the same opened folder, else the only one in the other folders.
    #[test]
    fn parent_in_another_open_project() {
        let dir = std::env::temp_dir().join(format!("ja-other-parent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let parent_of = |name: &str, version: &str| {
            format!(
                "<parent><groupId>ja.test.other</groupId><artifactId>{name}</artifactId>\
                 <version>{version}</version><relativePath/></parent>"
            )
        };
        let parent = |path: &str, name: &str, body: &str| {
            write(
                &format!("{path}/pom.xml"),
                &format!(
                    "<project><groupId>ja.test.other</groupId><artifactId>{name}</artifactId>\
                     <version>1</version>{body}</project>"
                ),
            )
        };
        let pom = |release: u32| {
            format!(
                "<packaging>pom</packaging><properties>\
                 <maven.compiler.release>{release}</maven.compiler.release></properties>"
            )
        };
        let app = |path: &str, version: &str| {
            write(
                &format!("{path}/pom.xml"),
                &format!(
                    "<project>{}<artifactId>app</artifactId></project>",
                    parent_of("parent", version)
                ),
            )
        };
        app("one/app", "1");
        parent("one/parent", "parent", &pom(17));
        app("two/app", "1");
        parent("two/parent", "parent", &pom(21));
        // Two copies in one folder
        app("twice/app", "1");
        parent("twice/a", "parent", &pom(11));
        parent("twice/b", "parent", &pom(17));
        // A project that lists the parent, which is found as a project too
        app("listed/app", "1");
        parent("listed/parent", "parent", &pom(17));
        parent(
            "listed/all",
            "all",
            "<packaging>pom</packaging><modules><module>../parent</module></modules>",
        );
        // The parent of the parent is in a third project
        app("chain/app", "1");
        let top = parent_of("top", "1");
        parent(
            "chain/parent",
            "parent",
            &format!("{top}<packaging>pom</packaging>"),
        );
        parent("chain/top", "top", &pom(17));
        // Not that parent
        app("version/app", "2");
        parent("version/parent", "parent", &pom(17));
        app("range/app", "[1,2)");
        parent("range/parent", "parent", &pom(17));
        app("property/app", "${revision}");
        write(
            "property/parent/pom.xml",
            &format!(
                "<project><groupId>ja.test.other</groupId><artifactId>parent</artifactId>\
                 <version>${{revision}}</version>{}</project>",
                pom(17)
            ),
        );
        // The parent of the parent is the root that lists it
        app("back/app", "1");
        parent(
            "back/all/parent",
            "parent",
            "<parent><groupId>ja.test.other</groupId><artifactId>all</artifactId>\
             <version>1</version></parent><packaging>pom</packaging>",
        );
        parent(
            "back/all",
            "all",
            &format!("{}<modules><module>parent</module></modules>", pom(17)),
        );
        // Not a project of the window: it is in the sources of one
        app("nested/app", "1");
        parent("nested/app/src/fixture/parent", "parent", &pom(17));
        app("jar/app", "1");
        parent("jar/parent", "parent", "");

        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        type Case<'a> = (&'a [&'a [&'a str]], &'a [(&'a str, Option<u32>)]);
        let cases: &[Case] = &[
            (&[&["one"]], &[("one/app", Some(17))]),
            (&[&["one/app", "one/parent"]], &[("one/app", Some(17))]),
            (&[&["one/parent", "one/app"]], &[("one/app", Some(17))]),
            // A folder in another one
            (&[&["one", "one/app"]], &[("one/app", Some(17))]),
            // Two checkouts: each uses its own copy
            (
                &[&["one", "two"]],
                &[("one/app", Some(17)), ("two/app", Some(21))],
            ),
            (
                &[&["two", "one"]],
                &[("one/app", Some(17)), ("two/app", Some(21))],
            ),
            (
                &[&["one/app", "one/parent", "two/parent"]],
                &[("one/app", None)],
            ),
            (&[&["twice"]], &[("twice/app", None)]),
            (&[&["twice", "one/parent"]], &[("twice/app", None)]),
            (&[&["listed"]], &[("listed/app", Some(17))]),
            (&[&["chain"]], &[("chain/app", Some(17))]),
            (&[&["version"]], &[("version/app", None)]),
            (&[&["range"]], &[("range/app", None)]),
            (&[&["jar"]], &[("jar/app", None)]),
            (&[&["property"]], &[("property/app", None)]),
            (&[&["back"]], &[("back/app", Some(17))]),
            // Only projects of the same window
            (&[&["one/app"], &["one/parent"]], &[("one/app", None)]),
            (
                &[&["nested/app"], &["nested/app/src/fixture/parent"]],
                &[("nested/app", None)],
            ),
            (&[&["twice"], &["twice/a"]], &[("twice/app", None)]),
            // The windows choose different copies
            (
                &[&["one/app", "two/parent"], &["one"]],
                &[("one/app", None)],
            ),
            // The same with the path written in another way
            (
                &[&["one/app/", "two/parent"], &["one"]],
                &[("one/app", None)],
            ),
            (
                &[&["one/app", "one/parent"], &["two/app", "two/parent"]],
                &[("one/app", Some(17)), ("two/app", Some(21))],
            ),
        ];
        for (windows, expected) in cases {
            let roots: Vec<Vec<PathBuf>> = windows
                .iter()
                .map(|window| window.iter().map(|root| dir.join(root)).collect())
                .collect();
            let loaded = load_window_projects(&roots, &options);
            for (app, level) in *expected {
                let app = real_path(&dir.join(app));
                let module = loaded
                    .graph
                    .modules
                    .iter()
                    .find(|m| real_path(&m.root) == app);
                assert_eq!(
                    module.unwrap().language_level,
                    *level,
                    "{windows:?} {app:?}"
                );
            }
            let missing = loaded.messages.iter().any(|m| m.contains("ja.test.other"));
            let expected = expected.iter().any(|(_, level)| level.is_none());
            assert_eq!(missing, expected, "{windows:?} {:?}", loaded.messages);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子模块的 `<parent>` 没写 `relativePath`，默认的 `../pom.xml` 不存在：到同级目录里找坐标和
    /// parent 一致、`<modules>` 列出了这个模块的聚合 POM，按它聚合的其他模块补根。
    #[test]
    fn single_module_root_finds_aggregating_parent_in_a_sibling_directory() {
        let dir = std::env::temp_dir().join(format!("ja-sibling-parent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let parent =
            "<parent><groupId>legacy-parent</groupId><artifactId>platform-parent</artifactId>\
             <version>1.0.0</version></parent>";
        write(
            "parent/pom.xml",
            "<project><groupId>legacy-parent</groupId><artifactId>platform-parent</artifactId>\
             <version>1.0.0</version><packaging>pom</packaging>\
             <modules><module>../app</module><module>../common</module></modules></project>",
        );
        // 坐标相同但版本不同的聚合 POM 不是它的 parent
        write(
            "old-parent/pom.xml",
            "<project><groupId>legacy-parent</groupId><artifactId>platform-parent</artifactId>\
             <version>0.9.0</version><packaging>pom</packaging>\
             <modules><module>../app</module><module>../stale</module></modules></project>",
        );
        write(
            "app/pom.xml",
            &format!(
                "<project>{parent}<groupId>com.example.app</groupId><artifactId>app</artifactId>\
                 <dependencies><dependency><groupId>com.example.common</groupId>\
                 <artifactId>common</artifactId><version>1.0.0</version></dependency></dependencies>\
                 </project>"
            ),
        );
        write(
            "common/pom.xml",
            &format!(
                "<project>{parent}<groupId>com.example.common</groupId>\
                 <artifactId>common</artifactId></project>"
            ),
        );
        write(
            "stale/pom.xml",
            &format!(
                "<project>{parent}<groupId>com.example.stale</groupId>\
                 <artifactId>stale</artifactId></project>"
            ),
        );
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(&[dir.join("app")], &options);
        let mut names: Vec<String> = loaded
            .graph
            .modules
            .iter()
            .map(|m| m.name.clone())
            .collect();
        names.sort();
        assert_eq!(names, ["app", "common"]);
        assert_eq!(module_deps(&loaded.graph, "app"), ["common"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没有本地聚合 POM 时的同级扫描只针对平铺的叶模块：打开的工程或候选目录自己是多模块工程的、
    /// parent 写了 `<relativePath/>` 的，都不按共享的 parent 坐标把邻居拉进来。
    #[test]
    fn independent_projects_sharing_a_corporate_parent_are_not_siblings() {
        let dir = std::env::temp_dir().join(format!("ja-corp-parent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: String| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let parent = "<parent><groupId>com.corp</groupId><artifactId>corp-parent</artifactId>\
                      <version>1.0.0</version></parent>";
        let service = |name: &str| {
            format!(
                "<project>{parent}<groupId>com.corp</groupId><artifactId>{name}</artifactId>\
                 <version>2.0.0</version><packaging>pom</packaging><modules>\
                 <module>{name}-api</module><module>{name}-core</module></modules></project>"
            )
        };
        let module = |service: &str, name: &str| {
            format!(
                "<project><parent><groupId>com.corp</groupId><artifactId>{service}</artifactId>\
                 <version>2.0.0</version></parent><artifactId>{name}</artifactId></project>"
            )
        };
        for name in ["service-a", "service-b"] {
            write(&format!("ws/{name}/pom.xml"), service(name));
            for suffix in ["api", "core"] {
                write(
                    &format!("ws/{name}/{name}-{suffix}/pom.xml"),
                    module(name, &format!("{name}-{suffix}")),
                );
            }
        }
        // 叶模块旁边的多模块工程也不是它的兄弟
        let leaf = |name: &str| {
            format!(
                "<project>{parent}<groupId>com.corp</groupId><artifactId>{name}</artifactId></project>"
            )
        };
        write("ws/tool/pom.xml", leaf("tool"));
        // `<relativePath/>`：parent 从仓库取，不扫同级目录
        let detached = |name: &str| {
            format!(
                "<project><parent><groupId>com.corp</groupId><artifactId>corp-parent</artifactId>\
                 <version>1.0.0</version><relativePath/></parent><groupId>com.corp</groupId>\
                 <artifactId>{name}</artifactId></project>"
            )
        };
        write("detached/one/pom.xml", detached("one"));
        write("detached/two/pom.xml", detached("two"));
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let names = |root: &str| {
            let mut names: Vec<String> = load_projects(&[dir.join(root)], &options)
                .graph
                .modules
                .iter()
                .map(|m| m.name.clone())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            names("ws/service-a"),
            ["service-a", "service-a-api", "service-a-core"]
        );
        assert_eq!(names("ws/tool"), ["tool"]);
        assert_eq!(names("detached/one"), ["one"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovers_nested_build_roots_without_reimporting_reactor_modules() {
        let dir = std::env::temp_dir().join(format!("ja-nested-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let pom = |artifact: &str, body: &str| {
            format!("<project><groupId>ja.test.nested</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>")
        };
        write("a/pom.xml", &pom("app", "<dependencies><dependency><groupId>ja.test.nested</groupId><artifactId>lib</artifactId><version>1</version></dependency></dependencies>"));
        write(
            "b/pom.xml",
            &pom(
                "parent",
                "<packaging>pom</packaging><modules><module>lib</module></modules>",
            ),
        );
        write("b/lib/pom.xml", &pom("lib", ""));
        write("b/example/pom.xml", &pom("not-a-reactor-module", ""));
        write("worktrees/a/pom.xml", &pom("app", ""));
        for skipped in [
            "target",
            "build",
            "node_modules",
            ".git",
            ".hidden",
            "one/two/three/four/five",
        ] {
            write(&format!("{skipped}/pom.xml"), &pom("ignored", ""));
        }
        let options = LoadOptions {
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(std::slice::from_ref(&dir), &options);
        assert_eq!(loaded.kind, ProjectKind::Maven);
        let roots: Vec<_> = loaded
            .graph
            .modules
            .iter()
            .map(|m| m.root.clone())
            .collect();
        assert_eq!(
            roots,
            [
                dir.join("a"),
                dir.join("b"),
                dir.join("b/lib"),
                dir.join("b/example"),
                dir.join("worktrees/a")
            ]
        );
        assert_eq!(module_deps(&loaded.graph, "app"), ["lib"]);
        assert!(loaded.build_files.contains(&dir.join("b/lib/pom.xml")));

        // Files with just `[rules]` do not change which projects are found
        let rules = "[rules]\nraw-type = 'off'\n";
        for place in ["", "b", "b/lib", "worktrees", "b/example/src"] {
            let config = Path::new(place).join(CONFIG_FILE_NAME);
            write(config.to_str().unwrap(), rules);
        }
        let same = load_projects(std::slice::from_ref(&dir), &options).graph;
        let levels = |graph: &ProjectGraph, dir: &Path| -> usize {
            graph
                .rules_of(dir)
                .iter()
                .map(|rules| rules.levels.len())
                .sum()
        };
        let same: Vec<_> = same
            .modules
            .iter()
            .map(|m| (&m.root, levels(&same, &m.root)))
            .collect();
        let own = [0, 1, 1, 0, 0];
        assert_eq!(same, roots.iter().zip(own).collect::<Vec<_>>());

        write(
            &format!("b/{CONFIG_FILE_NAME}"),
            &format!("[maven]\n{rules}"),
        );
        let loaded = load_project(&dir.join("b"), &options);
        assert_eq!(loaded.graph.modules.len(), 2);
        write(CONFIG_FILE_NAME, &format!("[maven]\n{rules}"));
        assert_eq!(load_project(&dir, &options).kind, ProjectKind::Plain);
        write(CONFIG_FILE_NAME, "");
        assert_eq!(load_project(&dir, &options).kind, ProjectKind::Plain);
        write(CONFIG_FILE_NAME, "[maven]\n");
        assert_eq!(load_project(&dir, &options).kind, ProjectKind::Plain);
        write(CONFIG_FILE_NAME, "[[module]]\nname = 'manual'\n");
        let manual = load_projects(std::slice::from_ref(&dir), &options);
        assert_eq!(manual.kind, ProjectKind::Manual);
        assert_eq!(manual.graph.modules.len(), 1);
        assert_eq!(manual.graph.modules[0].name, "manual");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A subproject with its own `[rules]` still belongs to the build above it.
    #[test]
    fn gradle_subprojects_with_rules_are_no_builds() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("settings.gradle"), "include 'sub'\n").unwrap();
        std::fs::write(sub.join("build.gradle"), "").unwrap();
        let file = sub.join("A.java");
        std::fs::write(&file, "class A {}").unwrap();
        for (config, builds) in [
            ("[rules]\nraw-type = 'off'\n", vec![real_path(&dir)]),
            (
                "[jdk]\nhome = '/jdk'\n",
                vec![real_path(&dir), real_path(&sub)],
            ),
        ] {
            std::fs::write(sub.join(CONFIG_FILE_NAME), config).unwrap();
            let around = builds_around(std::slice::from_ref(&file), &dir).remove(0);
            assert_eq!(around.candidates, builds, "{config}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluded_folders_are_not_searched_for_projects() {
        let dir = std::env::temp_dir().join(format!("ja-excluded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let parent = "<parent><groupId>g</groupId><artifactId>corp</artifactId><version>1</version></parent>";
        let pom = |artifact: &str, body: &str| {
            format!("<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>")
        };
        let app = pom("app", "");
        let reactor = pom("root", "<modules><module>lib</module></modules>");
        for (path, text) in [
            ("plain/app/pom.xml", &app),
            ("plain/copies/one/pom.xml", &app),
            ("reactor/pom.xml", &reactor),
            ("reactor/lib/pom.xml", &pom("lib", "")),
            ("reactor/copies/one/pom.xml", &reactor),
            ("reactor/copies/one/lib/pom.xml", &pom("lib", "")),
            ("siblings/app/pom.xml", &pom("app", parent)),
            ("siblings/copy/pom.xml", &pom("app", parent)),
            ("listed/pom.xml", &pom("corp", "<packaging>pom</packaging><modules><module>app</module><module>lib</module></modules>")),
            ("listed/app/pom.xml", &pom("app", parent)),
            ("listed/lib/pom.xml", &pom("lib", parent)),
            ("nested/app/pom.xml", &app),
            ("nested/inner/app/pom.xml", &app),
            ("nested/inner/skip/copy/pom.xml", &app),
        ] {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let load = |roots: &[&str], excluded: &[PathBuf]| {
            let options = LoadOptions {
                maven_use_cli: false,
                gradle_allow_run: false,
                excluded_folders: excluded.to_vec(),
                ..LoadOptions::default()
            };
            let roots: Vec<PathBuf> = roots.iter().map(|root| dir.join(root)).collect();
            let loaded = load_projects(&roots, &options);
            let modules = loaded.graph.modules.iter();
            let base = real_path(&dir);
            let mut roots: Vec<String> = modules
                .map(|m| {
                    real_path(&m.root)
                        .strip_prefix(&base)
                        .unwrap()
                        .display()
                        .to_string()
                })
                .map(|root| root.replace('\\', "/"))
                .collect();
            roots.sort();
            roots
        };
        let copies = [PathBuf::from("copies")];
        assert_eq!(load(&["plain"], &[]), ["plain/app", "plain/copies/one"]);
        assert_eq!(load(&["plain"], &copies), ["plain/app"]);
        assert_eq!(load(&["reactor"], &copies), ["reactor", "reactor/lib"]);
        assert_eq!(
            load(&["reactor"], &[dir.join("reactor/copies/one")]),
            ["reactor", "reactor/lib"]
        );
        // 只剩一个工程时补上的兄弟模块也不能是排除的目录
        assert_eq!(load(&["siblings"], &["copy".into()]), ["siblings/app"]);
        // 父 POM 列出的模块不是找出来的，照样导入
        assert_eq!(
            load(&["listed/app"], &["../lib".into()]),
            ["listed/app", "listed/lib"]
        );
        // 相对路径对每个根都算，一个根里面的另一个根也一样
        assert_eq!(
            load(&["nested", "nested/inner"], &["skip".into()]),
            ["nested/app", "nested/inner/app"]
        );
        // 直接打开的目录照样导入
        assert_eq!(
            load(&["plain", "plain/copies/one"], &[dir.join("plain/copies")]),
            ["plain/app", "plain/copies/one"]
        );
        assert_eq!(
            load(&["plain/copies/one"], &[dir.join("plain/copies")]),
            ["plain/copies/one"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 排除只决定去哪里找工程。导入了的工程从排除的目录里用到的东西照旧。
    #[test]
    fn excluded_folders_keep_what_imported_projects_use() {
        let dir = std::env::temp_dir().join(format!("ja-excluded-used-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let parent = "<project><groupId>g</groupId><artifactId>corp</artifactId><version>1</version><packaging>pom</packaging><properties><maven.compiler.release>17</maven.compiler.release></properties></project>";
        let app = "<project><parent><groupId>g</groupId><artifactId>corp</artifactId><version>1</version><relativePath>shared/parent.xml</relativePath></parent><artifactId>app</artifactId><modules><module>shared/lib</module></modules><dependencies><dependency><groupId>g</groupId><artifactId>local</artifactId><version>1</version><scope>system</scope><systemPath>${project.basedir}/shared/local.jar</systemPath></dependency></dependencies></project>";
        let lib = "<project><groupId>g</groupId><artifactId>lib</artifactId><version>1</version></project>";
        for (path, text) in [
            ("pom.xml", app),
            ("shared/parent.xml", parent),
            ("shared/lib/pom.xml", lib),
            ("shared/lib/src/main/java/L.java", "class L {}"),
            ("shared/local.jar", ""),
            ("src/main/java/A.java", "class A {}"),
            ("target/generated-sources/annotations/G.java", "class G {}"),
            (
                "target/generated-test-sources/test-annotations/T.java",
                "class T {}",
            ),
        ] {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let load = |excluded: &[&str]| {
            let options = LoadOptions {
                maven_use_cli: false,
                gradle_allow_run: false,
                excluded_folders: excluded.iter().map(PathBuf::from).collect(),
                ..LoadOptions::default()
            };
            load_projects(std::slice::from_ref(&dir), &options).graph
        };
        let graph = load(&[]);
        assert_eq!(graph.modules.len(), 2);
        assert_eq!(graph.modules[0].language_level, Some(17));
        assert_eq!(graph.libraries.len(), 1);
        let roots = &graph.modules[0].source_roots;
        let generated: Vec<_> = roots
            .iter()
            .filter(|root| root.kind.is_generated())
            .collect();
        assert_eq!(generated.len(), 2);
        let main = generated
            .iter()
            .find(|root| root.path.ends_with("target/generated-sources/annotations"))
            .unwrap();
        let test = generated
            .iter()
            .find(|root| {
                root.path
                    .ends_with("target/generated-test-sources/test-annotations")
            })
            .unwrap();
        assert!(!main.kind.is_test());
        assert!(test.kind.is_test());
        assert!(load(&["shared", "target", "shared/lib", "src"]) == graph);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 排除的目录的写法和扫描到的不一样，或者设置时还不存在。
    #[cfg(unix)]
    #[test]
    fn excluded_folders_match_by_real_path() {
        let dir = std::env::temp_dir().join(format!("ja-excluded-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pom =
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>";
        let add = |path: &str| {
            std::fs::create_dir_all(dir.join(path)).unwrap();
            std::fs::write(dir.join(path).join("pom.xml"), pom).unwrap();
        };
        add("ws/app");
        std::os::unix::fs::symlink(dir.join("ws"), dir.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.join("ws/copies"), dir.join("ws/alias")).unwrap();
        let count = |root: &str, excluded: PathBuf| {
            let options = LoadOptions {
                maven_use_cli: false,
                gradle_allow_run: false,
                excluded_folders: vec![excluded],
                ..LoadOptions::default()
            };
            load_projects(&[dir.join(root)], &options)
                .graph
                .modules
                .len()
        };
        assert_eq!(count("ws", "copies".into()), 1);
        add("ws/copies/one");
        assert_eq!(count("ws", "other".into()), 2);
        assert_eq!(count("ws", "copies".into()), 1);
        assert_eq!(count("ws", "alias".into()), 1);
        assert_eq!(count("ws", dir.join("link/copies")), 1);
        assert_eq!(count("link", dir.join("ws/copies")), 1);
        // 大小写不敏感的文件系统（macOS）
        if dir.join("WS").exists() {
            assert_eq!(count("ws", "Copies".into()), 1);
        }
        std::fs::remove_dir_all(dir.join("ws/copies")).unwrap();
        assert_eq!(count("ws", "copies".into()), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工作区根目录自己是个 Maven 聚合器、但只聚合了一部分子目录：旁边没列进 reactor 的独立
    /// 工程也要当成根导入，否则那里的源码属于不了任何模块，跨文件跳转、查找引用都没有结果。
    #[test]
    fn discovers_independent_projects_beside_a_reactor_root() {
        let dir = std::env::temp_dir().join(format!("ja-reactor-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let pom = |group: &str, artifact: &str, body: &str| {
            format!(
                "<project><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version>{body}</project>"
            )
        };
        write(
            "pom.xml",
            &pom(
                "ja.test.aggregator",
                "aggregator",
                "<packaging>pom</packaging><modules><module>app</module>\
                 <module>common/core</module></modules>",
            ),
        );
        write("app/pom.xml", &pom("ja.test.aggregator", "app", ""));
        // 嵌套两层的 reactor 模块已经跟着根工程导入，不能再当成独立的根
        write(
            "common/core/pom.xml",
            &pom("ja.test.aggregator", "core", ""),
        );
        // 旁边的 Gradle 示例工程不导入：打开 Maven 工程时不自动运行 Gradle
        write(
            "samples/gradle-demo/settings.gradle",
            "rootProject.name = 'demo'\n",
        );
        write(
            "samples/gradle-demo/build.gradle",
            "plugins { id 'java' }\n",
        );
        // 没列进 reactor 的独立工程：源码要能跳转，自己的依赖照常解析
        write("extra/pom.xml", &pom("ja.test.extra", "extra", ""));
        write("extra/src/main/java/Extra.java", "class Extra {}\n");
        // `src` 里的 pom.xml 是测试夹具，不当工程导入
        write(
            "src/test/resources/fixture/pom.xml",
            &pom("ja.test.fixture", "fixture", ""),
        );
        let options = LoadOptions {
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(std::slice::from_ref(&dir), &options);
        assert_eq!(loaded.kind, ProjectKind::Maven);
        let mut names: Vec<String> = loaded
            .graph
            .modules
            .iter()
            .map(|m| m.name.clone())
            .collect();
        names.sort();
        // aggregator（根目录自己）和它的模块 `app`、`core`，加上旁边独立的 `extra`
        assert_eq!(names, ["aggregator", "app", "core", "extra"]);
        assert!(loaded.build_files.contains(&dir.join("extra/pom.xml")));
        // `extra` 的源码根进了工程图：文件才能落到模块上，跳转才有目标
        assert!(loaded
            .graph
            .all_source_roots()
            .contains(&dir.join("extra/src/main/java")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 打开放着几个仓库的目录，找到的工程和分别打开那几个仓库一样。
    #[test]
    fn a_folder_of_repositories_has_the_projects_of_each() {
        let dir = std::env::temp_dir().join(format!("ja-repositories-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pom =
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>";
        let reactor = "<project><groupId>g</groupId><artifactId>r</artifactId><version>1</version>\
                       <packaging>pom</packaging><modules><module>core</module></modules></project>";
        for (path, text) in [
            ("one/pom.xml", reactor),
            ("one/core/pom.xml", pom),
            ("one/src/test/fixture/pom.xml", pom),
            ("one/tools/settings.gradle", ""),
            ("one/docs/en/samples/demo/pom.xml", pom),
            ("group/two/pom.xml", pom),
            ("group/two/extra/pom.xml", pom),
            ("three/settings.gradle", ""),
            ("three/extra/pom.xml", pom),
        ] {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let repositories = ["group/two", "one", "three"].map(|repository| dir.join(repository));
        let alone: Vec<PathBuf> = repositories
            .iter()
            .flat_map(|repository| discover_opened_root(repository, &[]))
            .collect();
        let together = discover_opened_root(&dir, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        let expected = [
            "group/two",
            "group/two/extra",
            "one",
            "one/docs/en/samples/demo",
            "three",
        ];
        assert_eq!(alone, expected.map(|project| dir.join(project)));
        assert_eq!(together, alone);
    }

    #[test]
    fn poms_starting_with_a_byte_order_mark_import_as_maven() {
        // Windows 上的编辑器保存的 pom.xml 常以 UTF-8 BOM 开头（l0ng-ai/openidea#4928）
        let dir = std::env::temp_dir().join(format!("ja-pom-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: String| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("\u{feff}{text}")).unwrap();
        };
        let group = "ja.test.bom";
        let pom = |artifact: &str, body: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <project><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version>{body}</project>"
            )
        };
        write(
            "pom.xml",
            pom(
                "parent",
                "<packaging>pom</packaging><modules><module>app</module><module>lib</module></modules>",
            ),
        );
        write(
            "app/pom.xml",
            pom(
                "app",
                &format!(
                    "<dependencies><dependency><groupId>{group}</groupId>\
                     <artifactId>lib</artifactId><version>1</version>\
                     </dependency></dependencies>"
                ),
            ),
        );
        write("lib/pom.xml", pom("lib", ""));
        let options = LoadOptions {
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_project(&dir, &options);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(loaded.kind, ProjectKind::Maven);
        assert_eq!(module_deps(&loaded.graph, "app"), ["lib"]);
        assert!(module_deps(&loaded.graph, "lib").is_empty());
    }

    /// 只有编译任务知道的目录，已有的源码根（也包括另一个工程的）加载了就不换模块，经链接到达的也一样
    #[cfg(unix)]
    #[test]
    fn directories_only_a_gradle_task_compiles_keep_their_owner() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("ja-gradle-task-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for path in [
            "a/src",
            "a/gen/pkg",
            "a/outer",
            "b/src/pkg",
            "shared/pkg",
            "linked",
        ] {
            std::fs::create_dir_all(dir.join(path)).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.join(name).join("settings.gradle"), "").unwrap();
        }
        // 目录自己是链接，目录里有链接，已有的源码根里有链接
        symlink(dir.join("b/src"), dir.join("a/alias")).unwrap();
        symlink(dir.join("b"), dir.join("a/outer/b")).unwrap();
        symlink(dir.join("linked"), dir.join("b/src/linked")).unwrap();
        let mut caches = Vec::new();
        for (name, src_dirs, task_dirs) in [
            (
                "a",
                vec!["a/src"],
                vec![
                    "a/src",
                    "a/gen",
                    "shared",
                    "shared/pkg",
                    "a/alias",
                    "a/outer",
                    "linked",
                ],
            ),
            ("b", vec!["b/src", "shared"], vec![]),
        ] {
            let task_dirs = task_dirs.iter();
            let task_dirs =
                task_dirs.map(|path| serde_json::json!({"path": dir.join(path), "filters": []}));
            let src_dirs: Vec<_> = src_dirs.iter().map(|path| dir.join(path)).collect();
            let model = serde_json::json!([
                {"name": name, "dir": dir.join(name), "buildDir": dir.join(name).join("build"),
                 "sourceSets": [{"name": "main", "srcDirs": src_dirs,
                                 "compiledDirs": task_dirs.collect::<Vec<_>>()}]}
            ]);
            let cache = gradle::cache_file(&dir.join(name)).expect("没有可用的缓存目录");
            std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
            std::fs::write(&cache, model.to_string()).unwrap();
            caches.push(cache);
        }
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        // 编译任务的工程先导入、后导入都一样
        let roots = |order: [&str; 2]| {
            let graph = load_projects(&order.map(|name| dir.join(name)), &options).graph;
            let module = graph.modules.into_iter().find(|module| module.name == "a");
            let roots = module.unwrap().source_roots.into_iter();
            roots.map(|root| root.path).collect::<Vec<_>>()
        };
        let expected = ["a/src", "a/gen"].map(|path| dir.join(path));
        assert_eq!(roots(["a", "b"]), expected);
        assert_eq!(roots(["b", "a"]), expected);
        for cache in caches {
            let _ = std::fs::remove_file(cache);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gradle_modules_link_across_roots_by_coordinates() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-cross-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("orders/settings.gradle", "rootProject.name = 'orders'\n");
        write(
            "users/settings.gradle",
            "rootProject.name = 'users'\ninclude 'api', 'core'\n",
        );
        // orders 用到的 users:core 已经发布到仓库（Gradle 缓存里有 jar），users:api 没有发布
        let core_jar = "cache/files-2.1/ja.test.users/core/1.0/h/core-1.0.jar";
        let gson_jar = "cache/files-2.1/com.google.code.gson/gson/2.11.0/h/gson-2.11.0.jar";
        write(core_jar, "");
        write(gson_jar, "");
        let d = |path: &str| dir.join(path).display().to_string();
        let set = |name: &str, classpath: Vec<String>, unresolved: Vec<&str>| {
            serde_json::json!({"name": name, "srcDirs": [], "outputDirs": [], "classpath": classpath,
                               "unresolved": unresolved})
        };
        let orders = serde_json::json!([
            {"name": "orders", "group": "ja.test.orders", "dir": d("orders"), "buildDir": d("orders/build"),
             "sourceSets": [set("main", vec![d(core_jar)], vec!["ja.test.users:api"])]}
        ]);
        let users = serde_json::json!([
            {"name": "api", "group": "ja.test.users", "dir": d("users/api"), "buildDir": d("users/api/build"),
             "sourceSets": [set("main", vec![d(gson_jar)], vec![])]},
            {"name": "core", "group": "ja.test.users", "dir": d("users/core"), "buildDir": d("users/core/build"),
             "sourceSets": [set("main", vec![d("users/api/build/classes/java/main"), d(gson_jar)], vec![])]}
        ]);
        // core 有一个下载不到的 jar
        let mut users = users;
        users[1]["sourceSets"][0]["classpathFailed"] = true.into();
        let mut caches = Vec::new();
        for (root, model) in [("orders", orders), ("users", users)] {
            let cache = gradle::cache_file(&dir.join(root)).expect("没有可用的缓存目录");
            std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
            std::fs::write(&cache, model.to_string()).unwrap();
            caches.push(cache);
        }
        let options = LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        let loaded = load_projects(&[dir.join("orders"), dir.join("users")], &options);
        let discovered = load_project(&dir, &options);
        assert_eq!(discovered.kind, ProjectKind::Gradle);
        assert_eq!(
            module_deps(&discovered.graph, "orders"),
            module_deps(&loaded.graph, "orders")
        );
        assert_eq!(discovered.graph.modules.len(), loaded.graph.modules.len());
        for cache in caches {
            let _ = std::fs::remove_file(cache);
        }
        let _ = std::fs::remove_dir_all(&dir);
        let graph = &loaded.graph;
        assert_eq!(loaded.kind, ProjectKind::Gradle);
        // 链接上的 api 不算缺
        let [ImportProblem::Unresolved { module, .. }] = &loaded.problems[..] else {
            panic!("{:?}", loaded.problems);
        };
        assert_eq!(graph.modules[module.0 as usize].name, "core");
        // 已发布的 jar 换成模块；没发布的依赖补上模块；被链接模块的依赖传递过来
        assert_eq!(
            module_deps(graph, "orders"),
            ["api", "com.google.code.gson:gson:2.11.0", "core"]
        );
        assert_eq!(
            module_deps(graph, "core"),
            ["api", "com.google.code.gson:gson:2.11.0"]
        );
    }

    /// 工作区根目录下没有构建文件、`settings.gradle` 和 wrapper 在子目录里：子目录就是 Gradle 工程的根
    #[test]
    fn gradle_root_in_a_subdirectory_is_discovered() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-subdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, text) in [
            ("server/settings.gradle", "include 'api', 'core'\n"),
            ("server/build.gradle", ""),
            ("server/api/build.gradle", ""),
            (
                "server/gradle/wrapper/gradle-wrapper.properties",
                "distributionUrl=https\\://services.gradle.org/distributions/gradle-4.10.2-bin.zip\n",
            ),
            ("docs/readme.txt", ""),
        ] {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut roots = Vec::new();
        discover_build_roots(&dir, 4, &[], &mut roots);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(roots, [dir.join("server")]);
    }

    /// `<jdk>` profile 里的模块已经跟着根工程导入，不再为它们运行 Maven；还带着没导入的模块时照旧
    #[test]
    fn maven_runs_once_for_modules_of_jdk_profiles() {
        let dir = std::env::temp_dir().join(format!("ja-jdk-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("jdk/lib/modules", "");
        write("jdk/release", "JAVA_VERSION=\"25.0.1\"\n");
        write(
            "w/pom.xml",
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>\
             <packaging>pom</packaging><profiles><profile><id>new</id>\
             <activation><jdk>[25,)</jdk></activation><modules><module>server</module></modules>\
             </profile></profiles></project>",
        );
        let server = |missing: &str, more: &str| {
            let text = format!(
                "<project><groupId>g</groupId><artifactId>server</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies><dependency><groupId>ja.missing</groupId>\
                 <artifactId>{missing}</artifactId><version>1</version></dependency></dependencies>\
                 {more}</project>"
            );
            write("w/server/pom.xml", &text);
        };
        let options = LoadOptions {
            jdk_home: Some(dir.join("jdk")),
            maven_use_cli: true,
            gradle_allow_run: false,
            ..LoadOptions::default()
        };
        // 和语言服务器一样每次在新的线程里导入
        let import = || {
            let import = || {
                let graph = load_projects(&[dir.join("w")], &options).graph;
                let runs = maven_settings::MAVEN_RUNS.with(|runs| runs.get());
                (graph.modules.len(), runs)
            };
            std::thread::scope(|scope| scope.spawn(import).join().unwrap())
        };
        server("first", "");
        // 下载缺件一次，解析依赖一次
        assert_eq!(import(), (2, 2));
        // 根工程按自己 `.mvn` 里的 profile 选 `server` 的模块，`server` 自己的 `.mvn` 多选了一个
        server(
            "second",
            "<profiles><profile><id>more</id><modules><module>more</module></modules></profile></profiles>",
        );
        write("w/.mvn/maven.config", "");
        write("w/server/.mvn/maven.config", "-Pmore");
        write(
            "w/server/more/pom.xml",
            "<project><groupId>g</groupId><artifactId>more</artifactId><version>1</version></project>",
        );
        let (modules, runs) = import();
        assert!(modules == 3 && runs > 2, "{modules} {runs}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一个依赖写了两遍、都没有版本号：只提示一次。
    #[test]
    fn identical_messages_are_reported_once() {
        let dir = std::env::temp_dir().join(format!("ja-same-message-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dependency = "<dependency><groupId>g</groupId><artifactId>a</artifactId></dependency>";
        std::fs::write(
            dir.join("pom.xml"),
            format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
                 <dependencies>{dependency}{dependency}</dependencies></project>"
            ),
        )
        .unwrap();
        let project = load_project(&dir, &LoadOptions::default());
        let about = |m: &&String| m.contains("g:a ");
        assert_eq!(project.messages.iter().filter(about).count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
