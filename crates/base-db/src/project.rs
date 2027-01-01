//! 与构建系统无关的工程模型。由 `project-model` 从 Maven / Gradle / 手动配置导入后填充。

use std::{
    collections::{BTreeMap, HashSet},
    ops::Bound,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModuleId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LibraryId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceRootKind {
    Main,
    Test,
    /// 注解处理器等生成的主代码。
    Generated,
    /// 注解处理器等生成的测试代码。
    GeneratedTest,
}

impl SourceRootKind {
    pub fn is_test(self) -> bool {
        matches!(self, Self::Test | Self::GeneratedTest)
    }

    pub fn is_generated(self) -> bool {
        matches!(self, Self::Generated | Self::GeneratedTest)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceRoot {
    pub path: PathBuf,
    pub kind: SourceRootKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Compile,
    Provided,
    Runtime,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DependencyTarget {
    Module(ModuleId),
    /// 模块的测试代码（Maven 的 `test-jar` 依赖）
    ModuleTests(ModuleId),
    Library(LibraryId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dependency {
    pub target: DependencyTarget,
    pub scope: Scope,
}

/// 模块的 main 或 test 编译。目录只列构建脚本直接写成路径的。
///
/// 文件只归一个模块，但别的模块也可以编译它（Gradle 的 `compileJava { source "../old/src" }`、
/// `srcDir "../old/src"`，Maven 的 build-helper-maven-plugin）。这里只用来避免把这样的类报成不存在。
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Compilation {
    pub sources: Vec<CompiledDir>,
    /// 类路径上不进 [`ProjectGraph::libraries`] 的目录
    pub class_dirs: Vec<PathBuf>,
    /// `--add-reads` 的 `(模块, 它另外读取的模块)`，后者可以是 `ALL-UNNAMED`。只有 main 的
    pub add_reads: Vec<(String, String)>,
    /// `--add-exports` 的 `(模块/包, 导出给的模块)`。只有 main 的
    pub add_exports: Vec<(String, String)>,
    /// There is no build file, or it could not be read: the class path is not known to be complete
    pub without_build: bool,
}

/// 交给 javac 的一个源码目录。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompiledDir {
    pub path: PathBuf,
    /// 里面的链接到达的目录，和它在这个目录里的位置：文件可能按别的模块的路径加载
    pub links: Vec<(Arc<vfs::LinkedDir>, PathBuf)>,
    /// 文件通过每一个过滤器才参与编译。同一个编译的目录共用过滤器
    pub filters: Vec<Arc<PathFilter>>,
}

/// Gradle 和 maven-compiler-plugin 的 `include` / `exclude`，相对于目录、区分大小写。没有 `include`
/// 时全部包含。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PathFilter {
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

impl CompiledDir {
    /// 目录 `dir`（[`crate::file_dir`] 的形式）里的文件 `name` 由这个目录带进编译时，它相对于这个目录的路径。同一个文件按几个路径加载时结果相同。
    pub fn compiled_as(&self, dir: &str, name: &str) -> Option<String> {
        let slashes = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let relative = |root: &Path, at: &str| {
            let root = slashes(root);
            let root = root.trim_end_matches('/');
            if !crate::dir_is_within(dir, root) {
                return None;
            }
            let path: Vec<&str> = at
                .split('/')
                .chain(dir[root.len()..].split('/'))
                .filter(|s| !s.is_empty())
                .chain([name])
                .collect();
            self.accepts(&path).then(|| path.join("/"))
        };
        relative(&self.path, "").or_else(|| {
            self.links.iter().find_map(|(link, at)| {
                let at = slashes(at);
                link.paths().find_map(|path| relative(path, &at))
            })
        })
    }

    fn accepts(&self, path: &[&str]) -> bool {
        self.filters.iter().all(|filter| {
            (filter.includes.is_empty() || filter.includes.iter().any(|p| pattern_matches(p, path)))
                // 排除一个目录就排除了里面的全部文件
                && !(1..=path.len())
                    .any(|len| filter.excludes.iter().any(|p| pattern_matches(p, &path[..len])))
        })
    }
}

fn pattern_matches(pattern: &str, path: &[&str]) -> bool {
    /// `star` 匹配任意多个元素。只需要回到最近的一个 `star`，不会指数级回溯
    fn matches<P, T>(
        pattern: &[P],
        text: &[T],
        star: impl Fn(&P) -> bool,
        one: impl Fn(&P, &T) -> bool,
    ) -> bool {
        let (mut p, mut t, mut retry) = (0, 0, None);
        while t < text.len() {
            if pattern.get(p).is_some_and(&star) {
                retry = Some((p + 1, t));
                p += 1;
            } else if pattern.get(p).is_some_and(|c| one(c, &text[t])) {
                (p, t) = (p + 1, t + 1);
            } else if let Some((after, from)) = retry {
                retry = Some((after, from + 1));
                (p, t) = (after, from + 1);
            } else {
                return false;
            }
        }
        pattern[p..].iter().all(star)
    }
    let mut parts: Vec<&str> = pattern
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    // `dir/` 就是 `dir/**`
    if pattern.ends_with(['/', '\\']) {
        parts.push("**");
    }
    matches(
        &parts,
        path,
        |part| *part == "**",
        |part, name| {
            let (part, name): (Vec<char>, Vec<char>) =
                (part.chars().collect(), name.chars().collect());
            matches(&part, &name, |c| *c == '*', |c, n| *c == '?' || c == n)
        },
    )
}

/// 见 [`ModuleData::replaced_jars`]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReplacedJar {
    pub jar: Dependency,
    /// 换成的模块
    pub module: ModuleId,
    /// 工作区里的是另一个版本；两边的版本不都知道时为 `None`
    pub other_version: Option<bool>,
    /// 打开了依赖它的模块的每个编辑器窗口都打开着的模块，同一个模块的各项相同；只有一个窗口时为 `None`
    pub window: Option<Arc<[ModuleId]>>,
}

/// `[rules]` as it is written. What it means is known to `ide_diagnostics::rule_problems` and
/// `ide_diagnostics::apply_rules`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Rules {
    /// The `java-analyzer.toml` of the imported project, which does not have to exist
    pub config: PathBuf,
    /// Diagnostic code → severity
    pub levels: std::collections::BTreeMap<String, String>,
    /// `rules` is there but no table
    pub malformed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModuleData {
    pub name: String,
    pub root: PathBuf,
    pub source_roots: Vec<SourceRoot>,
    /// main 和 test 的编译；不知道的部分为空
    pub compilations: [Compilation; 2],
    /// Java 语言级别（8、11、17、21 …）；未知时为 `None`
    pub language_level: Option<u32>,
    /// 测试代码单独设置的语言级别（Maven 的 `testRelease` / `testSource`）；`None` 时与
    /// `language_level` 相同
    pub test_language_level: Option<u32>,
    /// `javac --release N`：只能用 JDK 第 N 版的 API。只设了 `-source` 时为 `None`，
    /// 这时编译用的是 JDK 自身的全部 API
    pub api_release: Option<u32>,
    /// 编译时开启了预览特性（`--enable-preview`）
    pub preview: bool,
    pub dependencies: Vec<Dependency>,
    /// 构建时用的 jar，在 `dependencies` 里换成了工作区里同坐标的模块。
    /// 类型按那个模块的源码解析；这里只用来避免把它没有、jar 里有的类报成不存在（两边的版本都要知道），
    /// 和判断哪些模块可能用到一个类
    pub replaced_jars: Vec<ReplacedJar>,
    /// The jars of the build class path that `dependencies` holds as the module whose build directory
    /// they are in, or not at all. Only for the classes in them that no module compiles, such as a
    /// relocated library, and only where nothing else has the name. An entry may repeat
    pub repackaged_jars: Vec<(PathBuf, Scope)>,
    /// The jar that Maven packages the module into. The modules that depend on this one compile against
    /// it, so they see what a plugin put in: relocated classes, and libraries they do not depend on.
    /// The sources of the module still win over it. It may not exist yet
    pub artifact: Option<PathBuf>,
    /// 编译输出目录（`kind` 为 `Main` 或 `Test`），例如 Maven 的 `target/classes`、
    /// Gradle 的 `build/classes/java/main`。调试器拼运行时类路径时用；目录不一定已经存在
    pub output_dirs: Vec<SourceRoot>,
    /// 源文件编码（Maven 的 `project.build.sourceEncoding`、Gradle 的
    /// `compileJava.options.encoding`），按构建文件里写的原样给出；没有设置时为 `None`
    pub encoding: Option<String>,
    /// Explicit assumed Spring profiles for this application; None means unknown.
    /// A configured empty list uses the standard Spring default profile.
    pub spring_active_profiles: Option<Vec<String>>,
    /// `dependencies` 已经是按构建工具规则解析出的完整传递闭包（Maven 导入：版本仲裁、
    /// exclusion、optional 都处理过，经由依赖模块到达的库和模块也在里面）。这时拼运行时
    /// 类路径不能再展开依赖模块自己的依赖，否则会带进被排除的和 optional 的依赖。
    /// 其他情况为 `false`，依赖模块的依赖要展开：手动配置的模块；Gradle 导入的是编译类路径，
    /// 依赖模块的 `implementation` 依赖不在里面，运行时却需要
    pub transitive_dependencies: bool,
    /// The Gradle source sets, when there are several. `dependencies` has the class paths of all of them
    pub source_sets: Vec<SourceSet>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceSet {
    /// The directories it compiles. Another source set may compile them too
    pub roots: Vec<PathBuf>,
    /// The indices in [`ModuleData::source_sets`] of those whose output directory is on its class path
    pub uses: Vec<u32>,
}

impl ModuleData {
    /// The indices in [`Self::source_sets`] of those that compile the files in `dir`.
    pub fn source_sets_of(&self, dir: &Path) -> Vec<u32> {
        let sets = self.source_sets.iter().enumerate();
        sets.filter(|(_, set)| set.roots.iter().any(|root| dir.starts_with(root)))
            .map(|(idx, _)| idx as u32)
            .collect()
    }

    /// Whether it is built with another version of the module `id`, which it depends on.
    fn uses_other_version(&self, id: ModuleId) -> bool {
        let mut replaced = self.replaced_jars.iter();
        replaced.any(|jar| jar.other_version == Some(true) && jar.module == id)
    }

    pub(crate) fn source_root_candidates(
        &self,
    ) -> impl Iterator<Item = (&Path, bool, &SourceRoot)> {
        self.source_roots.iter().map(|root| {
            let internal = root.path.starts_with(&self.root);
            (root.path.as_path(), internal, root)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LibraryData {
    /// 展示用的名字，通常是 `group:artifact:version`
    pub name: String,
    pub jar: PathBuf,
    pub sources: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JdkInfo {
    pub home: PathBuf,
    /// 特性版本号（8、11、17、21 …）
    pub version: u32,
    /// 完整版本号，和这个 JDK 的 `java.version` 一样（`1.8.0_392`、`17.0.9`、`25-ea`）
    pub java_version: String,
    pub src_zip: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ProjectGraph {
    pub modules: Vec<ModuleData>,
    pub libraries: Vec<LibraryData>,
    pub jdk: Option<JdkInfo>,
    /// Module and source directories, as written and as on disk → the rules of the projects that import them.
    /// Empty when no project has any
    pub rules: BTreeMap<PathBuf, Vec<Arc<Rules>>>,
}

impl ProjectGraph {
    /// What the files in `dir` follow: a directory that was made after the import follows the one around it.
    pub fn rules_of(&self, dir: &Path) -> &[Arc<Rules>] {
        let rules = dir.ancestors().find_map(|dir| self.rules.get(dir));
        rules.map_or(&[], Vec::as_slice)
    }

    pub fn module(&self, id: ModuleId) -> &ModuleData {
        &self.modules[id.0 as usize]
    }

    pub fn library(&self, id: LibraryId) -> &LibraryData {
        &self.libraries[id.0 as usize]
    }

    /// The [output directories](ModuleData::output_dirs) of the sources that the main or test code of
    /// `module` sees, in the order of the class path. Only test code sees the output of tests.
    pub fn outputs_seen_by(&self, module: ModuleId, test: bool) -> impl Iterator<Item = &Path> {
        let user = self.module(module);
        let seen =
            move |dep: &&Dependency| test || !matches!(dep.scope, Scope::Test | Scope::Runtime);
        let dependencies = user.dependencies.iter().filter(seen);
        let dependencies = dependencies.filter_map(move |dep| match dep.target {
            DependencyTarget::Module(id) => (!user.uses_other_version(id)).then_some((id, false)),
            DependencyTarget::ModuleTests(id) => {
                (test && !user.uses_other_version(id)).then_some((id, true))
            }
            DependencyTarget::Library(_) => None,
        });
        let own = [(module, true), (module, false)];
        own.into_iter()
            .skip(!test as usize)
            .chain(dependencies)
            .filter_map(|(id, tests)| Some((self.modules.get(id.0 as usize)?, tests)))
            .flat_map(|(module, tests)| {
                let dirs = module.output_dirs.iter();
                dirs.filter(move |dir| dir.kind.is_test() == tests)
            })
            .map(|dir| dir.path.as_path())
    }

    /// The [artifacts](ModuleData::artifact) of the modules that `module` depends on.
    pub fn artifacts_used_by<'a>(
        &'a self,
        module: &'a ModuleData,
    ) -> impl Iterator<Item = &'a Path> + 'a {
        module.dependencies.iter().filter_map(|d| match d.target {
            DependencyTarget::Module(id) => self.artifact_for(module, id),
            _ => None,
        })
    }

    /// The artifact of `id` for `user`, which depends on it. None when `user` is built with another version.
    pub fn artifact_for(&self, user: &ModuleData, id: ModuleId) -> Option<&Path> {
        if user.uses_other_version(id) {
            return None;
        }
        self.modules.get(id.0 as usize)?.artifact.as_deref()
    }

    /// 几个模块的源码目录里有链接指向同一个目录时，文件只按其中一个路径加载（见
    /// [`vfs::load_sources`]）：在每个模块的编译里记下这个目录。
    pub fn add_linked_dirs(&mut self, linked: &vfs::LinkedDirs) {
        let mut by_path: BTreeMap<&Path, &Arc<vfs::LinkedDir>> = BTreeMap::new();
        for link in linked.shared() {
            by_path.extend(link.paths().map(|path| (path, link)));
        }
        if by_path.is_empty() {
            return;
        }
        let compilations = self.modules.iter_mut().flat_map(|m| &mut m.compilations);
        for dir in compilations.flat_map(|c| &mut c.sources) {
            let mut links = Vec::new();
            let mut added = HashSet::new();
            let mut reached = HashSet::new();
            // 链接到达的目录里也可能有这样的链接；每个目录只展开一次，所以环也会停
            let mut expanded: HashSet<&Path> = HashSet::new();
            let mut pending = vec![(dir.path.as_path(), PathBuf::new())];
            while let Some((base, at)) = pending.pop() {
                if !expanded.insert(base) {
                    continue;
                }
                let inside = by_path
                    .range::<Path, _>((Bound::Included(base), Bound::Unbounded))
                    .take_while(|(path, _)| path.starts_with(base));
                for (path, link) in inside {
                    let at = at.join(path.strip_prefix(base).unwrap_or(path));
                    if added.insert((Arc::as_ptr(link), at.clone())) {
                        if reached.insert(Arc::as_ptr(link)) {
                            pending.extend(link.paths().map(|path| (path, at.clone())));
                        }
                        links.push((Arc::clone(link), at));
                    }
                }
            }
            dir.links = links;
        }
    }

    /// 路径落在哪个模块的哪个源码根下。模块的内部根优先于其他模块的外部根。
    /// 同级时取最深的根，深度相同则取第一个。
    pub fn source_root_of(&self, path: &Path) -> Option<(ModuleId, &SourceRoot)> {
        vfs::select_source_root(
            path,
            self.modules.iter().enumerate().flat_map(|(index, module)| {
                module
                    .source_root_candidates()
                    .map(move |(path, internal, root)| {
                        (path, internal, (ModuleId(index as u32), root))
                    })
            }),
        )
    }

    /// 给很多文件找源码根时用，结果同 [`Self::source_root_of`]。
    pub fn source_root_index(&self) -> vfs::SourceRootIndex<(ModuleId, SourceRootKind)> {
        vfs::SourceRootIndex::new(self.modules.iter().enumerate().flat_map(|(index, module)| {
            module
                .source_root_candidates()
                .map(move |(path, internal, root)| {
                    (
                        path.to_path_buf(),
                        internal,
                        (ModuleId(index as u32), root.kind),
                    )
                })
        }))
    }

    pub fn all_source_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = self
            .modules
            .iter()
            .flat_map(|m| m.source_roots.iter().map(|r| r.path.clone()))
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    /// 每个源码根、它是否位于声明模块内，以及该模块声明的源文件编码。
    pub fn source_root_encodings(
        &self,
    ) -> impl Iterator<Item = (PathBuf, bool, Option<&str>)> + '_ {
        self.modules.iter().flat_map(|module| {
            module.source_root_candidates().map(|(path, internal, _)| {
                (path.to_path_buf(), internal, module.encoding.as_deref())
            })
        })
    }

    /// `modules` 选中的模块里用到的最高语言级别，用作不属于任何模块的文件的默认。
    pub fn max_language_level(&self, modules: impl Fn(ModuleId) -> bool) -> Option<u32> {
        self.modules
            .iter()
            .enumerate()
            .filter(|(idx, _)| modules(ModuleId(*idx as u32)))
            .flat_map(|(_, m)| [m.language_level, m.test_language_level])
            .flatten()
            .max()
    }

    /// 限制 JDK API 的版本：所有模块都用 `--release` 编译时取其中最高的；
    /// 有模块没限制时不限制。
    pub fn api_release(&self) -> Option<u32> {
        let mut max = None;
        for module in &self.modules {
            let release = module.api_release?;
            max = max.max(Some(release));
        }
        max
    }

    /// 按库名找它的源码包。
    pub fn library_by_jar(&self, jar: &Path) -> Option<&LibraryData> {
        self.libraries.iter().find(|lib| lib.jar == jar)
    }

    /// 容器（jar、JDK 镜像）的源码包：库自己配的；JDK 里的类用 JDK 的 `src.zip`。
    pub fn sources_of(&self, container: &Path) -> Option<PathBuf> {
        if let Some(library) = self.library_by_jar(container) {
            return library.sources.clone();
        }
        let jdk = self.jdk.as_ref()?;
        container
            .starts_with(&jdk.home)
            .then(|| jdk.src_zip.clone())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_dir_applies_gradle_patterns() {
        let compiles = |includes: &[&str], excludes: &[&str], dir: &str, name: &str| {
            let strings = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
            CompiledDir {
                path: "/old/src".into(),
                links: Vec::new(),
                filters: vec![Arc::new(PathFilter {
                    includes: strings(includes),
                    excludes: strings(excludes),
                })],
            }
            .compiled_as(dir, name)
            .is_some()
        };
        assert!(compiles(&[], &[], "/old/src/demo", "A.java"));
        assert!(!compiles(&[], &[], "/old/src2/demo", "A.java"));
        assert!(compiles(&["**/*.java"], &[], "/old/src", "A.java"));
        assert!(compiles(&["demo/"], &[], "/old/src/demo/a", "A.java"));
        assert!(!compiles(
            &["demo/*.java"],
            &[],
            "/old/src/demo/a",
            "A.java"
        ));
        assert!(!compiles(&["demo"], &[], "/old/src/demo", "A.java"));
        assert!(!compiles(&[], &["demo"], "/old/src/demo/a", "A.java"));
        assert!(!compiles(&[], &["**/A?.java"], "/old/src/demo", "Ab.java"));
        assert!(compiles(&[], &["**/a.java"], "/old/src/demo", "A.java"));
        assert!(compiles(
            &["**/demo/**/b/*"],
            &[],
            "/old/src/demo/a/b/b",
            "A.java"
        ));
        let stars = format!("**/{}B.java", "*".repeat(40));
        assert!(!compiles(
            &[&stars],
            &[],
            "/old/src/demo",
            &format!("{}.java", "a".repeat(200))
        ));
    }
}
