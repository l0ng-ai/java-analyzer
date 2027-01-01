//! Maven 工程导入：直接解析 POM，在本地仓库里解析依赖。
//!
//! 实现的部分：父 POM 继承、属性插值、`dependencyManagement`、BOM import、scope、
//! exclusion、最近者优先的版本仲裁、构件 relocation、profile（`activeByDefault`，以及按 JDK 版本、
//! 操作系统、属性、文件是否存在激活的）、`.mvn/maven.config` 里 `-D` 定义的属性和 `-P` 激活的 profile、
//! `settings.xml` 的 `<activeProfiles>`、多模块 reactor。
//!
//! 本地仓库缺的构件交给 `mvn` 下载（见 [`import`]）。
//!
//! 没有实现的部分（遇到时依赖会缺失，由调用方决定是否回退到 `mvn` 命令行）：
//! 版本区间的完整语义、`settings.xml` 自己定义的 profile、改变源码目录的插件。

mod range_graph;

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::VecDeque,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use base_db::{
    Compilation, CompiledDir, Dependency, DependencyTarget, LibraryData, LibraryId, ModuleData,
    ModuleId, PathFilter, Scope, SourceRoot, SourceRootKind,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    inputs::{self, Inputs, Probe},
    jdk::parse_feature_version,
    maven_output::reported_error,
    maven_settings::{
        maven_cancelled, maven_command, maven_in_background, maven_wrapper, resolved_setup,
        run_maven, run_maven_for_output, run_maven_for_reason, settings_profiles,
        settings_with_repositories, MavenCancel, ResolvedSetup, SettingsProfiles,
    },
    xml::{self, XmlNode},
    Missing, ModuleLink,
};

#[derive(Default, Clone, Debug)]
pub struct MavenImport {
    pub modules: Vec<ModuleData>,
    pub libraries: Vec<LibraryData>,
    pub messages: Vec<String>,
    /// 本地仓库里找不到的依赖构件（多个工作区根合并时，可能是另一个根里的模块）
    pub unresolved: Vec<crate::UnresolvedDep>,
    /// maven-toolchains-plugin 要求的 JDK 版本（`<toolchains><jdk><version>`），多个模块取最高的
    pub toolchain_jdk: Option<u32>,
    /// 模块目录 → 模块自己的版本
    pub versions: FxHashMap<PathBuf, String>,
    pub(crate) notes: MavenNotes,
    /// 各模块在 `unresolved` 之外缺的东西，写成给用户看的样子
    pub(crate) incomplete: Vec<Missing>,
    /// 读不了的模块：reactor 里列出的没有编号
    pub(crate) unread_modules: Vec<(Option<ModuleId>, PathBuf)>,
    /// 这次导入里 Maven 失败的原因
    pub(crate) failure: Option<String>,
    /// 模块的依赖库的 POM 继承或导入了本地仓库里没有的 POM。Maven 也找不到时只是跳过，所以只有没能运行
    /// Maven 去下载时才算进 `incomplete`
    library_poms: Vec<(ModuleId, String)>,
    facts: CombineFacts,
}

/// 缺的构件和失败的 Maven 运行：同一次导入的所有工程合起来各提示一条。
#[derive(Debug, Default, Clone)]
pub(crate) struct MavenNotes {
    /// 本地仓库里没有的构件
    pub(crate) missing: Vec<String>,
    /// Maven 没有给出依赖的模块
    pub(crate) failed: Vec<String>,
    /// Maven 说的失败原因
    pub(crate) reasons: Vec<String>,
}

impl MavenNotes {
    /// 提示里最多列几个构件、几个模块、几个原因
    const ARTIFACTS: usize = 10;
    const MODULES: usize = 5;
    const REASONS: usize = 3;

    pub(crate) fn merge(&mut self, other: MavenNotes) {
        self.missing.extend(other.missing);
        self.failed.extend(other.failed);
        self.reasons.extend(other.reasons);
    }

    pub(crate) fn into_messages(self) -> Vec<String> {
        let mut messages = Vec::new();
        let missing = distinct(self.missing);
        if missing.len() > Self::ARTIFACTS {
            tracing::info!("本地仓库里没有：{}", missing.join("、"));
        }
        match missing.as_slice() {
            [] => {}
            [key] => messages.push(base_db::tr!(
                "本地仓库里没有 {key}",
                "{key} is not in the local repository"
            )),
            _ => messages.push(base_db::tr!(
                "本地仓库里没有这 {} 个依赖：\n{}",
                "{} dependencies are not in the local repository:\n{}",
                missing.len(),
                shortened(&missing, Self::ARTIFACTS, "\n")
            )),
        }
        let failed = distinct(self.failed);
        if failed.len() > Self::MODULES {
            tracing::info!("调用 mvn 解析依赖失败的模块：{}", failed.join("、"));
        }
        if !failed.is_empty() {
            let mut message = base_db::tr!(
                "调用 mvn 解析 {} 的依赖失败",
                "Running mvn to resolve the dependencies of {} failed",
                shortened(&failed, Self::MODULES, ", ")
            );
            let reasons = distinct(self.reasons);
            if !reasons.is_empty() {
                message.push_str(":\n");
                message.push_str(&shortened(&reasons, Self::REASONS, "\n"));
            }
            messages.push(message);
        }
        messages
    }
}

/// 去掉重复的，保持顺序。
pub(crate) fn distinct(mut items: Vec<String>) -> Vec<String> {
    let mut seen = FxHashSet::default();
    items.retain(|item| seen.insert(item.clone()));
    items
}

fn shortened(items: &[String], limit: usize, separator: &str) -> String {
    let mut text = items[..items.len().min(limit)].join(separator);
    if items.len() > limit {
        text.push_str(separator);
        text.push_str(&base_db::tr!(
            "……还有 {} 个",
            "… and {} more",
            items.len() - limit
        ));
    }
    text
}

/// 判断一个工程能不能和别的工程合并运行 `dependency:list` 要用的事实（见 [`can_share_run`]）。
#[derive(Default, Clone, Debug)]
struct CombineFacts {
    /// 有缺件的模块
    incomplete_modules: Vec<IncompleteModule>,
    /// 从本地仓库读的依赖，和要到那里找的父 POM、BOM
    repository_modules: FxHashSet<Coord>,
    /// 有找不到的父 POM 或 BOM
    unreadable: bool,
    /// What a dependency requires in an exact version, which Maven then uses everywhere
    hard: FxHashSet<Coord>,
    /// 各模块的 POM 和它们继承的父 POM
    files: FxHashSet<PathBuf>,
    /// The parent POMs and BOMs taken from another project, which Maven itself does not find
    other_parents: FxHashSet<MissingArtifact>,
}

#[derive(Clone, Debug)]
struct IncompleteModule {
    dir: PathBuf,
    /// `group:artifact`
    name: String,
    /// 缺件里它直接声明的那些
    direct: Vec<MissingArtifact>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Coord {
    pub(crate) group: String,
    pub(crate) artifact: String,
}

#[derive(Clone, Debug, Default)]
struct RawDep {
    group: String,
    artifact: String,
    version: Option<String>,
    scope: Option<String>,
    kind: Option<String>,
    classifier: Option<String>,
    /// 原文：可能写成属性（`<optional>${foo.optional}</optional>`），插值之后再判断
    optional: Option<String>,
    exclusions: Vec<Coord>,
    /// `system` scope 的 `<systemPath>`
    system_path: Option<String>,
    /// 有一项的值和 Maven 读到的不一样，见 [`XmlNode::odd_space`]
    odd_space: bool,
}

impl RawDep {
    /// POM 里写的坐标：没有插值，写了但为空的 type、classifier 和没写的不同。
    fn raw_key(&self) -> ManagedKey {
        (
            self.group.clone(),
            self.artifact.clone(),
            self.kind.clone().unwrap_or_else(|| "jar".to_owned()),
            self.classifier.clone(),
        )
    }

    fn managed_key(&self) -> ManagedKey {
        let (group, artifact, mut kind, classifier) = self.raw_key();
        if kind.is_empty() {
            kind = "jar".to_owned();
        }
        (group, artifact, kind, classifier.filter(|c| !c.is_empty()))
    }

    fn coord(&self) -> Coord {
        Coord {
            group: self.group.clone(),
            artifact: self.artifact.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RawParent {
    group: String,
    artifact: String,
    version: String,
    relative_path: Option<String>,
    /// Maven 4 may fill an omitted parent version from the local model,
    /// including an interpolated CI-friendly version.
    version_inferred: bool,
}

/// `<distributionManagement><relocation>`：构件已经搬到别的坐标，Maven 解析时改按新坐标找。
/// 没写的项沿用原来的坐标。
#[derive(Clone, Debug, Default)]
struct RawRelocation {
    group: Option<String>,
    artifact: Option<String>,
    version: Option<String>,
}

/// build-helper-maven-plugin 的一个 execution。
#[derive(Clone, Debug)]
struct AddedSources {
    id: String,
    /// 编译 main、test 之前一定会加进去的目录（未插值）；写法不能确定时为 `None`
    dirs: Option<[Vec<String>; 2]>,
}

/// A plugin declaration, kept separate from its executions so that a
/// plugin-level configuration cannot accidentally be applied across POMs.
#[derive(Clone, Debug)]
struct AddedSourcePlugin {
    has_config: bool,
    simple_config: bool,
    executions: Vec<AddedSources>,
}

/// maven-compiler-plugin 编译源码目录里的哪些文件。
#[derive(Clone, Debug, Default, PartialEq)]
enum CompileFilter {
    #[default]
    All,
    /// 未插值
    Matching(PathFilter),
    /// A standard lifecycle execution with known filters (or no filters).
    /// Requires exactly one compiler declaration in the effective model.
    DefaultExecution(Option<PathFilter>),
    /// 有多处配置要合并，或者写法不能确定
    Unclear,
}

impl CompileFilter {
    fn merge(&mut self, other: &CompileFilter) {
        if *self == CompileFilter::All {
            *self = other.clone();
        } else if *other != CompileFilter::All && self != other {
            *self = CompileFilter::Unclear;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RawPom {
    parent: Option<RawParent>,
    group: Option<String>,
    artifact: String,
    version: Option<String>,
    /// `<prerequisites><maven>`（原文；有 `<prerequisites>` 时默认 2.0）
    prerequisites_maven: Option<String>,
    properties: Vec<(String, String)>,
    modules: Vec<String>,
    /// Maven 4 的 `<subprojects>`：读完 profile 后非空就取代 `modules`
    subprojects: Vec<String>,
    deps: Vec<RawDep>,
    /// 激活的 profile 里也声明了依赖，已经并进 `deps`
    profile_deps: bool,
    /// `<activation>` 里别的条件都满足、只看 `<file>` 决定是否激活的那些 profile 的 `<file>`
    file_conditions: Vec<FileCondition>,
    managed: Vec<RawDep>,
    source_dir: Option<String>,
    test_source_dir: Option<String>,
    /// build-helper-maven-plugin 的 add-source / add-test-source 额外源码目录（未插值）
    extra_sources: Vec<String>,
    extra_test_sources: Vec<String>,
    /// 上面两项里能确定生效的，见 [`added_sources`]
    added_sources: Vec<AddedSourcePlugin>,
    /// main 和 test 各编译哪些文件
    compile_filters: [CompileFilter; 2],
    compiler_declarations: usize,
    compiler_lifecycle_unclear: bool,
    /// `<build>` 里的 `directory`、`outputDirectory`、`testOutputDirectory`
    build_dir: Option<String>,
    output_dir: Option<String>,
    test_output_dir: Option<String>,
    compiler_level: Option<String>,
    /// maven-compiler-plugin 的 `<release>`
    compiler_release: Option<String>,
    /// 测试代码的 `<testRelease>`，没有时取 `<testSource>`
    compiler_test_level: Option<String>,
    /// maven-compiler-plugin 的 `<testRelease>`
    compiler_test_release: Option<String>,
    /// maven-compiler-plugin 开了预览特性（`<enablePreview>` 或 `--enable-preview`）
    compiler_preview: Option<bool>,
    /// 编译主代码的参数：maven-compiler-plugin 插件级的和 `default-compile` 的，未插值
    main_compiler_args: Vec<String>,
    /// maven-compiler-plugin 的 `<encoding>`
    compiler_encoding: Option<String>,
    /// maven-toolchains-plugin 的 `<toolchains><jdk><version>`（原文，可能是区间或属性）
    toolchain_jdk: Option<String>,
    /// `<build><plugins>` 里有编译 `src/main/groovy` 的插件（GMavenPlus，或用 groovy-eclipse-compiler
    /// 的 maven-compiler-plugin）：那里的 Java 文件和 Groovy 一起编译
    groovy_sources: bool,
    /// `<repositories>` 里的远程仓库：(id, url)
    repositories: Vec<(String, String)>,
    /// `<distributionManagement><relocation>`
    relocation: Option<RawRelocation>,
    /// `<packaging>`
    packaging: Option<String>,
}

impl RawPom {
    /// 聚合工程：有 `<modules>` 或 packaging 是 `pom`
    fn is_aggregator(&self) -> bool {
        !self.modules.is_empty() || self.packaging.as_deref() == Some("pom")
    }
}

fn text(node: &XmlNode, name: &str) -> Option<String> {
    node.child_text(name).map(str::to_owned)
}

fn read_dep(node: &XmlNode) -> Option<RawDep> {
    Some(RawDep {
        group: text(node, "groupId")?,
        artifact: text(node, "artifactId")?,
        version: text(node, "version"),
        scope: text(node, "scope"),
        kind: node.child("type").map(|n| n.text.clone()),
        classifier: node.child("classifier").map(|n| n.text.clone()),
        optional: text(node, "optional"),
        system_path: text(node, "systemPath"),
        odd_space: node.children.iter().any(|n| n.odd_space),
        exclusions: node
            .child("exclusions")
            .map(|e| {
                e.children_named("exclusion")
                    .filter_map(|x| {
                        Some(Coord {
                            group: text(x, "groupId")?,
                            artifact: text(x, "artifactId")?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// 读取 `<project>` 或 `<profile>` 里通用的那几节。
fn read_common(node: &XmlNode, pom: &mut RawPom) {
    if let Some(properties) = node.child("properties") {
        for prop in &properties.children {
            pom.properties.push((prop.name.clone(), prop.text.clone()));
        }
    }
    if let Some(modules) = node.child("modules") {
        pom.modules
            .extend(modules.children_named("module").map(|m| m.text.clone()));
    }
    if let Some(subprojects) = node.child("subprojects") {
        pom.subprojects.extend(
            subprojects
                .children_named("subproject")
                .map(|m| m.text.clone()),
        );
    }
    if let Some(deps) = node.child("dependencies") {
        pom.deps
            .extend(deps.children_named("dependency").filter_map(read_dep));
    }
    if let Some(deps) = node.path(&["dependencyManagement", "dependencies"]) {
        pom.managed
            .extend(deps.children_named("dependency").filter_map(read_dep));
    }
    if let Some(repositories) = node.child("repositories") {
        pom.repositories.extend(
            repositories
                .children_named("repository")
                .filter_map(|r| Some((text(r, "id")?, text(r, "url")?))),
        );
    }
    if let Some(build) = node.child("build") {
        pom.compiler_lifecycle_unclear |= build.child("extensions").is_some();
        if let Some(dir) = text(build, "sourceDirectory") {
            pom.source_dir = Some(dir);
        }
        if let Some(dir) = text(build, "testSourceDirectory") {
            pom.test_source_dir = Some(dir);
        }
        if let Some(dir) = text(build, "directory") {
            pom.build_dir = Some(dir);
        }
        if let Some(dir) = text(build, "outputDirectory") {
            pom.output_dir = Some(dir);
        }
        if let Some(dir) = text(build, "testOutputDirectory") {
            pom.test_output_dir = Some(dir);
        }
        if let Some(plugins) = build.child("plugins") {
            pom.groovy_sources |= plugins.children_named("plugin").any(|plugin| {
                plugin.child_text("artifactId") == Some("gmavenplus-plugin")
                    || plugin
                        .path(&["configuration", "compilerId"])
                        .map(|id| id.text.as_str())
                        == Some("groovy-eclipse-compiler")
            });
        }
        // Maven 4 的 `<sources>` 取代 `<sourceDirectory>`
        if build.child("sources").is_some() {
            pom.compile_filters = [CompileFilter::Unclear, CompileFilter::Unclear];
        }
        let plugin_lists = [
            (build.child("plugins"), false),
            (build.path(&["pluginManagement", "plugins"]), true),
        ];
        for (plugins, managed) in plugin_lists {
            for plugin in plugins.into_iter().flat_map(|p| p.children_named("plugin")) {
                pom.compiler_lifecycle_unclear |= plugin
                    .child("extensions")
                    .is_some_and(|node| node.text != "false");
                match plugin.child_text("artifactId") {
                    Some("maven-compiler-plugin") => {
                        pom.compiler_declarations = pom.compiler_declarations.saturating_add(1);
                        for (all, own) in
                            pom.compile_filters.iter_mut().zip(compile_filters(plugin))
                        {
                            all.merge(&own);
                        }
                        pom.main_compiler_args.extend(main_compiler_args(plugin));
                    }
                    Some("maven-toolchains-plugin") => {
                        if let Some(version) = toolchain_jdk_version(plugin) {
                            pom.toolchain_jdk = Some(version);
                        }
                        continue;
                    }
                    Some("build-helper-maven-plugin") => {
                        let (extra, extra_test) = build_helper_sources(plugin);
                        pom.extra_sources.extend(extra);
                        pom.extra_test_sources.extend(extra_test);
                        pom.added_sources.push(added_sources(plugin, managed));
                        continue;
                    }
                    _ => continue,
                }
                if let Some(config) = plugin.child("configuration") {
                    let release = text(config, "release");
                    let level = release.clone().or_else(|| text(config, "source"));
                    if level.is_some() {
                        pom.compiler_level = level;
                    }
                    if release.is_some() {
                        pom.compiler_release = release;
                    }
                    let test_release = text(config, "testRelease");
                    let test_level = test_release.clone().or_else(|| text(config, "testSource"));
                    if test_level.is_some() {
                        pom.compiler_test_level = test_level;
                    }
                    if test_release.is_some() {
                        pom.compiler_test_release = test_release;
                    }
                    let enable_preview = config.child_text("enablePreview") == Some("true");
                    let preview_arg = config.child("compilerArgs").is_some_and(|args| {
                        args.children.iter().any(|a| a.text == "--enable-preview")
                    }) || config.child_text("compilerArgument")
                        == Some("--enable-preview");
                    if enable_preview || preview_arg {
                        pom.compiler_preview = Some(true);
                    }
                    if let Some(encoding) = text(config, "encoding") {
                        pom.compiler_encoding = Some(encoding);
                    }
                }
            }
        }
    }
}

/// build-helper-maven-plugin 的 `add-source` / `add-test-source` execution 配置的源码目录。
/// Maven 运行插件时才把这些目录加入编译，静态导入不执行插件，只能直接读 `<executions>`。
fn build_helper_sources(plugin: &XmlNode) -> (Vec<String>, Vec<String>) {
    let mut main = Vec::new();
    let mut test = Vec::new();
    let Some(executions) = plugin.child("executions") else {
        return (main, test);
    };
    for execution in executions.children_named("execution") {
        if execution.child_text("phase") == Some("none") {
            continue;
        }
        let goals: Vec<&str> = execution
            .child("goals")
            .map(|g| g.children_named("goal").map(|n| n.text.as_str()).collect())
            .unwrap_or_default();
        let add_main = goals.contains(&"add-source");
        let add_test = goals.contains(&"add-test-source");
        if !add_main && !add_test {
            continue;
        }
        let config = execution
            .child("configuration")
            .or_else(|| plugin.child("configuration"));
        let Some(config) = config else { continue };
        if config.child_text("skip") == Some("true") {
            continue;
        }
        let Some(sources) = config.child("sources") else {
            continue;
        };
        let entries: Vec<String> = sources
            .children_named("source")
            .filter(|s| !s.text.is_empty())
            .map(|s| s.text.clone())
            .collect();
        if add_main {
            main.extend(entries.iter().cloned());
        }
        if add_test {
            test.extend(entries);
        }
    }
    (main, test)
}

/// 和 [`build_helper_sources`] 读的是同一个插件，但只认一定在编译之前生效的写法；`managed`：写在
/// `<pluginManagement>` 里，不一定运行。
fn added_sources(plugin: &XmlNode, managed: bool) -> AddedSourcePlugin {
    const BEFORE_COMPILE: &[&str] = &[
        "validate",
        "initialize",
        "generate-sources",
        "process-sources",
        "generate-resources",
        "process-resources",
    ];
    const BEFORE_TEST_COMPILE: &[&str] = &[
        "compile",
        "process-classes",
        "generate-test-sources",
        "process-test-sources",
        "generate-test-resources",
        "process-test-resources",
    ];
    let inherited = |node: &XmlNode| !node.child("inherited").is_some_and(|n| n.text != "true");
    let plugin_config = plugin.child("configuration");
    let executions = || {
        plugin
            .child("executions")
            .into_iter()
            .flat_map(|e| e.children_named("execution"))
    };
    // Only the real plugin's sources-only configuration, applied as-is to
    // each execution. Leave configuration merging and custom plugin behavior
    // to Maven; in particular do not combine plugin and execution configs.
    let simple_config = plugin.child_text("groupId") == Some("org.codehaus.mojo")
        && plugin.child("dependencies").is_none()
        && plugin.child("extensions").is_none()
        && plugin_config.is_some_and(simple_plugin_sources)
        && executions().all(|e| {
            e.child("configuration").is_none()
                && e.child("goals").is_some_and(|goals| {
                    goals
                        .children_named("goal")
                        .all(|goal| matches!(goal.text.as_str(), "add-source" | "add-test-source"))
                })
        });
    let read = |execution: &XmlNode| {
        let config = if plugin_config.is_some() {
            if !simple_config {
                return None;
            }
            plugin_config?
        } else {
            execution.child("configuration")?
        };
        let only_sources = config.children.iter().all(|c| c.name == "sources");
        if managed || !inherited(plugin) || !inherited(execution) || !only_sources {
            return None;
        }
        let goals = execution.child("goals")?;
        let has_goal = |name: &str| goals.children_named("goal").any(|goal| goal.text == name);
        // 空的 `<phase/>` 和 `none` 一样不运行
        let phase = execution.child("phase").map(|phase| phase.text.as_str());
        let dirs = |goal: &str, phases: &[&[&str]]| -> Option<Vec<String>> {
            if !has_goal(goal) {
                return Some(Vec::new());
            }
            if !phase.is_none_or(|phase| phases.iter().any(|p| p.contains(&phase))) {
                return None;
            }
            let sources = config.child("sources")?.children_named("source");
            let sources = sources.map(|source| source.text.clone());
            Some(sources.filter(|source| !source.is_empty()).collect())
        };
        Some([
            dirs("add-source", &[BEFORE_COMPILE])?,
            dirs("add-test-source", &[BEFORE_COMPILE, BEFORE_TEST_COMPILE])?,
        ])
    };
    AddedSourcePlugin {
        has_config: plugin_config.is_some(),
        simple_config,
        executions: executions()
            .map(|execution| AddedSources {
                id: text(execution, "id").unwrap_or_else(|| "default".to_owned()),
                dirs: read(execution),
            })
            .collect(),
    }
}

/// A plugin-level configuration can be treated as an execution configuration
/// only when it is exactly a sources list, without merge attributes, other
/// parameters or nested expressions that need a Maven model builder.
fn simple_plugin_sources(config: &XmlNode) -> bool {
    if !config.attrs.is_empty()
        || !config.text.is_empty()
        || config.odd_space
        || config.children.len() != 1
    {
        return false;
    }
    let Some(sources) = config.child("sources") else {
        return false;
    };
    sources.attrs.is_empty()
        && sources.text.is_empty()
        && !sources.odd_space
        && sources.children.iter().all(|source| {
            source.name == "source"
                && source.attrs.is_empty()
                && source.children.is_empty()
                && !source.odd_space
                && !source.text.is_empty()
        })
}

/// maven-compiler-plugin 插件级的和 `default-compile` 的 `<compilerArgs>`、`<compilerArgument>`。
fn main_compiler_args(plugin: &XmlNode) -> Vec<String> {
    let executions = plugin.child("executions").into_iter();
    let default_compile = executions
        .flat_map(|e| e.children_named("execution"))
        .filter(|execution| execution.child_text("id") == Some("default-compile"));
    std::iter::once(plugin)
        .chain(default_compile)
        .filter_map(|node| node.child("configuration"))
        .flat_map(|config| {
            let list = config.child("compilerArgs").into_iter();
            list.flat_map(|list| &list.children)
                .chain(config.child("compilerArgument"))
        })
        .map(|arg| arg.text.clone())
        .collect()
}

/// maven-compiler-plugin 的 main、test 编译各用哪些 `<includes>` / `<excludes>`。
fn compile_filters(plugin: &XmlNode) -> [CompileFilter; 2] {
    let executions = plugin.child("executions").into_iter();
    let mut executions = executions.flat_map(|e| e.children_named("execution"));
    let names = [["includes", "excludes"], ["testIncludes", "testExcludes"]];
    let configures = |config: &XmlNode, name: &str| config.child(name).is_some();
    let unclear = executions.any(|execution| {
        let phase = execution.child("phase");
        phase.is_some_and(|phase| matches!(phase.text.as_str(), "" | "none"))
            || execution.child("configuration").is_some_and(|config| {
                let mut names = names.iter().flatten().chain(&["compileSourceRoots"]);
                names.any(|name| configures(config, name))
            })
    });
    let config = plugin.child("configuration");
    if unclear || config.is_some_and(|config| configures(config, "compileSourceRoots")) {
        return default_execution_filters(plugin)
            .unwrap_or([CompileFilter::Unclear, CompileFilter::Unclear]);
    }
    names.map(|[includes, excludes]| {
        let patterns = |name: &str| -> Option<Vec<String>> {
            let Some(list) = config.and_then(|config| config.child(name)) else {
                return Some(Vec::new());
            };
            let patterns: Vec<String> = list.children.iter().map(|p| p.text.clone()).collect();
            (!patterns.is_empty() && patterns.iter().all(|p| !p.is_empty())).then_some(patterns)
        };
        match (patterns(includes), patterns(excludes)) {
            (Some(includes), Some(excludes)) if includes.is_empty() && excludes.is_empty() => {
                CompileFilter::All
            }
            (Some(includes), Some(excludes)) => {
                CompileFilter::Matching(PathFilter { includes, excludes })
            }
            _ => CompileFilter::Unclear,
        }
    })
}

/// One declaration of the real compiler plugin may configure the standard
/// lifecycle executions. The default IDs will be populated by Maven even if
/// their phases or goals are omitted. Do not combine execution configuration
/// from distinct declarations, arbitrary executions, or plugin-level filters.
fn default_execution_filters(plugin: &XmlNode) -> Option<[CompileFilter; 2]> {
    fn plain(node: &XmlNode) -> bool {
        node.attrs.is_empty() && !node.odd_space
    }
    fn scalar(node: &XmlNode) -> bool {
        plain(node) && node.children.is_empty() && !node.text.is_empty()
    }
    fn container(node: &XmlNode) -> bool {
        plain(node) && node.text.is_empty()
    }
    fn unique_children(node: &XmlNode, allowed: &[&str]) -> bool {
        let mut seen = FxHashSet::default();
        container(node)
            && node.children.iter().all(|child| {
                allowed.contains(&child.name.as_str()) && seen.insert(child.name.as_str())
            })
    }
    const SCALARS: &[&str] = &[
        "source",
        "target",
        "release",
        "encoding",
        "testSource",
        "testTarget",
        "testRelease",
    ];
    let valid_scalar = |node: &XmlNode| SCALARS.contains(&node.name.as_str()) && scalar(node);
    if !unique_children(
        plugin,
        &[
            "groupId",
            "artifactId",
            "version",
            "inherited",
            "configuration",
            "executions",
        ],
    ) || plugin
        .child("groupId")
        .is_some_and(|node| !scalar(node) || node.text != "org.apache.maven.plugins")
        || plugin
            .child("inherited")
            .is_some_and(|node| !scalar(node) || node.text != "true")
        || plugin.child("version").is_some_and(|node| {
            !scalar(node)
                || !node.text.starts_with("3.")
                || !node
                    .text
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return None;
    }
    if let Some(config) = plugin.child("configuration") {
        if !unique_children(config, SCALARS) || !config.children.iter().all(valid_scalar) {
            return None;
        }
    }

    let executions = plugin.child("executions")?;
    if !container(executions) {
        return None;
    }
    let mut filters: [Option<PathFilter>; 2] = [None, None];
    let mut seen = [false; 2];
    for execution in &executions.children {
        if execution.name != "execution"
            || !unique_children(
                execution,
                &["id", "phase", "goals", "configuration", "inherited"],
            )
            || execution
                .child("inherited")
                .is_some_and(|node| !scalar(node) || node.text != "true")
        {
            return None;
        }
        let id = execution.child("id").filter(|node| scalar(node))?;
        let (set, phase, goal, includes, excludes, include, exclude) = match id.text.as_str() {
            "default-compile" => (
                0, "compile", "compile", "includes", "excludes", "include", "exclude",
            ),
            "default-testCompile" => (
                1,
                "test-compile",
                "testCompile",
                "testIncludes",
                "testExcludes",
                "testInclude",
                "testExclude",
            ),
            _ => return None,
        };
        if std::mem::replace(&mut seen[set], true)
            || execution
                .child("phase")
                .is_some_and(|node| !scalar(node) || node.text != phase)
        {
            return None;
        }
        if let Some(goals) = execution.child("goals") {
            if !container(goals)
                || !matches!(goals.children.as_slice(), [one] if one.name == "goal" && scalar(one) && one.text == goal)
            {
                return None;
            }
        }
        let Some(config) = execution.child("configuration") else {
            continue;
        };
        let mut allowed = SCALARS.to_vec();
        allowed.extend([includes, excludes]);
        if !unique_children(config, &allowed) {
            return None;
        }
        let patterns = |name: &str, element: &str| -> Option<Vec<String>> {
            let Some(list) = config.child(name) else {
                return Some(Vec::new());
            };
            if !container(list) || list.children.is_empty() {
                return None;
            }
            list.children
                .iter()
                .map(|node| (node.name == element && scalar(node)).then(|| node.text.clone()))
                .collect()
        };
        let includes = patterns(includes, include)?;
        let excludes = patterns(excludes, exclude)?;
        if !config
            .children
            .iter()
            .filter(|node| SCALARS.contains(&node.name.as_str()))
            .all(valid_scalar)
        {
            return None;
        }
        if !includes.is_empty() || !excludes.is_empty() {
            filters[set] = Some(PathFilter { includes, excludes });
        }
    }
    filters
        .iter()
        .any(Option::is_some)
        .then(|| filters.map(CompileFilter::DefaultExecution))
}

/// maven-toolchains-plugin 配置里的 JDK 版本：插件级的 `<configuration>` 或某个 execution 的。
fn toolchain_jdk_version(plugin: &XmlNode) -> Option<String> {
    let executions = plugin
        .child("executions")
        .into_iter()
        .flat_map(|e| e.children_named("execution"))
        .filter_map(|e| e.child("configuration"));
    plugin
        .child("configuration")
        .into_iter()
        .chain(executions)
        .find_map(|config| text(config.path(&["toolchains", "jdk"])?, "version"))
}

/// `pom.xml` 的 `(groupId, artifactId)`；没写 groupId 时继承 parent 的。
pub(crate) fn pom_coordinates(path: &Path) -> Option<(String, String)> {
    let pom = read_raw_pom(path)?;
    let group = pom.group.or_else(|| pom.parent.map(|p| p.group))?;
    Some((group, pom.artifact))
}

/// 同一父目录下共享同一 parent 坐标（groupId:artifactId:version）的兄弟模块目录。
/// 工程没有根 pom、模块平铺时（IDE 的 root-marker 停在打开的那个模块上），只导入一个根
/// 不会做坐标链接，跨模块跳转全落到 jar 的物化文件上；这些兄弟目录补成根后链接才生效。
/// parent 坐标不同的邻居不扫进来。
///
/// 本地有聚合 POM 在 `<modules>` 里列出了这个模块时，直接取它聚合的其他模块（见
/// [`aggregated_module_roots`]）。否则只对平铺的叶模块按坐标扫同级目录：打开的工程和候选目录
/// 自己是聚合工程（有 `<modules>` 或 packaging 是 `pom`）的不算，那是各自独立的多模块工程；
/// `<relativePath/>` 声明了 parent 只从仓库取，也不扫。并且只认工程自己的 parent：parent 的
/// groupId 和模块的相同或互为前缀，前缀后面接 `.`、`-` 或 `_`（`com.corp` 和 `com.corp.team`、
/// `acme` 和 `acme-foo`）。继承 `spring-boot-starter-parent` 这类第三方 parent 的工程，同一个目录下
/// 往往还放着许多不相干的工程也继承它，不能都当成兄弟模块。
///
/// `excluded` 里的目录只在按坐标扫的时候跳过，父 POM 列出的模块照样要。
pub(crate) fn sibling_reactor_roots(root: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    set_user_properties(&root.join("pom.xml"), &resolved_setup().profiles);
    let _memo = LocalParentsMemo::start();
    let Some(pom) = read_raw_pom(&root.join("pom.xml")) else {
        return Vec::new();
    };
    if let Some(aggregated) = aggregated_module_roots(root, &pom) {
        return aggregated;
    }
    if pom.is_aggregator() {
        return Vec::new();
    }
    let Some(parent) = pom.parent else {
        return Vec::new();
    };
    if parent.relative_path.as_deref() == Some("") {
        return Vec::new();
    }
    let related = |a: &str, b: &str| {
        let extends = |long: &str, short: &str| {
            long.strip_prefix(short)
                .is_some_and(|rest| rest.starts_with(['.', '-', '_']))
        };
        a == b || extends(a, b) || extends(b, a)
    };
    if !pom
        .group
        .as_deref()
        .is_none_or(|group| related(group, &parent.group))
    {
        return Vec::new();
    }
    sibling_dirs(root)
        .into_iter()
        .filter(|candidate| {
            if !excluded.is_empty() {
                let real = crate::real_path(candidate);
                if excluded.iter().any(|dir| real.starts_with(dir)) {
                    return false;
                }
            }
            read_raw_pom(&candidate.join("pom.xml")).is_some_and(|pom| {
                !pom.is_aggregator()
                    && pom.parent.is_some_and(|p| {
                        p.group == parent.group
                            && p.artifact == parent.artifact
                            && p.version == parent.version
                    })
            })
        })
        .collect()
}

/// `root` 所在目录下的其他子目录，按路径排序。
fn sibling_dirs(root: &Path) -> Vec<PathBuf> {
    let Some(dir) = root.parent() else {
        return Vec::new();
    };
    let Ok(entries) = inputs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .into_iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| path != root)
        .collect();
    dirs.sort();
    dirs
}

/// 本地的父 POM 在 `<modules>` 里列出了这个模块时，父 POM 聚合的其他模块目录；没找到聚合它的
/// 父 POM 时是 `None`。父 POM 按 `relativePath`（默认 `../pom.xml`）找；没写 `relativePath`、
/// 默认位置又不是聚合它的父 POM 时，再到同级目录里找坐标和 parent 一致的聚合 POM。父 POM 放在
/// 同级目录（`../parent/pom.xml`）、用 `../app`、`../common` 聚合模块的工程，坐标不必相关，
/// 只打开一个模块也能把别的模块补成根。
fn aggregated_module_roots(root: &Path, pom: &RawPom) -> Option<Vec<PathBuf>> {
    let parent = pom.parent.as_ref()?;
    let relative = parent.relative_path.as_deref().unwrap_or("../pom.xml");
    if relative.is_empty() {
        return None;
    }
    let mut parent_pom = root.join(relative);
    if parent_pom.probe_dir() {
        parent_pom = parent_pom.join("pom.xml");
    }
    let found = read_raw_pom(&parent_pom)
        .filter(|aggregator| local_parent_matches(parent, aggregator))
        .and_then(|aggregator| modules_besides(root, &parent_pom, &aggregator));
    if found.is_some() || parent.relative_path.is_some() {
        return found;
    }
    sibling_dirs(root).into_iter().find_map(|dir| {
        let path = dir.join("pom.xml");
        let aggregator = read_raw_pom(&path)?;
        if !local_parent_matches(parent, &aggregator) {
            return None;
        }
        modules_besides(root, &path, &aggregator)
    })
}

/// `parent` 的子目录里的聚合 POM 和它们的 reactor（见 [`reactor_module_dirs`]），按路径排序。
pub(crate) fn aggregators_in(parent: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let entries = inputs::read_dir(parent).into_iter().flatten();
    let mut dirs: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
    dirs.sort();
    dirs.retain(|dir| {
        read_raw_pom(&dir.join("pom.xml")).is_some_and(|pom| !pom.modules.is_empty())
    });
    dirs.into_iter()
        .map(|dir| {
            let reactor = reactor_module_dirs(&dir);
            (dir, reactor)
        })
        .collect()
}

/// A relative path is only a hint. Maven checks the candidate's raw GAV
/// (including group and version inherited from its own parent), and otherwise
/// resolves the declared parent from the repository. Version ranges may match
/// a local version, but a different literal version must not be used.
fn local_parent_matches(parent: &RawParent, candidate: &RawPom) -> bool {
    let Some((group, artifact, version)) = raw_pom_coordinates(candidate) else {
        return false;
    };
    if group != parent.group || artifact != parent.artifact {
        return false;
    }
    if parent.version.is_empty() || version == parent.version {
        return true;
    }
    // Only a version filled in by Maven 4's local-parent inference is
    // compared after interpolation. Maven 3 compares explicit raw versions,
    // including literal CI-friendly expressions such as `${revision}`.
    if parent.version_inferred && interpolated_local_version(candidate, version) == parent.version {
        return true;
    }
    parse_range(&parent.version)
        .is_some_and(|ranges| ranges.iter().any(|range| in_range(version, range)))
}

fn raw_pom_coordinates(pom: &RawPom) -> Option<(&str, &str, &str)> {
    let group = pom
        .group
        .as_deref()
        .or_else(|| pom.parent.as_ref().map(|parent| parent.group.as_str()))?;
    let version = pom
        .version
        .as_deref()
        .or_else(|| pom.parent.as_ref().map(|parent| parent.version.as_str()))?;
    Some((group, &pom.artifact, version))
}

fn interpolated_local_version(pom: &RawPom, version: &str) -> String {
    let mut properties: FxHashMap<String, String> = pom.properties.iter().cloned().collect();
    USER_PROPERTIES.with(|user| {
        properties.extend(
            user.borrow()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
    });
    interpolate(version, &properties)
}

/// `aggregator`（位于 `aggregator_pom`）的 `<modules>` 列出了 `root` 时，它聚合的其他模块目录。
fn modules_besides(
    root: &Path,
    aggregator_pom: &Path,
    aggregator: &RawPom,
) -> Option<Vec<PathBuf>> {
    let dir = normalize(aggregator_pom.parent().unwrap_or(Path::new(".")));
    let root = normalize(root);
    let modules: Vec<PathBuf> = aggregator
        .modules
        .iter()
        .map(|module| {
            let path = normalize(&dir.join(module));
            // `<module>` 也可以直接写 pom 文件
            if path.probe_file() {
                path.parent().map(Path::to_path_buf).unwrap_or(path)
            } else {
                path
            }
        })
        .filter(|path| path.join("pom.xml").probe_file())
        .collect();
    if !modules.contains(&root) {
        return None;
    }
    let mut res: Vec<PathBuf> = Vec::new();
    for module in modules {
        if module != root && !res.contains(&module) {
            res.push(module);
        }
    }
    Some(res)
}

/// 按字面化简路径里的 `.` 和 `..`（不访问文件系统）：`/w/app/../parent` → `/w/parent`。
fn normalize(path: &Path) -> PathBuf {
    let mut res = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !res.pop() {
                    res.push("..");
                }
            }
            other => res.push(other.as_os_str()),
        }
    }
    res
}

/// 按 Maven 4 的规则补全 parent 缺的坐标：`relativePath` 不是空的，就读它指向的本地 POM（没写时是
/// `..`），写了的 groupId、artifactId、version 都和它对得上时，整组换成它的坐标（groupId、version
/// 没写的取它自己的 parent 的）。4.1.0 模型里 parent 可以只写 `relativePath`，甚至什么都不写。
fn infer_parent(pom_path: &Path, parent: &mut RawParent, depth: u32) {
    let relative = parent.relative_path.as_deref().unwrap_or("..");
    if relative.is_empty() || depth >= 32 {
        return;
    }
    let target = pom_path.parent().unwrap_or(Path::new(".")).join(relative);
    // Keyed before touching the file system: a long parent chain asks for the same parent often
    let key = normalize(&target);
    let memo = LOCAL_PARENTS.with(|m| m.borrow().as_ref().and_then(|m| m.get(&key).cloned()));
    let coordinates = memo.unwrap_or_else(|| {
        let local = if target.probe_dir() {
            key.join("pom.xml")
        } else {
            key.clone()
        };
        let coordinates =
            read_raw_pom_at(&local, PomRole::Project, Some(depth + 1)).and_then(|found| {
                let (group, artifact, version) = raw_pom_coordinates(&found)?;
                // Maven 4 fills the interpolated CI-friendly version.
                Some((
                    group.to_owned(),
                    artifact.to_owned(),
                    interpolated_local_version(&found, version),
                ))
            });
        LOCAL_PARENTS.with(|m| {
            if let Some(m) = m.borrow_mut().as_mut() {
                m.insert(key, coordinates.clone());
            }
        });
        coordinates
    });
    let Some((group, artifact, version)) = coordinates else {
        return;
    };
    let fits = |declared: &str, actual: &str| declared.is_empty() || declared == actual;
    if fits(&parent.group, &group)
        && fits(&parent.artifact, &artifact)
        && fits(&parent.version, &version)
    {
        parent.version_inferred = parent.version.is_empty();
        parent.group = group;
        parent.artifact = artifact;
        parent.version = version;
    }
}

/// 本地父 POM 的 (groupId, artifactId, version)
type Coordinates = (String, String, String);

thread_local! {
    /// 一次导入里本地父 POM 的坐标（`infer_parent` 用）：长的 parent 链不用每层重读整条链。
    /// 导入结束后清掉，下次导入读到改过的 POM
    static LOCAL_PARENTS: std::cell::RefCell<Option<FxHashMap<PathBuf, Option<Coordinates>>>> =
        const { std::cell::RefCell::new(None) };
}

fn forget_local_parents() {
    LOCAL_PARENTS.with_borrow_mut(|memo| memo.iter_mut().for_each(FxHashMap::clear));
}

/// 在它活着的时候记住 [`LOCAL_PARENTS`]；嵌套时由最外层的那个清掉。
struct LocalParentsMemo {
    outermost: bool,
}

impl LocalParentsMemo {
    fn start() -> Self {
        let outermost = LOCAL_PARENTS.with(|m| {
            let mut m = m.borrow_mut();
            let outermost = m.is_none();
            if outermost {
                *m = Some(FxHashMap::default());
            }
            outermost
        });
        LocalParentsMemo { outermost }
    }
}

impl Drop for LocalParentsMemo {
    fn drop(&mut self) {
        if self.outermost {
            LOCAL_PARENTS.with(|m| *m.borrow_mut() = None);
        }
    }
}

/// 工作区里的 POM：按 Maven 4 的规则补全 parent 缺的坐标。本地仓库里的 POM 见
/// [`Resolver::read_raw_pom_as`]。
fn read_raw_pom(path: &Path) -> Option<RawPom> {
    read_raw_pom_at(path, PomRole::Project, Some(0))
}

/// POM 所在的目录。
fn pom_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

/// `depth`：补全 parent 坐标时往上读了几层本地父 POM（防止互相指向的 POM 无限递归）；
/// `None` 时不补。
fn read_raw_pom_at(path: &Path, role: PomRole, depth: Option<u32>) -> Option<RawPom> {
    parse_raw_pom(path, &xml::read(path)?, role, depth, pom_dir(path))
}

/// `basedir`：正在构建的模块的目录，`<activation><file>` 按它判断。读父 POM 时是子模块的目录，不是父 POM 的。
fn parse_raw_pom(
    path: &Path,
    content: &str,
    role: PomRole,
    depth: Option<u32>,
    basedir: &Path,
) -> Option<RawPom> {
    let root = xml::parse(content)?;
    if root.name != "project" {
        return None;
    }
    let mut pom = RawPom {
        group: text(&root, "groupId"),
        artifact: text(&root, "artifactId")?,
        version: text(&root, "version"),
        prerequisites_maven: root.child("prerequisites").map(|prerequisites| {
            prerequisites
                .child("maven")
                .map(|maven| maven.text.clone())
                .unwrap_or_else(|| "2.0".to_owned())
        }),
        packaging: text(&root, "packaging"),
        ..RawPom::default()
    };
    if let Some(parent) = root.child("parent") {
        let mut parent = RawParent {
            group: text(parent, "groupId").unwrap_or_default(),
            artifact: text(parent, "artifactId").unwrap_or_default(),
            version: text(parent, "version").unwrap_or_default(),
            relative_path: parent.child("relativePath").map(|n| n.text.clone()),
            version_inferred: false,
        };
        if let Some(depth) = depth {
            if parent.group.is_empty() || parent.artifact.is_empty() || parent.version.is_empty() {
                infer_parent(path, &mut parent, depth);
            }
        }
        if parent.group.is_empty() || parent.artifact.is_empty() {
            return None;
        }
        pom.parent = Some(parent);
    }
    read_common(&root, &mut pom);
    if let Some(relocation) = root.path(&["distributionManagement", "relocation"]) {
        let relocation = RawRelocation {
            group: text(relocation, "groupId"),
            artifact: text(relocation, "artifactId"),
            version: text(relocation, "version"),
        };
        // 只有 `<message>` 的 relocation 不改变坐标
        if relocation.group.is_some()
            || relocation.artifact.is_some()
            || relocation.version.is_some()
        {
            pom.relocation = Some(relocation);
        }
    }
    if let Some(profiles) = root.child("profiles") {
        // 和 Maven 一样，没写 `<id>` 的 profile 的 id 是 `default`
        let profiles: Vec<(&XmlNode, String)> = profiles
            .children_named("profile")
            .map(|profile| {
                let id = text(profile, "id").unwrap_or_else(|| "default".to_owned());
                (profile, id)
            })
            .collect();
        // `-P` 只作用于工程自己的 POM；`!id` 停用的 profile 不管激活条件和 `activeByDefault` 都不生效。
        // 每个 profile 带上是否被 `-P` 激活
        let profiles: Vec<(&XmlNode, bool)> = match role {
            PomRole::Project | PomRole::Module => EXPLICIT_PROFILES.with(|explicit| {
                let explicit = explicit.borrow();
                profiles
                    .iter()
                    .filter(|(_, id)| !explicit.inactive.contains(id))
                    .map(|(profile, id)| (*profile, explicit.active.contains(id)))
                    .collect()
            }),
            PomRole::Import | PomRole::Descriptor => profiles
                .iter()
                .map(|(profile, _)| (*profile, false))
                .collect(),
        };
        pom.file_conditions = profiles
            .iter()
            .filter(|(_, explicit)| !explicit)
            .filter_map(|(profile, _)| profile.child("activation"))
            .filter(|activation| other_conditions_match(activation, role).is_some())
            .filter_map(|activation| activation.child("file"))
            .map(FileCondition::read)
            .collect();
        let triggered: Vec<&XmlNode> = profiles
            .iter()
            .filter(|(profile, explicit)| {
                *explicit
                    || profile
                        .child("activation")
                        .is_some_and(|activation| activation_matches(activation, basedir, role))
            })
            .map(|(profile, _)| *profile)
            .collect();
        // `activeByDefault` 的 profile 只在同一个 POM 里没有别的 profile 被 `-P` 或条件激活时生效
        let active = if triggered.is_empty() {
            profiles
                .iter()
                .map(|(profile, _)| *profile)
                .filter(|profile| {
                    profile
                        .path(&["activation", "activeByDefault"])
                        .is_some_and(|n| n.text == "true")
                })
                .collect()
        } else {
            triggered
        };
        let (deps, managed) = (pom.deps.len(), pom.managed.len());
        for profile in active {
            read_common(profile, &mut pom);
        }
        pom.profile_deps = pom.deps.len() > deps;
        merge_profile_deps(&mut pom.deps, deps);
        merge_profile_deps(&mut pom.managed, managed);
    }
    // 和 Maven 4 一样：激活 profile 之后有 `<subprojects>` 就只用它
    if !pom.subprojects.is_empty() {
        pom.modules = std::mem::take(&mut pom.subprojects);
    }
    Some(pom)
}

/// `deps[start..]` 是各个激活的 profile 里的依赖声明，依次并进前面 POM 本体的声明。和 Maven 一样，
/// 与已有声明（同一 groupId、artifactId、type、classifier）重复的整条取代它，不保留它的 version、
/// scope、exclusions；其余的追加在后面。
///
/// 同一个 POM 里还有别的声明可能是同一个依赖时（坐标里有属性，或者写了空的 type、classifier），
/// Maven 3 和 Maven 4 对哪些算重复看法不同，照旧逐项合并，profile 里写了的项优先。
fn merge_profile_deps(deps: &mut Vec<RawDep>, start: usize) {
    let keys: Vec<ManagedKey> = deps.iter().map(RawDep::raw_key).collect();
    for dep in deps.split_off(start) {
        let key = dep.managed_key();
        let Some(existing) = deps.iter_mut().find(|d| d.managed_key() == key) else {
            deps.push(dep);
            continue;
        };
        if !keys.iter().any(|other| may_be_same_dependency(other, &key)) {
            *existing = dep;
            continue;
        }
        existing.version = dep.version.or(existing.version.take());
        existing.scope = dep.scope.or(existing.scope.take());
        existing.optional = dep.optional.or(existing.optional.take());
        existing.system_path = dep.system_path.or(existing.system_path.take());
        for exclusion in dep.exclusions {
            if !existing.exclusions.contains(&exclusion) {
                existing.exclusions.push(exclusion);
            }
        }
    }
}

/// `deps[..own]` 是当前 POM 自己的声明，后面是继承来的，`raw` 是它们没插值的原文。同一个依赖
/// 声明了几次时和 Maven 3 一样只留最后一次，放在第一次的位置。继承来的重复 Maven 3 和 Maven 4
/// 取的不同，照旧取第一个；可能还有别的声明是同一个依赖时（见 [`merge_profile_deps`]）、
/// 或者有一次声明的值和 Maven 读到的不一样时也是。
fn keep_last_declarations(deps: &mut Vec<RawDep>, raw: &[RawDep], own: usize) {
    let keys: Vec<ManagedKey> = raw.iter().map(RawDep::raw_key).collect();
    let mut first = FxHashMap::default();
    let mut repeated: Vec<(usize, usize)> = Vec::new();
    for (position, key) in keys[..own].iter().enumerate() {
        let first = *first.entry(key).or_insert(position);
        if first != position {
            repeated.push((first, position));
        }
    }
    if repeated.is_empty() {
        return;
    }
    // 看不清的坐标按哪几项看不清分组，只比其余几项：逐个调用 `may_be_same_dependency` 在很大的 POM 里太慢
    let known_parts = |key, unclear: [bool; 4]| {
        let parts = key_parts(key);
        std::array::from_fn::<_, 4, _>(|i| parts[i].filter(|_| !unclear[i]))
    };
    let mut unclear: FxHashMap<[bool; 4], FxHashSet<[Option<&str>; 4]>> = FxHashMap::default();
    for key in &keys {
        let parts = key_parts(key).map(|part| part.is_some_and(is_unclear));
        if parts.contains(&true) {
            unclear
                .entry(parts)
                .or_default()
                .insert(known_parts(key, parts));
        }
    }
    let odd: FxHashSet<&ManagedKey> = raw
        .iter()
        .zip(&keys)
        .filter_map(|(dep, key)| dep.odd_space.then_some(key))
        .collect();
    repeated.retain(|(first, _)| {
        let key = &keys[*first];
        !odd.contains(key)
            && !unclear
                .iter()
                .any(|(parts, known)| known.contains(&known_parts(key, *parts)))
    });
    for &(first, position) in &repeated {
        deps.swap(first, position);
    }
    let dropped: FxHashSet<usize> = repeated.into_iter().map(|(_, position)| position).collect();
    let mut position = 0;
    deps.retain(|_| {
        position += 1;
        !dropped.contains(&(position - 1))
    });
}

/// `other` 里有属性或者写了空的 type、classifier，因此看不出和 `key` 是不是同一个依赖。
fn may_be_same_dependency(other: &ManagedKey, key: &ManagedKey) -> bool {
    let parts = key_parts(other);
    parts.iter().any(|part| part.is_some_and(is_unclear))
        && parts
            .iter()
            .zip(key_parts(key))
            .all(|(part, of)| *part == of || part.is_some_and(is_unclear))
}

fn key_parts(key: &ManagedKey) -> [Option<&str>; 4] {
    [Some(&key.0), Some(&key.1), Some(&key.2), key.3.as_deref()]
}

fn is_unclear(part: &str) -> bool {
    part.is_empty() || part.contains("${")
}

thread_local! {
    /// 导入时用的 JDK 的 `java.version`：`<activation><jdk>` 按它判断（Maven 按运行它的 JDK 判断）
    static ACTIVATION_JDK: std::cell::RefCell<Option<JavaVersion>> =
        const { std::cell::RefCell::new(None) };
    /// `.mvn/maven.config` 里 `-D` 定义的用户属性（见 [`maven_config_properties`]），
    /// 读某个工程的 POM 之前用 [`set_user_properties`] 设好
    static USER_PROPERTIES: std::cell::RefCell<FxHashMap<String, String>> =
        std::cell::RefCell::default();
    /// `.mvn/maven.config` 里 `-P` 指定的 profile（见 [`maven_config_profiles`]）和 `settings.xml`
    /// 的 `<activeProfiles>`，和 `USER_PROPERTIES` 一起设好
    static EXPLICIT_PROFILES: std::cell::RefCell<ExplicitProfiles> =
        std::cell::RefCell::default();
    /// Properties of the active profiles that `settings.xml` itself defines. They override those of
    /// the project's POMs, but not `USER_PROPERTIES`
    static SETTINGS_PROPERTIES: std::cell::RefCell<FxHashMap<String, String>> =
        std::cell::RefCell::default();
}

/// 读 `root_pom` 所在工程的 POM 之前调用：profile 激活和插值要用它的用户属性、`-P` 和
/// `settings.xml` 的 `<activeProfiles>`。`selected` 是设置里选的 profile，相当于命令行上的 `-P`，Maven 把它排在
/// `.mvn/maven.config` 后面。返回激活的 profile id 和它的来源，以及不用 `<activeProfiles>` 的原因，记日志用。
fn set_user_properties(
    root_pom: &Path,
    selected: &[String],
) -> (Vec<(String, String)>, Option<String>) {
    let mut args = maven_config_args(root_pom);
    let root = root_pom.parent().unwrap_or(Path::new("."));
    let (settings, skipped) = match settings_profiles(root, &args, maven_config_dir(root_pom)) {
        Ok(settings) => (settings, None),
        Err(reason) => (SettingsProfiles::default(), Some(reason)),
    };
    let configured = maven_config_profiles(&args).active;
    if !selected.is_empty() {
        args.extend(["-P".to_owned(), selected.join(",")]);
    }
    USER_PROPERTIES.with(|p| *p.borrow_mut() = maven_config_properties(&args));
    let mut profiles = maven_config_profiles(&args);
    let mut sources: Vec<(String, String)> = profiles
        .active
        .iter()
        .map(|id| {
            let source = if configured.contains(id) {
                ".mvn/maven.config"
            } else {
                "maven.profiles"
            };
            (id.clone(), source.to_owned())
        })
        .collect();
    sources.sort();
    for (id, file) in settings.active {
        // `-P !id` 优先于 `<activeProfiles>`
        if !profiles.inactive.contains(&id) && profiles.active.insert(id.clone()) {
            sources.push((id, file.display().to_string()));
        }
    }
    // Unlike in a POM, an `activeByDefault` profile stays active next to other active profiles
    let properties = settings
        .defined
        .into_iter()
        .filter(|profile| !profiles.inactive.contains(&profile.id))
        .filter(|profile| {
            profiles.active.contains(&profile.id)
                || profile.activation.as_ref().is_some_and(|activation| {
                    text(activation, "activeByDefault").as_deref() == Some("true")
                        || activation_matches(activation, root, PomRole::Descriptor)
                })
        })
        .flat_map(|profile| profile.properties)
        .collect();
    SETTINGS_PROPERTIES.with(|p| *p.borrow_mut() = properties);
    EXPLICIT_PROFILES.with(|p| *p.borrow_mut() = profiles);
    (sources, skipped)
}

/// 按哪种身份读 POM：决定 `.mvn/maven.config` 里的 `-D` 和 `-P` 怎么作用于它。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum PomRole {
    /// reactor 模块和它们的父 POM：用户属性覆盖 POM 里的同名属性，`-P` 生效
    Project,
    /// A reactor module (and its parents) that another module depends on: Maven uses the model of the
    /// module itself, so it is read like `Project`, but cached separately to count missing artifacts
    /// for each dependent module
    Module,
    /// 工程导入的 BOM 和它的父 POM：用户属性覆盖，`-P` 不生效（Maven 构建导入的 POM 时不传 profile id）
    Import,
    /// 依赖的描述 POM：用户属性只补上没定义的属性，`-P` 不生效
    Descriptor,
}

/// `-P` 和 `<activeProfiles>` 显式激活、`-P` 停用的 profile id。
#[derive(Clone, Default, Debug, PartialEq)]
struct ExplicitProfiles {
    active: FxHashSet<String>,
    inactive: FxHashSet<String>,
}

impl ExplicitProfiles {
    fn is_empty(&self) -> bool {
        self.active.is_empty() && self.inactive.is_empty()
    }
}

/// 工程的 `.mvn/maven.config` 拆成的参数，Maven 每次运行都把它们当命令行参数。
/// `.mvn` 和 Maven 一样从 POM 所在目录往上找。Maven 3.9 起一行一个参数，之前按空白拆分；
/// 这里两种写法都按空白拆分。
fn maven_config_args(root_pom: &Path) -> Vec<String> {
    let Some(config) = maven_config_dir(root_pom)
        .and_then(|dir| inputs::read_to_string(dir.join(".mvn/maven.config")).ok())
    else {
        return Vec::new();
    };
    config
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect()
}

/// `root_pom` 所在目录往上最近的有 `.mvn` 的目录。
fn maven_config_dir(root_pom: &Path) -> Option<&Path> {
    root_pom
        .parent()?
        .ancestors()
        .find(|dir| dir.join(".mvn").probe_dir())
}

/// `args` 里选项 `short` / `long` 的值：`-Xv`、`-X v`、`--long v`、`--long=v` 几种写法。
fn option_values<'a>(
    args: &'a [String],
    short: &'a str,
    long: &'a str,
) -> impl Iterator<Item = &'a str> {
    let mut args = args.iter().map(String::as_str);
    std::iter::from_fn(move || {
        while let Some(arg) = args.next() {
            let value = if arg == short || arg == long {
                args.next()
            } else {
                arg.strip_prefix(long)
                    .and_then(|rest| rest.strip_prefix('='))
                    .or_else(|| arg.strip_prefix(short))
            };
            if value.is_some() {
                return value;
            }
        }
        None
    })
}

/// `-P` / `--activate-profiles` 列出的 profile：逗号分隔，可以写多次；`!id` 或 `-id` 停用，
/// `+id` 和 `id` 激活，`?` 前缀（工程里没有这个 profile 也不报错）不影响激活。
/// 和 Maven 一样，同一个 id 以最后一次出现为准。
fn maven_config_profiles(args: &[String]) -> ExplicitProfiles {
    let mut profiles = ExplicitProfiles::default();
    for list in option_values(args, "-P", "--activate-profiles") {
        for id in list.split(',').map(str::trim) {
            let (active, id) = match id.strip_prefix(['!', '-']) {
                Some(id) => (false, id),
                None => (true, id.strip_prefix('+').unwrap_or(id)),
            };
            let id = id.strip_prefix('?').unwrap_or(id);
            if id.is_empty() {
                continue;
            }
            let (add, remove) = if active {
                (&mut profiles.active, &mut profiles.inactive)
            } else {
                (&mut profiles.inactive, &mut profiles.active)
            };
            remove.remove(id);
            add.insert(id.to_owned());
        }
    }
    profiles
}

/// `.mvn/maven.config` 的参数（见 [`maven_config_args`]）里 `-D` / `--define` 定义的属性。
/// 只写名字的 `-Dx` 值为 `true`。
fn maven_config_properties(args: &[String]) -> FxHashMap<String, String> {
    let mut properties = FxHashMap::default();
    for define in option_values(args, "-D", "--define").filter(|d| !d.is_empty()) {
        let (name, value) = define.split_once('=').unwrap_or((define, "true"));
        // 和 Maven 的命令行解析一样去掉值两头的引号
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        properties.insert(name.to_owned(), value.to_owned());
    }
    properties
}

/// profile 的激活条件是否满足：写了的条件都得满足（`jdk`、`os`、`property`、`file`）。
/// 只有 `activeByDefault` 时不算条件激活。
///
/// `<property>` 只看 `.mvn/maven.config` 定义的用户属性和环境变量（`env.NAME`），不看系统属性：和 Maven 一样，没有 `<value>`
/// 时按属性是否非空判断，`<value>` 按是否相等判断，`!` 取反。
/// In the project's own POMs (`role`) the properties of active settings profiles count too.
fn activation_matches(activation: &XmlNode, dir: &Path, role: PomRole) -> bool {
    match (
        other_conditions_match(activation, role),
        activation.child("file"),
    ) {
        (None, _) => false,
        (Some(_), Some(file)) => FileCondition::read(file).holds(dir),
        (Some(any), None) => any,
    }
}

/// 除了 `<file>`，写了的条件是不是都满足：不满足时是 `None`，否则是有没有写。
fn other_conditions_match(activation: &XmlNode, role: PomRole) -> Option<bool> {
    let mut any = false;
    if let Some(jdk) = text(activation, "jdk") {
        any = true;
        let matches = ACTIVATION_JDK.with(|version| {
            let version = version.borrow();
            version
                .as_ref()
                .is_some_and(|version| jdk_matches(jdk.trim(), version))
        });
        if !matches {
            return None;
        }
    }
    if let Some(os) = activation.child("os") {
        any = true;
        if !os_matches(os, OS_NAME, OS_ARCH) {
            return None;
        }
    }
    if let Some(property) = activation.child("property") {
        any = true;
        let name = text(property, "name").unwrap_or_default();
        let (negated, name) = match name.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, name.as_str()),
        };
        let defined = USER_PROPERTIES
            .with(|p| p.borrow().get(name).cloned())
            .or_else(|| {
                matches!(role, PomRole::Project | PomRole::Module)
                    .then(|| SETTINGS_PROPERTIES.with(|p| p.borrow().get(name).cloned()))?
            })
            .or_else(|| std::env::var(name.strip_prefix("env.")?).ok());
        let matches = match text(property, "value").filter(|v| !v.is_empty()) {
            Some(value) => match value.strip_prefix('!') {
                Some(value) => defined.as_deref() != Some(value),
                None => defined.as_deref() == Some(value.as_str()),
            },
            None => defined.is_some_and(|v| !v.is_empty()) != negated,
        };
        if !matches {
            return None;
        }
    }
    Some(any)
}

/// profile 的 `<activation><file>`。
#[derive(Clone, Debug)]
struct FileCondition {
    exists: Option<String>,
    missing: Option<String>,
}

impl FileCondition {
    fn read(file: &XmlNode) -> FileCondition {
        FileCondition {
            exists: text(file, "exists"),
            missing: text(file, "missing"),
        }
    }

    /// 构建目录 `dir` 里的模块时是否满足。
    fn holds(&self, dir: &Path) -> bool {
        let found = |path: &String| {
            let dir_text = dir.to_string_lossy();
            let path = path
                .replace("${project.basedir}", &dir_text)
                .replace("${basedir}", &dir_text);
            dir.join(path).probe().is_ok()
        };
        // 两个都写时和 Maven 3.9 一样只看 `<exists>`
        match &self.exists {
            Some(path) => found(path),
            None => self.missing.as_ref().is_some_and(|path| !found(path)),
        }
    }
}

/// 小写的 `os.name`。Windows 的 `os.name` 带版本（`windows 11`），这里只写 `windows`。
const OS_NAME: &str = if cfg!(target_os = "macos") {
    "mac os x"
} else {
    std::env::consts::OS
};

/// `os.arch`，按本进程的架构，不是 JDK 的。JVM 对 x86 的叫法随系统不同。
const OS_ARCH: &str = if cfg!(all(target_arch = "x86_64", not(target_os = "macos"))) {
    "amd64"
} else if cfg!(all(target_arch = "x86", target_os = "linux")) {
    "i386"
} else {
    std::env::consts::ARCH
};

/// `<os>` 是否满足，规则和 Maven 的 `OperatingSystemProfileActivator` 一样：写了的 `<family>`、
/// `<name>`、`<arch>` 都得满足，不分大小写，`!` 取反。不看 `<version>`。
/// 判断不了的 `<name>`、`<arch>`（带属性的，Windows 上带版本的名字）在写了 `<family>` 时不看。
fn os_matches(os: &XmlNode, os_name: &str, os_arch: &str) -> bool {
    let has_family = text(os, "family").is_some();
    let undecidable =
        |value: &str| value.contains("${") || (os_name == "windows" && value.contains("windows "));
    let holds = |tag: &str, test: &dyn Fn(&str) -> bool| {
        text(os, tag).is_none_or(|value| {
            let value = value.to_ascii_lowercase();
            if tag != "family" && has_family && undecidable(&value) {
                return true;
            }
            match value.strip_prefix('!') {
                Some(value) => !test(value),
                None => test(&value),
            }
        })
    };
    holds("family", &|family| match family {
        "unix" => !os_name.contains("windows"),
        _ => os_name.contains(family),
    }) && holds("name", &|name| name == os_name)
        && holds("arch", &|arch| arch == os_arch)
}

/// 一个 JDK 的 `java.version`，区间要比较的数字先拆好。
#[derive(Clone, PartialEq)]
struct JavaVersion {
    text: String,
    numbers: Vec<Option<i32>>,
}

impl JavaVersion {
    fn new(text: &str) -> Self {
        let digits = text.replace(|c: char| !matches!(c, '0'..='9' | '.' | '_' | '-'), "");
        JavaVersion {
            text: text.to_owned(),
            numbers: version_numbers(&digits, &['.', '_', '-']).collect(),
        }
    }
}

/// 版本的前三段数字，读不出来的是 `None`。和 Java 的 `split` 一样不留末尾的空段，缺的段算 0。
fn version_numbers<'a>(
    text: &'a str,
    separators: &'a [char],
) -> impl Iterator<Item = Option<i32>> + 'a {
    let text = text.trim_end_matches(separators);
    text.split(separators)
        .filter(|_| !text.is_empty())
        .map(|part| part.parse().ok())
        .chain(std::iter::repeat(Some(0)))
        .take(3)
}

/// `<jdk>` 是否满足，规则和 Maven 的 `JdkVersionProfileActivator` 一样：
/// `!` 开头时版本不能以后面的字开头，`[`、`(` 开头时是区间，其余是前缀（`1` 也匹配 `17`）。
/// 区间只有前两段算数（`(,1.8],[11,)` 就是 `(,1.8]`），比较三段数字（`17.0.12` 不在 `(,17]` 里），
/// 数字读不出来时不满足（`[17]` 去掉左括号后是 `17]`）。
fn jdk_matches(spec: &str, version: &JavaVersion) -> bool {
    // 这里不展开属性，也不认其他文字的数字，这两种只按特性版本号比较
    if spec.contains("${") || !spec.is_ascii() {
        return parse_feature_version(&version.text)
            .is_some_and(|version| jdk_feature_matches(spec, version));
    }
    if let Some(prefix) = spec.strip_prefix('!') {
        return !version.text.starts_with(prefix);
    }
    if !spec.starts_with(['[', '(']) {
        return version.text.starts_with(spec);
    }
    // 每段的值，和它是不是闭区间的一端
    let mut bounds = spec.trim_end_matches(',').split(',').filter_map(|token| {
        let bracket = token
            .chars()
            .next()
            .filter(|c| matches!(c, '[' | '('))
            .or_else(|| token.chars().last().filter(|c| matches!(c, ']' | ')')));
        match bracket {
            Some(c) => {
                let space = |c| c <= ' ';
                let value = token.trim_matches(c);
                let value = if value.contains(c) {
                    Cow::from(value.replace(c, "").trim_matches(space).to_owned())
                } else {
                    Cow::from(value.trim_matches(space))
                };
                Some((value, matches!(c, '[' | ']')))
            }
            None => token.is_empty().then(|| (Cow::from(""), false)),
        }
    });
    let compare = |bound: &str| -> Option<Ordering> {
        for (version, bound) in version.numbers.iter().zip(version_numbers(bound, &['.'])) {
            let order = (*version)?.cmp(&bound?);
            if order.is_ne() {
                return Some(order);
            }
        }
        Some(Ordering::Equal)
    };
    let above_lower = match bounds.next() {
        Some((lower, closed)) if !lower.is_empty() => match compare(&lower) {
            Some(Ordering::Equal) => return closed,
            order => order == Some(Ordering::Greater),
        },
        _ => true,
    };
    above_lower
        && match bounds.next() {
            Some((upper, closed)) if !upper.is_empty() => match compare(&upper) {
                Some(Ordering::Equal) => closed,
                order => order == Some(Ordering::Less),
            },
            _ => true,
        }
}

/// 只按特性版本号比较的 `<jdk>`：读不出数字的界限当作没有限制。
fn jdk_feature_matches(spec: &str, version: u32) -> bool {
    if let Some(rest) = spec.strip_prefix('!') {
        return !jdk_feature_matches(rest, version);
    }
    if spec.starts_with('[') || spec.starts_with('(') {
        let mut ranges = Vec::new();
        let mut start = 0;
        for (idx, c) in spec.char_indices() {
            if matches!(c, ']' | ')') {
                ranges.push(spec[start..=idx].trim().trim_start_matches(','));
                start = idx + 1;
            }
        }
        return ranges.into_iter().any(|range| {
            let range = range.trim();
            let lower_inclusive = range.starts_with('[');
            let upper_inclusive = range.ends_with(']');
            let inner = range.trim_matches(|c| matches!(c, '[' | ']' | '(' | ')'));
            let (lower, upper) = match inner.split_once(',') {
                Some((lower, upper)) => (lower.trim(), upper.trim()),
                // `[17]`：恰好是这个版本
                None => (inner.trim(), inner.trim()),
            };
            let lower_ok = match parse_feature_version(lower) {
                Some(lower) if lower_inclusive => version >= lower,
                Some(lower) => version > lower,
                None => true,
            };
            let upper_ok = match parse_feature_version(upper) {
                Some(upper) if upper_inclusive || !inner.contains(',') => version <= upper,
                Some(upper) => version < upper,
                None => true,
            };
            lower_ok && upper_ok
        });
    }
    parse_feature_version(spec) == Some(version)
}

#[derive(Clone, Debug, Default)]
struct Managed {
    version: Option<String>,
    scope: Option<String>,
    exclusions: Vec<Coord>,
    system_path: Option<String>,
}

// 受管的 `<type>pom</type>` 只管同样是 pom 类型的依赖（Maven 的键里有 type）：
// `kotlin-bom` 管理的 `kotlin-stdlib-common:pom` 不能改 jar 依赖的版本
type ManagedKey = (String, String, String, Option<String>);

/// 受管条目表：受管键 → 受管版本信息。
type ManagedMap = FxHashMap<ManagedKey, Managed>;
/// 导入的 BOM 组合（路径与读取身份，依次）。
type ImportedManagedKey = Vec<(PathBuf, PomRole)>;

/// 一个 POM 的有效 `<dependencyManagement>`：自己（含继承来的）声明的条目优先，其次是导入的 BOM，
/// 先导入的优先。
///
/// BOM 带来的条目常有上千条，许多模块导入同一组 BOM。它们放在按 BOM 组合共享的表里
/// （见 [`Resolver::imported_managed`]），不在每个 POM 里各复制一份。
#[derive(Clone, Debug, Default)]
struct ManagedTable {
    own: ManagedMap,
    imported: Arc<ManagedMap>,
}

impl ManagedTable {
    fn get(&self, key: &ManagedKey) -> Option<&Managed> {
        self.own.get(key).or_else(|| self.imported.get(key))
    }

    /// 所有生效的条目，每个键一次
    fn iter(&self) -> impl Iterator<Item = (&ManagedKey, &Managed)> {
        self.own.iter().chain(
            self.imported
                .iter()
                .filter(|(key, _)| !self.own.contains_key(*key)),
        )
    }
}

/// 继承、插值之后的有效 POM。
#[derive(Clone, Debug, Default)]
struct Effective {
    group: String,
    artifact: String,
    version: String,
    dir: PathBuf,
    properties: FxHashMap<String, String>,
    /// 不继承的模型字段遮住的普通属性，构建子 POM 时还原。
    shadowed_properties: Vec<(&'static str, Option<String>)>,
    deps: Vec<RawDep>,
    managed: ManagedTable,
    /// 继承链上没插值的 `<dependencies>` 和 `<dependencyManagement>`，都是自己在前、祖先在后。
    /// Maven 先合并继承链、再用最终的属性插值：子模块覆盖的属性（`<logback.version>`）
    /// 对父 POM 里写的依赖和受管版本、以及父 POM 导入哪个版本的 BOM 都生效
    raw_deps: Vec<RawDep>,
    raw_managed: Vec<RawDep>,
    /// `<build>` 里的 `sourceDirectory`、`testSourceDirectory`、`directory`、`outputDirectory`、
    /// `testOutputDirectory`，没插值的原文。和依赖一样先继承、用到时再用模块自己的属性插值：
    /// 父 POM 里写的 `${project.basedir}/custom` 对子模块是子模块目录下的 `custom`
    source_dir: Option<String>,
    test_source_dir: Option<String>,
    /// build-helper-maven-plugin 额外加的源码目录（未插值，和 build 目录一样先继承再按模块插值）
    extra_sources: Vec<String>,
    extra_test_sources: Vec<String>,
    added_sources: Vec<AddedSourcePlugin>,
    compile_filters: [CompileFilter; 2],
    compiler_declarations: usize,
    compiler_lifecycle_unclear: bool,
    /// 继承链上各处写的都算，和 `preview` 一样；子模块整份换掉父 POM 的参数时会多算
    main_compiler_args: Vec<String>,
    /// 模块自己的 `<packaging>`，不继承
    packaging: Option<String>,
    build_dir: Option<String>,
    output_dir: Option<String>,
    test_output_dir: Option<String>,
    /// 继承链上没插值的编译器插件配置：`source`、`release`、`testSource`、`testRelease`。
    /// 和依赖一样，父 POM 里的 `${maven.compile.source}` 要用子模块覆盖后的属性来插值
    raw_level: Option<String>,
    raw_release: Option<String>,
    raw_test_level: Option<String>,
    raw_test_release: Option<String>,
    /// 继承链上没插值的编译器插件 `<encoding>`
    raw_encoding: Option<String>,
    level: Option<u32>,
    /// `--release`：限制 JDK API 的版本
    release: Option<u32>,
    /// 测试代码单独设置的语言级别（`testRelease` / `testSource`）
    test_level: Option<u32>,
    /// 测试代码的 `--release`
    test_release: Option<u32>,
    preview: bool,
    /// 源文件编码：编译器插件的 `<encoding>`，没有时取 `project.build.sourceEncoding`
    encoding: Option<String>,
    /// maven-toolchains-plugin 的 JDK 版本：没插值的原文和解析出的特性版本号
    raw_toolchain: Option<String>,
    toolchain: Option<u32>,
    /// 这个模块或它的父 POM 声明了编译 `src/main/groovy` 的插件
    groovy_sources: bool,
    /// 继承链上有找不到的父 POM 或导入的 BOM：缺版本号可能只是因为没读全
    incomplete: bool,
    /// 本地仓库里的这个 POM 会被 Maven 判为无效（见 [`invalid_reason`]）
    invalid: bool,
    /// 这个 POM 和它继承的父 POM
    files: Vec<PathBuf>,
    /// 继承链上找不到的父 POM 和导入的 BOM，写成给用户看的样子
    missing_poms: Vec<String>,
    /// `incomplete` and `missing_poms` of the parents alone: a child imports every BOM again, with
    /// its own properties, and can find one that its parent did not
    lineage: (bool, Vec<String>),
    /// 自己的 `<modules>`，不继承
    modules: Vec<String>,
}

/// `value` 里 Maven 也肯定插值不出来的 `${..}`。系统属性、环境变量和这里没写进属性表的
/// 模型字段（`${project.name}`、不带前缀的 `${version}`）Maven 可能认得，不算。
fn has_undefined_property(value: &str) -> bool {
    const SYSTEM: &[&str] = &[
        "project.", "pom.", "parent.", "env.", "java.", "javax.", "jdk.", "sun.", "os.", "user.",
        "file.", "path.", "line.", "native.", "maven.", "awt.", "http.", "https.", "library.",
    ];
    const MODEL: &[&str] = &[
        "modelVersion",
        "groupId",
        "artifactId",
        "version",
        "packaging",
        "name",
        "description",
        "url",
        "inceptionYear",
        "basedir",
    ];
    value.split("${").skip(1).any(|rest| {
        rest.split_once('}').is_some_and(|(key, _)| {
            !SYSTEM.iter().any(|prefix| key.starts_with(prefix)) && !MODEL.contains(&key)
        })
    })
}

/// Maven 会不会把依赖的描述 POM 判为无效：无效时它只警告一句，这个 POM 的传递依赖全部忽略。
/// 返回第一条原因。规则按 Maven 3.9 实测：
///
/// - `<dependencies>` 和 `<dependencyManagement>` 里的 `groupId` / `artifactId` 插值后仍有
///   没定义的属性；版本号、scope、classifier 里有则不影响有效性
/// - 导入的 BOM 没写版本号
/// - `<dependencies>` 里（包括 optional 和 test 的）有依赖没有版本号，也没有受管的版本号
///
/// 导入的 BOM 自己无效时也无效，由调用方判断。
fn invalid_reason(eff: &Effective) -> Option<String> {
    let managed = eff
        .raw_managed
        .iter()
        .map(|dep| interpolate_dep(dep, &eff.properties));
    for dep in managed {
        if has_undefined_property(&dep.group) || has_undefined_property(&dep.artifact) {
            return Some(format!("{}:{}", dep.group, dep.artifact));
        }
        let import = dep.kind.as_deref() == Some("pom") && dep.scope.as_deref() == Some("import");
        if import && dep.version.is_none() {
            return Some(format!("{}:{} (no version)", dep.group, dep.artifact));
        }
    }
    for dep in &eff.deps {
        if has_undefined_property(&dep.group) || has_undefined_property(&dep.artifact) {
            return Some(format!("{}:{}", dep.group, dep.artifact));
        }
        let versioned = dep.version.is_some()
            || eff
                .managed
                .get(&dep.managed_key())
                .is_some_and(|managed| managed.version.is_some());
        if !versioned && !eff.incomplete {
            return Some(format!("{}:{} (no version)", dep.group, dep.artifact));
        }
    }
    None
}

fn interpolate(value: &str, properties: &FxHashMap<String, String>) -> String {
    let mut current = value.to_owned();
    // 属性可以互相引用；限制轮数以防循环定义
    for _ in 0..10 {
        let Some(start) = current.find("${") else {
            break;
        };
        let Some(len) = current[start..].find('}') else {
            break;
        };
        let key = &current[start + 2..start + len];
        // Maven 先查显式属性，再把无前缀的坐标解析为当前项目的字段。
        // 不能把这些别名写入 properties，否则子模块会继承父项目的坐标。
        let Some(replacement) = properties.get(key).or_else(|| match key {
            "groupId" => properties.get("project.groupId"),
            "artifactId" => properties.get("project.artifactId"),
            "version" => properties.get("project.version"),
            _ => None,
        }) else {
            break;
        };
        current = format!(
            "{}{}{}",
            &current[..start],
            replacement,
            &current[start + len + 1..]
        );
    }
    current
}

fn interpolate_dep(dep: &RawDep, properties: &FxHashMap<String, String>) -> RawDep {
    let i = |s: &String| interpolate(s, properties);
    RawDep {
        group: i(&dep.group),
        artifact: i(&dep.artifact),
        version: dep.version.as_ref().map(i),
        scope: dep.scope.as_ref().map(i),
        kind: dep.kind.clone().filter(|k| !k.is_empty()),
        // 和 Maven 一样把空的 classifier（常见于默认值为空的属性）当作没有 classifier
        classifier: dep.classifier.as_ref().map(i).filter(|c| !c.is_empty()),
        optional: dep.optional.as_ref().map(i),
        odd_space: dep.odd_space,
        exclusions: dep
            .exclusions
            .iter()
            .map(|e| Coord {
                group: own_coordinates(&e.group, properties),
                artifact: own_coordinates(&e.artifact, properties),
            })
            .collect(),
        system_path: dep.system_path.as_ref().map(i),
    }
}

/// 只展开 ${project.groupId} 和 ${project.artifactId}。别的属性可能被这里读不到的命令行或 settings.xml
/// 改掉，展开错了会排除 Maven 保留的依赖；不展开只是排除项不生效。
fn own_coordinates(value: &str, properties: &FxHashMap<String, String>) -> String {
    let mut value = value.to_owned();
    for key in ["project.groupId", "project.artifactId"] {
        if let Some(own) = properties.get(key) {
            value = value.replace(&format!("${{{key}}}"), own);
        }
    }
    value
}

/// 区间的一端：（版本，是否包含它）；`None` 是没有这一端（`(,1.0]`、`[1.0,)`）。
type RangeBound = Option<(String, bool)>;

/// 解析版本区间：`[1.0,2.0)`、`(,1.0]`、`[1.0]`、并集 `[1,2),(3,)`。不是区间时返回 `None`。
/// 并集只在 `],` / `),` 处分开，每段里的逗号是上下界的分隔。
fn parse_range(spec: &str) -> Option<Vec<(RangeBound, RangeBound)>> {
    let mut rest = spec.trim();
    if !rest.starts_with(['[', '(']) {
        return None;
    }
    let bound = |v: &str, inclusive: bool| {
        let v = v.trim();
        (!v.is_empty()).then(|| (v.to_owned(), inclusive))
    };
    let mut ranges = Vec::new();
    while !rest.is_empty() {
        let lower_inclusive = match rest.as_bytes()[0] {
            b'[' => true,
            b'(' => false,
            _ => return None,
        };
        let end = rest.find([']', ')'])?;
        let upper_inclusive = rest.as_bytes()[end] == b']';
        let inner = &rest[1..end];
        ranges.push(match inner.split_once(',') {
            Some((lower, upper)) => (bound(lower, lower_inclusive), bound(upper, upper_inclusive)),
            // `[1.0]`：恰好是这个版本
            None => {
                let pin = bound(inner, true)?;
                (Some(pin.clone()), Some(pin))
            }
        });
        rest = rest[end + 1..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    }
    Some(ranges)
}

fn in_range(version: &str, (lower, upper): &(RangeBound, RangeBound)) -> bool {
    let above = lower
        .as_ref()
        .is_none_or(|(v, inclusive)| match compare_versions(version, v) {
            Ordering::Greater => true,
            Ordering::Equal => *inclusive,
            Ordering::Less => false,
        });
    let below = upper
        .as_ref()
        .is_none_or(|(v, inclusive)| match compare_versions(version, v) {
            Ordering::Less => true,
            Ordering::Equal => *inclusive,
            Ordering::Greater => false,
        });
    above && below
}

enum VersionToken {
    /// 去掉前导零的数字
    Number(String),
    /// 小写的限定词
    Qualifier(String),
}

impl VersionToken {
    /// 等同于没有这一项的：`0`、`ga`、`final`、`release`
    fn is_null(&self) -> bool {
        match self {
            VersionToken::Number(n) => n.is_empty(),
            VersionToken::Qualifier(q) => qualifier_rank(q).0 == 5,
        }
    }
}

/// 限定词的顺序：alpha < beta < milestone < rc < snapshot < 正式版 < sp < 其它（按字母）。
fn qualifier_rank(qualifier: &str) -> (u8, &str) {
    match qualifier {
        "alpha" | "a" => (0, ""),
        "beta" | "b" => (1, ""),
        "milestone" | "m" => (2, ""),
        "rc" | "cr" => (3, ""),
        "snapshot" => (4, ""),
        "" | "ga" | "final" | "release" => (5, ""),
        "sp" => (6, ""),
        other => (7, other),
    }
}

/// 按 `.`、`-` 和数字/字母的交界切分；限定词前面和末尾等同于没有的项去掉（`1.0-rc` == `1-rc`，`1.0` == `1`）。
fn version_tokens(version: &str) -> Vec<VersionToken> {
    let mut tokens = Vec::new();
    let lower = version.to_ascii_lowercase();
    let push = |tokens: &mut Vec<VersionToken>, part: &str| {
        let token = if part.starts_with(|c: char| c.is_ascii_digit()) {
            VersionToken::Number(part.trim_start_matches('0').to_owned())
        } else {
            while tokens.last().is_some_and(VersionToken::is_null) {
                tokens.pop();
            }
            VersionToken::Qualifier(part.to_owned())
        };
        tokens.push(token);
    };
    for part in lower.split(['.', '-']) {
        let mut start = 0;
        let bytes = part.as_bytes();
        for i in 1..bytes.len() {
            if bytes[i].is_ascii_digit() != bytes[i - 1].is_ascii_digit() {
                push(&mut tokens, &part[start..i]);
                start = i;
            }
        }
        push(&mut tokens, &part[start..]);
    }
    while tokens.last().is_some_and(VersionToken::is_null) {
        tokens.pop();
    }
    tokens
}

/// 比较两个 Maven 版本号。
// shortcut: not full GenericVersionScheme (unknown-qualifier and padding edge cases); upgrade if a real project mis-orders
fn compare_versions(a: &str, b: &str) -> Ordering {
    use VersionToken::{Number, Qualifier};
    let (a, b) = (version_tokens(a), version_tokens(b));
    for i in 0..a.len().max(b.len()) {
        let ordering = match (a.get(i), b.get(i)) {
            (Some(Number(x)), Some(Number(y))) => x.len().cmp(&y.len()).then_with(|| x.cmp(y)),
            (Some(Number(_)), Some(Qualifier(_))) => Ordering::Greater,
            (Some(Qualifier(_)), Some(Number(_))) => Ordering::Less,
            (Some(Qualifier(x)), Some(Qualifier(y))) => qualifier_rank(x).cmp(&qualifier_rank(y)),
            // 短的一方缺的项当作 `0` / 正式版
            (Some(Number(x)), None) => (!x.is_empty()).cmp(&false),
            (None, Some(Number(y))) => false.cmp(&!y.is_empty()),
            (Some(Qualifier(x)), None) => qualifier_rank(x).cmp(&qualifier_rank("")),
            (None, Some(Qualifier(y))) => qualifier_rank("").cmp(&qualifier_rank(y)),
            (None, None) => Ordering::Equal,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn parse_scope(scope: Option<&str>) -> Scope {
    match scope {
        Some("test") => Scope::Test,
        Some("provided") => Scope::Provided,
        Some("runtime") => Scope::Runtime,
        _ => Scope::Compile,
    }
}

/// 传递依赖的 scope 合成规则。返回 `None` 表示该传递依赖不进入 classpath。
pub(crate) fn combine_scope(parent: Scope, child: Scope) -> Option<Scope> {
    if matches!(child, Scope::Test | Scope::Provided) {
        return None;
    }
    Some(match (parent, child) {
        (Scope::Test, _) => Scope::Test,
        (Scope::Provided, _) => Scope::Provided,
        (Scope::Runtime, _) => Scope::Runtime,
        (Scope::Compile, Scope::Runtime) => Scope::Runtime,
        (Scope::Compile, _) => Scope::Compile,
    })
}

pub(crate) fn is_excluded(exclusions: &[Coord], coord: &Coord) -> bool {
    exclusions.iter().any(|e| {
        (e.group == "*" || e.group == coord.group)
            && (e.artifact == "*" || e.artifact == coord.artifact)
    })
}

/// 本地仓库里缺的构件，带上让 Maven 下载它所需的全部坐标。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MissingArtifact {
    group: String,
    artifact: String,
    version: String,
    /// 依赖的 `<type>`：`jar`、`test-jar`、`pom`……
    kind: String,
    classifier: Option<String>,
}

#[derive(Clone)]
struct ReactorArtifact {
    pom: PathBuf,
    version: String,
}

/// 见 [`Resolver::variants`]；第三项是空的时候就是 [`Resolver::cache`] 里的。
type Variant = (PathBuf, PomRole, Vec<bool>);

/// 正在构建的模块的继承链上的一个 POM。
struct Ancestor {
    /// 第一次读它时的路径
    path: PathBuf,
    /// [`RawPom::file_conditions`]
    file_conditions: Vec<FileCondition>,
    /// `file_conditions` 按 POM 自己的目录各自是否满足
    holds: Vec<bool>,
    parent: Option<PathBuf>,
}

struct Resolver<'a> {
    repo: PathBuf,
    /// See [`other_parent`]
    other_parent: Option<&'a OtherParent<'a>>,
    /// A reactor can contain multiple versions of the same group/artifact.
    reactor: FxHashMap<Coord, Vec<ReactorArtifact>>,
    /// (pom.xml 路径, 按什么身份读) → 有效 POM：几种读法的用户属性优先级和 `-P` 不同
    cache: FxHashMap<(PathBuf, PomRole), Option<Arc<Effective>>>,
    /// 按正在构建的模块的目录判断 `<file>` 条件、结果和各按自己的目录判断不同的父 POM。
    /// 第三项是它和它的父 POM 的 [`RawPom::file_conditions`] 各自是否满足：结果相同的模块共用一份
    variants: FxHashMap<Variant, Option<Arc<Effective>>>,
    /// 正在构建的模块的有效 POM：每处依赖都会问，不用每次再走一遍继承链
    modules: FxHashMap<(PathBuf, PomRole), Option<Arc<Effective>>>,
    /// (真实路径, 按什么身份读)：各模块的 `relativePath` 用不同的写法指向同一个父 POM 时共用它和它的有效 POM。
    /// 读不出来的 POM 是 `None`
    ancestors: FxHashMap<(PathBuf, PomRole), Option<Arc<Ancestor>>>,
    messages: Vec<String>,
    missing: FxHashSet<MissingArtifact>,
    /// `missing` 里要提示的，写成给用户看的样子
    missing_names: Vec<String>,
    /// 遇到缺件的次数（同一个构件重复算）：判断某个模块有没有缺件用
    missing_hits: usize,
    /// 见 [`CombineFacts::repository_modules`]
    repository_modules: FxHashSet<Coord>,
    /// See [`CombineFacts::hard`]
    hard: FxHashSet<Coord>,
    /// See [`CombineFacts::other_parents`]
    other_parents: FxHashSet<MissingArtifact>,
    /// 正在解析的模块直接声明的依赖里缺的
    missing_direct: Vec<MissingArtifact>,
    /// 正在解析的模块的 [`MavenImport::incomplete`] 和 [`MavenImport::library_poms`]
    incomplete: Vec<Missing>,
    library_poms: Vec<String>,
    /// 工程自己的 POM 导入的 BOM 有找不到的
    missing_bom: bool,
    /// [`Resolver::relocate`] 的结果：(坐标, 版本, `expand_own`) → relocation 之后的 (坐标, 版本)
    relocations: FxHashMap<(Coord, String, bool), (Coord, String)>,
    /// [`Resolver::imported_managed`] 的结果：按导入的 BOM（路径与读取身份，依次）共享
    imported_managed: FxHashMap<ImportedManagedKey, Arc<ManagedMap>>,
}

/// 时间戳快照版本（`1.0-20240101.120000-3`）的基础版本 `1.0-SNAPSHOT`；别的版本返回 `None`。
pub(crate) fn snapshot_base_version(version: &str) -> Option<String> {
    let (rest, build) = version.rsplit_once('-')?;
    let (base, stamp) = rest.rsplit_once('-')?;
    let (date, time) = stamp.split_once('.')?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    (digits(date, 8)
        && digits(time, 6)
        && !build.is_empty()
        && build.bytes().all(|b| b.is_ascii_digit()))
    .then(|| format!("{base}-SNAPSHOT"))
}

impl Resolver<'_> {
    /// Build the reactor index from the effective coordinates, not just the
    /// raw XML. Maven 3 accepts property expressions in groupId/artifactId
    /// (with warnings); the effective group can also use inherited properties.
    /// Keep the ordinary literal-coordinate path cheap for large reactors.
    fn index_reactor(&mut self, poms: &[PathBuf]) {
        let mut coordinates = Vec::new();
        for pom in poms {
            if let Some(raw) = read_raw_pom(pom) {
                let coord = Coord {
                    group: raw
                        .group
                        .or_else(|| raw.parent.as_ref().map(|p| p.group.clone()))
                        .unwrap_or_default(),
                    artifact: raw.artifact,
                };
                let entry = ReactorArtifact {
                    pom: pom.clone(),
                    version: raw
                        .version
                        .or_else(|| raw.parent.map(|p| p.version))
                        .unwrap_or_default(),
                };
                self.reactor
                    .entry(coord.clone())
                    .or_default()
                    .push(entry.clone());
                coordinates.push((coord, entry));
            }
        }
        let needs_interpolation = |coord: &Coord, entry: &ReactorArtifact| {
            coord.group.contains("${")
                || coord.artifact.contains("${")
                || entry.version.contains("${")
                || entry.version.is_empty()
        };
        if !coordinates
            .iter()
            .any(|(coord, entry)| needs_interpolation(coord, entry))
        {
            return;
        }

        // Effective POMs reuse the normal parent/property/profile machinery.
        // This preliminary read is only for identities, as BOM imports and
        // dependencies may still be resolved against the provisional index.
        for (coord, entry) in &mut coordinates {
            if !needs_interpolation(coord, entry) {
                continue;
            }
            if let Some(effective) = self.effective(&entry.pom, 0) {
                *coord = Coord {
                    group: effective.group.clone(),
                    artifact: effective.artifact.clone(),
                };
                entry.version = effective.version.clone();
            }
        }
        // Preserve ordering, including the existing last-wins policy for
        // duplicate *identical* GAVs. Discard provisional model state.
        self.reactor.clear();
        for (coord, entry) in coordinates {
            self.reactor.entry(coord).or_default().push(entry);
        }
        self.cache.clear();
        self.variants.clear();
        self.modules.clear();
        self.ancestors.clear();
        self.relocations.clear();
        self.messages.clear();
        self.missing.clear();
        self.missing_names.clear();
        self.missing_hits = 0;
        self.repository_modules.clear();
        self.other_parents.clear();
        self.imported_managed.clear();
        self.missing_direct.clear();
        self.missing_bom = false;
    }

    fn reactor_pom(&self, coord: &Coord, version: &str) -> Option<&PathBuf> {
        let entries = self.reactor.get(coord)?;
        if !version.is_empty() {
            if let Some(entry) = entries.iter().rev().find(|entry| entry.version == version) {
                return Some(&entry.pom);
            }
        }
        // Keep the incomplete-model fallback only when the version is not
        // known and a single module can be identified. A known mismatch is
        // an ordinary repository dependency, not a workspace module.
        if let [entry] = entries.as_slice() {
            if version.is_empty()
                || version.contains("${")
                || entry.version.is_empty()
                || entry.version.contains("${")
            {
                return Some(&entry.pom);
            }
        }
        None
    }

    fn reactor_versions(&self, coord: &Coord) -> impl Iterator<Item = &str> {
        self.reactor
            .get(coord)
            .into_iter()
            .flatten()
            .map(|entry| entry.version.as_str())
            .filter(|version| !version.is_empty() && !version.contains("${"))
    }

    /// 依赖声明里的版本。区间（`[1.0,2.0)`）和 Maven 一样取落在区间里的最高版本，候选只看本地仓库里的
    /// 版本目录（不读 `maven-metadata*.xml`）：优先取目录里有依赖要用的文件 `{artifact}-{v}{suffix}`
    /// （见 `artifact_suffix`）的最高版本，避免离线或远程仓库不可达时因别的工程留下的纯 pom 目录顶掉已有构件；
    /// 区间里没有任何版本有构件文件时，退而取有 `.pom` 的最高版本（展开已安装的传递依赖并按缺件
    /// 交给 Maven 补下载）；只有 `*.lastUpdated` 的目录不算候选；一个都没有时原样返回区间，
    /// 交给 Maven 自己按区间下载。元版本 `RELEASE` / `LATEST` 见 [`Resolver::resolve_meta_version`]。
    /// 软性版本（`1.0`）原样返回。
    fn resolve_version(&self, group: &str, artifact: &str, spec: &str, suffix: &str) -> String {
        if matches!(spec, "RELEASE" | "LATEST") {
            return self.resolve_meta_version(group, artifact, spec, suffix);
        }
        let Some(ranges) = parse_range(spec) else {
            return spec.to_owned();
        };
        if let [(Some((lower, true)), Some((upper, true)))] = ranges.as_slice() {
            if lower == upper {
                return lower.clone();
            }
        }
        let coord = Coord {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
        };
        if let Some(module_version) = self
            .reactor_versions(&coord)
            .filter(|version| ranges.iter().any(|range| in_range(version, range)))
            .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
        {
            // A range can select either the reactor version or a higher
            // installed artifact. Compare actual versions, not the bounds.
            let versions: Vec<String> = self
                .local_versions(group, artifact)
                .into_iter()
                .filter(|v| ranges.iter().any(|range| in_range(v, range)))
                .collect();
            let repository = self.highest_installed(group, artifact, &versions, suffix);
            return repository
                .filter(|v| {
                    compare_versions(v, module_version)
                        .then_with(|| v.as_str().cmp(module_version))
                        .is_gt()
                })
                .unwrap_or_else(|| module_version.to_owned());
        }
        self.local_range_version(group, artifact, &ranges, suffix)
            .unwrap_or_else(|| spec.to_owned())
    }

    fn local_range_version(
        &self,
        group: &str,
        artifact: &str,
        ranges: &[(RangeBound, RangeBound)],
        suffix: &str,
    ) -> Option<String> {
        let in_range_versions: Vec<String> = self
            .local_versions(group, artifact)
            .into_iter()
            .filter(|v| ranges.iter().any(|range| in_range(v, range)))
            .collect();
        self.highest_installed(group, artifact, &in_range_versions, suffix)
    }

    /// 元版本：`RELEASE` 是最新的正式版，`LATEST` 是最新的版本（含 SNAPSHOT）。先看本地仓库里
    /// `maven-metadata*.xml` 记下的 `<release>` / `<latest>`（Maven 解析出的就是它们），那个版本有构件时
    /// 用它；否则和区间一样，在本地的版本目录里挑（`RELEASE` 不算 SNAPSHOT）。都没有时原样返回，交给 Maven。
    fn resolve_meta_version(
        &self,
        group: &str,
        artifact: &str,
        spec: &str,
        suffix: &str,
    ) -> String {
        let coord = Coord {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
        };
        let release = spec == "RELEASE";
        let dir = self.repo.join(group.replace('.', "/")).join(artifact);
        let recorded: Vec<String> = inputs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.starts_with("maven-metadata") && name.ends_with(".xml")
                })
            })
            .filter_map(|entry| {
                let root = xml::parse(&inputs::read_to_string(entry.path()).ok()?)?;
                let versioning = root.child("versioning")?;
                let version = if release {
                    versioning.child_text("release")
                } else {
                    versioning
                        .child_text("latest")
                        .or_else(|| versioning.child_text("release"))
                };
                Some(version?.trim().to_owned())
            })
            .filter(|v| !v.is_empty())
            .collect();
        let has_file = |v: &String| {
            self.artifact_dir(group, artifact, v)
                .join(format!("{artifact}-{v}{suffix}"))
                .probe_file()
                || self.reactor_pom(&coord, v).is_some()
        };
        if let Some(version) = recorded
            .iter()
            .filter(|v| has_file(v))
            .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
        {
            return version.clone();
        }
        let candidates: Vec<String> = self
            .local_versions(group, artifact)
            .into_iter()
            .filter(|v| !release || !v.ends_with("-SNAPSHOT"))
            .collect();
        self.highest_installed(group, artifact, &candidates, suffix)
            .or_else(|| {
                self.reactor_versions(&coord)
                    .filter(|v| !release || !v.ends_with("-SNAPSHOT"))
                    .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| spec.to_owned())
    }

    /// 本地仓库里一个构件的各个版本目录的名字。
    fn local_versions(&self, group: &str, artifact: &str) -> Vec<String> {
        let dir = self.repo.join(group.replace('.', "/")).join(artifact);
        inputs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter(|entry| entry.path().probe_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    }

    /// `versions` 里目录中有 `{artifact}-{v}{suffix}` 的最高版本；一个都没有时取有 `.pom` 的最高版本。
    fn highest_installed(
        &self,
        group: &str,
        artifact: &str,
        versions: &[String],
        suffix: &str,
    ) -> Option<String> {
        let highest_with = |ext: &str| {
            versions
                .iter()
                .filter(|v| {
                    self.artifact_dir(group, artifact, v)
                        .join(format!("{artifact}-{v}{ext}"))
                        .probe_file()
                })
                // `1.0` 和 `1.0.0` 相等时按字符串定下来，不受目录顺序影响
                .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
                .cloned()
        };
        highest_with(suffix).or_else(|| (suffix != ".pom").then(|| highest_with(".pom")).flatten())
    }

    /// 版本目录。时间戳快照（`1.0-20240101.120000-3`，依赖里直接写了某一次发布）和 Maven 一样放在
    /// 基础版本的目录（`1.0-SNAPSHOT/`）里，文件名仍带时间戳。
    fn artifact_dir(&self, group: &str, artifact: &str, version: &str) -> PathBuf {
        self.repo
            .join(group.replace('.', "/"))
            .join(artifact)
            .join(snapshot_base_version(version).as_deref().unwrap_or(version))
    }

    fn repo_pom(&self, group: &str, artifact: &str, version: &str) -> PathBuf {
        self.artifact_dir(group, artifact, version)
            .join(format!("{artifact}-{version}.pom"))
    }

    fn pom_for(&self, coord: &Coord, version: &str) -> PathBuf {
        match self.reactor_pom(coord, version) {
            Some(path) => path.clone(),
            None => self.repo_pom(&coord.group, &coord.artifact, version),
        }
    }

    /// 本地仓库里的 POM（依赖、父 POM、BOM）按 [`xml::read_lossy`] 读，和 Maven 一样：读不进来时
    /// 它带进来的依赖全都没了，也不报缺件。工程自己的 POM 和找工程用的仍照 [`xml::read`]。
    /// 和 Maven 一样只给工作区里的 POM 补全 parent 缺的坐标，本地仓库里的不补。
    fn read_raw_pom_as(&self, path: &Path, role: PomRole) -> Option<RawPom> {
        self.read_raw_pom_in(path, role, None)
    }

    /// `basedir` 见 [`parse_raw_pom`]，`None` 是 POM 自己的目录。
    fn read_raw_pom_in(
        &self,
        path: &Path,
        role: PomRole,
        basedir: Option<&Path>,
    ) -> Option<RawPom> {
        let basedir = basedir.unwrap_or(pom_dir(path));
        if path.starts_with(&self.repo) {
            parse_raw_pom(path, &xml::read_lossy(path)?, role, None, basedir)
        } else {
            parse_raw_pom(path, &xml::read(path)?, role, Some(0), basedir)
        }
    }

    /// 构件 POM 里写了 `<distributionManagement><relocation>` 时，和 Maven 一样改按新坐标解析
    /// （老构件在仓库里只留一个指向新坐标的 POM）。relocation 没写的项沿用原来的；
    /// 坐标没变（只有 `<message>`）或绕成环时停下。
    ///
    /// 每条依赖边都要问一次，结果按坐标缓存，免得同一个 POM 反复读、反复解析。
    ///
    /// `expand_own`：relocation 里的 `${project.version}` 等也换成这个 POM 自己的坐标，见
    /// [`Resolver::relocate_dependency`]。
    fn relocate(&mut self, coord: &Coord, version: &str, expand_own: bool) -> (Coord, String) {
        let key = (coord.clone(), version.to_owned(), expand_own);
        if let Some(relocated) = self.relocations.get(&key) {
            return relocated.clone();
        }
        let relocated = self.follow_relocations(coord, version, expand_own);
        self.relocations.insert(key, relocated.clone());
        relocated
    }

    /// 依赖的 relocation。`io.quarkus:quarkus-junit5` 的写着 `${project.version}`，版本是从 `<parent>` 继承的。
    /// Maven 不按 relocation 找父 POM 和 BOM，所以只有依赖这样展开。
    ///
    /// Maven 对新坐标会再套一遍受管信息和排除项，这里没有：它们会改变结果时保留没展开的坐标，
    /// 当作缺件交给 `mvn`。
    fn relocate_dependency(&mut self, root: &Effective, pending: &Pending) -> (Coord, String) {
        let unresolved = |(coord, version): &(Coord, String)| {
            [&coord.group, &coord.artifact, version]
                .into_iter()
                .any(|value| value.contains("${"))
        };
        let old = pending.dep.coord();
        let declared = self.relocate(&old, &pending.version, false);
        if !unresolved(&declared) {
            return declared;
        }
        let relocated = self.relocate(&old, &pending.version, true);
        let (coord, version) = &relocated;
        let mut key = pending.dep.managed_key();
        key.0.clone_from(&coord.group);
        key.1.clone_from(&coord.artifact);
        // 直接依赖的版本和 scope 就是写的那个，不受管理
        let managed = root.managed.get(&key).is_some_and(|managed| {
            !managed.exclusions.is_empty()
                || !pending.direct
                    && (managed.scope.is_some()
                        || managed.version.as_ref().is_some_and(|v| v != version))
        });
        let excluded = !pending.direct && is_excluded(&pending.exclusions, coord);
        if unresolved(&relocated) || managed || excluded {
            declared
        } else {
            relocated
        }
    }

    fn follow_relocations(
        &self,
        coord: &Coord,
        version: &str,
        expand_own: bool,
    ) -> (Coord, String) {
        let mut coord = coord.clone();
        let mut version = version.to_owned();
        let mut visited = FxHashSet::default();
        while visited.insert((coord.group.clone(), coord.artifact.clone(), version.clone())) {
            let path = self.pom_for(&coord, &version);
            // Maven 不看工作区里的模块自己的 relocation；不展开时照旧
            if expand_own && !path.starts_with(&self.repo) {
                break;
            }
            let Some(raw) = self.read_raw_pom_as(&path, PomRole::Descriptor) else {
                break;
            };
            let Some(relocation) = &raw.relocation else {
                break;
            };
            let properties: FxHashMap<String, String> = raw.properties.into_iter().collect();
            let parent = raw.parent.as_ref();
            let own = [
                ("groupId", raw.group.as_ref().or(parent.map(|p| &p.group))),
                ("artifactId", Some(&raw.artifact)),
                (
                    "version",
                    raw.version.as_ref().or(parent.map(|p| &p.version)),
                ),
            ];
            let resolve = |value: &str| {
                let mut value = value.to_owned();
                for (field, own) in own.iter().filter(|_| expand_own) {
                    let Some(own) = own else { continue };
                    for prefix in ["project", "pom"] {
                        value = value.replace(&format!("${{{prefix}.{field}}}"), own);
                    }
                }
                interpolate(&value, &properties)
            };
            let group = relocation
                .group
                .as_deref()
                .map(resolve)
                .unwrap_or_else(|| coord.group.clone());
            let artifact = relocation
                .artifact
                .as_deref()
                .map(resolve)
                .unwrap_or_else(|| coord.artifact.clone());
            let new_version = relocation
                .version
                .as_deref()
                .map(resolve)
                .unwrap_or_else(|| version.clone());
            if group == coord.group && artifact == coord.artifact && new_version == version {
                break;
            }
            coord = Coord { group, artifact };
            version = new_version;
        }
        (coord, version)
    }

    /// 依次导入 `boms`（POM 路径、读取身份和解析结果）得到的受管条目：先导入的优先。
    /// 导入同一组 BOM 的 POM 共用一张表；有效 POM 按 `(路径, PomRole)` 缓存，同一键的内容不会变。
    fn imported_managed(
        &mut self,
        boms: Vec<(PathBuf, PomRole, Arc<Effective>)>,
    ) -> Arc<ManagedMap> {
        if boms.is_empty() {
            return Arc::default();
        }
        let key: ImportedManagedKey = boms
            .iter()
            .map(|(path, role, _)| (path.clone(), *role))
            .collect();
        if let Some(cached) = self.imported_managed.get(&key) {
            return cached.clone();
        }
        let mut table = FxHashMap::default();
        for (_, _, bom) in &boms {
            for (key, managed) in bom.managed.iter() {
                table.entry(key.clone()).or_insert_with(|| managed.clone());
            }
        }
        let table = Arc::new(table);
        self.imported_managed.insert(key, table.clone());
        table
    }

    /// 工程自己的有效 POM（reactor 模块和它们的父 POM）。
    fn effective(&mut self, pom_path: &Path, depth: u32) -> Option<Arc<Effective>> {
        self.effective_as(pom_path, depth, PomRole::Project, true)
    }

    /// `building`：是正在构建的模块，它和它的父 POM 的 `<activation><file>` 都按它的目录判断；
    /// 不是时（BOM、依赖的描述 POM）每个 POM 按自己的目录。
    fn effective_as(
        &mut self,
        pom_path: &Path,
        depth: u32,
        role: PomRole,
        building: bool,
    ) -> Option<Arc<Effective>> {
        // 没有 `-P` 和 `settings.xml` 的属性时导入的 BOM 和工程自己的 POM 读出来一样，共用缓存
        let role = match role {
            PomRole::Import
                if EXPLICIT_PROFILES.with(|p| p.borrow().is_empty())
                    && SETTINGS_PROPERTIES.with(|p| p.borrow().is_empty()) =>
            {
                PomRole::Project
            }
            role => role,
        };
        if building {
            let key = (pom_path.to_path_buf(), role);
            if let Some(known) = self.modules.get(&key) {
                return known.clone();
            }
            let result = self.module_effective(pom_path, depth, role);
            self.modules.insert(key, result.clone());
            return result;
        }
        let key = (pom_path.to_path_buf(), role);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if depth > 32 {
            return None;
        }
        // 先占位，遇到循环的父子关系时直接返回 None
        self.cache.insert(key.clone(), None);
        let result = self.read_raw_pom_as(pom_path, role).map(|raw| {
            let parent = raw.parent.as_ref().and_then(|parent| {
                let (path, _) = self.parent_pom(pom_path, parent);
                self.effective_as(&path, depth + 1, role, false)
            });
            Arc::new(self.compute_effective(pom_path, raw, parent, depth, role))
        });
        self.cache.insert(key, result.clone());
        result
    }

    fn variant(&self, key: &Variant) -> Option<Option<Arc<Effective>>> {
        match key.2.is_empty() {
            true => self.cache.get(&(key.0.clone(), key.1)).cloned(),
            false => self.variants.get(key).cloned(),
        }
    }

    fn insert_variant(&mut self, key: Variant, effective: Option<Arc<Effective>>) {
        match key.2.is_empty() {
            true => self.cache.insert((key.0, key.1), effective),
            false => self.variants.insert(key, effective),
        };
    }

    fn module_effective(
        &mut self,
        pom_path: &Path,
        depth: u32,
        role: PomRole,
    ) -> Option<Arc<Effective>> {
        let basedir = pom_dir(pom_path);
        let (lineage, mut read) = self.lineage(pom_path, role);
        let holds: Vec<Vec<bool>> = lineage
            .iter()
            .map(|(_, pom)| {
                pom.file_conditions
                    .iter()
                    .map(|c| c.holds(basedir))
                    .collect()
            })
            .collect();
        let as_module = |i: usize| {
            let mut poms = lineage[i..].iter().zip(&holds[i..]);
            if poms.all(|((_, pom), holds)| pom.holds == *holds) {
                Vec::new()
            } else {
                holds[i..].concat()
            }
        };
        // 从最近的一个算过的往下算。先占位：导入的 BOM 又继承了正在算的 POM 时直接得到 `None`
        let mut result = None;
        let mut pending = Vec::new();
        for (i, (path, _)) in lineage.iter().enumerate() {
            let key = (path.clone(), role, as_module(i));
            if let Some(cached) = self.variant(&key) {
                result = cached;
                break;
            }
            self.insert_variant(key.clone(), None);
            pending.push(key);
        }
        while let Some(key) = pending.pop() {
            let raw = match read[pending.len()].take() {
                Some(raw) => Some(raw),
                None => self.read_raw_pom_in(&key.0, role, Some(basedir)),
            };
            result = raw
                .map(|raw| self.compute_effective(&key.0, raw, result.take(), depth, role))
                .map(Arc::new);
            self.insert_variant(key, result.clone());
        }
        result
    }

    /// `pom_path` 和它的父 POM，从近到远，以及这次读过的（按链上的位置，之前就知道的是 `None`）。
    /// 绕成环时在重复的地方断开。
    #[allow(clippy::type_complexity)]
    fn lineage(
        &mut self,
        pom_path: &Path,
        role: PomRole,
    ) -> (Vec<(PathBuf, Arc<Ancestor>)>, Vec<Option<RawPom>>) {
        let basedir = pom_dir(pom_path);
        let mut lineage = Vec::new();
        let mut read = Vec::new();
        // `relativePath` 互相指来指去时路径每绕一圈都更长，按真实路径认出循环
        let mut seen = Vec::new();
        let mut next = Some(pom_path.to_path_buf());
        while let Some(path) = next.take() {
            // 只解析目录：POM 文件本身是符号链接时，`..` 和 `<file>` 看的是链接所在的目录
            let real_path = match (inputs::canonicalize(pom_dir(&path)), path.file_name()) {
                (Ok(dir), Some(name)) => dir.join(name),
                _ => path.clone(),
            };
            if seen.contains(&real_path) {
                break;
            }
            seen.push(real_path.clone());
            let key = (real_path, role);
            let mut raw = None;
            let known = self.ancestors.get(&key).cloned();
            let pom = known.unwrap_or_else(|| {
                raw = self.read_raw_pom_in(&path, role, Some(basedir));
                let pom = raw.as_mut().map(|raw| {
                    let file_conditions = std::mem::take(&mut raw.file_conditions);
                    let parent = raw.parent.as_ref();
                    Arc::new(Ancestor {
                        holds: file_conditions
                            .iter()
                            .map(|c| c.holds(pom_dir(&path)))
                            .collect(),
                        file_conditions,
                        parent: parent.map(|parent| self.parent_pom(&path, parent).0),
                        path: path.clone(),
                    })
                });
                self.ancestors.insert(key, pom.clone());
                pom
            });
            let Some(pom) = pom else { break };
            next = pom.parent.clone();
            // 模块自己的目录按它自己的写法；父 POM 不管从哪个模块找来都用同一个写法，才共用得到
            let path = if lineage.is_empty() {
                path
            } else {
                pom.path.clone()
            };
            lineage.push((path, pom));
            read.push(raw);
        }
        (lineage, read)
    }

    /// 父 POM 的路径，以及它是不是工作区里的。
    fn parent_pom(&mut self, pom_path: &Path, parent: &RawParent) -> (PathBuf, bool) {
        let relative = parent.relative_path.as_deref().unwrap_or("../pom.xml");
        let mut local = pom_dir(pom_path).join(relative);
        if local.probe_dir() {
            local = local.join("pom.xml");
        }
        // Like Maven, a POM from the repository takes its parent from the repository too
        let local_matches = !pom_path.starts_with(&self.repo)
            && !relative.is_empty()
            && local.probe_file()
            && self
                .read_raw_pom_as(&local, PomRole::Project)
                .is_some_and(|candidate| local_parent_matches(parent, &candidate));
        if local_matches {
            return (local, true);
        }
        let coord = Coord {
            group: parent.group.clone(),
            artifact: parent.artifact.clone(),
        };
        // Maven resolves a parent POM from the reactor too, even when
        // `<relativePath/>` disables the literal local lookup; m2e/JDT and
        // a reactor build do the same, so a workspace parent does not need
        // to be installed in the local repository.
        let reactor_parent = match parse_range(&parent.version) {
            Some(ranges) => {
                let version = self
                    .reactor_versions(&coord)
                    .filter(|version| ranges.iter().any(|range| in_range(version, range)))
                    .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
                    .map(str::to_owned);
                version.and_then(|version| self.reactor_pom(&coord, &version).cloned())
            }
            None => self.reactor_pom(&coord, &parent.version).cloned(),
        };
        if let Some(reactor_parent) = reactor_parent {
            return (reactor_parent, false);
        }
        self.repository_modules.insert(coord.clone());
        // A version range that did not match the local parent
        // still resolves against the repository, not the reactor.
        let version = parse_range(&parent.version)
            .and_then(|ranges| {
                self.local_range_version(&parent.group, &parent.artifact, &ranges, ".pom")
            })
            .unwrap_or_else(|| parent.version.clone());
        let (relocated, version) = self.relocate(&coord, &version, false);
        let installed = self.repo_pom(&relocated.group, &relocated.artifact, &version);
        let other = self.other_pom(pom_path, coord, &parent.version);
        (other.unwrap_or(installed), false)
    }

    /// The POM of another project for a parent or BOM that `pom_path` names and that is not installed.
    /// A POM from the repository takes both from the repository only.
    fn other_pom(&mut self, pom_path: &Path, coord: Coord, version: &str) -> Option<PathBuf> {
        let find = self.other_parent?;
        if pom_path.starts_with(&self.repo)
            || version.contains("${")
            || self
                .repo_pom(&coord.group, &coord.artifact, version)
                .probe_file()
        {
            return None;
        }
        let key = (coord, version.to_owned());
        let found = find(&key)?;
        let (Coord { group, artifact }, version) = key;
        self.other_parents.insert(MissingArtifact {
            group,
            artifact,
            version,
            kind: "pom".to_owned(),
            classifier: None,
        });
        Some(found)
    }

    /// The BOM that another project has at `path`, as Maven reads it once that project is installed.
    /// `None` when what gets installed is not this POM.
    fn borrowed_bom(
        &mut self,
        path: &Path,
        bom: &RawDep,
        version: &str,
        depth: u32,
        role: PomRole,
    ) -> Option<Arc<Effective>> {
        let found = self.effective_as(path, depth, role, false)?;
        if (
            found.group.as_str(),
            found.artifact.as_str(),
            found.version.as_str(),
        ) != (bom.group.as_str(), bom.artifact.as_str(), version)
        {
            return None;
        }
        match flatten_mode(&found.files).as_deref() {
            None | Some("resolveCiFriendliesOnly") => Some(found),
            Some("bom") => {
                // Installed without its parent, so without the versions that only the parent manages
                let raw = self.read_raw_pom_as(path, role)?;
                let Some(parent) = &raw.parent else {
                    return Some(found);
                };
                let (parent, _) = self.parent_pom(path, parent);
                let mut parent = (*self.effective_as(&parent, depth + 1, role, false)?).clone();
                parent.raw_managed.clear();
                let parent = Some(Arc::new(parent));
                Some(Arc::new(
                    self.compute_effective(path, raw, parent, depth, role),
                ))
            }
            // Without dependencyManagement, or a mode that is not known here
            Some(_) => None,
        }
    }

    fn compute_effective(
        &mut self,
        pom_path: &Path,
        raw: RawPom,
        parent: Option<Arc<Effective>>,
        depth: u32,
        role: PomRole,
    ) -> Effective {
        let dir = pom_dir(pom_path).to_path_buf();
        if let (Some(p), None) = (&raw.parent, &parent) {
            let (path, local) = self.parent_pom(pom_path, p);
            if !local && !path.probe_file() {
                self.missing.insert(missing_parent(p));
            }
            let message = base_db::tr!(
                "找不到父 POM {}:{}:{}（{} 需要它）",
                "Parent POM {}:{}:{} not found (required by {})",
                p.group,
                p.artifact,
                p.version,
                pom_path.display()
            );
            // 条件结果不同的模块各算一次它的父 POM
            if !self.messages.contains(&message) {
                self.messages.push(message);
            }
        }

        let mut eff = Effective {
            dir,
            artifact: raw.artifact.clone(),
            packaging: raw.packaging.clone(),
            incomplete: match &parent {
                Some(parent) => parent.lineage.0,
                None => raw.parent.is_some(),
            },
            ..Effective::default()
        };
        eff.files.push(pom_path.to_path_buf());
        eff.modules.clone_from(&raw.modules);
        if let (Some(p), None) = (&raw.parent, &parent) {
            eff.missing_poms
                .push(format!("{}:{}:{} (pom)", p.group, p.artifact, p.version));
        }
        if let Some(parent) = &parent {
            eff.missing_poms.clone_from(&parent.lineage.1);
            eff.files.extend(parent.files.iter().cloned());
            eff.properties = parent.properties.clone();
            for (key, value) in &parent.shadowed_properties {
                if let Some(value) = value {
                    eff.properties.insert((*key).to_owned(), value.clone());
                } else {
                    eff.properties.remove(*key);
                }
            }
            eff.raw_deps = parent.raw_deps.clone();
            eff.raw_managed = parent.raw_managed.clone();
            eff.source_dir = parent.source_dir.clone();
            eff.test_source_dir = parent.test_source_dir.clone();
            eff.extra_sources = parent.extra_sources.clone();
            eff.extra_test_sources = parent.extra_test_sources.clone();
            eff.added_sources = parent.added_sources.clone();
            eff.compile_filters = parent.compile_filters.clone();
            eff.compiler_declarations = parent.compiler_declarations;
            eff.compiler_lifecycle_unclear = parent.compiler_lifecycle_unclear;
            eff.main_compiler_args = parent.main_compiler_args.clone();
            eff.build_dir = parent.build_dir.clone();
            eff.output_dir = parent.output_dir.clone();
            eff.test_output_dir = parent.test_output_dir.clone();
            eff.raw_level = parent.raw_level.clone();
            eff.raw_release = parent.raw_release.clone();
            eff.raw_test_level = parent.raw_test_level.clone();
            eff.raw_test_release = parent.raw_test_release.clone();
            eff.raw_encoding = parent.raw_encoding.clone();
            eff.level = parent.level;
            eff.release = parent.release;
            eff.test_level = parent.test_level;
            eff.test_release = parent.test_release;
            eff.preview = parent.preview;
            eff.raw_toolchain = parent.raw_toolchain.clone();
            eff.groovy_sources = parent.groovy_sources;
            eff.toolchain = parent.toolchain;
        }
        eff.group = raw
            .group
            .clone()
            .or_else(|| raw.parent.as_ref().map(|p| p.group.clone()))
            .unwrap_or_default();
        eff.version = raw
            .version
            .clone()
            .or_else(|| raw.parent.as_ref().map(|p| p.version.clone()))
            .unwrap_or_default();

        for (key, value) in &raw.properties {
            eff.properties.insert(key.clone(), value.clone());
        }
        if matches!(role, PomRole::Project | PomRole::Module) {
            SETTINGS_PROPERTIES.with(|settings| eff.properties.extend(settings.borrow().clone()));
        }
        // 用户属性：工程的 POM 和命令行一样，优先于 POM 里的同名属性（`project.*` 除外，
        // 它们在下面才写入）；依赖的描述 POM 里只补上没定义的，Maven 把它们并进系统属性（MNG-7563）
        USER_PROPERTIES.with(|user| {
            for (key, value) in user.borrow().iter() {
                if role != PomRole::Descriptor || !eff.properties.contains_key(key) {
                    eff.properties.insert(key.clone(), value.clone());
                }
            }
        });
        if let Some(p) = &raw.parent {
            let (parent_group, parent_artifact, parent_version) = match &parent {
                Some(parent) => (&parent.group, &parent.artifact, &parent.version),
                None => (&p.group, &p.artifact, &p.version),
            };
            for prefix in ["project.parent", "pom.parent", "parent"] {
                eff.properties
                    .insert(format!("{prefix}.groupId"), parent_group.clone());
                eff.properties
                    .insert(format!("{prefix}.artifactId"), parent_artifact.clone());
                eff.properties
                    .insert(format!("{prefix}.version"), parent_version.clone());
            }
        }
        if let Some(maven) = &raw.prerequisites_maven {
            for key in ["project.prerequisites.maven", "pom.prerequisites.maven"] {
                let previous = eff.properties.insert(key.to_owned(), maven.clone());
                eff.shadowed_properties.push((key, previous));
            }
        }
        eff.version = interpolate(&eff.version, &eff.properties);
        eff.group = interpolate(&eff.group, &eff.properties);
        eff.artifact = interpolate(&eff.artifact, &eff.properties);
        for prefix in ["project", "pom"] {
            eff.properties
                .insert(format!("{prefix}.groupId"), eff.group.clone());
            eff.properties
                .insert(format!("{prefix}.artifactId"), eff.artifact.clone());
            eff.properties
                .insert(format!("{prefix}.version"), eff.version.clone());
        }
        let basedir = eff.dir.to_string_lossy().into_owned();
        eff.properties
            .insert("project.basedir".into(), basedir.clone());
        eff.properties.insert("pom.basedir".into(), basedir.clone());
        eff.properties.insert("basedir".into(), basedir);

        eff.lineage = (eff.incomplete, eff.missing_poms.clone());
        let unfound = parent.as_ref().is_some_and(|parent| parent.incomplete);
        // 自己声明的 dependencyManagement 覆盖继承来的；BOM 只补缺（先导入的优先，子模块的在前）
        // Like Maven, a BOM that the child imports again replaces the inherited import
        let again: FxHashSet<_> = raw
            .managed
            .iter()
            .filter(|dep| dep.scope.as_deref() == Some("import"))
            .map(|dep| dep.managed_key())
            .collect();
        if !again.is_empty() {
            eff.raw_managed
                .retain(|dep| !again.contains(&dep.managed_key()));
        }
        eff.raw_managed.splice(0..0, raw.managed.iter().cloned());
        let mut boms: Vec<RawDep> = Vec::new();
        for dep in &eff.raw_managed {
            let dep = interpolate_dep(dep, &eff.properties);
            if dep.kind.as_deref() == Some("pom") && dep.scope.as_deref() == Some("import") {
                boms.push(dep);
                continue;
            }
            eff.managed.own.entry(dep.managed_key()).or_insert(Managed {
                version: dep.version,
                scope: dep.scope,
                exclusions: dep.exclusions,
                system_path: dep.system_path,
            });
        }
        let mut invalid_bom = None;
        let mut imported_boms: Vec<(PathBuf, PomRole, Arc<Effective>)> = Vec::new();
        for bom in boms {
            let Some(version) = bom
                .version
                .as_deref()
                .map(|v| self.resolve_version(&bom.group, &bom.artifact, v, ".pom"))
            else {
                eff.missing_poms.push(no_version(&bom));
                continue;
            };
            self.repository_modules.insert(bom.coord());
            let named = version.clone();
            let (bom_coord, version) = self.relocate(&bom.coord(), &version, false);
            let mut path = self.pom_for(&bom_coord, &version);
            let bom_role = match role {
                PomRole::Project | PomRole::Module | PomRole::Import => PomRole::Import,
                PomRole::Descriptor => PomRole::Descriptor,
            };
            let mut found = self.effective_as(&path, depth + 1, bom_role, false);
            if found.is_none() {
                if let Some(other) = self.other_pom(pom_path, bom.coord(), &named) {
                    found = self.borrowed_bom(&other, &bom, &named, depth + 1, bom_role);
                    path = other;
                }
            }
            match found {
                Some(imported) => {
                    eff.incomplete |= imported.incomplete;
                    eff.missing_poms
                        .extend(imported.missing_poms.iter().cloned());
                    if imported.invalid {
                        invalid_bom = Some(format!("{}:{}", bom.group, bom.artifact));
                    }
                    imported_boms.push((path, bom_role, imported));
                }
                // 依赖库自己（或它的父 POM）导入的 BOM 只影响它没写版本号的那些传递依赖，
                // Maven 遇到这种缺件也只是跳过：不算缺件，免得为此去跑 `mvn`
                None if pom_path.starts_with(&self.repo) => {
                    eff.incomplete = true;
                    eff.missing_poms
                        .push(format!("{}:{}:{version} (pom)", bom.group, bom.artifact));
                }
                None => {
                    // As before, for a BOM that an incomplete parent names
                    eff.incomplete |= unfound;
                    eff.missing_poms
                        .push(format!("{}:{}:{version} (pom)", bom.group, bom.artifact));
                    self.missing_bom = true;
                    self.note_missing(MissingArtifact {
                        group: bom.group.clone(),
                        artifact: bom.artifact.clone(),
                        version,
                        kind: "pom".to_owned(),
                        classifier: None,
                    });
                }
            }
        }
        // 几个 BOM 常常导入同一个
        eff.missing_poms = distinct(std::mem::take(&mut eff.missing_poms));
        eff.managed.imported = self.imported_managed(imported_boms);

        eff.groovy_sources |= raw.groovy_sources;
        // #673: a child's own dependency declaration overrides an inherited one.
        // Like Maven, the child's declarations come first and the inherited ones it
        // doesn't redeclare (same group:artifact:type:classifier) follow: between two
        // equally near versions the first declaration wins, and the class path keeps this order.
        let local_keys: FxHashSet<_> = raw.deps.iter().map(|dep| dep.managed_key()).collect();
        eff.raw_deps
            .retain(|dep| !local_keys.contains(&dep.managed_key()));
        eff.raw_deps.splice(0..0, raw.deps.iter().cloned());
        eff.deps = eff
            .raw_deps
            .iter()
            .map(|dep| interpolate_dep(dep, &eff.properties))
            .collect();
        // Maven 也是先去掉重复的声明，再检查 POM 是否有效
        if !raw.profile_deps && local_keys.len() < raw.deps.len() {
            keep_last_declarations(&mut eff.deps, &eff.raw_deps, raw.deps.len());
        }
        // 工程自己的 POM 无效时 Maven 直接失败，这里照常尽量解析；只看本地仓库里的
        if pom_path.starts_with(&self.repo) {
            if let Some(reason) = invalid_bom.or_else(|| invalid_reason(&eff)) {
                eff.invalid = true;
                tracing::info!("无效的 POM {}：{reason}", pom_path.display());
            }
        }
        for (raw_dir, eff_dir) in [
            (&raw.source_dir, &mut eff.source_dir),
            (&raw.test_source_dir, &mut eff.test_source_dir),
            (&raw.build_dir, &mut eff.build_dir),
            (&raw.output_dir, &mut eff.output_dir),
            (&raw.test_output_dir, &mut eff.test_output_dir),
        ] {
            if let Some(dir) = raw_dir {
                *eff_dir = Some(dir.clone());
            }
        }
        eff.extra_sources.extend(raw.extra_sources.iter().cloned());
        eff.extra_test_sources
            .extend(raw.extra_test_sources.iter().cloned());
        eff.added_sources.extend(raw.added_sources.iter().cloned());
        for (all, own) in eff.compile_filters.iter_mut().zip(&raw.compile_filters) {
            all.merge(own);
        }
        eff.compiler_declarations = eff
            .compiler_declarations
            .saturating_add(raw.compiler_declarations);
        eff.compiler_lifecycle_unclear |= raw.compiler_lifecycle_unclear;
        eff.main_compiler_args
            .extend(raw.main_compiler_args.iter().cloned());
        let mut seen = FxHashSet::default();
        eff.extra_sources
            .retain(|source| seen.insert(source.clone()));
        let mut seen = FxHashSet::default();
        eff.extra_test_sources
            .retain(|source| seen.insert(source.clone()));

        for (own, inherited) in [
            (&raw.compiler_level, &mut eff.raw_level),
            (&raw.compiler_release, &mut eff.raw_release),
            (&raw.compiler_test_level, &mut eff.raw_test_level),
            (&raw.compiler_test_release, &mut eff.raw_test_release),
            (&raw.compiler_encoding, &mut eff.raw_encoding),
            (&raw.toolchain_jdk, &mut eff.raw_toolchain),
        ] {
            if own.is_some() {
                inherited.clone_from(own);
            }
        }
        let level = eff
            .raw_level
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.release").cloned())
            .or_else(|| eff.properties.get("maven.compiler.source").cloned())
            .or_else(|| eff.properties.get("java.version").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if level.is_some() {
            eff.level = level;
        }
        let release = eff
            .raw_release
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.release").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if release.is_some() {
            eff.release = release;
        }
        let test_level = eff
            .raw_test_level
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.testRelease").cloned())
            .or_else(|| eff.properties.get("maven.compiler.testSource").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if test_level.is_some() {
            eff.test_level = test_level;
        }
        let test_release = eff
            .raw_test_release
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.testRelease").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if test_release.is_some() {
            eff.test_release = test_release;
        }
        // 区间（`[1.8,9)`、`[11,)`）取下界
        let toolchain = eff
            .raw_toolchain
            .as_deref()
            .and_then(|v| parse_feature_version(&interpolate(v, &eff.properties)));
        if toolchain.is_some() {
            eff.toolchain = toolchain;
        }
        let preview_property = eff
            .properties
            .get("maven.compiler.enablePreview")
            .is_some_and(|v| v == "true");
        if raw.compiler_preview == Some(true) || preview_property {
            eff.preview = true;
        }
        // 属性在继承链上合并过，子模块覆盖的值也算在内；插值不完的（引用了不知道的属性）当没设置
        eff.encoding = eff
            .raw_encoding
            .as_deref()
            .or_else(|| {
                eff.properties
                    .get("project.build.sourceEncoding")
                    .map(String::as_str)
            })
            .map(|e| interpolate(e, &eff.properties).trim().to_owned())
            .filter(|e| !e.is_empty() && !e.contains("${"));
        eff
    }

    fn note_missing(&mut self, missing: MissingArtifact) {
        self.missing_hits += 1;
        // 和解析时一样，`test-jar` 没写 classifier 就是 `tests`
        let classifier = missing
            .classifier
            .as_deref()
            .or((missing.kind == "test-jar").then_some("tests"))
            .map(|c| format!(":{c}"))
            .unwrap_or_default();
        let key = format!(
            "{}:{}:{}{classifier} ({})",
            missing.group,
            missing.artifact,
            missing.version,
            if missing.kind == "pom" { "pom" } else { "jar" }
        );
        if self.missing.insert(missing) {
            self.missing_names.push(key);
        }
    }

    /// The streaming resolver can usually keep the nearest concrete version.
    /// Retain a hard requirement just long enough to detect when a later edge
    /// disproves that choice; then re-collect rather than patching its result.
    fn pending_version(
        &self,
        group: &str,
        artifact: &str,
        spec: String,
        suffix: &str,
    ) -> (String, Option<String>) {
        let version = self.resolve_version(group, artifact, &spec, suffix);
        let hard = spec.trim_start().starts_with(['[', '(']).then_some(spec);
        (version, hard)
    }

    /// 把 `coord` 的传递依赖按 `pending` 的 scope 和排除项放进队列。
    fn enqueue_transitives(
        &mut self,
        root: &Effective,
        coord: &Coord,
        version: &str,
        pending: &Pending,
        queue: &mut VecDeque<Pending>,
    ) {
        // Maven's WAR/EAR/RAR artifact handlers include their dependencies.
        if bundled_artifact(pending.dep.kind.as_deref().unwrap_or("jar")) {
            return;
        }
        let pom_path = self.pom_for(coord, version);
        let role = if self.reactor_pom(coord, version).is_some() {
            PomRole::Module
        } else {
            PomRole::Descriptor
        };
        let Some(dep_pom) = self.effective_as(&pom_path, 0, role, role == PomRole::Module) else {
            // 只用来带进它的依赖的 POM 读不了：那些依赖全都缺
            if pending.dep.kind.as_deref() == Some("pom") && pom_path.probe_file() {
                self.incomplete.push(Missing {
                    scope: pending.scope,
                    transitive: !is_optional(&root.deps[pending.tree_path[0]]),
                    ..Missing::new(pom_path.display().to_string())
                });
            }
            return;
        };
        self.library_poms
            .extend(dep_pom.missing_poms.iter().cloned());
        if dep_pom.invalid {
            return;
        }
        for (position, transitive) in dep_pom.deps.iter().enumerate() {
            if is_optional(transitive) {
                continue;
            }
            let t_coord = transitive.coord();
            if is_excluded(&pending.exclusions, &t_coord) {
                continue;
            }
            let key = transitive.managed_key();
            let own_managed = dep_pom.managed.get(&key);
            let root_managed = root.managed.get(&key);
            let raw_scope = transitive
                .scope
                .as_deref()
                .or_else(|| own_managed.and_then(|m| m.scope.as_deref()));
            let child_scope = parse_scope(raw_scope);
            let Some(mut scope) = combine_scope(pending.scope, child_scope) else {
                continue;
            };
            // 根模块 dependencyManagement 里的 scope 在 Maven 里是推导完之后注入的：它直接替换
            // 传递依赖推导出的 scope（`test` 的依赖带来的 compile 依赖被管理成 compile 时又变回
            // compile），但救不回因为自身 test / provided 被剪掉的节点。直接依赖自己声明的
            // scope 优先，不受它影响（见 `resolve_dependencies`）。
            if let Some(managed_scope) = root_managed.and_then(|m| m.scope.as_deref()) {
                scope = parse_scope(Some(managed_scope));
            }
            // 根模块的 dependencyManagement 对传递依赖的版本同样生效
            let version = root_managed
                .and_then(|m| m.version.clone())
                .map(|v| interpolate(&v, &root.properties))
                .or_else(|| transitive.version.clone())
                .or_else(|| own_managed.and_then(|m| m.version.clone()))
                .map(|v| {
                    let v = interpolate(&v, &dep_pom.properties);
                    let suffix = artifact_suffix(transitive);
                    self.pending_version(&transitive.group, &transitive.artifact, v, &suffix)
                })
                .or_else(|| {
                    self.reactor_pom(&t_coord, "")
                        .map(|_| (String::new(), None))
                });
            let Some((version, hard_requirement)) = version else {
                // 依赖库的 POM 写错了时 Maven 也只是跳过
                if role == PomRole::Module {
                    self.incomplete.push(Missing {
                        coord: t_coord,
                        scope,
                        transitive: !is_optional(&root.deps[pending.tree_path[0]]),
                        ..Missing::new(no_version(transitive))
                    });
                }
                continue;
            };

            let mut exclusions = (*pending.exclusions).clone();
            exclusions.extend(transitive.exclusions.iter().cloned());
            // 依赖库自己的 dependencyManagement 里写的排除项也合进它的依赖声明（Maven 注入受管信息时
            // 一并带上）：`velocity-tools` 管理 `commons-digester3` 时排除了 `cglib`
            if let Some(managed) = own_managed {
                exclusions.extend(managed.exclusions.iter().cloned());
            }
            if let Some(managed) = root_managed {
                exclusions.extend(managed.exclusions.iter().cloned());
            }
            let system_path = system_path(
                raw_scope,
                transitive.system_path.as_deref(),
                own_managed,
                &dep_pom.properties,
            );
            let mut tree_path = pending.tree_path.clone();
            tree_path.push(position);
            queue.push_back(Pending {
                dep: transitive.clone(),
                version,
                hard_requirement,
                scope,
                exclusions: Arc::new(exclusions),
                direct: false,
                system_path,
                tree_path,
            });
        }
    }

    /// 解析一个模块的传递依赖闭包（广度优先，最近者优先）。结果按 Maven 类路径的顺序排列：
    /// 依赖树的先序遍历，一个依赖带来的依赖紧跟在它后面。
    fn resolve_dependencies(&mut self, root: &Effective) -> Vec<ResolvedDep> {
        let mut result: Vec<ResolvedDep> = Vec::new();
        let mut seen: FxHashMap<_, Seen> = FxHashMap::default();
        let mut queue: VecDeque<Pending> = VecDeque::new();
        let mut hard_conflict = false;
        let missing_before = self.missing_hits;
        // Jar/POM coordinate facts from the streaming result are committed only
        // after deciding whether that graph is valid. A successful graph plan
        // replaces them with the facts for its selected occurrences.
        let mut repository_modules = FxHashSet::default();

        for (position, dep) in root.deps.iter().enumerate() {
            let key = dep.managed_key();
            let managed = root.managed.get(&key);
            let Some((version, hard_requirement)) = dep
                .version
                .clone()
                .or_else(|| managed.and_then(|m| m.version.clone()))
                .map(|v| {
                    let v = interpolate(&v, &root.properties);
                    let suffix = artifact_suffix(dep);
                    self.pending_version(&dep.group, &dep.artifact, v, &suffix)
                })
                // reactor 里的模块用不上版本号：管理它版本的 BOM 没算全时也照样依赖这个模块
                .or_else(|| {
                    self.reactor_pom(&dep.coord(), "")
                        .map(|_| (String::new(), None))
                })
            else {
                self.messages.push(base_db::tr!(
                    "{}:{} 没有版本号（{}）",
                    "{}:{} has no version ({})",
                    dep.group,
                    dep.artifact,
                    root.artifact
                ));
                let scope = managed.and_then(|m| m.scope.as_deref());
                self.incomplete.push(Missing {
                    coord: dep.coord(),
                    scope: parse_scope(dep.scope.as_deref().or(scope)),
                    transitive: !is_optional(dep),
                    ..Missing::new(no_version(dep))
                });
                continue;
            };
            let raw_scope = dep
                .scope
                .as_deref()
                .or_else(|| managed.and_then(|m| m.scope.as_deref()));
            let scope = parse_scope(raw_scope);
            let system_path = system_path(
                raw_scope,
                dep.system_path.as_deref(),
                managed,
                &root.properties,
            );
            let mut exclusions = dep.exclusions.clone();
            if let Some(managed) = managed {
                exclusions.extend(managed.exclusions.iter().cloned());
            }
            queue.push_back(Pending {
                dep: dep.clone(),
                version,
                hard_requirement,
                scope,
                exclusions: Arc::new(exclusions),
                direct: true,
                system_path,
                tree_path: vec![position],
            });
        }

        let direct_incomplete = self.incomplete.len();
        while let Some(pending) = queue.pop_front() {
            // 老构件在本地仓库里可能只有指向新坐标的 relocation POM：和 Maven 一样改按新坐标找
            let (coord, version) = if pending.system_path.is_some()
                || self
                    .reactor_pom(&pending.dep.coord(), &pending.version)
                    .is_some()
            {
                (pending.dep.coord(), pending.version.clone())
            } else {
                self.relocate_dependency(root, &pending)
            };
            if pending.hard_requirement.is_some() {
                self.hard.insert(coord.clone());
            }
            let kind = pending.dep.kind.as_deref().unwrap_or("jar");
            // POM 和 jar 是不同的构件；`test-jar` 和同一模块的普通依赖也是不同的构件，
            // 但 `test-jar` 和带 `<classifier>tests</classifier>` 的 jar 是同一个构件
            let key = (
                coord.group.clone(),
                coord.artifact.clone(),
                artifact_extension(kind),
                pending
                    .dep
                    .classifier
                    .clone()
                    .or_else(|| (kind == "test-jar").then(|| "tests".to_owned())),
            );
            // 同一个构件经由多条路径到达：版本取最近的那条（先到先得），scope 取最宽的
            // （按 Maven 的顺序 compile > runtime > provided > test），模块直接声明的依赖除外：
            // 它的 scope 就是写的那个，不随传递依赖变宽。
            // 变宽时它的传递依赖也要按新的 scope 再走一遍，和 Maven 一样沿用胜出那条路径上的
            // 排除项：变宽的那条路径排除掉的依赖照样跟着变宽
            if let Some(seen) = seen.get_mut(&key) {
                if pending
                    .hard_requirement
                    .as_deref()
                    .and_then(parse_range)
                    .is_some_and(|ranges| {
                        !ranges.iter().any(|range| in_range(&seen.version, range))
                    })
                {
                    hard_conflict = true;
                }
                if seen.direct || maven_scope_rank(pending.scope) <= maven_scope_rank(seen.scope) {
                    continue;
                }
                seen.scope = pending.scope;
                if let Some(index) = seen.index {
                    result[index].set_scope(pending.scope);
                }
                let version = seen.version.clone();
                let winner = Pending {
                    exclusions: seen.exclusions.clone(),
                    tree_path: seen.tree_path.clone(),
                    ..pending
                };
                self.enqueue_transitives(root, &coord, &version, &winner, &mut queue);
                continue;
            }
            let index_before = result.len();

            if let Some(jar) = &pending.system_path {
                // `system` 依赖直接用磁盘上的 jar，不去本地仓库找，也不展开它的依赖
                if jar.probe_file() {
                    result.push(ResolvedDep::Library {
                        name: format!("{}:{}:{}", coord.group, coord.artifact, pending.version),
                        jar: jar.clone(),
                        sources: None,
                        scope: pending.scope,
                    });
                } else {
                    self.incomplete.push(Missing {
                        scope: pending.scope,
                        transitive: !is_optional(&root.deps[pending.tree_path[0]]),
                        ..Missing::new(jar.display().to_string())
                    });
                }
                seen.insert(
                    key,
                    Seen {
                        index: (result.len() > index_before).then_some(index_before),
                        scope: pending.scope,
                        version: version.clone(),
                        exclusions: pending.exclusions.clone(),
                        direct: pending.direct,
                        tree_path: pending.tree_path,
                    },
                );
                continue;
            } else if let Some(pom) = self.reactor_pom(&coord, &version).cloned() {
                // `<type>test-jar</type>` 和 `<classifier>tests</classifier>` 都是测试代码的 jar
                if bundled_artifact(kind) {
                    // Packaged applications have neither a classpath entry nor
                    // transitive dependencies to enqueue, so they need no Seen entry.
                    continue;
                }
                let test_jar =
                    kind == "test-jar" || pending.dep.classifier.as_deref() == Some("tests");
                // A POM dependency contributes its transitive dependencies, not Java sources.
                if kind != "pom" {
                    result.push(ResolvedDep::Module {
                        pom,
                        scope: pending.scope,
                        test_jar,
                    });
                }
            } else if kind != "pom" {
                let dir = self.artifact_dir(&coord.group, &coord.artifact, &version);
                let stem = format!("{}-{}", coord.artifact, version);
                let suffix = artifact_suffix(&pending.dep);
                let file = dir.join(format!("{stem}{suffix}"));
                let found = file.probe_file();
                // Maven uses a type it does not know as the extension: `protoc` is an `exe`
                let own_extension = || {
                    let classifier = suffix.strip_suffix(".jar").filter(|_| kind != "jar");
                    classifier.is_some_and(|c| dir.join(format!("{stem}{c}.{kind}")).probe_file())
                };
                if found || own_extension() {
                    repository_modules.extend([pending.dep.coord(), coord.clone()]);
                    if found && suffix.ends_with(".jar") {
                        let sources = dir.join(format!("{stem}-sources.jar"));
                        result.push(ResolvedDep::Library {
                            name: format!("{}:{}:{}", coord.group, coord.artifact, version),
                            jar: file,
                            sources: sources.probe_file().then_some(sources),
                            scope: pending.scope,
                        });
                    }
                } else {
                    let missing = MissingArtifact {
                        group: coord.group.clone(),
                        artifact: coord.artifact.clone(),
                        version: version.clone(),
                        kind: kind.to_owned(),
                        classifier: pending.dep.classifier.clone(),
                    };
                    if pending.direct {
                        self.missing_direct.push(missing.clone());
                    }
                    self.note_missing(missing);
                    result.push(ResolvedDep::Missing {
                        group: coord.group.clone(),
                        artifact: coord.artifact.clone(),
                        // `exe` 没有自己的扩展名规则，按 jar 算
                        on_class_path: kind != "exe" && artifact_extension(kind) == "jar",
                        scope: pending.scope,
                        exclusions: pending.exclusions.clone(),
                        transitive: !is_optional(&root.deps[pending.tree_path[0]]),
                    });
                }
            } else if !self
                .repo_pom(&coord.group, &coord.artifact, &version)
                .probe_file()
            {
                // `<type>pom</type>` 的依赖只用来带进它的依赖：POM 不在时那些依赖全都缺，要报出来
                self.incomplete.push(Missing {
                    coord: coord.clone(),
                    scope: pending.scope,
                    transitive: !is_optional(&root.deps[pending.tree_path[0]]),
                    ..Missing::new(format!(
                        "{}:{}:{version} (pom)",
                        coord.group, coord.artifact
                    ))
                });
                self.note_missing(MissingArtifact {
                    group: coord.group.clone(),
                    artifact: coord.artifact.clone(),
                    version: version.clone(),
                    kind: kind.to_owned(),
                    classifier: None,
                });
            } else {
                repository_modules.extend([pending.dep.coord(), coord.clone()]);
            }

            seen.insert(
                key,
                Seen {
                    index: (result.len() > index_before).then_some(index_before),
                    scope: pending.scope,
                    version: version.clone(),
                    exclusions: pending.exclusions.clone(),
                    direct: pending.direct,
                    tree_path: pending.tree_path.clone(),
                },
            );
            self.enqueue_transitives(root, &coord, &version, &pending, &mut queue);
        }
        // 从别的路径拿到了的不缺
        let found: FxHashSet<Coord> = match self.incomplete.len() > direct_incomplete {
            true => {
                let found = seen.keys().filter(|(_, _, kind, _)| *kind != "pom");
                let coord = |group: &String, artifact: &String| Coord {
                    group: group.clone(),
                    artifact: artifact.clone(),
                };
                found
                    .map(|(group, artifact, ..)| coord(group, artifact))
                    .collect()
            }
            false => FxHashSet::default(),
        };
        let mut index = 0;
        self.incomplete.retain(|missing| {
            index += 1;
            index <= direct_incomplete || !found.contains(&missing.coord)
        });

        // Do not replay speculative constraints into the old queue: the
        // chosen version can have an entirely different dependency tree. The
        // graph collector has isolated state and either produces a complete
        // ordered result or leaves this streaming result intact. Missing
        // descriptor/artifact side effects from an incomplete streaming walk
        // are not eligible for replacement.
        if hard_conflict && self.missing_hits == missing_before && !root.incomplete && !root.invalid
        {
            match range_graph::collect_and_select(self, root) {
                Ok(plan) => {
                    self.repository_modules.extend(plan.repository_modules);
                    return plan.dependencies;
                }
                Err(range_graph::GraphError::Selection(range_graph::SelectError::Conflict {
                    key,
                    requirements,
                })) => {
                    self.messages.push(base_db::tr!(
                            "Maven 依赖 {}:{} 没有满足全部版本区间（{}）的本地版本；使用近似类路径",
                            "No local version of Maven dependency {}:{} satisfies all version ranges ({}); using an approximate classpath",
                            key.coord.group, key.coord.artifact, requirements.join(", ")
                        ));
                }
                Err(error) => {
                    tracing::info!(
                        "Cannot fully mediate Maven hard ranges for {}: {error:?}",
                        root.artifact
                    );
                    self.messages.push(base_db::tr!(
                        "不能完整仲裁 {} 的 Maven 版本区间；使用近似类路径",
                        "Could not fully mediate Maven hard version ranges for {}; using an approximate classpath",
                        root.artifact
                    ));
                }
            }
        }
        self.repository_modules.extend(repository_modules);
        let mut tree_paths = vec![Vec::new(); result.len()];
        for seen in seen.into_values() {
            if let Some(index) = seen.index {
                tree_paths[index] = seen.tree_path;
            }
        }
        let mut ordered: Vec<_> = tree_paths.into_iter().zip(result).collect();
        ordered.sort_by(|(a, _), (b, _)| a.cmp(b));
        ordered.into_iter().map(|(_, dep)| dep).collect()
    }
}

fn is_optional(dep: &RawDep) -> bool {
    dep.optional.as_deref().map(str::trim) == Some("true")
}

fn no_version(dep: &RawDep) -> String {
    base_db::tr!(
        "{}:{}（没有版本号）",
        "{}:{} (no version)",
        dep.group,
        dep.artifact
    )
}

/// 依赖类型对应的文件扩展名。只有 POM 和已知的非 jar 归档类型按类型名取扩展名，
/// 未知类型（如 `hk2-jar`、`bundle`）照旧按 `jar`。只有 `jar` 进类路径。
fn artifact_extension(kind: &str) -> &'static str {
    match kind {
        "pom" => "pom",
        "war" => "war",
        "ear" => "ear",
        "rar" => "rar",
        "zip" => "zip",
        "tar.gz" => "tar.gz",
        "tgz" => "tgz",
        "aar" => "aar",
        _ => "jar",
    }
}

// Built-in Maven artifact handlers with includesDependencies=true and addedToClasspath=false.
fn bundled_artifact(kind: &str) -> bool {
    matches!(kind, "war" | "ear" | "rar")
}

/// 依赖在本地仓库里的文件名去掉 `{artifact}-{version}` 之后的部分：`.pom`、`.jar`、`-tests.jar`、`.war`、`.zip`……
fn artifact_suffix(dep: &RawDep) -> String {
    let kind = dep.kind.as_deref().unwrap_or("jar");
    let ext = artifact_extension(kind);
    match (&dep.classifier, kind) {
        (_, "pom") => ".pom".to_owned(),
        (Some(c), _) => format!("-{c}.{ext}"),
        (None, "test-jar") => "-tests.jar".to_owned(),
        _ => format!(".{ext}"),
    }
}

struct Pending {
    dep: RawDep,
    version: String,
    /// Original interpolated hard version specification, if any.
    hard_requirement: Option<String>,
    scope: Scope,
    exclusions: Arc<Vec<Coord>>,
    /// 模块自己声明的依赖（不是传递来的）
    direct: bool,
    /// `system` scope 的依赖：`<systemPath>` 插值后的路径
    system_path: Option<PathBuf>,
    /// 在依赖树里的位置：从直接依赖往下，每一层在所在依赖列表里的下标
    tree_path: Vec<usize>,
}

/// `system` scope 依赖的 jar：取依赖声明或受管声明里的 `<systemPath>`。
fn system_path(
    raw_scope: Option<&str>,
    declared: Option<&str>,
    managed: Option<&Managed>,
    properties: &FxHashMap<String, String>,
) -> Option<PathBuf> {
    if raw_scope.map(|s| interpolate(s, properties)).as_deref() != Some("system") {
        return None;
    }
    let path = declared.or_else(|| managed.and_then(|m| m.system_path.as_deref()))?;
    Some(PathBuf::from(interpolate(path, properties)))
}

/// 解析时已经处理过的构件。
struct Seen {
    /// 它在结果里的下标（没有进结果的为 `None`）
    index: Option<usize>,
    /// 目前的 scope
    scope: Scope,
    /// Version of the nearest (winning) dependency path.
    version: String,
    /// 最先到达（也就是胜出）的那条路径上的排除项
    exclusions: Arc<Vec<Coord>>,
    /// 模块直接声明的依赖
    direct: bool,
    /// 胜出的那条路径在依赖树里的位置
    tree_path: Vec<usize>,
}

enum ResolvedDep {
    Module {
        pom: PathBuf,
        scope: Scope,
        /// `<type>test-jar</type>`：依赖的是这个模块的测试代码
        test_jar: bool,
    },
    Library {
        name: String,
        jar: PathBuf,
        sources: Option<PathBuf>,
        scope: Scope,
    },
    /// 本地仓库里没有的 jar
    Missing {
        group: String,
        artifact: String,
        on_class_path: bool,
        scope: Scope,
        exclusions: Arc<Vec<Coord>>,
        /// 依赖这个模块的模块也用得到
        transitive: bool,
    },
}

impl ResolvedDep {
    fn set_scope(&mut self, new: Scope) {
        match self {
            ResolvedDep::Module { scope, .. }
            | ResolvedDep::Library { scope, .. }
            | ResolvedDep::Missing { scope, .. } => *scope = new,
        }
    }
}

/// scope 覆盖的范围由窄到宽：只在测试里可见 < 不参与编译主代码的运行期 / 容器提供 < 编译期。
pub(crate) fn scope_rank(scope: Scope) -> u8 {
    match scope {
        Scope::Test => 0,
        Scope::Runtime => 1,
        Scope::Provided => 2,
        Scope::Compile => 3,
    }
}

/// 同一个构件经由几条路径到达时 Maven 取哪个 scope：compile > runtime > provided > test。
/// 和 [`scope_rank`] 不同，runtime 排在 provided 前面：既是 runtime 又是 provided 的依赖
/// 在 Maven 里是 runtime 的，在运行时类路径上。
fn maven_scope_rank(scope: Scope) -> u8 {
    match scope {
        Scope::Test => 0,
        Scope::Provided => 1,
        Scope::Runtime => 2,
        Scope::Compile => 3,
    }
}

/// 根 POM 的 reactor 里（含嵌套模块）各个模块的目录。
///
/// 一个工程的根是 Maven 聚合器时，只有这里列出来的目录会跟着根工程一起导入；
/// 没列进来的子目录要当成独立的工程去导入（见 `discover_build_roots`）。
pub(crate) fn reactor_module_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = reactor_modules(root)
        .into_iter()
        .map(|dir| inputs::canonicalize(&dir).unwrap_or(dir))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// `root` 的 reactor 里各模块的目录。
pub(crate) fn reactor_modules(root: &Path) -> Vec<PathBuf> {
    set_user_properties(&root.join("pom.xml"), &resolved_setup().profiles);
    let _memo = LocalParentsMemo::start();
    let mut poms = Vec::new();
    collect_reactor(&root.join("pom.xml"), &mut poms);
    poms.iter()
        .filter_map(|pom| Some(pom.parent()?.to_path_buf()))
        .collect()
}

/// 之后读 POM 时按这个 JDK 版本激活 `<jdk>` profile。
pub(crate) fn set_activation_jdk(jdk_version: Option<&str>) {
    ACTIVATION_JDK.with(|v| *v.borrow_mut() = jdk_version.map(JavaVersion::new));
}

/// 收集 reactor 里所有模块的 pom.xml（根在前）。
fn collect_reactor(pom_path: &Path, out: &mut Vec<PathBuf>) {
    visit_reactor(pom_path, out, &mut |_, _| {});
}

fn visit_reactor(pom_path: &Path, out: &mut Vec<PathBuf>, visit: &mut dyn FnMut(&Path, &RawPom)) {
    if out.iter().any(|p| p == pom_path) || out.len() > 2000 {
        return;
    }
    let Some(raw) = read_raw_pom(pom_path) else {
        return;
    };
    out.push(pom_path.to_path_buf());
    visit(pom_path, &raw);
    let dir = pom_path.parent().unwrap_or(Path::new("."));
    for module in &raw.modules {
        let path = module_pom(dir, module);
        if path.probe_file() {
            visit_reactor(&path, out, visit);
        }
    }
}

/// `<module>` 指的 POM：写的是目录，或者 POM 文件自己。
fn module_pom(dir: &Path, module: &str) -> PathBuf {
    let path = crate::without_cur_dirs(&dir.join(module));
    match path.probe_dir() {
        true => path.join("pom.xml"),
        false => path,
    }
}

/// `<sourceDirectory>` 这类配置写的源码目录。
fn source_path(eff: &Effective, dir: &str) -> PathBuf {
    crate::source_dir(&eff.dir, interpolate(dir, &eff.properties))
}

fn source_roots(eff: &Effective) -> Vec<SourceRoot> {
    let resolve = |dir: &str| PathBuf::from(interpolate(dir, &eff.properties));
    let mut roots = Vec::new();
    let mut add = |path: PathBuf, kind, configured| {
        let path = crate::source_dir(&eff.dir, path);
        // 显式配置的目录可能稍后才创建。
        let keep = match path.probe() {
            Ok(metadata) => metadata.is_dir(),
            Err(err) => configured && err.kind() == std::io::ErrorKind::NotFound,
        };
        if keep {
            roots.push(SourceRoot { path, kind });
        }
    };
    add(
        resolve(eff.source_dir.as_deref().unwrap_or("src/main/java")),
        SourceRootKind::Main,
        eff.source_dir.is_some(),
    );
    add(
        resolve(eff.test_source_dir.as_deref().unwrap_or("src/test/java")),
        SourceRootKind::Test,
        eff.test_source_dir.is_some(),
    );
    for source in &eff.extra_sources {
        add(resolve(source), SourceRootKind::Main, true);
    }
    for source in &eff.extra_test_sources {
        add(resolve(source), SourceRootKind::Test, true);
    }
    // GMavenPlus / groovy-eclipse-compiler 联合编译 `src/main/groovy` 里的 Java 文件
    if eff.groovy_sources {
        add(eff.dir.join("src/main/groovy"), SourceRootKind::Main, false);
        add(eff.dir.join("src/test/groovy"), SourceRootKind::Test, false);
    }
    // 注解处理器等生成的源码
    for (generated, kind) in [
        ("target/generated-sources", SourceRootKind::Generated),
        (
            "target/generated-test-sources",
            SourceRootKind::GeneratedTest,
        ),
    ] {
        if let Ok(entries) = inputs::read_dir(eff.dir.join(generated)) {
            for entry in entries {
                add(entry.path(), kind, false);
            }
        }
    }
    let mut seen = FxHashSet::default();
    roots.retain(|root| seen.insert((root.path.clone(), root.kind)));
    roots
}

/// main 和 test 编译哪些目录。只收能确定的写法，其余的不列：那里的类照常报不存在。
fn compilations(eff: &Effective) -> [Compilation; 2] {
    let compiles_java = matches!(
        eff.packaging.as_deref(),
        None | Some("jar" | "war" | "ejb" | "maven-plugin" | "bundle")
    );
    if !compiles_java || eff.incomplete {
        return Default::default();
    }
    // `skipAddSource` / `skipAddTestSource` 也可以用属性设置
    let mut properties = eff.properties.keys();
    let has_plugin_config = eff.added_sources.iter().any(|plugin| plugin.has_config);
    // A sources-only plugin configuration is understood only when exactly one
    // declaration is inherited from the active POM model. Another declaration
    // (even without its own execution) can change the effective configuration.
    let simple_plugin_config =
        matches!(eff.added_sources.as_slice(), [plugin] if plugin.simple_config);
    let added_unclear = (has_plugin_config && !simple_plugin_config)
        || properties.any(|name| name.starts_with("buildhelper."));
    let executions = || {
        eff.added_sources
            .iter()
            .flat_map(|plugin| &plugin.executions)
    };
    // 同一个 id 的 execution 写了几处时 Maven 会合并
    let written_once = |added: &&AddedSources| {
        let mut others = executions().filter(|other| other.id == added.id);
        others.nth(1).is_none()
    };
    let added: Vec<&[Vec<String>; 2]> = executions()
        .filter(|_| !added_unclear)
        .filter(written_once)
        .filter_map(|added| added.dirs.as_ref())
        .collect();
    let own = [
        eff.source_dir.as_deref().unwrap_or("src/main/java"),
        eff.test_source_dir.as_deref().unwrap_or("src/test/java"),
    ];
    [0, 1].map(|set| {
        let filter = match &eff.compile_filters[set] {
            CompileFilter::All => None,
            CompileFilter::Matching(filter) => Some(filter),
            CompileFilter::DefaultExecution(filter)
                if eff.compiler_declarations == 1
                    && !eff.compiler_lifecycle_unclear
                    && !eff.groovy_sources
                    && eff.packaging.as_deref() != Some("bundle")
                    && ![
                        "maven.main.skip",
                        "maven.test.skip",
                        "maven.compiler.skip",
                        "maven.compiler.skipMain",
                    ]
                    .iter()
                    .any(|name| eff.properties.contains_key(*name)) =>
            {
                filter.as_ref()
            }
            CompileFilter::DefaultExecution(_) | CompileFilter::Unclear => {
                return Compilation::default()
            }
        };
        let filters = match filter {
            None => Vec::new(),
            Some(filter) => {
                let patterns = |list: &[String]| -> Vec<String> {
                    list.iter()
                        .map(|p| interpolate(p, &eff.properties))
                        .collect()
                };
                let (includes, excludes) = (patterns(&filter.includes), patterns(&filter.excludes));
                // `%regex[..]`、`glob:..` 和没有定义的属性
                if includes
                    .iter()
                    .chain(&excludes)
                    .any(|p| p.contains(['%', ':', '$']))
                {
                    return Compilation::default();
                }
                vec![Arc::new(PathFilter { includes, excludes })]
            }
        };
        let added = added.iter().flat_map(|dirs| &dirs[set]).map(String::as_str);
        Compilation {
            sources: std::iter::once(own[set])
                .chain(added)
                .map(|dir| CompiledDir {
                    path: source_path(eff, dir),
                    links: Vec::new(),
                    filters: filters.clone(),
                })
                .collect(),
            ..Compilation::default()
        }
    })
}

/// `project.build.directory`
fn build_dir(eff: &Effective) -> PathBuf {
    let dir = eff.build_dir.as_deref().unwrap_or("target");
    eff.dir.join(interpolate(dir, &eff.properties))
}

/// 编译输出目录：默认 `target/classes` 和 `target/test-classes`，可被 `<build>` 里的配置覆盖。
fn output_dirs(eff: &Effective) -> Vec<SourceRoot> {
    let build_dir = build_dir(eff);
    let build_dir_text = build_dir.to_string_lossy().into_owned();
    let resolve = |configured: &Option<String>, default: &str| match configured {
        Some(dir) => eff.dir.join(interpolate(
            &dir.replace("${project.build.directory}", &build_dir_text),
            &eff.properties,
        )),
        None => build_dir.join(default),
    };
    vec![
        SourceRoot {
            path: resolve(&eff.output_dir, "classes"),
            kind: SourceRootKind::Main,
        },
        SourceRoot {
            path: resolve(&eff.test_output_dir, "test-classes"),
            kind: SourceRootKind::Test,
        },
    ]
}

/// reactor 级的 `mvn` 让每个模块把依赖列表写到这里（相对模块目录）。
const DEPENDENCY_LIST_FILE: &str = "target/java-analyzer-dependencies.txt";
const DEPENDENCY_CLASSPATH_FILE: &str = "target/java-analyzer-classpath.txt";

/// `mvn dependency:list` 列出的一个依赖。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ListedDependency {
    group: String,
    artifact: String,
    /// `jar`、`test-jar`、`pom`……
    kind: String,
    classifier: Option<String>,
    version: String,
    scope: Scope,
    /// 解析到的文件；Maven 没有给出时为 `None`
    file: Option<PathBuf>,
}

fn parse_list_scope(scope: &str) -> Option<Scope> {
    Some(match scope {
        "compile" => Scope::Compile,
        "provided" => Scope::Provided,
        // `system` 和 `compile` 一样进编译和运行类路径，只是 jar 由 `<systemPath>` 指定
        "system" => Scope::Compile,
        "runtime" => Scope::Runtime,
        "test" => Scope::Test,
        _ => return None,
    })
}

/// 解析 `dependency:list -DoutputAbsoluteArtifactFilename=true` 的输出：每行是
/// `group:artifact:type[:classifier]:version:scope:/abs/path`，后面可能跟着 ` (optional)` 和
/// ` -- module 名字`。路径里可以有冒号（Windows 的盘符）。
fn parse_dependency_list(text: &str) -> Vec<ListedDependency> {
    text.lines().filter_map(parse_listed_dependency).collect()
}

fn parse_listed_dependency(line: &str) -> Option<ListedDependency> {
    let mut line = line.trim();
    if let Some(at) = line.find(" -- module ") {
        line = &line[..at];
    }
    let line = line.strip_suffix(" (optional)").unwrap_or(line).trim_end();
    let parts: Vec<&str> = line.splitn(7, ':').collect();
    let (classifier, version, scope_at) =
        if parts.len() >= 5 && parse_list_scope(parts[4]).is_some() {
            (None, parts[3], 4)
        } else if parts.len() >= 6 && parse_list_scope(parts[5]).is_some() {
            (Some(parts[3]), parts[4], 5)
        } else {
            return None;
        };
    if parts[..scope_at]
        .iter()
        .any(|p| p.is_empty() || p.contains(' '))
    {
        return None;
    }
    let file = line
        .splitn(scope_at + 2, ':')
        .nth(scope_at + 1)
        .map(str::trim)
        .filter(|f| !f.is_empty() && *f != "null")
        .map(PathBuf::from);
    Some(ListedDependency {
        group: parts[0].to_owned(),
        artifact: parts[1].to_owned(),
        kind: parts[2].to_owned(),
        classifier: classifier.map(str::to_owned),
        version: version.to_owned(),
        scope: parse_list_scope(parts[scope_at])?,
        file,
    })
}

/// 在整个 reactor 上运行一次 Maven，让它自己解析各模块的依赖（会联网下载缺失的构件）。
/// 返回模块目录 → 依赖列表（已经是仲裁过的完整传递闭包），Maven 没有给出结果的模块不在里面；以及失败的原因。
fn reactor_dependency_lists(
    root_pom: &Path,
    module_dirs: &[PathBuf],
    setup: &ResolvedSetup,
) -> (DependencyLists, Option<String>) {
    let root_dir = root_pom.parent().unwrap_or(Path::new("."));
    remove_dependency_lists(module_dirs);
    // `-fae`：一个模块失败了也接着算其他模块
    let mut command = dependency_list_command(root_dir, root_pom, "-fae", setup);
    // Only this caller consumes the lists. The combined resolution probe
    // deliberately keeps its original dependency:list-only invocation.
    command
        .arg("dependency:build-classpath")
        .arg(format!("-Dmdep.outputFile={DEPENDENCY_CLASSPATH_FILE}"));
    let failure = run_maven_for_reason(
        &mut command,
        "本地仓库里还缺构件，让 Maven 解析各模块的依赖",
    );
    (read_dependency_lists(module_dirs), failure)
}

fn remove_dependency_lists(module_dirs: &[PathBuf]) {
    for dir in module_dirs {
        let _ = std::fs::remove_file(dir.join(DEPENDENCY_LIST_FILE));
        let _ = std::fs::remove_file(dir.join(DEPENDENCY_CLASSPATH_FILE));
    }
}

/// 相对路径的输出文件按各模块的目录解析：一次调用给出每个模块的结果。
fn dependency_list_command(
    dir: &Path,
    pom: &Path,
    failure_mode: &str,
    setup: &ResolvedSetup,
) -> Command {
    let mut command = maven_command(dir, setup);
    command
        .arg("-q")
        .arg("-B")
        .arg(failure_mode)
        .arg("-f")
        .arg(pom)
        .args(setup.profile_args())
        .arg("dependency:list")
        .arg("-DoutputAbsoluteArtifactFilename=true")
        .arg("-DappendOutput=false")
        .arg(format!("-DoutputFile={DEPENDENCY_LIST_FILE}"));
    command
}

/// Older dependency-plugin versions collect `dependency:list` artifacts in a
/// HashSet, so the printed order can differ from Maven's compile classpath.
/// Keep the mediated coordinates/scopes from the list, but use the actual
/// build-classpath order when the two outputs identify the same unique files.
fn order_dependency_list(listed: &mut [ListedDependency], classpath: &str) {
    let paths: Vec<_> = std::env::split_paths(classpath.trim_end_matches(['\r', '\n'])).collect();
    if paths.len() != listed.len() {
        return;
    }
    let normalize = |path: &Path| inputs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut ranks = FxHashMap::default();
    for (index, path) in paths.iter().enumerate() {
        if ranks.insert(normalize(path), index).is_some() {
            return;
        }
    }
    let mut ordered = Vec::with_capacity(listed.len());
    for dep in listed.iter() {
        let Some(rank) = dep
            .file
            .as_deref()
            .and_then(|path| ranks.remove(&normalize(path)))
        else {
            // Missing, filtered or ambiguous artifacts: don't invent an order.
            return;
        };
        ordered.push((rank, dep.clone()));
    }
    ordered.sort_unstable_by_key(|(rank, _)| *rank);
    for (dep, (_, sorted)) in listed.iter_mut().zip(ordered) {
        *dep = sorted;
    }
}

fn read_dependency_lists(module_dirs: &[PathBuf]) -> DependencyLists {
    let mut result = FxHashMap::default();
    for dir in module_dirs {
        let file = dir.join(DEPENDENCY_LIST_FILE);
        let classpath_file = dir.join(DEPENDENCY_CLASSPATH_FILE);
        let classpath = inputs::read_to_string(&classpath_file).ok();
        let _ = std::fs::remove_file(&classpath_file);
        let Ok(content) = inputs::read_to_string(&file) else {
            continue;
        };
        let _ = std::fs::remove_file(&file);
        let mut listed = parse_dependency_list(&content);
        if let Some(classpath) = classpath {
            order_dependency_list(&mut listed, &classpath);
        }
        result.insert(dir.clone(), listed);
    }
    result
}

/// 补下载缺件最多跑几轮：每轮只下载已知缺的构件本身，它们的 POM 到手后才知道下一层缺什么
const MAX_FETCH_ROUNDS: usize = 12;

/// 本进程里交给 Maven 下载过、却还是缺的构件，按 [`ResolvedSetup::key`] 分开。
/// 重新导入（改了 POM、配置变了 …）时不再为它们运行 Maven：下载不到的构件每次都下载不到，
/// 每次导入都跑一遍 Maven 只是白白多花几十秒。换了本地仓库或设置文件时重新尝试。
static FAILED_FETCHES: LazyLock<Mutex<FxHashSet<(String, MissingArtifact)>>> =
    LazyLock::new(Default::default);

/// 本进程里 reactor 级 `mvn` 解析出的依赖：键是（根 POM，设置），值是当时缺的构件、结果和
/// [`Listing::confirmed`]。缺的构件没变时直接复用，不再运行 Maven。
type DependencyLists = FxHashMap<PathBuf, Vec<ListedDependency>>;
type DependencyListCache =
    FxHashMap<(PathBuf, String), (Vec<MissingArtifact>, DependencyLists, Vec<PathBuf>)>;
static DEPENDENCY_LIST_CACHE: LazyLock<Mutex<DependencyListCache>> =
    LazyLock::new(Default::default);

fn sorted_missing(missing: &FxHashSet<MissingArtifact>) -> Vec<MissingArtifact> {
    let mut list: Vec<MissingArtifact> = missing.iter().cloned().collect();
    list.sort_by(|a, b| {
        (&a.group, &a.artifact, &a.version, &a.kind, &a.classifier).cmp(&(
            &b.group,
            &b.artifact,
            &b.version,
            &b.kind,
            &b.classifier,
        ))
    });
    list
}

/// 导入 Maven 工程。
///
/// 本地仓库里构件齐全时不运行 Maven。[`MavenRoot::use_cli`] 为真时，本地仓库缺的构件交给 `mvn` 下载后重新解析；
/// 还缺的话再在整个 reactor 上运行一次 `mvn` 解析依赖。
/// [`MavenRoot::jdk_version`] 是导入时用的 JDK 的 `java.version`，按 `<activation><jdk>` 激活 profile 时用。
///
/// 几个工程只是在等彼此没有安装的模块时，合成一次运行来确认（见 [`can_share_run`]）。结果和 `roots` 一一对应，
/// 读不了的工程是 `None`。
pub fn import(roots: &[MavenRoot]) -> Vec<Option<MavenImport>> {
    import_with(roots, &resolved_setup())
}

/// 和 [`import`] 一样，但是不运行 Maven：要运行它才能确定的工程先用静态解析的结果，由返回的
/// [`DeferredMaven`] 在后台运行。它的结果留在本进程的缓存里，下次导入直接用。
pub(crate) fn import_deferring(
    roots: Vec<MavenRoot>,
) -> (Vec<Option<MavenImport>>, Option<DeferredMaven>) {
    import_deferring_with(roots, resolved_setup())
}

fn import_deferring_with(
    roots: Vec<MavenRoot>,
    setup: ResolvedSetup,
) -> (Vec<Option<MavenImport>>, Option<DeferredMaven>) {
    let (mut imports, module_dirs) = import_in(&roots, &setup, true);
    if module_dirs.is_empty() {
        return (imports, None);
    }
    let before = imports.iter().map(|i| i.as_ref().map(Resolution::of));
    let before = before.collect();
    for import in imports.iter_mut().flatten() {
        // Maven 可能会补上它们：运行完再提示
        import.messages.clear();
        import.notes = MavenNotes::default();
    }
    let deferred = DeferredMaven {
        roots,
        setup,
        before,
        module_dirs,
    };
    (imports, Some(deferred))
}

/// 导入先用了静态解析的结果，还没有运行的 Maven。
#[derive(Debug)]
pub struct DeferredMaven {
    roots: Vec<MavenRoot>,
    setup: ResolvedSetup,
    before: Vec<Option<Resolution>>,
    module_dirs: Vec<PathBuf>,
}

/// [`DeferredMaven::run`] 的结果。
#[derive(Debug)]
pub struct MavenOutcome {
    /// 和静态解析的结果不同，要重新导入
    pub changed: bool,
    /// 每个工程的目录和要告诉用户的问题：仍然缺的依赖、失败的运行
    pub(crate) messages: Vec<(PathBuf, (Vec<String>, MavenNotes))>,
}

/// 后台运行一次只有一个：被取代的那个可能还在收尾，两个会写同一个输出文件。
static BACKGROUND_RUN: Mutex<()> = Mutex::new(());

impl DeferredMaven {
    /// 一起导入的工程的目录：运行完之前，它们都还没有提示。
    pub(crate) fn projects(&self) -> impl Iterator<Item = &Path> {
        self.roots.iter().filter_map(|root| root.pom.parent())
    }

    /// 等 Maven 结果的那些工程的模块目录。
    pub fn module_dirs(&self) -> &[PathBuf] {
        &self.module_dirs
    }

    /// 运行 Maven，直到结束或者 `cancel` 取消；取消了时返回 `None`，不留下任何结果。
    pub fn run(self, cancel: &MavenCancel) -> Option<MavenOutcome> {
        let _one = BACKGROUND_RUN.lock().unwrap_or_else(|e| e.into_inner());
        let _scope = cancel.enter();
        let (imports, _) = import_in(&self.roots, &self.setup, false);
        if cancel.is_cancelled() {
            return None;
        }
        let after = imports.iter().map(|i| i.as_ref().map(Resolution::of));
        let changed = !after.eq(self.before);
        let messages = self.roots.iter().zip(imports).filter_map(|(root, import)| {
            let (dir, import) = (root.pom.parent()?.to_path_buf(), import?);
            Some((dir, (import.messages, import.notes)))
        });
        Some(MavenOutcome {
            changed,
            messages: messages.collect(),
        })
    }
}

/// 导入结果里影响工程模型的部分。
#[derive(Debug, PartialEq)]
struct Resolution {
    modules: Vec<ModuleData>,
    libraries: Vec<LibraryData>,
    unresolved: Vec<crate::UnresolvedDep>,
    toolchain_jdk: Option<u32>,
    versions: FxHashMap<PathBuf, String>,
}

impl Resolution {
    fn of(import: &MavenImport) -> Resolution {
        Resolution {
            modules: import.modules.clone(),
            libraries: import.libraries.clone(),
            unresolved: import.unresolved.clone(),
            toolchain_jdk: import.toolchain_jdk,
            versions: import.versions.clone(),
        }
    }
}

/// 要导入的一个 Maven 工程。
#[derive(Debug)]
pub struct MavenRoot {
    pub pom: PathBuf,
    pub jdk_version: Option<String>,
    /// 本地仓库里缺构件时运行 Maven
    pub use_cli: bool,
    /// The windows it is a project of, each with the innermost folder opened there that contains it
    pub windows: Vec<(usize, PathBuf)>,
}

/// The POMs that can be the parent or a BOM of another project.
type ParentPoms = FxHashMap<Coord, Vec<OtherPom>>;
type OtherParent<'a> = dyn Fn(&(Coord, String)) -> Option<PathBuf> + 'a;

/// What reading the POMs of a project needs besides the files: found once per project, as it looks
/// for `mvn` and reads its settings.
#[derive(PartialEq)]
struct PomSettings {
    jdk: Option<JavaVersion>,
    user_properties: FxHashMap<String, String>,
    settings_properties: FxHashMap<String, String>,
    profiles: ExplicitProfiles,
}

impl PomSettings {
    fn current() -> Self {
        PomSettings {
            jdk: ACTIVATION_JDK.with_borrow(Clone::clone),
            user_properties: USER_PROPERTIES.with_borrow(Clone::clone),
            settings_properties: SETTINGS_PROPERTIES.with_borrow(Clone::clone),
            profiles: EXPLICIT_PROFILES.with_borrow(Clone::clone),
        }
    }

    fn apply(&self) {
        ACTIVATION_JDK.set(self.jdk.clone());
        USER_PROPERTIES.set(self.user_properties.clone());
        SETTINGS_PROPERTIES.set(self.settings_properties.clone());
        EXPLICIT_PROFILES.set(self.profiles.clone());
    }
}

/// A project before its dependencies are resolved.
struct Reactor {
    settings: PomSettings,
    poms: Vec<PathBuf>,
    names: ModuleNames,
}

struct OtherPom {
    /// The index of its project
    root: usize,
    path: PathBuf,
    /// As written
    version: String,
    /// The settings of its project, when the version is written with properties
    settings: Option<PomSettings>,
    /// That version, by the settings it was read with
    expanded: std::cell::RefCell<Vec<(PomSettings, String)>>,
}

impl OtherPom {
    /// Whether it has this version, for its own project and as the project being resolved reads it.
    fn has_version(&self, version: &str) -> bool {
        let Some(own) = &self.settings else {
            return self.version == version;
        };
        let current = PomSettings::current();
        if self.version_with(&current) != version {
            return false;
        }
        own.apply();
        let same = self.version_with(own) == version;
        current.apply();
        same
    }

    /// `settings` are the ones now set.
    fn version_with(&self, settings: &PomSettings) -> String {
        let mut expanded = self.expanded.borrow_mut();
        if let Some((_, version)) = expanded.iter().find(|(with, _)| with == settings) {
            return version.clone();
        }
        let version = expanded_version(&self.path, &self.version);
        expanded.push((PomSettings::current(), version.clone()));
        version
    }
}

/// The `flattenMode` of flatten-maven-plugin for the first of `files` (a POM and its parents): the
/// nearest one written. `Some("")` when the plugin is named without one, or with two.
fn flatten_mode(files: &[PathBuf]) -> Option<String> {
    let mut named = false;
    for file in files {
        let text = inputs::read(file).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        named |= text.contains("<artifactId>flatten-maven-plugin<");
        let mut modes = text
            .split("<flattenMode>")
            .skip(1)
            .map(|rest| rest.split('<').next().unwrap_or_default().trim());
        if let Some(mode) = modes.next() {
            return Some(if modes.all(|other| other == mode) {
                mode.to_owned()
            } else {
                String::new()
            });
        }
    }
    named.then(String::new)
}

fn missing_parent(parent: &RawParent) -> MissingArtifact {
    MissingArtifact {
        group: parent.group.clone(),
        artifact: parent.artifact.clone(),
        version: parent.version.clone(),
        kind: "pom".to_owned(),
        classifier: None,
    }
}

/// Reads the modules of `roots[index]` and adds those that can be a parent or BOM to `parents`.
fn read_reactor(
    index: usize,
    root: &MavenRoot,
    setup: &ResolvedSetup,
    parents: &mut ParentPoms,
) -> Reactor {
    let root_pom = root.pom.as_path();
    set_activation_jdk(root.jdk_version.as_deref());
    let (profiles, skipped) = set_user_properties(root_pom, &setup.profiles);
    if let Some(reason) = skipped {
        tracing::info!(
            "Maven 工程 {} 不用 settings.xml 的 <activeProfiles>：{reason}",
            root_pom.display()
        );
    }
    if !profiles.is_empty() {
        let profiles: Vec<String> = profiles
            .iter()
            .map(|(id, source)| format!("{id}（{source}）"))
            .collect();
        tracing::info!(
            "Maven 工程 {} 指定激活的 profile：{}",
            root_pom.display(),
            profiles.join("、")
        );
    }
    let _memo = LocalParentsMemo::start();
    let mut poms = Vec::new();
    let mut names = ModuleNames::default();
    visit_reactor(root_pom, &mut poms, &mut |path, pom| {
        let group = pom.group.as_ref();
        if let Some(group) = group.or_else(|| pom.parent.as_ref().map(|p| &p.group)) {
            names.insert((group.clone(), pom.artifact.clone()));
        }
        if pom.packaging.as_deref() != Some("pom") {
            return;
        }
        if let Some((group, artifact, version)) = raw_pom_coordinates(pom) {
            let coord = Coord {
                group: group.to_owned(),
                artifact: artifact.to_owned(),
            };
            parents.entry(coord).or_default().push(OtherPom {
                root: index,
                path: path.to_path_buf(),
                version: version.to_owned(),
                settings: version.contains("${").then(PomSettings::current),
                expanded: Default::default(),
            });
        }
    });
    Reactor {
        settings: PomSettings::current(),
        poms,
        names,
    }
}

/// `version`, as written in the workspace POM `path`, with the properties of that POM and its local
/// parents, and the user properties now set.
fn expanded_version(path: &Path, version: &str) -> String {
    let mut properties = USER_PROPERTIES.with(|user| user.borrow().clone());
    let mut path = path.to_path_buf();
    let mut expanded = version.to_owned();
    let mut next = read_raw_pom(&path);
    for _ in 0..32 {
        let Some(pom) = next else { break };
        for (key, value) in pom.properties.into_iter().rev() {
            properties.entry(key).or_insert(value);
        }
        expanded = interpolate(version, &properties);
        let Some(parent) = pom.parent.filter(|_| expanded.contains("${")) else {
            break;
        };
        path = module_pom(
            pom_dir(&path),
            parent.relative_path.as_deref().unwrap_or("../pom.xml"),
        );
        next = read_raw_pom(&path).filter(|found| local_parent_matches(&parent, found));
    }
    expanded
}

/// The parent POM or BOM of a module of `roots[index]` that is neither in its reactor nor installed: the
/// only one in the projects of the same opened folder, else the only one in the same window. Of two
/// copies (two checkouts of a repository) none is chosen.
fn other_parent(
    index: usize,
    roots: &[MavenRoot],
    parents: &ParentPoms,
    (coord, version): &(Coord, String),
) -> Option<PathBuf> {
    let root = &roots[index];
    let mut found = parents.get(coord)?.iter().collect::<Vec<_>>();
    found.retain(|pom| pom.has_version(version));
    let only = |of: &dyn Fn(&MavenRoot) -> bool| {
        let mut paths = found
            .iter()
            .filter(|pom| of(&roots[pom.root]))
            .map(|pom| &pom.path);
        let first = paths.next()?;
        // Two projects can list the same module
        let same = |path: &PathBuf| crate::real_path(path) == crate::real_path(first);
        Some(paths.all(same).then(|| first.clone()))
    };
    // A project open in two windows is imported once: both have to choose the same
    let mut chosen = root.windows.iter().map(|home| {
        only(&|other| other.windows.contains(home))
            .or_else(|| only(&|other| other.windows.iter().any(|(window, _)| *window == home.0)))
            .flatten()
    });
    let first = chosen.next()??;
    chosen
        .all(|other| other.as_ref() == Some(&first))
        .then_some(first)
}

fn import_with(roots: &[MavenRoot], setup: &ResolvedSetup) -> Vec<Option<MavenImport>> {
    import_in(roots, setup, false).0
}

/// `defer` 时不运行 Maven，还返回要运行它才能确定的工程的模块目录。
fn import_in(
    roots: &[MavenRoot],
    setup: &ResolvedSetup,
    defer: bool,
) -> (Vec<Option<MavenImport>>, Vec<PathBuf>) {
    let mut parents = ParentPoms::default();
    let mut coordinates: Vec<ModuleNames> = Vec::new();
    let mut reactors = Vec::new();
    for (i, root) in roots.iter().enumerate() {
        let reactor = read_reactor(i, root, setup, &mut parents);
        coordinates.push(reactor.names);
        reactors.push((reactor.settings, reactor.poms));
    }
    let parents = &parents;
    let find_for = |index| move |key: &(Coord, String)| other_parent(index, roots, parents, key);
    let mut imports: Vec<Option<MavenImport>> = Vec::new();
    let mut waiting: Vec<(usize, ResolvedRoot)> = Vec::new();
    let mut deferred = Vec::new();
    for ((i, root), (settings, poms)) in roots.iter().enumerate().zip(reactors) {
        let find_parent = find_for(i);
        let resolved = resolve_root(root, settings, poms, setup, &find_parent, defer);
        imports.push(match resolved {
            Some(resolved) if defer => {
                let dirs = module_dirs(&resolved.poms);
                let (import, complete) = resolved.finish_static(setup, &find_parent);
                if !complete {
                    deferred.extend(dirs);
                }
                Some(import)
            }
            Some(resolved)
                if roots.len() > 1 && can_share_run(i, &resolved, setup, &coordinates) =>
            {
                waiting.push((i, resolved));
                None
            }
            resolved => resolved.map(|resolved| resolved.finish(setup, &find_parent)),
        });
    }
    if waiting.len() > 1 {
        confirm_failures(&mut waiting, &coordinates, setup);
    }
    for (i, resolved) in waiting {
        imports[i] = Some(resolved.finish(setup, &find_for(i)));
    }
    with_remembered(|all| all.retain(|(pom, _), _| roots.iter().any(|root| root.pom == *pom)));
    (imports, deferred)
}

/// 静态解析、下载过缺件的工程。
struct ResolvedRoot<'a> {
    root: &'a MavenRoot,
    settings: PomSettings,
    poms: Vec<PathBuf>,
    import: MavenImport,
    elapsed: Duration,
    /// 还缺构件，要用 Maven 解析出的依赖
    listing: Option<Listing>,
    /// 有还没让 Maven 下载过的缺件，留到后台
    fetch_deferred: bool,
    /// 有缺件，但是没能运行 Maven 去下载
    not_fetched: bool,
}

struct Listing {
    cache_key: (PathBuf, String),
    /// 缺的构件
    snapshot: Vec<MissingArtifact>,
    /// 已经有的结果：上次导入留下的；合并运行确认了缺件的模块都解析不出来时是空的
    lists: Option<DependencyLists>,
    /// 结果来自合并运行时，确认了解析不出来的那些模块的目录；单独运行时是空的
    confirmed: Vec<PathBuf>,
    /// 这次导入里 Maven 失败的原因。不留到下次导入：那时可能已经改好了
    failure: Option<String>,
}

/// 没有为 `import` 里缺件的哪个模块问过 Maven 时，合并运行的结果不能用。
fn covers(confirmed: &[PathBuf], import: &MavenImport) -> bool {
    let modules = &import.facts.incomplete_modules;
    confirmed.is_empty() || modules.iter().all(|m| confirmed.contains(&m.dir))
}

impl Listing {
    fn set(&mut self, lists: DependencyLists, confirmed: Vec<PathBuf>) {
        // 中途取消的运行没有列完
        if maven_cancelled() {
            return;
        }
        if let Ok(mut cache) = DEPENDENCY_LIST_CACHE.lock() {
            let entry = (self.snapshot.clone(), lists.clone(), confirmed.clone());
            cache.insert(self.cache_key.clone(), entry);
        }
        self.lists = Some(lists);
        self.confirmed = confirmed;
    }
}

impl ResolvedRoot<'_> {
    fn import_listed(
        &self,
        lists: &DependencyLists,
        setup: &ResolvedSetup,
        other_parent: &OtherParent,
    ) -> MavenImport {
        self.settings.apply();
        let _memo = LocalParentsMemo::start();
        import_once(&self.poms, &setup.repo, Some(lists), Some(other_parent)).0
    }

    /// 不运行 Maven 能得到的结果，和它是不是已经完整（不缺构件，或者上次运行的结果还能用）。
    fn finish_static(
        self,
        setup: &ResolvedSetup,
        other_parent: &OtherParent,
    ) -> (MavenImport, bool) {
        if self.fetch_deferred {
            return (self.import, false);
        }
        let Some(listing) = &self.listing else {
            return (self.import, true);
        };
        let Some(lists) = &listing.lists else {
            return (self.import, false);
        };
        let import = self.import_listed(lists, setup, other_parent);
        let complete = covers(&listing.confirmed, &import);
        (import, complete)
    }

    /// 没有 Maven 的结果时在这个工程上运行一次，再用它重新解析。
    fn finish(mut self, setup: &ResolvedSetup, other_parent: &OtherParent) -> MavenImport {
        let start = Instant::now();
        if let Some(listing) = &mut self.listing {
            let module_dirs = module_dirs(&self.poms);
            let run_alone = || reactor_dependency_lists(&self.root.pom, &module_dirs, setup);
            let import = |lists: &DependencyLists| {
                self.settings.apply();
                let _memo = LocalParentsMemo::start();
                import_once(&self.poms, &setup.repo, Some(lists), Some(other_parent)).0
            };
            if listing.lists.is_none() {
                let (lists, failure) = run_alone();
                listing.set(lists, Vec::new());
                listing.failure = failure;
            }
            self.import = import(listing.lists.get_or_insert_default());
            // 后面的工程下载了东西之后，缺件的模块可能变多
            if !covers(&listing.confirmed, &self.import) {
                let (lists, failure) = run_alone();
                listing.set(lists, Vec::new());
                listing.failure = failure;
                self.import = import(listing.lists.get_or_insert_default());
            }
            self.import.failure.clone_from(&listing.failure);
            // 列出了依赖之后才失败的（build-classpath）不用提示
            if !self.import.notes.failed.is_empty() {
                self.import.notes.reasons.extend(listing.failure.take());
            }
        }
        if self.not_fetched {
            let library_poms = std::mem::take(&mut self.import.library_poms);
            let library_poms = library_poms.into_iter();
            let missing = library_poms.map(|(module, name)| Missing {
                module,
                ..Missing::new(name)
            });
            self.import.incomplete.extend(missing);
        }
        tracing::info!(
            "Maven 工程 {} 导入完成，用时 {} ms",
            self.root.pom.display(),
            (self.elapsed + start.elapsed()).as_millis()
        );
        self.import
    }
}

fn module_dirs(poms: &[PathBuf]) -> Vec<PathBuf> {
    let dir = |pom: &PathBuf| pom.parent().unwrap_or(Path::new(".")).to_path_buf();
    poms.iter().map(dir).collect()
}

/// 静态解析 `root`，本地仓库里缺的构件让 Maven 下载；`defer` 时只记下要下载。
fn resolve_root<'a>(
    root: &'a MavenRoot,
    settings: PomSettings,
    poms: Vec<PathBuf>,
    setup: &ResolvedSetup,
    other_parent: &OtherParent,
    defer: bool,
) -> Option<ResolvedRoot<'a>> {
    let root_pom = root.pom.as_path();
    let start = Instant::now();
    settings.apply();
    let _memo = LocalParentsMemo::start();
    if poms.is_empty() {
        return None;
    }
    let repo = &setup.repo;
    let (mut import, mut missing) = import_once(&poms, repo, None, Some(other_parent));
    tracing::info!(
        "Maven 工程 {}：{} 个模块，本地仓库 {}，静态解析用时 {} ms，缺 {} 个构件",
        root_pom.display(),
        poms.len(),
        repo.display(),
        start.elapsed().as_millis(),
        missing.len()
    );
    let not_fetched = std::cell::Cell::new(false);
    let done = |poms, import, listing, fetch_deferred| {
        Some(ResolvedRoot {
            not_fetched: not_fetched.get(),
            root,
            settings,
            poms,
            import,
            elapsed: start.elapsed(),
            listing,
            fetch_deferred,
        })
    };
    if missing.is_empty() {
        return done(poms, import, None, false);
    }
    if !root.use_cli {
        tracing::info!("maven.useCli 已关闭，不运行 Maven 下载缺件");
        not_fetched.set(true);
        return done(poms, import, None, false);
    }
    if no_repository_has(&missing, &import.facts, root_pom) {
        tracing::info!("缺的都是 SNAPSHOT，没有仓库提供 SNAPSHOT，不运行 Maven");
        return done(poms, import, None, false);
    }
    // 不能直接在模块目录里让 Maven 解析依赖：兄弟模块没有 install 到本地仓库时整个解析都会失败。
    // 这里的解析结果已经是 Maven 会选的那些版本，把缺的构件逐个交给 Maven 下载就行
    let key = setup.key();
    let mut requested: FxHashSet<MissingArtifact> = FAILED_FETCHES
        .lock()
        .map(|set| {
            set.iter()
                .filter(|(k, _)| *k == key)
                .map(|(_, m)| m.clone())
                .collect()
        })
        .unwrap_or_default();
    let repositories = reactor_repositories(&poms);
    let mut fetched_any = false;
    for _ in 0..MAX_FETCH_ROUNDS {
        let mut batch: Vec<MissingArtifact> = missing
            .iter()
            .filter(|m| !requested.contains(*m))
            .cloned()
            .collect();
        if batch.is_empty() {
            break;
        }
        if defer {
            tracing::info!(
                "先用静态解析的结果，{} 个缺件在后台让 Maven 下载",
                batch.len()
            );
            return done(poms, import, None, true);
        }
        batch.sort_by(|a, b| {
            (&a.group, &a.artifact, &a.version).cmp(&(&b.group, &b.artifact, &b.version))
        });
        tracing::info!(
            "让 Maven 下载 {} 个缺件，例如 {}:{}:{}",
            batch.len(),
            batch[0].group,
            batch[0].artifact,
            batch[0].version
        );
        if !fetch_artifacts(root_pom, &batch, &repositories, setup) {
            not_fetched.set(true);
        }
        if maven_cancelled() {
            // 没有下载完，不能记成下载不到
            return done(poms, import, None, false);
        }
        fetched_any = true;
        requested.extend(batch);
        (import, missing) = import_once(&poms, repo, None, Some(other_parent));
        if missing.is_empty() {
            return done(poms, import, None, false);
        }
    }
    if let Ok(mut set) = FAILED_FETCHES.lock() {
        for artifact in missing.iter().filter(|m| requested.contains(*m)) {
            set.insert((key.clone(), artifact.clone()));
        }
    }
    if !fetched_any {
        tracing::info!(
            "缺的 {} 个构件本次运行里已经让 Maven 下载过、没有下载到，不再为它们运行 Maven 下载",
            missing.len()
        );
    }

    // Installing such a parent changes what Maven lists
    missing.extend(import.facts.other_parents.iter().cloned());
    let snapshot = sorted_missing(&missing);
    // `mvn` 解析出的依赖取决于 `.mvn/maven.config` 的属性和 `-P`，改了它们要重新解析
    let sorted = |properties: &FxHashMap<String, String>| {
        let mut properties: Vec<_> = properties.clone().into_iter().collect();
        properties.sort();
        properties
    };
    let user_properties = USER_PROPERTIES.with(|p| sorted(&p.borrow()));
    let settings_properties = SETTINGS_PROPERTIES.with(|p| sorted(&p.borrow()));
    let mut profiles: Vec<(bool, String)> = EXPLICIT_PROFILES.with(|p| {
        let p = p.borrow();
        let active = p.active.iter().map(|id| (true, id.clone()));
        active
            .chain(p.inactive.iter().map(|id| (false, id.clone())))
            .collect()
    });
    profiles.sort();
    let cache_key = (
        root_pom.to_path_buf(),
        format!("{key}\n{user_properties:?}\n{settings_properties:?}\n{profiles:?}"),
    );
    let cached = DEPENDENCY_LIST_CACHE.lock().ok().and_then(|cache| {
        cache
            .get(&cache_key)
            .filter(|(was_missing, _, confirmed)| {
                *was_missing == snapshot && covers(confirmed, &import)
            })
            .map(|(_, lists, confirmed)| (lists.clone(), confirmed.clone()))
    });
    if cached.is_some() {
        tracing::info!("缺的构件和上次导入时一样，沿用上次 Maven 解析出的依赖");
    }
    let (lists, confirmed) = cached.unzip();
    let listing = Listing {
        cache_key,
        snapshot,
        lists,
        confirmed: confirmed.unwrap_or_default(),
        failure: None,
    };
    done(poms, import, Some(listing), false)
}

/// Whether Maven is certain to find nothing of `missing`: snapshots, and every repository that the
/// project or the settings declare, also in a profile that is not active, turns snapshots off.
/// Central has none. Typical of modules of the workspace that are not installed.
///
/// Nothing is remembered: installing a module or adding a repository counts at the next import.
fn no_repository_has(
    missing: &FxHashSet<MissingArtifact>,
    facts: &CombineFacts,
    root_pom: &Path,
) -> bool {
    let snapshot = |m: &MissingArtifact| {
        let coord = Coord {
            group: m.group.clone(),
            artifact: m.artifact.clone(),
        };
        m.version.ends_with("-SNAPSHOT")
            && !m.version.contains("${")
            && !facts.hard.contains(&coord)
    };
    // What only a library needs can come from a repository in the POM of the library
    let declared = |m: &MissingArtifact| {
        let mut modules = facts.incomplete_modules.iter();
        modules.any(|module| module.direct.contains(m))
    };
    if facts.unreadable
        || !missing.iter().chain(&facts.other_parents).all(snapshot)
        || !missing.iter().all(declared)
    {
        return false;
    }
    let mvn_dir = maven_config_dir(root_pom);
    if mvn_dir.is_some_and(|dir| !same_downloads(&dir.join(".mvn"))) {
        return false;
    }
    let root = root_pom.parent().unwrap_or(Path::new("."));
    let args = maven_config_args(root_pom);
    let Some(settings) = settings_with_repositories(root, &args, mvn_dir) else {
        return false;
    };
    !settings.iter().chain(&facts.files).any(|file| {
        let text = inputs::read(file).unwrap_or_default();
        let Some(node) = xml::parse(&String::from_utf8_lossy(&text)) else {
            return true;
        };
        let profiles = node.children_named("profiles");
        let profiles = profiles.flat_map(|list| list.children_named("profile"));
        let declaring = std::iter::once(&node).chain(profiles);
        let mut repositories = declaring
            .flat_map(|node| node.children_named("repositories"))
            .flat_map(|list| list.children_named("repository"));
        repositories.any(|repository| {
            let enabled = repository.path(&["snapshots", "enabled"]);
            enabled.is_none_or(|enabled| enabled.text.trim() != "false")
        })
    })
}

/// 一个工程各模块的 (groupId, artifactId)。
type ModuleNames = FxHashSet<(String, String)>;

/// `group:artifact` 是别的工程的模块。
fn of_another_root(root: usize, coordinates: &[ModuleNames], group: &str, artifact: &str) -> bool {
    let key = (group.to_owned(), artifact.to_owned());
    !coordinates[root].contains(&key) && coordinates.iter().any(|c| c.contains(&key))
}

/// 缺的、模块直接声明的、别的工程的模块，写成 Maven 报错里的坐标。类型不是 jar 的不算：它在报错里的
/// 扩展名和 classifier 由 Maven 的插件决定。
fn missing_siblings(
    root: usize,
    module: &IncompleteModule,
    coordinates: &[ModuleNames],
) -> Vec<String> {
    let siblings = module.direct.iter();
    siblings
        .filter(|m| of_another_root(root, coordinates, &m.group, &m.artifact))
        .filter_map(|m| {
            let classifier = match (m.kind.as_str(), &m.classifier) {
                ("jar", None) => String::new(),
                ("jar" | "test-jar", Some(classifier)) => format!(":{classifier}"),
                ("test-jar", None) => ":tests".to_owned(),
                _ => return None,
            };
            Some(format!(
                "{}:{}:jar{classifier}:{}",
                m.group, m.artifact, m.version
            ))
        })
        .collect()
}

/// POM 里有这些的工程单独运行：Maven 会从 [`fetch_artifacts`] 没有用到的仓库下载，或者值随运行 Maven
/// 的目录变。
const RUN_ALONE: [&str; 7] = [
    "<repositories",
    "user.dir",
    "env.PWD",
    "env.MAVEN_",
    "rootDirectory",
    "topDirectory",
    "multiModuleProjectDirectory",
];

/// [`fetch_artifacts`] 的临时 POM 读不到 `.mvn`：里面的设置肯定不影响 Maven 能下载到什么、运行哪些模块。
fn same_downloads(mvn_dir: &Path) -> bool {
    let read = |name: &str| inputs::read_to_string(mvn_dir.join(name)).unwrap_or_default();
    let (maven, jvm) = (read("maven.config"), read("jvm.config"));
    let harmless = |arg: &str| {
        let thread_count = arg
            .strip_prefix("-T")
            .is_some_and(|count| !count.is_empty());
        thread_count
            || arg.starts_with("-D")
            || ["-B", "-ntp", "--no-transfer-progress"].contains(&arg)
    };
    let network = ["http", "proxy", "ssl", "repo"];
    let both = format!("{maven}{jvm}").to_lowercase();
    !mvn_dir.join("extensions.xml").probe().is_ok()
        && maven.split_whitespace().all(harmless)
        && !network.iter().any(|word| both.contains(word))
}

/// 这个工程要运行的 `dependency:list` 能不能和别的工程合成一次。
///
/// 兄弟工程没有安装到本地仓库时，每个工程的运行都以同一种失败告终，而且每次打开都要重来；合并运行
/// （见 [`confirm_failures`]）只用来确认这种失败。合并之后 Maven 读得到别的工程的 POM，所以只有肯定和
/// 单独运行一样的才合并：
/// - 每个有缺件的模块都直接依赖一个缺的、别的工程的模块；
/// - 单独运行时 Maven 能用的仓库，下载缺件时都用过了：别的工程的模块如果发布过，已经在本地仓库里；
/// - 依赖、父 POM、BOM 里没有别的工程发布过的模块：合并之后读到的会是工作区里的 POM；
/// - 父 POM 和 BOM 都找得到，没有坐标相同的模块：否则 Maven 拒绝整次运行。
fn can_share_run(
    index: usize,
    root: &ResolvedRoot,
    setup: &ResolvedSetup,
    coordinates: &[ModuleNames],
) -> bool {
    let facts = &root.import.facts;
    if root.listing.as_ref().is_none_or(|l| l.lists.is_some())
        || facts.unreadable
        || !facts.other_parents.is_empty()
        || facts.incomplete_modules.is_empty()
        || facts.incomplete_modules.iter().any(|m| m.direct.is_empty())
        || !setup.profiles.is_empty()
    {
        return false;
    }
    if maven_config_dir(&root.root.pom).is_some_and(|dir| !same_downloads(&dir.join(".mvn"))) {
        return false;
    }
    let has_sibling = |m: &IncompleteModule| !missing_siblings(index, m, coordinates).is_empty();
    coordinates[index].len() == root.poms.len()
        && facts.incomplete_modules.iter().all(has_sibling)
        && !facts
            .repository_modules
            .iter()
            .any(|module| of_another_root(index, coordinates, &module.group, &module.artifact))
        && !facts.files.iter().any(|file| {
            let text = inputs::read(file).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            RUN_ALONE.iter().any(|word| text.contains(word))
        })
}

/// 用一个聚合 `roots` 的临时 POM 只运行一次 Maven，确认它们的模块确实因为缺兄弟工程解析不出来。
///
/// 只采信这种失败：Maven 说找不到的，正是模块直接声明的、别的工程的那个构件。列出的依赖可能和单独
/// 运行的不同，所以不用。没有确认的工程由 [`ResolvedRoot::finish`] 单独运行。
fn confirm_failures(
    roots: &mut [(usize, ResolvedRoot)],
    coordinates: &[ModuleNames],
    setup: &ResolvedSetup,
) {
    // Maven 的设置（`.mvn`、wrapper）和 JDK 相同的工程才放在一起
    type Settings = (Option<PathBuf>, Option<PathBuf>, Option<String>);
    let mut groups: Vec<(Settings, Vec<&mut (usize, ResolvedRoot)>)> = Vec::new();
    for entry in roots {
        let root = entry.1.root;
        let settings = (
            maven_config_dir(&root.pom).map(Path::to_path_buf),
            maven_wrapper(root.pom.parent().unwrap_or(Path::new("."))),
            root.jdk_version.clone(),
        );
        match groups.iter_mut().find(|(s, _)| *s == settings) {
            Some((_, group)) => group.push(entry),
            None => groups.push((settings, vec![entry])),
        }
    }
    for ((mvn_dir, ..), mut group) in groups {
        // 一个模块只能列一次：包含别的工程的排在前面，被包含的跟着它；只有一部分模块相同的、
        // 坐标相同的会让 Maven 拒绝整次运行，单独运行
        group.sort_by_key(|(_, root)| std::cmp::Reverse(root.poms.len()));
        let mut listed: Vec<PathBuf> = Vec::new();
        let mut included: FxHashSet<PathBuf> = FxHashSet::default();
        let mut taken: ModuleNames = FxHashSet::default();
        group.retain(|(index, root)| {
            if root.poms.iter().all(|pom| included.contains(pom)) {
                return true;
            }
            if !taken.is_disjoint(&coordinates[*index]) {
                return false;
            }
            listed.push(root.root.pom.clone());
            included.extend(root.poms.iter().cloned());
            taken.extend(coordinates[*index].iter().cloned());
            true
        });
        if group.len() < 2 {
            continue;
        }
        let dirs: Vec<PathBuf> = group
            .iter()
            .flat_map(|(_, root)| module_dirs(&root.poms))
            .collect();
        let Some(output) = combined_run(&listed, &dirs, mvn_dir.as_deref(), setup) else {
            continue;
        };
        let missing = missing_in_output(&output);
        let failure = reported_error(output.lines());
        for (index, root) in group {
            let confirmed = root.import.facts.incomplete_modules.iter().all(|module| {
                let siblings = missing_siblings(*index, module, coordinates);
                let reported = missing.get(&module.name);
                reported.is_some_and(|r| siblings.iter().any(|s| r.contains(s)))
            });
            if let Some(listing) = root.listing.as_mut().filter(|_| confirmed) {
                let modules = &root.import.facts.incomplete_modules;
                let modules = modules.iter().map(|m| m.dir.clone()).collect();
                listing.set(DependencyLists::default(), modules);
                listing.failure = failure.clone();
            }
        }
    }
}

/// 在聚合 `poms` 的临时 POM 上运行一次 `dependency:list`，返回 Maven 的输出。`mvn_dir` 是这些工程放
/// `.mvn` 的目录。
fn combined_run(
    poms: &[PathBuf],
    module_dirs: &[PathBuf],
    mvn_dir: Option<&Path>,
    setup: &ResolvedSetup,
) -> Option<String> {
    let first = poms.first()?.parent()?;
    let created = temporary_dir("list");
    std::fs::create_dir(&created).ok()?;
    // Maven 把 `<module>` 当成相对路径，按字面化简其中的 `..`
    let dir = inputs::canonicalize(&created).unwrap_or_else(|_| created.clone());
    let modules: Option<String> = poms
        .iter()
        .map(|pom| {
            let path = relative_path(&dir, pom)?;
            Some(format!("<module>{}</module>\n", xml_escape(&path)))
        })
        .collect();
    let pom = dir.join("pom.xml");
    let text = format!(
        "{POM_HEADER}<artifactId>list</artifactId><version>1</version>\
         <packaging>pom</packaging><modules>{}</modules></project>\n",
        modules.as_deref().unwrap_or_default()
    );
    let output = (modules.is_some() && write_file(&pom, &text)).then(|| {
        // `-fn`：`-fae` 会跳过依赖了失败模块的模块，单独运行时它们在不同的工程里、不会跳过
        let mut command = dependency_list_command(first, &pom, "-fn", setup);
        if let Some(mvn_dir) = mvn_dir {
            // Maven 从 POM 的位置往上找 `.mvn`，临时 POM 上面没有
            command.env("MAVEN_BASEDIR", mvn_dir);
        }
        run_maven_for_output(
            &mut command,
            &format!(
                "本地仓库里还缺构件，确认 {} 个工程的兄弟工程都没有安装",
                poms.len()
            ),
        )
    });
    remove_dependency_lists(module_dirs);
    let _ = std::fs::remove_dir_all(&created);
    output
}

/// 从 `dir` 到 `path` 的相对路径，两个都是绝对路径；在 Windows 的不同盘上时是 `None`。
fn relative_path(dir: &Path, path: &Path) -> Option<String> {
    let mut dir = dir.components().peekable();
    let mut path = path.components().peekable();
    if dir.peek()? != path.peek()? {
        return None;
    }
    while dir.peek().is_some() && dir.peek() == path.peek() {
        dir.next();
        path.next();
    }
    let up = dir.map(|_| "..".to_owned());
    let down = path.map(|part| part.as_os_str().to_string_lossy().into_owned());
    Some(up.chain(down).collect::<Vec<_>>().join("/"))
}

/// Maven 的输出里，解析依赖失败的模块（`group:artifact`）和它在仓库里找不到的构件。
/// 读不到依赖的描述 POM 之类别的失败不算。
fn missing_in_output(output: &str) -> FxHashMap<String, FxHashSet<String>> {
    let mut result: FxHashMap<String, FxHashSet<String>> = FxHashMap::default();
    // Maven 3.9 每个构件占一行，更早的版本全写在一行里
    for failure in output.split("Failed to execute goal").skip(1) {
        let failure = failure.split("[Help").next().unwrap_or(failure);
        let Some((_, failure)) = failure.split_once("Could not resolve dependencies for project ")
        else {
            continue;
        };
        let mut module = failure.splitn(3, ':');
        let (Some(group), Some(artifact)) = (module.next(), module.next()) else {
            continue;
        };
        if failure.contains("artifact descriptor") || failure.contains("Failed to collect") {
            continue;
        }
        let missing = result.entry(format!("{group}:{artifact}")).or_default();
        for reason in ["Could not find artifact ", "Failure to find "] {
            let found = failure.split(reason).skip(1);
            missing
                .extend(found.filter_map(|text| Some(text.split_whitespace().next()?.to_owned())));
        }
        let mut before: Vec<&str> = failure.split(" was not found in ").collect();
        before.pop();
        let cached = before
            .iter()
            .filter_map(|text| text.split_whitespace().next_back());
        missing.extend(cached.map(str::to_owned));
    }
    result
}

/// reactor 里各个 POM 声明的远程仓库（去重）。
fn reactor_repositories(poms: &[PathBuf]) -> Vec<(String, String)> {
    let mut repositories: Vec<(String, String)> = Vec::new();
    for raw in poms.iter().filter_map(|p| read_raw_pom(p)) {
        for repository in raw.repositories {
            if !repositories.iter().any(|(id, _)| *id == repository.0) {
                repositories.push(repository);
            }
        }
    }
    repositories
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 把缺件分成几组，每组里同一个构件（groupId、artifactId、type、classifier）只出现一次：
/// 同一个 POM 里重复声明的依赖 Maven 只保留最后一个，不同模块要的不同版本得分开下载。
fn fetch_groups(artifacts: &[MissingArtifact]) -> Vec<Vec<&MissingArtifact>> {
    let mut groups: Vec<Vec<&MissingArtifact>> = Vec::new();
    for artifact in artifacts {
        let same = |other: &&MissingArtifact| {
            other.group == artifact.group
                && other.artifact == artifact.artifact
                && other.kind == artifact.kind
                && other.classifier == artifact.classifier
        };
        match groups.iter_mut().find(|group| !group.iter().any(same)) {
            Some(group) => group.push(artifact),
            None => groups.push(vec![artifact]),
        }
    }
    groups
}

const POM_HEADER: &str = "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n\
     <modelVersion>4.0.0</modelVersion>\n\
     <groupId>java-analyzer</groupId>\n";

/// 下载用的临时 POM：每个缺件是一个排除了全部传递依赖的直接依赖，
/// Maven 只下载它们本身（和解析它们时要读的 POM），版本不会被它自己的仲裁改掉。
fn fetch_pom(
    artifact_id: &str,
    artifacts: &[&MissingArtifact],
    repositories: &[(String, String)],
) -> String {
    let mut pom = format!(
        "{POM_HEADER}<artifactId>{artifact_id}</artifactId>\n\
         <version>1</version>\n\
         <packaging>pom</packaging>\n"
    );
    if !repositories.is_empty() {
        pom.push_str("<repositories>\n");
        for (id, url) in repositories {
            pom.push_str(&format!(
                "<repository><id>{}</id><url>{}</url></repository>\n",
                xml_escape(id),
                xml_escape(url)
            ));
        }
        pom.push_str("</repositories>\n");
    }
    pom.push_str("<dependencies>\n");
    for artifact in artifacts {
        pom.push_str(&format!(
            "<dependency><groupId>{}</groupId><artifactId>{}</artifactId><version>{}</version><type>{}</type>",
            xml_escape(&artifact.group),
            xml_escape(&artifact.artifact),
            xml_escape(&artifact.version),
            xml_escape(&artifact.kind)
        ));
        if let Some(classifier) = &artifact.classifier {
            pom.push_str(&format!(
                "<classifier>{}</classifier>",
                xml_escape(classifier)
            ));
        }
        pom.push_str(
            "<exclusions><exclusion><groupId>*</groupId><artifactId>*</artifactId></exclusion></exclusions></dependency>\n",
        );
    }
    pom.push_str("</dependencies>\n</project>\n");
    pom
}

/// 让 Maven 把 `artifacts` 下载进本地仓库。返回 Maven 有没有运行起来。
fn fetch_artifacts(
    root_pom: &Path,
    artifacts: &[MissingArtifact],
    repositories: &[(String, String)],
    setup: &ResolvedSetup,
) -> bool {
    let root_dir = root_pom.parent().unwrap_or(Path::new("."));
    let dir = temporary_dir("fetch");
    let pom = dir.join("pom.xml");
    let groups = fetch_groups(artifacts);
    let written = if let [group] = groups.as_slice() {
        write_file(&pom, &fetch_pom("fetch", group, repositories))
    } else {
        // 分成几组时用一个聚合工程，一次 Maven 调用下载完
        let mut modules = String::new();
        let mut written = true;
        for (i, group) in groups.iter().enumerate() {
            let name = format!("fetch-{i}");
            modules.push_str(&format!("<module>{name}</module>"));
            written &= write_file(
                &dir.join(&name).join("pom.xml"),
                &fetch_pom(&name, group, repositories),
            );
        }
        written
            && write_file(
                &pom,
                &format!(
                    "{POM_HEADER}<artifactId>fetch</artifactId><version>1</version>\
                     <packaging>pom</packaging><modules>{modules}</modules></project>\n"
                ),
            )
    };
    // A wrapper passes the project's `.mvn/maven.config`. With `${session.rootDirectory}` in it, Maven
    // stops unless the POM or a directory above it has a `.mvn`
    if maven_config_dir(&pom).is_none() {
        let _ = std::fs::create_dir(dir.join(".mvn"));
    }
    let ran = written && {
        // 其中有下载不到的构件时 Maven 会报错，但能下载的那些已经放进了本地仓库；
        // `-fae`：一组失败了也接着下载其他组
        let reason = format!("本地仓库里缺 {} 个构件，让 Maven 下载", artifacts.len());
        run_maven(
            maven_command(root_dir, setup)
                .arg("-q")
                .arg("-B")
                .arg("-fae")
                .arg("-f")
                .arg(&pom)
                .arg("dependency:resolve"),
            &reason,
        )
        .is_some()
    };
    let _ = std::fs::remove_dir_all(&dir);
    ran
}

fn write_file(path: &Path, text: &str) -> bool {
    path.parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
        && std::fs::write(path, text).is_ok()
}

static TEMPORARY_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 临时目录或文件的路径，还没有创建。
pub(crate) fn temporary_dir(purpose: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "java-analyzer-{purpose}-{}-{}",
        std::process::id(),
        TEMPORARY_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// Everything [`resolve_once`] gets besides the file system and `other_parent`. The environment
/// (`${env.X}`) does not change while the process runs.
#[derive(PartialEq)]
struct ImportKey {
    /// As text: two spellings of a path can be equal, but the result has them as given
    poms: Vec<OsString>,
    repo: OsString,
    cli_lists: Option<DependencyLists>,
    settings: PomSettings,
    /// Of the messages
    lang: base_db::Lang,
}

struct Remembered {
    key: ImportKey,
    other_parents: FxHashMap<(Coord, String), Option<OsString>>,
    inputs: Inputs,
    result: (MavenImport, FxHashSet<MissingArtifact>),
}

/// The last import of each root POM, without and with the lists of Maven.
type RememberedImports = FxHashMap<(PathBuf, bool), Remembered>;

/// A run of Maven in the background neither uses nor changes them: a newer import can replace it at any
/// moment, and must not find what it left.
fn with_remembered<T: Default>(f: impl FnOnce(&mut RememberedImports) -> T) -> T {
    let f = |all: &mut RememberedImports| {
        if maven_in_background() {
            T::default()
        } else {
            f(all)
        }
    };
    #[cfg(not(test))]
    {
        static ALL: LazyLock<Mutex<RememberedImports>> = LazyLock::new(Mutex::default);
        f(&mut ALL.lock().unwrap_or_else(|err| err.into_inner()))
    }
    // Tests run side by side in one process, and each import forgets the projects it does not have
    #[cfg(test)]
    {
        thread_local!(static ALL: std::cell::RefCell<RememberedImports> = std::cell::RefCell::default());
        ALL.with_borrow_mut(f)
    }
}

/// [`resolve_once`], or its last result when nothing it depends on has changed. A project is always
/// resolved as a whole.
fn import_once(
    poms: &[PathBuf],
    repo: &Path,
    cli_lists: Option<&DependencyLists>,
    other_parent: Option<&OtherParent>,
) -> (MavenImport, FxHashSet<MissingArtifact>) {
    let key = ImportKey {
        poms: poms.iter().map(|pom| pom.clone().into()).collect(),
        repo: repo.into(),
        cli_lists: cli_lists.cloned(),
        settings: PomSettings::current(),
        lang: base_db::lang(),
    };
    let find_parent = |key: &(Coord, String)| other_parent.and_then(|find| find(key));
    let slot = (
        poms.first().cloned().unwrap_or_default(),
        cli_lists.is_some(),
    );
    // Taken out, so that the lock is not held while files are read
    if let Some(last) = with_remembered(|all| all.remove(&slot)) {
        if last.key == key
            && last
                .other_parents
                .iter()
                .all(|(key, was)| find_parent(key).map(OsString::from) == *was)
            && last.inputs.unchanged()
        {
            let result = last.result.clone();
            #[cfg(test)]
            {
                forget_local_parents();
                let again = resolve_once(poms, repo, cli_lists, other_parent);
                tests::assert_same_import(&result, &again);
            }
            with_remembered(|all| all.insert(slot, last));
            return result;
        }
    }
    #[cfg(test)]
    tests::RESOLVED.with(|count| count.set(count.get() + 1));
    // What another project has read is not recorded for this one
    forget_local_parents();
    let other_parents = std::cell::RefCell::new(FxHashMap::default());
    let ask = |key: &(Coord, String)| {
        let answer = find_parent(key);
        let new = answer.clone().map(OsString::from);
        let old = other_parents.borrow_mut().insert(key.clone(), new.clone());
        if old.is_some_and(|old| old != new) {
            inputs::unsettle();
        }
        answer
    };
    let (result, inputs) = inputs::record(|| resolve_once(poms, repo, cli_lists, Some(&ask)));
    if let Some(inputs) = inputs {
        let last = Remembered {
            key,
            other_parents: other_parents.into_inner(),
            inputs,
            result: result.clone(),
        };
        with_remembered(|all| all.insert(slot, last));
    }
    result
}

/// 静态解析一遍：本地仓库里有什么就用什么。`cli_lists` 是 Maven 解析出的各模块依赖
/// （模块目录 → 依赖列表），有缺件的模块改用它。
fn resolve_once(
    poms: &[PathBuf],
    repo: &Path,
    cli_lists: Option<&DependencyLists>,
    other_parent: Option<&OtherParent>,
) -> (MavenImport, FxHashSet<MissingArtifact>) {
    let mut resolver = Resolver {
        repo: repo.to_path_buf(),
        other_parent,
        reactor: FxHashMap::default(),
        cache: FxHashMap::default(),
        variants: FxHashMap::default(),
        modules: FxHashMap::default(),
        ancestors: FxHashMap::default(),
        messages: Vec::new(),
        missing: FxHashSet::default(),
        missing_names: Vec::new(),
        missing_hits: 0,
        repository_modules: FxHashSet::default(),
        hard: FxHashSet::default(),
        other_parents: FxHashSet::default(),
        missing_direct: Vec::new(),
        incomplete: Vec::new(),
        library_poms: Vec::new(),
        missing_bom: false,
        relocations: FxHashMap::default(),
        imported_managed: FxHashMap::default(),
    };
    resolver.index_reactor(poms);

    let module_index: FxHashMap<&Path, ModuleId> = poms
        .iter()
        .enumerate()
        .map(|(i, p)| (p.as_path(), ModuleId(i as u32)))
        .collect();

    // Eclipse 插件按符号名互相依赖：符号名（没有清单时用 artifactId）→ 模块
    let mut bundle_modules: FxHashMap<String, ModuleId> = FxHashMap::default();
    for (idx, pom) in poms.iter().enumerate() {
        let dir = pom.parent().unwrap_or(Path::new("."));
        let name = crate::eclipse::symbolic_name(dir)
            .or_else(|| read_raw_pom(pom).map(|raw| raw.artifact));
        if let Some(name) = name {
            bundle_modules.entry(name).or_insert(ModuleId(idx as u32));
        }
    }

    let mut import = MavenImport::default();
    let mut library_ids: FxHashMap<PathBuf, LibraryId> = FxHashMap::default();
    let mut add_library = |import: &mut MavenImport, name: String, jar: PathBuf, sources| {
        *library_ids.entry(jar.clone()).or_insert_with(|| {
            import.libraries.push(LibraryData { name, jar, sources });
            LibraryId((import.libraries.len() - 1) as u32)
        })
    };

    // 以 Require-Bundle 依赖了别的工作区插件的模块：插件之间的依赖没有展开传递依赖
    let mut bundle_users: Vec<ModuleId> = Vec::new();
    let mut bundle_links: Vec<ModuleLink> = Vec::new();
    for pom in poms {
        let missing_before = resolver.missing_hits;
        let id = ModuleId(import.modules.len() as u32);
        let Some(eff) = resolver.effective(pom, 0) else {
            import.unread_modules.push((Some(id), pom.clone()));
            // 保持模块下标与 poms 对齐
            import.modules.push(ModuleData {
                name: pom.display().to_string(),
                root: pom.parent().unwrap_or(Path::new(".")).to_path_buf(),
                source_roots: Vec::new(),
                compilations: Default::default(),
                language_level: None,
                test_language_level: None,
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
            });
            continue;
        };
        import.versions.insert(eff.dir.clone(), eff.version.clone());
        let mut dependencies = Vec::new();
        let resolved = resolver.resolve_dependencies(&eff);
        let module_missing = resolver.missing_hits > missing_before;
        import.facts.unreadable |= eff.incomplete;
        import.facts.files.extend(eff.files.iter().cloned());
        let direct = std::mem::take(&mut resolver.missing_direct);
        if module_missing {
            import.facts.incomplete_modules.push(IncompleteModule {
                dir: eff.dir.clone(),
                name: format!("{}:{}", eff.group, eff.artifact),
                direct,
            });
        }
        let listed = cli_lists
            .filter(|_| module_missing)
            .map(|lists| lists.get(&eff.dir));
        for module in &eff.modules {
            let pom = module_pom(&eff.dir, module);
            if !module_index.contains_key(pom.as_path()) {
                import.unread_modules.push((None, pom));
            }
        }
        let mut incomplete = std::mem::take(&mut resolver.incomplete);
        let mut library_poms = std::mem::take(&mut resolver.library_poms);
        incomplete.extend(eff.missing_poms.iter().cloned().map(Missing::new));
        if let Some(Some(_)) = listed {
            // Maven 解析出来了
            incomplete.clear();
            library_poms.clear();
        }
        if let Some(Some(listed)) = listed {
            // Maven 解析出的依赖是完整的、仲裁过的，代替静态解析的结果
            let this = module_index.get(pom.as_path()).copied();
            for dep in listed {
                // A reactor POM is not a Java classpath entry either.
                if dep.kind == "pom" {
                    continue;
                }
                let coord = Coord {
                    group: dep.group.clone(),
                    artifact: dep.artifact.clone(),
                };
                let target = if let Some(module_pom) = resolver.reactor_pom(&coord, &dep.version) {
                    let Some(&id) = module_index.get(module_pom.as_path()) else {
                        continue;
                    };
                    if Some(id) == this || bundled_artifact(&dep.kind) {
                        continue;
                    }
                    if dep.kind == "test-jar" || dep.classifier.as_deref() == Some("tests") {
                        DependencyTarget::ModuleTests(id)
                    } else {
                        DependencyTarget::Module(id)
                    }
                } else {
                    // 列表里也有 `<type>pom</type>`、zip 这类依赖，它们不进类路径
                    if artifact_extension(&dep.kind) != "jar" {
                        continue;
                    }
                    let Some(jar) = dep.file.clone().filter(|f| f.probe_file()) else {
                        incomplete.push(Missing {
                            coord,
                            scope: dep.scope,
                            ..Missing::new(format!(
                                "{}:{}:{}",
                                dep.group, dep.artifact, dep.version
                            ))
                        });
                        continue;
                    };
                    let sources =
                        jar.with_file_name(format!("{}-{}-sources.jar", dep.artifact, dep.version));
                    let name = format!("{}:{}:{}", dep.group, dep.artifact, dep.version);
                    DependencyTarget::Library(add_library(
                        &mut import,
                        name,
                        jar,
                        sources.probe_file().then_some(sources),
                    ))
                };
                match dependencies
                    .iter_mut()
                    .find(|d: &&mut Dependency| d.target == target)
                {
                    Some(existing) => {
                        if scope_rank(dep.scope) > scope_rank(existing.scope) {
                            existing.scope = dep.scope;
                        }
                    }
                    None => dependencies.push(Dependency {
                        target,
                        scope: dep.scope,
                    }),
                }
            }
        }
        if let Some(None) = listed {
            import.notes.failed.push(eff.artifact.clone());
        }
        for dep in resolved
            .into_iter()
            .filter(|_| !matches!(listed, Some(Some(_))))
        {
            match dep {
                ResolvedDep::Module {
                    pom,
                    scope,
                    test_jar,
                } => {
                    if let Some(&id) = module_index.get(pom.as_path()) {
                        dependencies.push(Dependency {
                            target: if test_jar {
                                DependencyTarget::ModuleTests(id)
                            } else {
                                DependencyTarget::Module(id)
                            },
                            scope,
                        });
                    }
                }
                ResolvedDep::Library {
                    name,
                    jar,
                    sources,
                    scope,
                    ..
                } => {
                    let id = add_library(&mut import, name, jar, sources);
                    dependencies.push(Dependency {
                        target: DependencyTarget::Library(id),
                        scope,
                    });
                }
                ResolvedDep::Missing {
                    group,
                    artifact,
                    on_class_path,
                    scope,
                    exclusions,
                    transitive,
                } => import.unresolved.push(crate::UnresolvedDep {
                    module: ModuleId(import.modules.len() as u32),
                    group,
                    artifact,
                    on_class_path,
                    scope,
                    exclusions,
                    transitive,
                }),
            }
        }

        // Eclipse 插件（Tycho）的依赖写在 MANIFEST.MF 里
        let mut missing_bundles: Vec<String> = Vec::new();
        for required in crate::eclipse::required_bundles(&eff.dir) {
            let bundle = required.name;
            let target = match bundle_modules.get(&bundle) {
                Some(&id) if Some(&id) == module_index.get(pom.as_path()) => None,
                Some(&id) => Some(DependencyTarget::Module(id)),
                None => crate::eclipse::p2_bundle_jar(&resolver.repo, &bundle).map(|jar| {
                    let name = jar
                        .file_stem()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| bundle.clone());
                    DependencyTarget::Library(add_library(&mut import, name, jar, None))
                }),
            };
            match target {
                Some(target) => {
                    if let DependencyTarget::Module(target) = target {
                        bundle_users.push(ModuleId(import.modules.len() as u32));
                        bundle_links.push(ModuleLink {
                            user: ModuleId(import.modules.len() as u32),
                            target,
                            scope: Scope::Compile,
                            exclusions: Arc::default(),
                            transitive: required.reexport,
                            sees_all: required.host,
                        });
                    }
                    if !dependencies.iter().any(|d: &Dependency| d.target == target) {
                        dependencies.push(Dependency {
                            target,
                            scope: Scope::Compile,
                        });
                    }
                }
                None if !bundle_modules.contains_key(&bundle) => {
                    if !required.optional {
                        incomplete.push(Missing {
                            transitive: required.reexport,
                            ..Missing::new(bundle.clone())
                        });
                    }
                    missing_bundles.push(bundle);
                }
                None => {}
            }
        }
        if !missing_bundles.is_empty() {
            resolver.messages.push(base_db::tr!(
                "{} 依赖的插件不在本地仓库的 p2 缓存里（先用 Tycho 构建一次）：{}",
                "Plug-ins required by {} are not in the local repository's p2 cache (build once with Tycho): {}",
                eff.artifact,
                missing_bundles.join(", ")
            ));
        }
        let incomplete = incomplete.into_iter();
        let incomplete = incomplete.map(|missing| Missing {
            module: id,
            ..missing
        });
        import.incomplete.extend(incomplete);
        let library_poms = distinct(library_poms).into_iter();
        import
            .library_poms
            .extend(library_poms.map(|name| (id, name)));

        let mut roots = source_roots(&eff);
        for root in crate::eclipse::source_roots(&eff.dir) {
            if !roots.iter().any(|r| r.path == root.path) {
                roots.push(root);
            }
        }
        import.toolchain_jdk = import.toolchain_jdk.max(eff.toolchain);
        let mut compilations = compilations(&eff);
        let args = eff.main_compiler_args.iter();
        let args: Vec<String> = args.map(|arg| interpolate(arg, &eff.properties)).collect();
        crate::read_module_args(&mut compilations[0], &args);
        import.modules.push(ModuleData {
            name: eff.artifact.clone(),
            root: eff.dir.clone(),
            source_roots: roots,
            compilations,
            language_level: eff.level,
            test_language_level: eff.test_level,
            // JDK 的 API 整个工作区共用一份：测试代码用更高的 `--release` 编译时放宽到它
            api_release: match (eff.release, eff.test_release) {
                (Some(main), Some(test)) => Some(main.max(test)),
                (release, _) => release,
            },
            preview: eff.preview,
            dependencies,
            artifact: (eff.packaging.as_deref() != Some("pom")).then(|| {
                let jar = format!("{}-{}.jar", eff.artifact, eff.version);
                build_dir(&eff).join(jar)
            }),
            output_dirs: output_dirs(&eff),
            encoding: eff.encoding.clone(),
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            transitive_dependencies: true,
            source_sets: Vec::new(),
        });
    }

    // 是否 `visibility:=reexport` 没有区分，宽松地按传递依赖处理
    bundle_users.dedup();
    crate::inherit_module_dependencies(&mut import.modules, &bundle_users);
    let inherited = crate::inherit_missing(&import.incomplete, &bundle_links, |_, _| false);
    import.incomplete.extend(inherited);
    import.messages = resolver.messages;
    import.notes.missing = resolver.missing_names;
    import.facts.repository_modules = resolver.repository_modules;
    import.facts.hard = resolver.hard;
    import.facts.other_parents = resolver.other_parents;
    import.facts.unreadable |= resolver.missing_bom;
    (import, resolver.missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How often a project was resolved instead of reused.
        pub(super) static RESOLVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Every import that is reused in a test is also resolved again and compared.
    pub(super) fn assert_same_import(
        reused: &(MavenImport, FxHashSet<MissingArtifact>),
        fresh: &(MavenImport, FxHashSet<MissingArtifact>),
    ) {
        fn sorted<T: std::fmt::Debug>(items: impl IntoIterator<Item = T>) -> Vec<String> {
            let mut items: Vec<String> = items.into_iter().map(|i| format!("{i:?}")).collect();
            items.sort();
            items
        }
        let all = |(import, missing): &(MavenImport, FxHashSet<MissingArtifact>)| {
            // Every field: a new one has to be compared too
            let MavenImport {
                modules,
                libraries,
                messages,
                unresolved,
                toolchain_jdk,
                versions,
                notes,
                incomplete,
                unread_modules,
                failure,
                library_poms,
                facts,
            } = import;
            let CombineFacts {
                incomplete_modules,
                repository_modules,
                unreadable,
                hard,
                files,
                other_parents,
            } = facts;
            [
                format!(
                    "{modules:#?} {libraries:#?} {messages:#?} {unresolved:#?} {toolchain_jdk:?}"
                ),
                format!("{notes:#?} {incomplete_modules:#?} {unreadable:?}"),
                format!("{incomplete:#?} {unread_modules:#?} {failure:?} {library_poms:#?}"),
                sorted(versions).join("\n"),
                sorted(repository_modules).join("\n"),
                sorted(hard).join("\n"),
                sorted(files).join("\n"),
                sorted(other_parents).join("\n"),
                sorted(missing).join("\n"),
            ]
        };
        assert_eq!(all(reused), all(fresh));
    }

    /// What is read past `inputs` is not compared, and an import would be reused although it changed.
    #[test]
    fn files_are_only_read_through_inputs() {
        let sources = [
            include_str!("maven.rs"),
            include_str!("maven/range_graph.rs"),
            include_str!("maven/range_graph.rs"),
            include_str!("eclipse.rs"),
            include_str!("xml.rs"),
        ];
        for source in sources {
            for direct in [
                "fs::read",
                "fs::metadata",
                "fs::symlink_metadata",
                "fs::exists",
                "fs::canonicalize",
                "File::open",
                "crate::canonicalize",
                ".is_file()",
                ".exists()",
                ".try_exists()",
                ".metadata()",
                ".symlink_metadata()",
                ".is_dir()",
                ".is_symlink()",
                ".canonicalize()",
                ".read_dir()",
                ".read_link()",
            ] {
                let mut code = source.lines().take_while(|line| *line != "mod tests {");
                // Asks what was read already
                let known = |line: &str| {
                    line.contains("metadata.is_dir()") || line.contains("kind.is_dir()")
                };
                let found = code.find(|line| line.contains(direct) && !known(line));
                assert_eq!(found, None, "{direct}");
            }
        }
    }

    #[test]
    fn a_project_is_resolved_again_when_something_it_read_changes() {
        let dir = temp_dir("reuse-import");
        let repo = dir.join("repo");
        let project = |artifact: &str, version: &str, body: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>{version}</version>{body}</project>"
            )
        };
        let file = |artifact: &str, version: &str, ext: &str| {
            repo.join(format!("g/{artifact}/{version}/{artifact}-{version}{ext}"))
        };
        let install = |artifact: &str, version: &str, body: &str| {
            let pom = project(artifact, version, body);
            write(&file(artifact, version, ".pom"), &pom);
            write(&file(artifact, version, ".jar"), "");
        };
        let managed = |version: &str| {
            format!(
                "<packaging>pom</packaging><dependencyManagement><dependencies><dependency>\
                 <groupId>g</groupId><artifactId>managed</artifactId><version>{version}</version>\
                 </dependency></dependencies></dependencyManagement>"
            )
        };
        install("lib", "1", "");
        let lib = |ext: &str| file("lib", "1", ext);
        install("managed", "1", "");
        install("managed", "2", "");
        install("ranged", "1.0", "");
        install("bom", "1", &managed("1"));
        let parent = dir.join("work/pom.xml");
        let parent_text = |value: &str| {
            project(
                "parent",
                "1",
                &format!("<packaging>pom</packaging><properties><p>{value}</p></properties>"),
            )
        };
        write(&parent, &parent_text("a"));
        let app = dir.join("work/app/pom.xml");
        let app_text = |lib_version: &str| {
            format!(
                "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version></parent>\
                 <artifactId>app</artifactId>\
                 <dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>bom</artifactId>\
                 <version>1</version><type>pom</type><scope>import</scope></dependency></dependencies></dependencyManagement>\
                 <dependencies>\
                 <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>{lib_version}</version></dependency>\
                 <dependency><groupId>g</groupId><artifactId>managed</artifactId></dependency>\
                 <dependency><groupId>g</groupId><artifactId>ranged</artifactId><version>[1,9)</version></dependency>\
                 <dependency><groupId>g</groupId><artifactId>snap</artifactId><version>1-SNAPSHOT</version></dependency>\
                 </dependencies>\
                 <profiles><profile><id>f</id><activation><file><exists>marker</exists></file></activation>\
                 <dependencies><dependency><groupId>g</groupId><artifactId>gone</artifactId><version>1</version></dependency></dependencies>\
                 </profile></profiles></project>"
            )
        };
        write(&app, &app_text("1"));
        let base = dir.join("work/app");
        write(&base.join("src/main/java/A.java"), "class A {}");
        let other = std::cell::RefCell::new(None);
        // Whether the import was reused; that it is the right one is checked by `import_once`
        let reused = |what: &str| {
            let before = RESOLVED.get();
            let find = |_: &(Coord, String)| other.borrow().clone();
            super::import_once(std::slice::from_ref(&app), &repo, None, Some(&find));
            let first = RESOLVED.get() == before;
            super::import_once(std::slice::from_ref(&app), &repo, None, Some(&find));
            assert_eq!(
                RESOLVED.get(),
                before + usize::from(!first),
                "{what}: twice"
            );
            first
        };
        assert!(!reused("the first import"));
        // The same file, but the result has the path as it was given
        let respelled = base.join("./pom.xml");
        let import =
            |pom: &PathBuf| super::import_once(std::slice::from_ref(pom), &repo, None, None).0;
        assert_eq!(respelled, app);
        for pom in [&app, &respelled] {
            assert_eq!(
                import(pom).modules[0].root.as_os_str(),
                pom.parent().unwrap().as_os_str()
            );
        }
        assert!(!reused("the first path"));
        // Not read by the import: the class path compares the archives
        write(&lib(".jar"), "another jar");
        write(&base.join("src/main/java/B.java"), "class B {}");
        write(&dir.join("work/other/pom.xml"), &project("other", "1", ""));
        assert!(reused("nothing it reads"));

        let changes: [(&str, &dyn Fn()); 17] = [
            // As long as before, and maybe at the same time for the file system
            ("its POM", &|| write(&app, &app_text("2"))),
            ("its POM back", &|| write(&app, &app_text("1"))),
            ("the parent", &|| write(&parent, &parent_text("b"))),
            ("the BOM", &|| install("bom", "1", &managed("2"))),
            ("sources appear", &|| write(&lib("-sources.jar"), "")),
            ("a jar is removed", &|| {
                std::fs::remove_file(lib(".jar")).unwrap()
            }),
            ("a jar comes back", &|| write(&lib(".jar"), "")),
            ("a newer version", &|| install("ranged", "1.1", "")),
            ("a snapshot is installed", &|| {
                install("snap", "1-SNAPSHOT", "")
            }),
            ("the POM of the snapshot", &|| {
                let body = dep("managed", "");
                let body = format!("<dependencies>{body}</dependencies>");
                write(
                    &file("snap", "1-SNAPSHOT", ".pom"),
                    &project("snap", "1-SNAPSHOT", &body),
                )
            }),
            ("the file of a profile", &|| write(&base.join("marker"), "")),
            ("generated sources", &|| {
                write(&base.join("target/generated-sources/gen/B.java"), "")
            }),
            ("Eclipse source folders", &|| {
                write(
                    &base.join(".classpath"),
                    "<classpath><classpathentry kind=\"src\" path=\"extra\"/></classpath>",
                )
            }),
            ("the Eclipse source folder appears", &|| {
                write(&base.join("extra/C.java"), "")
            }),
            ("a user property", &|| {
                let properties = [("p".to_owned(), "c".to_owned())];
                USER_PROPERTIES.set(properties.into_iter().collect())
            }),
            ("the language", &|| {
                let other = match base_db::lang() {
                    base_db::Lang::Zh => base_db::Lang::En,
                    _ => base_db::Lang::Zh,
                };
                base_db::set_lang(other)
            }),
            ("the parent is gone", &|| {
                std::fs::remove_file(&parent).unwrap()
            }),
        ];
        for (what, change) in changes {
            change();
            assert!(!reused(what), "{what}");
        }
        // The parent in another project of the window
        let elsewhere = dir.join("elsewhere/pom.xml");
        write(&elsewhere, &parent_text("a"));
        other.replace(Some(elsewhere.clone()));
        assert!(!reused("another project has the parent"));
        write(&elsewhere, &parent_text("d"));
        assert!(!reused("the parent in another project"));
        // Found for one module and not for the other: neither answer stands for the import
        let second = dir.join("work/second/pom.xml");
        write(
            &second,
            &app_text("1").replace("<artifactId>app<", "<artifactId>second<"),
        );
        let poms = [app.clone(), second];
        let asked = std::cell::Cell::new(0);
        let find = |_: &(Coord, String)| {
            asked.set(asked.get() + 1);
            (asked.get() > 1).then(|| elsewhere.clone())
        };
        let before = RESOLVED.get();
        for _ in 0..2 {
            super::import_once(&poms, &repo, None, Some(&find));
        }
        assert!(asked.get() > 1);
        assert_eq!(RESOLVED.get(), before + 2, "two answers for one parent");
        USER_PROPERTIES.set(FxHashMap::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_changed_project_is_resolved_again() {
        let dir = temp_dir("reuse-projects");
        let repo = dir.join("repo");
        install_relocated_to_own_version(&repo);
        install_version(&repo, "new", "2", "");
        install_version(&repo, "lib", "1", "");
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let pom = |project: &str, dependency: &str| {
            let text = format!(
                "<project><groupId>g</groupId><artifactId>{project}</artifactId><version>1</version>                 <dependencies>{}</dependencies></project>",
                with_version(dep(dependency, ""), "1")
            );
            write(&dir.join(project).join("pom.xml"), &text);
        };
        pom("app", "old");
        pom("other", "old");
        // How many projects were resolved, and the jars of the first one
        let import = |projects: &[&str]| {
            let roots: Vec<_> = projects
                .iter()
                .map(|project| MavenRoot {
                    pom: dir.join(project).join("pom.xml"),
                    jdk_version: None,
                    use_cli: false,
                    windows: vec![(0, dir.clone())],
                })
                .collect();
            let before = RESOLVED.get();
            let imports = super::import_with(&roots, &setup);
            let first = imports.into_iter().next().unwrap().unwrap();
            let jars = first.libraries.iter().map(|lib| {
                let name = lib.jar.file_name().unwrap();
                name.to_str().unwrap().to_owned()
            });
            (RESOLVED.get() - before, jars.collect::<Vec<_>>().join(" "))
        };
        let both = ["app", "other"];
        assert_eq!(import(&both), (2, "new-1.jar".to_owned()));
        assert_eq!(import(&both), (0, "new-1.jar".to_owned()));
        pom("app", "lib");
        assert_eq!(import(&both), (1, "lib-1.jar".to_owned()));
        // Only the project that is relocated by the changed POM
        let old = repo.join("g/old/1/old-1.pom");
        let text = std::fs::read_to_string(&old).unwrap();
        write(
            &old,
            &text.replace(
                "<version>1</version></parent>",
                "<version>2</version></parent>",
            ),
        );
        assert_eq!(import(&["other", "app"]), (1, "new-2.jar".to_owned()));
        // A project that is not open anymore is forgotten
        assert_eq!(import(&["app"]).0, 0);
        assert_eq!(import(&both).0, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven keeps such a dependency off the main class path too, so it must not become `compile`
    #[test]
    fn test_scope_followed_by_no_break_space() {
        let dir = temp_dir("scope-space");
        let jar = dir.join("repo/g/a/1/a-1.jar");
        write(&jar, "");
        write(
            &jar.with_extension("pom"),
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>",
        );
        let pom = dir.join("app/pom.xml");
        write(
            &pom,
            "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
             <dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version><scope>test&#160;</scope></dependency></dependencies></project>",
        );
        let setup = ResolvedSetup {
            repo: dir.join("repo"),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&pom, false, None, &setup).unwrap();
        let scopes: Vec<Scope> = import.modules[0]
            .dependencies
            .iter()
            .map(|dep| dep.scope)
            .collect();
        assert_eq!(scopes, [Scope::Test]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Class paths of small projects compared with what Maven resolved for them. The table explains
    /// its format; the script next to it fills in the answers.
    #[test]
    fn class_paths_match_maven() {
        let dir = temp_dir("class-paths");
        let repo = dir.join("repo");
        // Maven options found above the projects would apply to them
        std::fs::create_dir_all(dir.join(".mvn")).unwrap();
        let project = |artifact: &str, version: &str, body: &str| {
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
                 <artifactId>{artifact}</artifactId><version>{version}</version>{body}</project>"
            )
        };
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let class_path = |app: &Path| {
            let import = import_with(app, false, None, &setup).unwrap();
            let entries: Vec<String> = import.modules[0]
                .dependencies
                .iter()
                .filter_map(|dep| {
                    let DependencyTarget::Library(id) = dep.target else {
                        return None;
                    };
                    let jar = &import.libraries[id.0 as usize].jar;
                    let name = jar.file_stem()?.to_str()?;
                    Some(match dep.scope {
                        Scope::Compile => name.to_owned(),
                        Scope::Provided => format!("{name}:provided"),
                        Scope::Runtime => format!("{name}:runtime"),
                        Scope::Test => format!("{name}:test"),
                    })
                })
                .collect();
            entries.join(" ")
        };

        let table = include_str!("../test_data/maven_class_paths.txt").replace('\r', "");
        let mut cases = 0;
        let mut wrong = Vec::new();
        for entry in table.split("\n\n") {
            let Some((header, rest)) = entry.trim().split_once('\n').or(Some((entry.trim(), "")))
            else {
                continue;
            };
            if let Some(library) = header.strip_prefix("library ") {
                let (artifact, version) = library.rsplit_once('-').unwrap();
                let base = repo.join("g").join(artifact).join(version);
                write(
                    &base.join(format!("{library}.pom")),
                    &project(artifact, version, rest),
                );
                write(&base.join(format!("{library}.jar")), "");
                continue;
            }
            let Some(name) = header.strip_prefix("case ") else {
                continue;
            };
            cases += 1;
            let (mut parent, mut app, mut in_app) = (None, String::new(), false);
            let (mut known, mut expected) = (false, None);
            for line in rest.lines() {
                if line == "parent" {
                    parent = Some(String::new());
                } else if line == "app" {
                    in_app = true;
                } else if line.starts_with("known ") {
                    known = true;
                } else if let Some(answer) = line.strip_prefix("maven3: ") {
                    expected = Some(answer);
                } else if line.starts_with("maven4: ") {
                    continue;
                } else if in_app {
                    app.push_str(line);
                } else {
                    parent.as_mut().unwrap().push_str(line);
                }
            }
            let root = dir.join(name);
            if let Some(parent) = parent {
                let body = format!("<packaging>pom</packaging>{parent}");
                write(&root.join("pom.xml"), &project("parent", "1", &body));
                app.insert_str(
                    0,
                    "<parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version></parent>",
                );
            }
            let app_pom = root.join("app/pom.xml");
            write(&app_pom, &project("app", "1", &app));
            let expected = expected.unwrap();
            let actual = class_path(&app_pom);
            if known {
                assert_ne!(actual, expected, "{name} is fixed: remove its `known` line");
            } else if actual != expected {
                wrong.push(format!(
                    "{name}\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
        assert!(cases > 30, "{cases}");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interpolation() {
        let mut props = FxHashMap::default();
        props.insert("a".to_owned(), "1".to_owned());
        props.insert("b".to_owned(), "${a}.2".to_owned());
        assert_eq!(interpolate("v${b}-x", &props), "v1.2-x");
        assert_eq!(interpolate("${missing}", &props), "${missing}");
        assert_eq!(interpolate("plain", &props), "plain");
    }

    #[test]
    fn scopes() {
        assert_eq!(
            combine_scope(Scope::Compile, Scope::Compile),
            Some(Scope::Compile)
        );
        assert_eq!(
            combine_scope(Scope::Compile, Scope::Runtime),
            Some(Scope::Runtime)
        );
        assert_eq!(
            combine_scope(Scope::Test, Scope::Compile),
            Some(Scope::Test)
        );
        assert_eq!(combine_scope(Scope::Compile, Scope::Test), None);
        assert_eq!(combine_scope(Scope::Compile, Scope::Provided), None);
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn pom(group: &str, artifact: &str, deps: &str) -> String {
        format!(
            "<project><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
             <version>1</version><dependencies>{deps}</dependencies></project>"
        )
    }

    fn dep(artifact: &str, extra: &str) -> String {
        format!("<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{extra}</dependency>")
    }

    /// 本地仓库里放一个构件：pom 和空 jar。
    fn install(repo: &Path, artifact: &str, deps: &str) {
        let dir = repo.join("g").join(artifact).join("1");
        write(
            &dir.join(format!("{artifact}-1.pom")),
            &pom("g", artifact, deps),
        );
        write(&dir.join(format!("{artifact}-1.jar")), "");
    }

    fn resolver(repo: PathBuf) -> Resolver<'static> {
        Resolver {
            repo,
            other_parent: None,
            reactor: FxHashMap::default(),
            cache: FxHashMap::default(),
            variants: FxHashMap::default(),
            modules: FxHashMap::default(),
            ancestors: FxHashMap::default(),
            messages: Vec::new(),
            missing: FxHashSet::default(),
            missing_names: Vec::new(),
            missing_hits: 0,
            hard: FxHashSet::default(),
            repository_modules: FxHashSet::default(),
            other_parents: FxHashSet::default(),
            missing_direct: Vec::new(),
            incomplete: Vec::new(),
            library_poms: Vec::new(),
            missing_bom: false,
            relocations: FxHashMap::default(),
            imported_managed: FxHashMap::default(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ja-maven-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 期望值取自 Maven 3.9.16 的 `help:active-profiles -Djava.version=…`，最后三行除外：它们只按特性版本号比较。
    #[test]
    fn jdk_activation_specs() {
        let versions = ["1.8.0_514", "11", "17.0.12", "25-ea"].map(JavaVersion::new);
        for (spec, expected) in [
            // 前缀
            ("1.8", [true, false, false, false]),
            ("8", [false; 4]),
            ("1", [true, true, true, false]),
            ("17.0", [false, false, true, false]),
            ("!1.8", [false, true, true, true]),
            ("![11,)", [true; 4]),
            // 区间，按三段数字比较
            ("[11,)", [false, true, true, true]),
            ("(11,)", [false, false, true, true]),
            ("[1.8,11)", [true, false, false, false]),
            ("(,17]", [true, true, false, false]),
            ("(,17.0.12]", [true, true, true, false]),
            ("[8,17)", [false, true, false, false]),
            // 没写完的区间
            ("[11", [false, true, true, true]),
            ("[11,", [false, true, true, true]),
            ("[11,17", [false, true, true, true]),
            ("(,11", [true; 4]),
            ("[ ,17]", [true, true, false, false]),
            ("[11, ]", [false, true, true, true]),
            // 只有前两段算数
            ("(,1.8],[11,)", [true, false, false, false]),
            ("[8,9),[17,18)", [false; 4]),
            // 读不出数字
            ("[17]", [false; 4]),
            ("[11.0.x", [false, false, true, true]),
            ("[.,25)", [true, true, true, false]),
            // 有属性或非 ASCII 字符时只按特性版本号比较
            ("[${low},18)", [true, true, true, false]),
            ("[\u{661}\u{667},18)", [true, true, true, false]),
            ("(11\u{a0},)", [false, false, true, true]),
        ] {
            let actual = [0, 1, 2, 3].map(|idx| jdk_matches(spec, &versions[idx]));
            assert_eq!(actual, expected, "{spec}");
        }
    }

    /// 期望值取自 Maven 的 `help:active-profiles -Dos.name=… -Dos.arch=…`，最后三行除外。
    #[test]
    fn os_activation_specs() {
        let systems = [
            ("windows", "amd64"),
            ("linux", "amd64"),
            ("linux", "aarch64"),
            ("mac os x", "x86_64"),
            ("mac os x", "aarch64"),
        ];
        for (spec, expected) in [
            // org.openjfx:javafx 的 profile
            (
                "<family>windows</family><arch>amd64</arch>",
                [true, false, false, false, false],
            ),
            (
                "<family>windows</family><arch>x86</arch>",
                [false, false, false, false, false],
            ),
            (
                "<name>linux</name><arch>amd64</arch>",
                [false, true, false, false, false],
            ),
            (
                "<name>linux</name><arch>aarch64</arch>",
                [false, false, true, false, false],
            ),
            (
                "<name>mac os x</name><arch>x86_64</arch>",
                [false, false, false, true, false],
            ),
            (
                "<name>mac os x</name><arch>aarch64</arch>",
                [false, false, false, false, true],
            ),
            // 只写 `<arch>`，取反，不分大小写
            ("<arch>amd64</arch>", [true, true, false, false, false]),
            ("<arch>!AArch64</arch>", [true, true, false, true, false]),
            // `<family>` 和 `<name>` 都要满足
            ("<family>unix</family>", [false, true, true, true, true]),
            ("<family>mac</family>", [false, false, false, true, true]),
            ("<family>Linux</family>", [false, true, true, false, false]),
            ("<family>!windows</family>", [false, true, true, true, true]),
            (
                "<family>unix</family><name>Linux</name>",
                [false, true, true, false, false],
            ),
            (
                "<family>unix</family><name>!Mac OS X</name>",
                [false, true, true, false, false],
            ),
            ("<name>mac</name>", [false, false, false, false, false]),
            // 判断不了的，和 Maven 可能不同
            (
                "<family>windows</family><name>Windows 11</name>",
                [true, false, false, false, false],
            ),
            ("<name>Windows 11</name>", [false; 5]),
            (
                "<family>unix</family><arch>${target.arch}</arch>",
                [false, true, true, true, true],
            ),
        ] {
            let os = xml::parse(&format!("<os>{spec}</os>")).unwrap();
            let actual = systems.map(|(name, arch)| os_matches(&os, name, arch));
            assert_eq!(actual, expected, "{spec}");
        }
    }

    #[test]
    fn profiles_activated_by_conditions() {
        let dir = temp_dir("profiles");
        let pom_path = dir.join("pom.xml");
        let profile = |id: &str, activation: &str, version: &str| {
            format!(
                "<profile><id>{id}</id><activation>{activation}</activation>\
                 <properties><v>{version}</v></properties></profile>"
            )
        };
        let write_pom = |profiles: String| {
            write(
                &pom_path,
                &format!(
                    "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
                     <properties><v>0</v></properties><profiles>{profiles}</profiles></project>"
                ),
            );
        };
        // 后读到的同名属性覆盖先前的（profile 里的覆盖工程本身的）
        let value = || {
            read_raw_pom(&pom_path)
                .unwrap()
                .properties
                .iter()
                .rev()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.clone())
        };

        ACTIVATION_JDK.with(|v| *v.borrow_mut() = Some(JavaVersion::new("25.0.1")));
        write_pom(
            profile(
                "default",
                "<activeByDefault>true</activeByDefault>",
                "default",
            ) + &profile("new-jdk", "<jdk>[25,)</jdk>", "jdk25"),
        );
        // 别的 profile 被条件激活时 `activeByDefault` 的不生效
        assert_eq!(value().as_deref(), Some("jdk25"));

        write_pom(
            profile(
                "default",
                "<activeByDefault>true</activeByDefault>",
                "default",
            ) + &profile("old-jdk", "<jdk>1.8</jdk>", "jdk8"),
        );
        assert_eq!(value().as_deref(), Some("default"));

        write_pom(
            profile(
                "by-prop",
                "<property><name>release</name></property>",
                "release",
            ) + &profile(
                "not-prop",
                "<property><name>!skipDefault</name></property>",
                "neg",
            ),
        );
        assert_eq!(value().as_deref(), Some("neg"));

        // 按架构分的 profile 只激活本机架构的，不是最后一个
        write_pom(
            profile(
                "this-arch",
                &format!("<os><arch>{OS_ARCH}</arch></os>"),
                "this-arch",
            ) + &profile(
                "other-arch",
                &format!("<os><name>{OS_NAME}</name><arch>sparc</arch></os>"),
                "other-arch",
            ),
        );
        assert_eq!(value().as_deref(), Some("this-arch"));

        write(&dir.join("marker.txt"), "");
        write_pom(profile(
            "file",
            "<file><exists>${basedir}/marker.txt</exists></file>",
            "file",
        ));
        assert_eq!(value().as_deref(), Some("file"));
        ACTIVATION_JDK.with(|v| *v.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 里按 `<file>` 激活的 profile 看的是正在构建的模块的目录，和用 Maven 3.9 的
    /// `help:active-profiles` 看到的一样
    #[test]
    fn file_activation_in_a_parent_pom_uses_the_directory_of_the_module() {
        let dir = temp_dir("profile-basedir");
        let profile = |id: &str, file: &str| {
            format!(
                "<profile><id>{id}</id><activation><file>{file}</file></activation>\
                 <properties><{id}>on</{id}></properties></profile>"
            )
        };
        write(
            &dir.join("pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><profiles>{}{}{}{}{}{}\
                 <profile><id>default</id><activation><activeByDefault>true</activeByDefault>\
                 </activation><properties><default>on</default></properties></profile>\
                 </profiles></project>",
                profile("exists", "<exists>marker</exists>"),
                profile("missing", "<missing>marker</missing>"),
                profile("based", "<exists>${basedir}/marker</exists>"),
                profile("root", "<exists>root-only</exists>"),
                profile("empty", ""),
                profile("both", "<exists>marker</exists><missing>marker</missing>"),
            ),
        );
        write(&dir.join("root-only"), "");
        write(&dir.join("with/marker"), "");
        for name in ["with", "without"] {
            // 中间再隔一层没有 profile 的父 POM
            write(
                &dir.join(format!("{name}/pom.xml")),
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>middle</artifactId>\
                     <version>1</version><relativePath>../middle/pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId></project>"
                ),
            );
        }
        write(
            &dir.join("middle/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><artifactId>middle</artifactId>\
             <packaging>pom</packaging></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let mut active = |pom: &str| -> Vec<&str> {
            let eff = resolver.effective(&dir.join(pom), 0).unwrap();
            [
                "exists", "missing", "based", "root", "empty", "both", "default",
            ]
            .into_iter()
            .filter(|id| eff.properties.contains_key(*id))
            .collect()
        };
        assert_eq!(active("pom.xml"), ["missing", "root"]);
        assert_eq!(active("with/pom.xml"), ["exists", "based", "both"]);
        assert_eq!(active("without/pom.xml"), ["missing"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<file>` 条件结果相同的模块共用父 POM 的有效 POM，模块多时不用各算一份
    #[test]
    fn modules_with_the_same_file_activation_share_the_parent_pom() {
        let dir = temp_dir("profile-basedir-shared");
        let parent = dir.join("repo/g/parent/1/parent-1.pom");
        write(
            &parent,
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><profiles><profile><id>marked</id><activation>\
             <file><exists>marker</exists></file></activation></profile>\
             <profile><id>never</id><activation><property><name>opt.in</name></property>\
             <file><exists>pom.xml</exists></file></activation></profile>\
             <profile><id>also-never</id><activation><property><name>opt.in</name></property>\
             <file><exists>a</exists></file></activation></profile></profiles></project>",
        );
        // 别的条件不满足的 profile 不管文件在不在都不激活，不用为它另算一份
        write(&dir.join("b/a"), "");
        let mut resolver = resolver(dir.join("repo"));
        for name in ["a", "b", "c", "marked"] {
            let pom = dir.join(name).join("pom.xml");
            write(
                &pom,
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version><relativePath/></parent>\
                     <artifactId>{name}</artifactId></project>"
                ),
            );
            if name == "marked" {
                write(&dir.join("marked/marker"), "");
            }
            resolver.effective(&pom, 0).unwrap();
        }
        let read = resolver.cache.keys().filter(|key| key.0 == parent);
        assert_eq!(read.count(), 1);
        let variants = resolver.variants.keys().filter(|key| key.0 == parent);
        assert_eq!(variants.count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 各模块的 `relativePath` 从自己的目录写起，路径不同，指向的是同一个父 POM：只算一份
    #[test]
    fn modules_that_spell_the_path_of_the_parent_pom_differently_share_it() {
        let dir = temp_dir("parent-spelling");
        write(
            &dir.join("base/pom.xml"),
            "<project><groupId>g</groupId><artifactId>base</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><top>on</top></properties></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        for name in ["a", "b"] {
            let pom = dir.join(name).join("pom.xml");
            write(
                &pom,
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>base</artifactId>\
                     <version>1</version><relativePath>../base/pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId></project>"
                ),
            );
            let eff = resolver.effective(&pom, 0).unwrap();
            assert!(eff.properties.contains_key("top"), "{name}");
        }
        assert_eq!(resolver.cache.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两个符号链接指向同一个父 POM 文件：它的 `relativePath` 从链接所在的目录算，各找各的父 POM
    #[cfg(unix)]
    #[test]
    fn a_parent_pom_linked_into_two_directories_has_its_own_parent_in_each() {
        let dir = temp_dir("parent-file-link");
        let pom = |parent: &str, artifact: &str, body: &str| {
            format!(
                "<project>{parent}<groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version><packaging>pom</packaging>{body}</project>"
            )
        };
        let parent = |artifact: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version></parent>"
            )
        };
        write(&dir.join("shared/mid.xml"), &pom(&parent("top"), "mid", ""));
        let mut resolver = resolver(dir.join("repo"));
        for side in ["left", "right"] {
            let top = format!("<properties><side>{side}</side></properties>");
            write(&dir.join(side).join("pom.xml"), &pom("", "top", &top));
            let module = dir.join(side).join("mid/module/pom.xml");
            write(&module, &pom(&parent("mid"), "module", ""));
            let link = dir.join(side).join("mid/pom.xml");
            std::os::unix::fs::symlink(dir.join("shared/mid.xml"), link).unwrap();
            let eff = resolver.effective(&module, 0).unwrap();
            assert_eq!(eff.properties["side"], side);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 导入的 BOM 不是正在构建的模块，它的目录不算数
    #[test]
    fn file_activation_in_the_parent_of_an_imported_bom_ignores_the_bom_directory() {
        let dir = temp_dir("profile-bom-basedir");
        write(
            &dir.join("base/pom.xml"),
            "<project><groupId>g</groupId><artifactId>base</artifactId><version>1</version>\
             <packaging>pom</packaging><profiles><profile><id>marked</id><activation>\
             <file><exists>marker</exists></file></activation>\
             <properties><marked>on</marked></properties></profile></profiles></project>",
        );
        write(
            &dir.join("bom/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>base</artifactId><version>1</version>\
             <relativePath>../base/pom.xml</relativePath></parent><artifactId>bom</artifactId>\
             <packaging>pom</packaging></project>",
        );
        write(&dir.join("bom/marker"), "");
        let bom = dir.join("bom/pom.xml");
        let mut resolver = resolver(dir.join("repo"));
        for _ in 0..2 {
            let module = resolver.effective(&bom, 0).unwrap();
            assert!(module.properties.contains_key("marked"));
            let imported = resolver.effective_as(&bom, 1, PomRole::Import, false);
            assert!(!imported.unwrap().properties.contains_key("marked"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 在激活的 profile 里导入 BOM，这个 BOM 又继承同一个父 POM：作为 BOM 的父 POM 读时
    /// profile 不激活，不是循环。Maven 3.9 能构建
    #[test]
    fn a_bom_imported_by_a_file_activated_profile_can_inherit_the_same_parent() {
        let dir = temp_dir("profile-basedir-reentry");
        let pom = |artifact: &str, body: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>\
                 <packaging>pom</packaging>{body}</project>"
            )
        };
        let managed = |body: &str| {
            format!(
                "<dependencyManagement><dependencies>{body}</dependencies></dependencyManagement>"
            )
        };
        let hub = "<parent><groupId>g</groupId><artifactId>hub</artifactId><version>1</version>\
                   <relativePath/></parent>";
        let bill = managed(&dep("bill", "<type>pom</type><scope>import</scope>"));
        write(
            &dir.join("repo/g/hub/1/hub-1.pom"),
            &pom(
                "hub",
                &format!(
                    "{}<profiles><profile><id>p</id><activation><file><exists>marker</exists></file>\
                     </activation>{bill}</profile></profiles>",
                    managed(&dep("lib", ""))
                ),
            ),
        );
        write(&dir.join("repo/g/bill/1/bill-1.pom"), &pom("bill", hub));
        write(&dir.join("child/pom.xml"), &pom("child", hub));
        write(&dir.join("child/marker"), "");
        write(&dir.join("user/pom.xml"), &pom("user", &bill));
        let mut resolver = resolver(dir.join("repo"));
        for name in ["child", "user"] {
            let eff = resolver.effective(&dir.join(name).join("pom.xml"), 0);
            let eff = eff.unwrap();
            let versions: Vec<_> = eff.managed.iter().map(|(_, m)| m.version.clone()).collect();
            assert_eq!(versions, [Some("1".to_owned())], "{name}");
        }
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工作区里互为父 POM 的两个 POM：Maven 拒绝，导入时绕一圈就停
    #[test]
    fn workspace_poms_that_are_each_others_parent_end_the_lineage() {
        let dir = temp_dir("parent-cycle");
        for (name, parent) in [("a", "b"), ("b", "a")] {
            write(
                &dir.join(name).join("pom.xml"),
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>{parent}</artifactId>\
                     <version>1</version><relativePath>../{parent}/pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId><packaging>pom</packaging></project>"
                ),
            );
        }
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&dir.join("a/pom.xml"), 0).unwrap();
        assert_eq!(eff.files.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 链很长时，前面算过的模块不影响后面的：几个模块都继承得到最上面的声明
    #[test]
    fn a_long_parent_chain_does_not_lose_declarations() {
        let dir = temp_dir("profile-basedir-deep");
        let pom = |artifact: &str, parent: Option<String>, body: &str| {
            let parent = parent.map_or(String::new(), |parent| {
                format!(
                    "<parent><groupId>g</groupId><artifactId>{parent}</artifactId>\
                     <version>1</version><relativePath/></parent>"
                )
            });
            format!(
                "<project>{parent}<groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version><packaging>pom</packaging>{body}</project>"
            )
        };
        for i in 0..40 {
            let marked = "<properties><top>on</top></properties><profiles><profile><id>p</id>\
                          <activation><file><exists>marker</exists></file></activation>\
                          </profile></profiles>";
            write(
                &dir.join(format!("repo/g/p{i}/1/p{i}-1.pom")),
                &pom(
                    &format!("p{i}"),
                    (i > 0).then(|| format!("p{}", i - 1)),
                    if i == 0 { marked } else { "" },
                ),
            );
        }
        write(&dir.join("deep/marker"), "");
        let mut resolver = resolver(dir.join("repo"));
        for (name, parent) in [("near", "p1"), ("deep", "p39"), ("last", "p1")] {
            let path = dir.join(name).join("pom.xml");
            write(&path, &pom(name, Some(parent.to_owned()), ""));
            let eff = resolver.effective(&path, 0).unwrap();
            assert!(eff.properties.contains_key("top"), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 激活的 profile 里的 `<dependencyManagement>` / `<dependencies>` 和工程本身的声明是同一个构件时，
    /// 用 profile 里的那条（`org.xmlunit:xmlunit-parent` 在按 JDK 激活的 profile 里
    /// 覆盖了 `mockito-core` 的受管版本），不是留下工程本身的那条。
    #[test]
    fn active_profile_overrides_same_dependency_declarations() {
        let dir = temp_dir("profile-managed");
        let repo = dir.join("repo");
        for (artifact, version) in [("lib", "1"), ("lib", "2"), ("other", "1"), ("other", "3")] {
            install_version(&repo, artifact, version, "");
        }
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencyManagement><dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version></dependency>\
             </dependencies></dependencyManagement>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId></dependency>\
             <dependency><groupId>g</groupId><artifactId>other</artifactId><version>1</version>\
             <scope>test</scope></dependency>\
             </dependencies>\
             <profiles><profile><id>newer</id>\
             <activation><activeByDefault>true</activeByDefault></activation>\
             <dependencyManagement><dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>2</version></dependency>\
             </dependencies></dependencyManagement>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>other</artifactId><version>3</version></dependency>\
             </dependencies>\
             </profile></profiles>",
        );
        assert_eq!(libs, ["g:lib:2", "g:other:3"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// profile 里重复声明的依赖整条取代 POM 本体的那条，不逐项合并。期望值和 Maven 3.9.16、
    /// 4.0.0-rc-7 一致。
    #[test]
    fn profile_declaration_replaces_the_one_of_the_pom() {
        let dir = temp_dir("profile-replaces");
        let repo = dir.join("repo");
        let no_low = "<exclusions><exclusion><groupId>g</groupId><artifactId>low</artifactId>\
                      </exclusion></exclusions>";
        let test = "<scope>test</scope>";
        for version in ["1", "3"] {
            install_version(&repo, "low", version, "");
        }
        install(&repo, "mid", &dep("low", ""));
        let low = || dep("low", "");
        let low_test = deps(&dep("low", test));
        install_version(
            &repo,
            "lib",
            "1",
            &(low_test.clone() + &profile("p", &deps(&low()))),
        );
        install_version(
            &repo,
            "bom",
            "1",
            &(managed(&dep("mid", no_low)) + &profile("p", &managed(&dep("mid", "")))),
        );

        use Scope::Compile;
        for (name, body, expected) in [
            (
                "scope",
                low_test + &profile("p", &deps(&low())),
                &[("low:1", Compile)][..],
            ),
            (
                "exclusions",
                deps(&dep("mid", no_low)) + &profile("p", &deps(&dep("mid", ""))),
                &[("mid:1", Compile), ("low:1", Compile)],
            ),
            (
                "version",
                managed(&with_version(low(), "3"))
                    + &deps(&low())
                    + &profile("p", &deps(&with_version(low(), ""))),
                &[("low:3", Compile)],
            ),
            (
                "managed",
                managed(&dep("mid", no_low))
                    + &deps(&with_version(dep("mid", ""), ""))
                    + &profile("p", &managed(&dep("mid", ""))),
                &[("mid:1", Compile), ("low:1", Compile)],
            ),
            (
                "two-profiles",
                deps(&dep("low", test))
                    + &profile("p", &deps(&dep("low", "<scope>provided</scope>")))
                    + &profile("q", &deps(&with_version(low(), "3"))),
                &[("low:3", Compile)],
            ),
            (
                "library",
                deps(&dep("lib", "")),
                &[("lib:1", Compile), ("low:1", Compile)],
            ),
            (
                "bom",
                managed(&dep("bom", "<type>pom</type><scope>import</scope>"))
                    + &deps(&with_version(dep("mid", ""), "")),
                &[("mid:1", Compile), ("low:1", Compile)],
            ),
        ] {
            assert_libraries(&dir, &repo, name, &body, expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 坐标里有属性或者写了空的 type、classifier 时，Maven 3 和 Maven 4 对哪些算重复看法不同，
    /// 照旧逐项合并。期望值和 Maven 3.9.16 一致；`empty-type` 它不接受，和 4.0.0-rc-7 一致。
    #[test]
    fn unclear_profile_declarations_do_not_replace() {
        let dir = temp_dir("profile-unclear");
        let repo = dir.join("repo");
        let test = "<scope>test</scope>";
        let empty = "<classifier></classifier>";
        let import = "<type>pom</type><scope>import</scope>";
        for version in ["1", "2"] {
            install_version(&repo, "a", version, "");
            install_version(&repo, "x", version, "");
        }
        install(&repo, "ax", &dep("x", ""));
        install_version(
            &repo,
            "bom",
            "1",
            &managed(&with_version(dep("x", ""), "2")),
        );
        let a = |extra: &str| dep("a", extra);
        let a_without_version = |extra: &str| with_version(dep("a", extra), "");
        install_version(
            &repo,
            "lib",
            "1",
            &(deps(&a(test))
                + &profile("p", &deps(&a("<type></type>")))
                + &profile("q", &deps(&a(""))))
                .replace("</profiles><profiles>", ""),
        );

        use Scope::{Compile, Test};
        for (name, body, expected) in [
            (
                "property",
                "<properties><key>a</key></properties>".to_owned()
                    + &deps(&a(test))
                    + &profile("p", &deps(&dep("${key}", ""))),
                &[("a:1", Test)][..],
            ),
            (
                "empty-classifier",
                deps(&a(test)) + &profile("p", &deps(&with_version(a(empty), "2"))),
                &[("a:2", Test)],
            ),
            (
                "empty-classifier-import",
                managed(&dep("bom", import))
                    + &deps(&dep("ax", ""))
                    + &profile(
                        "p",
                        &managed(&dep("bom", &format!("<type>pom</type>{empty}"))),
                    ),
                &[("ax:1", Compile), ("x:2", Compile)],
            ),
            (
                "empty-classifier-import-two-profiles",
                managed(&dep("bom", "<type>pom</type>"))
                    + &deps(&dep("ax", ""))
                    + &profile("p", &managed(&dep("bom", &format!("{import}{empty}"))))
                    + &profile("q", &managed(&dep("bom", "<type>pom</type>"))),
                &[("ax:1", Compile), ("x:2", Compile)],
            ),
            (
                "empty-classifier-managed",
                managed(&a(""))
                    + &deps(&a_without_version(empty))
                    + &profile("p", &managed(&with_version(a(empty), "2")))
                    + &profile("q", &managed(&a_without_version(""))),
                &[("a:2", Compile)],
            ),
            (
                "empty-type",
                managed(&a("<type></type>"))
                    + &deps(&a_without_version(""))
                    + &profile("p", &managed(&with_version(a(""), "2")))
                    + &profile("q", &managed(&a_without_version("<type></type>"))),
                &[("a:2", Compile)],
            ),
            (
                "library-empty-type",
                deps(&dep("lib", "")),
                &[("lib:1", Compile)],
            ),
        ] {
            assert_libraries(&dir, &repo, name, &body, expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn deps(list: &str) -> String {
        format!("<dependencies>{list}</dependencies>")
    }

    fn managed(list: &str) -> String {
        format!(
            "<dependencyManagement>{}</dependencyManagement>",
            deps(list)
        )
    }

    /// 一直激活的 profile。
    fn profile(id: &str, body: &str) -> String {
        format!(
            "<profiles><profile><id>{id}</id><activation><activeByDefault>true</activeByDefault>\
             </activation>{body}</profile></profiles>"
        )
    }

    fn with_version(dep: String, version: &str) -> String {
        dep.replace(
            "<version>1</version>",
            &format!("<version>{version}</version>"),
        )
    }

    fn assert_libraries(
        dir: &Path,
        repo: &Path,
        name: &str,
        body: &str,
        expected: &[(&str, Scope)],
    ) {
        // 几个 profile 放进同一个 `<profiles>`
        let body = body.replace("</profiles><profiles>", "");
        let expected: Vec<_> = expected
            .iter()
            .map(|(lib, scope)| (format!("g:{lib}"), *scope))
            .collect();
        let graph = import_graph(&dir.join(name), repo, &body);
        assert_eq!(library_scopes(&graph), expected, "{name}");
    }

    #[test]
    fn widest_scope_wins_across_paths() {
        let dir = temp_dir("scope");
        let repo = dir.join("repo");
        install(&repo, "api", &dep("api-dep", ""));
        install(&repo, "api-dep", "");
        // 先经由 test scope 的依赖到达 api，再经由 compile scope 的依赖到达
        install(&repo, "simple", &dep("api", ""));
        install(&repo, "bridge", &dep("api", ""));
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &pom(
                "g",
                "app",
                &(dep("simple", "<scope>test</scope>") + &dep("bridge", "")),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let scopes: Vec<(String, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let scope_of = |name: &str| {
            scopes
                .iter()
                .find(|(n, _)| n == &format!("g:{name}:1"))
                .map(|(_, s)| *s)
        };
        assert_eq!(scope_of("simple"), Some(Scope::Test));
        assert_eq!(scope_of("bridge"), Some(Scope::Compile));
        assert_eq!(scope_of("api"), Some(Scope::Compile));
        // 变宽后传递依赖也跟着变宽
        assert_eq!(scope_of("api-dep"), Some(Scope::Compile));
        assert_eq!(scopes.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// eladmin：`jakarta.xml.bind-api` 先经由 test scope 的 starter 到达，再经由一条排除了
    /// `jakarta.activation-api` 的 compile 路径到达而变宽。Maven 里胜出的是先到的那个节点，
    /// 它的依赖按它自己路径上的排除项展开：`activation-api` 跟着 `xml.bind-api` 变成 compile。
    #[test]
    fn widened_scope_keeps_the_exclusions_of_the_nearest_path() {
        let dir = temp_dir("widen-exclusions");
        let repo = dir.join("repo");
        install(&repo, "activation", "");
        install(&repo, "bind", &dep("activation", ""));
        install(&repo, "starter-test", &dep("bind", ""));
        install(
            &repo,
            "runtime",
            &dep(
                "bind",
                "<exclusions><exclusion><groupId>g</groupId>\
                 <artifactId>activation</artifactId></exclusion></exclusions>",
            ),
        );
        install(&repo, "druid", &dep("runtime", ""));
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &pom(
                "g",
                "app",
                &(dep("starter-test", "<scope>test</scope>") + &dep("druid", "")),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let scopes: Vec<(String, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let scope_of = |name: &str| {
            scopes
                .iter()
                .find(|(n, _)| n == &format!("g:{name}:1"))
                .map(|(_, s)| *s)
        };
        assert_eq!(scope_of("bind"), Some(Scope::Compile));
        assert_eq!(scope_of("activation"), Some(Scope::Compile), "{scopes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// pig：模块直接声明为 provided 的 `lombok`、`spring-webmvc` 经由 compile 的传递依赖也能到达，
    /// Maven 里仍然是 provided；`http-converter` 一条路径是 runtime、一条是 provided，取 runtime。
    #[test]
    fn direct_scope_is_kept_and_runtime_beats_provided() {
        let dir = temp_dir("direct-scope");
        let repo = dir.join("repo");
        install(&repo, "lombok", "");
        install(&repo, "converter", "");
        install(&repo, "screw", &dep("lombok", ""));
        install(&repo, "webmvc", &dep("converter", "<scope>runtime</scope>"));
        install(
            &repo,
            "restclient",
            &dep("converter", "<scope>runtime</scope>"),
        );
        install(&repo, "springdoc", &dep("webmvc", ""));
        install(&repo, "gateway", &dep("restclient", ""));
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &pom(
                "g",
                "app",
                &(dep("gateway", "<scope>provided</scope>")
                    + &dep("screw", "")
                    + &dep("springdoc", "")
                    + &dep("lombok", "<scope>provided</scope>")),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let scopes: Vec<(String, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let scope_of = |name: &str| {
            scopes
                .iter()
                .find(|(n, _)| n == &format!("g:{name}:1"))
                .map(|(_, s)| *s)
        };
        assert_eq!(scope_of("lombok"), Some(Scope::Provided), "{scopes:?}");
        assert_eq!(scope_of("restclient"), Some(Scope::Provided));
        assert_eq!(scope_of("converter"), Some(Scope::Runtime), "{scopes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 解析一个根 POM（`body` 是 `<project>` 里的内容），返回依赖图。
    fn import_graph(dir: &Path, repo: &Path, body: &str) -> base_db::ProjectGraph {
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId>\
                 <version>1</version>{body}</project>"
            ),
        );
        let (import, missing) = import_once(&[root_pom], repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        assert!(import.messages.is_empty(), "{:?}", import.messages);
        base_db::ProjectGraph {
            rules: Default::default(),
            modules: import.modules,
            libraries: import.libraries,
            jdk: None,
        }
    }

    /// 模块直接依赖的库：(名字, scope)，按声明顺序。
    fn library_scopes(graph: &base_db::ProjectGraph) -> Vec<(String, Scope)> {
        graph
            .module(ModuleId(0))
            .dependencies
            .iter()
            .filter_map(|dep| match dep.target {
                DependencyTarget::Library(id) => {
                    Some((graph.libraries[id.0 as usize].name.clone(), dep.scope))
                }
                _ => None,
            })
            .collect()
    }

    /// #720：类路径的顺序和 Maven 一样，是依赖树的先序遍历：`common` 带来的 `api` 排在它后面声明的
    /// `util` 前面。`util` 虽然也经由 `common` 到达，留下的是更近的直接依赖，位置也按它算。
    #[test]
    fn transitive_dependencies_follow_the_dependency_that_brings_them() {
        let dir = temp_dir("class-path-order");
        let repo = dir.join("repo");
        install(&repo, "util", "");
        install(&repo, "api", "");
        install(&repo, "common", &(dep("util", "") + &dep("api", "")));
        let graph = import_graph(
            &dir,
            &repo,
            &format!(
                "<dependencies>{}{}</dependencies>",
                dep("common", ""),
                dep("util", "")
            ),
        );
        assert_eq!(
            class_path(&graph, false),
            ["common", "api", "util"].map(|name| repo.join(format!("g/{name}/1/{name}-1.jar")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn class_path(graph: &base_db::ProjectGraph, test: bool) -> Vec<PathBuf> {
        crate::runtime_class_path(graph, ModuleId(0), test).entries
    }

    /// #184：根 `dependencyManagement` 里给传递依赖写的 scope 也要生效。`junit` 传递带来的
    /// `hamcrest` 被管理成 test 后不在 runtime classpath 上，仍在 test classpath 上。
    #[test]
    fn managed_scope_applies_to_transitive_dependencies() {
        let dir = temp_dir("managed-scope");
        let repo = dir.join("repo");
        install(&repo, "junit", &dep("hamcrest", ""));
        install(&repo, "hamcrest", "");
        let graph = import_graph(
            &dir,
            &repo,
            &(format!("<dependencies>{}</dependencies>", dep("junit", ""))
                + "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                   <artifactId>hamcrest</artifactId><version>1</version><scope>test</scope>\
                   </dependency></dependencies></dependencyManagement>"),
        );
        let junit = repo.join("g/junit/1/junit-1.jar");
        let hamcrest = repo.join("g/hamcrest/1/hamcrest-1.jar");
        assert_eq!(
            library_scopes(&graph),
            [
                ("g:junit:1".to_owned(), Scope::Compile),
                ("g:hamcrest:1".to_owned(), Scope::Test),
            ]
        );
        assert_eq!(class_path(&graph, false), std::slice::from_ref(&junit));
        assert_eq!(class_path(&graph, true), [junit, hamcrest]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #184：scope 也可以在导入的 BOM 里管理。
    #[test]
    fn bom_managed_scope_applies_to_transitive_dependencies() {
        let dir = temp_dir("bom-managed-scope");
        let repo = dir.join("repo");
        install(&repo, "junit", &dep("hamcrest", ""));
        install(&repo, "hamcrest", "");
        install_version(
            &repo,
            "bom",
            "1",
            "<packaging>pom</packaging><dependencyManagement><dependencies>\
             <dependency><groupId>g</groupId><artifactId>hamcrest</artifactId><version>1</version>\
             <scope>test</scope></dependency></dependencies></dependencyManagement>",
        );
        let graph = import_graph(
            &dir,
            &repo,
            &(format!("<dependencies>{}</dependencies>", dep("junit", ""))
                + "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                   <artifactId>bom</artifactId><version>1</version><type>pom</type>\
                   <scope>import</scope></dependency></dependencies></dependencyManagement>"),
        );
        assert_eq!(
            library_scopes(&graph),
            [
                ("g:junit:1".to_owned(), Scope::Compile),
                ("g:hamcrest:1".to_owned(), Scope::Test),
            ]
        );
        assert_eq!(
            class_path(&graph, false),
            [repo.join("g/junit/1/junit-1.jar")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 受管版本的优先级：自己声明的 > 先导入的 BOM > 后导入的 BOM，BOM 再导入的 BOM 排在它自己的
    /// 条目之后。导入同一组 BOM 的模块共用一张受管表，各自声明的条目互不影响。
    #[test]
    fn managed_versions_prefer_own_then_earlier_boms() {
        let dir = temp_dir("managed-precedence");
        let repo = dir.join("repo");
        for artifact in ["a", "b", "c", "d"] {
            for version in ["1", "2", "3"] {
                install_version(&repo, artifact, version, "");
            }
        }
        let managed = |entries: &[(&str, &str)], boms: &[&str]| {
            let mut body = String::from("<dependencyManagement><dependencies>");
            for (artifact, version) in entries {
                body += &format!(
                    "<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                     <version>{version}</version></dependency>"
                );
            }
            for bom in boms {
                body += &format!(
                    "<dependency><groupId>g</groupId><artifactId>{bom}</artifactId>\
                     <version>1</version><type>pom</type><scope>import</scope></dependency>"
                );
            }
            body + "</dependencies></dependencyManagement>"
        };
        let unversioned = |artifacts: &[&str]| {
            let deps: String = artifacts
                .iter()
                .map(|a| {
                    format!(
                        "<dependency><groupId>g</groupId><artifactId>{a}</artifactId></dependency>"
                    )
                })
                .collect();
            format!("<dependencies>{deps}</dependencies>")
        };
        install_version(
            &repo,
            "bom-nested",
            "1",
            &managed(&[("c", "3"), ("d", "3")], &[]),
        );
        install_version(
            &repo,
            "bom-first",
            "1",
            &managed(&[("a", "1"), ("b", "1"), ("c", "1")], &["bom-nested"]),
        );
        install_version(
            &repo,
            "bom-second",
            "1",
            &managed(&[("a", "2"), ("b", "2"), ("c", "2"), ("d", "2")], &[]),
        );

        let module = |name: &str, own: &[(&str, &str)]| {
            let own = managed(own, &["bom-first", "bom-second"]);
            write(
                &dir.join(name).join("pom.xml"),
                &format!(
                    "<project><groupId>g</groupId><artifactId>{name}</artifactId>\
                     <version>1</version>{}{own}</project>",
                    unversioned(&["a", "b", "c", "d"])
                ),
            );
            dir.join(name).join("pom.xml")
        };
        let poms = [module("app", &[("b", "3")]), module("other", &[])];
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        assert!(import.messages.is_empty(), "{:?}", import.messages);
        let graph = base_db::ProjectGraph {
            rules: Default::default(),
            modules: import.modules,
            libraries: import.libraries,
            jdk: None,
        };
        let names = |module: u32| -> Vec<String> {
            graph
                .module(ModuleId(module))
                .dependencies
                .iter()
                .filter_map(|dep| match dep.target {
                    DependencyTarget::Library(id) => Some(graph.library(id).name.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(names(0), ["g:a:1", "g:b:3", "g:c:1", "g:d:3"]);
        assert_eq!(names(1), ["g:a:1", "g:b:1", "g:c:1", "g:d:3"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #184：直接依赖自己声明的 scope 优先于 dependencyManagement；没写 scope 时才用受管的。
    #[test]
    fn direct_dependency_scope_wins_over_managed_scope() {
        let dir = temp_dir("direct-managed-scope");
        let repo = dir.join("repo");
        install(&repo, "junit", &dep("hamcrest", ""));
        install(&repo, "hamcrest", "");
        let managed = "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                      <artifactId>junit</artifactId><version>1</version><scope>test</scope>\
                      </dependency></dependencies></dependencyManagement>";
        let explicit = import_graph(
            &dir,
            &repo,
            &(format!(
                "<dependencies>{}</dependencies>",
                dep("junit", "<scope>provided</scope>")
            ) + managed),
        );
        assert_eq!(
            library_scopes(&explicit),
            [
                ("g:junit:1".to_owned(), Scope::Provided),
                ("g:hamcrest:1".to_owned(), Scope::Provided),
            ]
        );
        let managed_only = import_graph(
            &dir,
            &repo,
            &(format!("<dependencies>{}</dependencies>", dep("junit", "")) + managed),
        );
        assert_eq!(
            library_scopes(&managed_only),
            [
                ("g:junit:1".to_owned(), Scope::Test),
                ("g:hamcrest:1".to_owned(), Scope::Test),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_written_as_property() {
        let dir = temp_dir("optional");
        let repo = dir.join("repo");
        install(&repo, "extra", "");
        install(&repo, "plain", "");
        // `<optional>${extra.optional}</optional>`：属性在库自己的 POM 里定义成 true
        let lib_dir = repo.join("g/lib/1");
        write(
            &lib_dir.join("lib-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>lib</artifactId><version>1</version>\
                 <properties><extra.optional>true</extra.optional></properties>\
                 <dependencies>{}{}</dependencies></project>",
                dep("extra", "<optional>${extra.optional}</optional>"),
                dep("plain", ""),
            ),
        );
        write(&lib_dir.join("lib-1.jar"), "");
        let root_pom = dir.join("app/pom.xml");
        write(&root_pom, &pom("g", "app", &dep("lib", "")));
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let names: Vec<String> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        assert_eq!(names, vec!["g:lib:1".to_owned(), "g:plain:1".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_scope_uses_the_system_path() {
        let dir = temp_dir("system-scope");
        let repo = dir.join("repo");
        write(&dir.join("lib/oshi-1.jar"), "");
        write(&dir.join("lib/jna-1.jar"), "");
        // 受管声明给出 `<systemPath>`，依赖本身只写坐标
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
                 <dependencyManagement><dependencies>{}</dependencies></dependencyManagement>\
                 <dependencies>{}{}{}</dependencies></project>",
                dep(
                    "jna",
                    "<scope>system</scope><systemPath>${project.basedir}/../lib/jna-1.jar</systemPath>"
                ),
                dep(
                    "oshi",
                    "<scope>system</scope><systemPath>${project.basedir}/../lib/oshi-1.jar</systemPath>"
                ),
                "<dependency><groupId>g</groupId><artifactId>jna</artifactId></dependency>",
                dep(
                    "absent",
                    "<scope>system</scope><systemPath>${basedir}/../lib/absent-1.jar</systemPath>"
                ),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let libs: Vec<(String, PathBuf, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library {
                    name, jar, scope, ..
                } => Some((name, jar, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let app = dir.join("app");
        assert_eq!(
            libs,
            vec![
                (
                    "g:oshi:1".to_owned(),
                    app.join("../lib/oshi-1.jar"),
                    Scope::Compile
                ),
                (
                    "g:jna:1".to_owned(),
                    app.join("../lib/jna-1.jar"),
                    Scope::Compile
                ),
            ]
        );
        // 磁盘上没有的 system jar 不当作本地仓库缺的构件，不会为它跑 Maven
        assert!(resolver.missing.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_scope_expands_basedir_property() {
        let dir = temp_dir("system-scope-basedir");
        let repo = dir.join("repo");
        write(&dir.join("app/lib/loc.jar"), "");
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>demo</groupId><artifactId>basedir</artifactId><version>1</version>\
                 <dependencies>{}</dependencies></project>",
                dep(
                    "loc",
                    "<scope>system</scope><systemPath>${basedir}/lib/loc.jar</systemPath>"
                ),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let libs: Vec<(String, PathBuf, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library {
                    name, jar, scope, ..
                } => Some((name, jar, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let app = dir.join("app");
        assert_eq!(
            libs,
            vec![(
                "g:loc:1".to_owned(),
                app.join("lib/loc.jar"),
                Scope::Compile
            )]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_relative_path_requires_matching_coordinates() {
        // Maven 3.9.9 validates these same shapes offline. A mismatched
        // group/version or unsatisfied range uses the repository POM; a
        // matching local parent does not need to be installed.
        let cases = [
            ("wrong-group", "bad", "1", "1", false),
            ("wrong-version", "g", "2", "1", false),
            ("wrong-both", "bad", "2", "1", false),
            ("exact", "g", "1", "1", true),
            ("range-in", "g", "2", "[1,3)", true),
            ("range-out", "g", "3", "[1,2)", false),
            ("revision-same", "g", "${revision}", "${revision}", true),
            ("revision-skew", "g", "${revision}", "1", false),
        ];
        let mut failures = Vec::new();
        for (name, group, version, expected, local) in cases {
            let dir = temp_dir(&format!("parent-coordinates-{name}"));
            let repo = dir.join("repo");
            let parent = dir.join("pom.xml");
            let repository_parent = repo.join("g/parent/1/parent-1.pom");
            let child = dir.join("app/pom.xml");
            let local_dependency_version = if local { "7" } else { "99" };
            let parent_pom = |group: &str, version: &str, dependency_version: &str| {
                format!(
                    "<project><groupId>{group}</groupId><artifactId>parent</artifactId>\
                     <version>{version}</version><packaging>pom</packaging>\
                     <properties><revision>1</revision></properties>\
                     <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                     <artifactId>lib</artifactId><version>{dependency_version}</version>\
                     </dependency></dependencies></dependencyManagement></project>"
                )
            };
            write(
                &parent,
                &parent_pom(group, version, local_dependency_version),
            );
            if !local {
                write(&repository_parent, &parent_pom("g", "1", "7"));
            }
            write(
                &child,
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>{expected}</version></parent><artifactId>app</artifactId>\
                     <version>1</version><dependencies><dependency><groupId>g</groupId>\
                     <artifactId>lib</artifactId></dependency></dependencies></project>"
                ),
            );
            install_version(&repo, "lib", "7", "");
            install_version(&repo, "lib", "99", "");
            let mut resolver = resolver(repo);
            let eff = resolver.effective(&child, 0).unwrap();
            let chosen = if local { &parent } else { &repository_parent };
            let libs: Vec<_> = resolver
                .resolve_dependencies(&eff)
                .into_iter()
                .filter_map(|dep| match dep {
                    ResolvedDep::Library { name, .. } => Some(name),
                    _ => None,
                })
                .collect();
            if eff.incomplete
                || !eff.files.iter().any(|path| normalize(path) == *chosen)
                || libs != ["g:lib:7"]
            {
                failures.push(format!(
                    "{name}: {:?}, {libs:?}, {:?}",
                    eff.files, resolver.messages
                ));
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn parent_in_reactor_resolves_with_empty_relative_path() {
        let dir = temp_dir("parent-reactor-relative-empty");
        let repo = dir.join("repo");
        let parent = dir.join("pom.xml");
        write(
            &parent,
            "<project><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version><packaging>pom</packaging>\
             <properties><selected>reactor</selected></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>lib</artifactId><version>1</version></dependency>\
             </dependencies></dependencyManagement></project>",
        );
        let child = dir.join("app/pom.xml");
        write(
            &child,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version><relativePath/></parent><artifactId>app</artifactId>\
             <dependencies><dependency><groupId>g</groupId>\
             <artifactId>lib</artifactId></dependency></dependencies></project>",
        );
        install_version(&repo, "lib", "1", "");
        let mut resolver = resolver(repo);
        resolver.index_reactor(&[parent.clone(), child.clone()]);
        let eff = resolver.effective(&child, 0).unwrap();
        assert_eq!(
            eff.properties.get("selected").map(String::as_str),
            Some("reactor")
        );
        assert!(
            eff.files
                .iter()
                .any(|path| normalize(path) == normalize(&parent)),
            "{:?}",
            eff.files
        );
        assert!(!eff.incomplete, "{:?}", resolver.messages);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(
            resolver.repository_modules.is_empty(),
            "{:?}",
            resolver.repository_modules
        );
        let libs: Vec<_> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(libs, ["g:lib:1"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inherited_parent_coordinates_and_repository_only_paths() {
        let cases = [
            ("inherited-exact", Some("1"), false, true),
            ("inherited-wrong-version", Some("2"), false, false),
            ("repository-only", None, true, false),
            ("missing-correct-parent", None, false, false),
        ];
        let mut failures = Vec::new();
        for (name, inherited, repository_only, local_matches) in cases {
            let dir = temp_dir(&format!("parent-inherited-{name}"));
            let repo = dir.join("repo");
            let local = dir.join("pom.xml");
            let repository = repo.join("g/parent/1/parent-1.pom");
            let child = dir.join("app/pom.xml");
            let local_coordinates = if let Some(version) = inherited {
                write(
                    &repo.join(format!("g/grand/{version}/grand-{version}.pom")),
                    &format!(
                        "<project><groupId>g</groupId><artifactId>grand</artifactId>\
                         <version>{version}</version><packaging>pom</packaging></project>"
                    ),
                );
                format!(
                    "<parent><groupId>g</groupId><artifactId>grand</artifactId>\
                     <version>{version}</version><relativePath/></parent><artifactId>parent</artifactId>"
                )
            } else {
                format!(
                    "<groupId>g</groupId><artifactId>parent</artifactId><version>{}</version>",
                    if repository_only { "1" } else { "2" }
                )
            };
            write(
                &local,
                &format!(
                    "<project>{local_coordinates}<packaging>pom</packaging>\
                     <properties><selected>local</selected></properties></project>"
                ),
            );
            if !local_matches && name != "missing-correct-parent" {
                write(
                    &repository,
                    "<project><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version><packaging>pom</packaging>\
                     <properties><selected>repository</selected></properties></project>",
                );
            }
            let relative = if repository_only {
                "<relativePath/>"
            } else {
                ""
            };
            write(
                &child,
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version>{relative}</parent><artifactId>app</artifactId></project>"
                ),
            );
            let mut resolver = resolver(repo);
            let eff = resolver.effective(&child, 0).unwrap();
            let expected = if name == "missing-correct-parent" {
                None
            } else if local_matches {
                Some("local")
            } else {
                Some("repository")
            };
            let selected = eff.properties.get("selected").map(String::as_str);
            if selected != expected
                || eff.incomplete != expected.is_none()
                || (expected.is_none()
                    && !resolver.missing.iter().any(|artifact| {
                        artifact.group == "g"
                            && artifact.artifact == "parent"
                            && artifact.version == "1"
                            && artifact.kind == "pom"
                    }))
            {
                failures.push(format!("{name}: {selected:?}, {:?}", resolver.messages));
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn parent_aggregation_uses_the_same_coordinate_check() {
        let dir = temp_dir("parent-aggregation-coordinates");
        let app = dir.join("app");
        let raw_parent = |relative: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version>{relative}</parent>"
            )
        };
        let child = |relative: &str| {
            format!(
                "<project>{}<artifactId>app</artifactId></project>",
                raw_parent(relative)
            )
        };
        let aggregator = |g: &str, v: &str, extra: &str| {
            format!(
                "<project><groupId>{g}</groupId><artifactId>parent</artifactId>\
             <version>{v}</version><packaging>pom</packaging>\
             <modules><module>app</module><module>stale</module></modules>{extra}</project>"
            )
        };
        write(&dir.join("stale/pom.xml"), &pom("g", "stale", ""));
        write(
            &app.join("pom.xml"),
            &child("<relativePath>../pom.xml</relativePath>"),
        );
        for (group, version) in [("bad", "1"), ("g", "2")] {
            write(&dir.join("pom.xml"), &aggregator(group, version, ""));
            let raw = read_raw_pom(&app.join("pom.xml")).unwrap();
            assert!(
                aggregated_module_roots(&app, &raw).is_none(),
                "{group}:{version}"
            );
        }
        // With no explicit path, a wrong default POM must not hide a matching
        // sibling aggregator that really lists the opened module.
        write(&app.join("pom.xml"), &child(""));
        write(&dir.join("common/pom.xml"), &pom("g", "common", ""));
        write(&dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>../app</module><module>../common</module></modules></project>");
        let raw = read_raw_pom(&app.join("pom.xml")).unwrap();
        assert_eq!(
            aggregated_module_roots(&app, &raw),
            Some(vec![dir.join("common")])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_properties_apply_to_inherited_management() {
        let dir = temp_dir("inherited-props");
        let repo = dir.join("repo");
        for version in ["1", "2"] {
            let lib_dir = repo.join(format!("g/log/{version}"));
            write(
                &lib_dir.join(format!("log-{version}.pom")),
                &format!("<project><groupId>g</groupId><artifactId>log</artifactId><version>{version}</version></project>"),
            );
            write(&lib_dir.join(format!("log-{version}.jar")), "");
        }
        // 父 POM（像 spring-boot-dependencies）用属性管理版本，子模块覆盖这个属性
        let parent_dir = repo.join("g/parent/1");
        write(
            &parent_dir.join("parent-1.pom"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><log.version>2</log.version></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>log</artifactId><version>${log.version}</version></dependency>\
             </dependencies></dependencyManagement></project>",
        );
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath/></parent><artifactId>app</artifactId>\
             <properties><log.version>1</log.version></properties>\
             <dependencies><dependency><groupId>g</groupId><artifactId>log</artifactId></dependency>\
             </dependencies></project>",
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let names: Vec<String> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        assert_eq!(names, vec!["g:log:1".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn managed_pom_dependencies_keep_transitive_libraries() {
        let dir = temp_dir("managed-pom");
        let repo = dir.join("repo");
        install(&repo, "leaf", "");
        write(
            &repo.join("g/bundle/1/bundle-1.pom"),
            &pom("g", "bundle", &dep("leaf", ""))
                .replace("<dependencies>", "<packaging>pom</packaging><dependencies>"),
        );
        let managed_pom = dep("bundle", "<type>pom</type>");
        let managed_dep = managed_pom.replace("<version>1</version>", "");
        let management = |deps: &str| {
            format!(
                "<dependencyManagement><dependencies>{deps}</dependencies></dependencyManagement>"
            )
        };
        let project = |name: &str, deps: &str, managed: &str| {
            pom("g", name, deps)
                .replace("</project>", &format!("{}</project>", management(managed)))
        };
        write(
            &repo.join("g/bom/1/bom-1.pom"),
            &project("bom", "", &managed_pom)
                .replace("<project>", "<project><packaging>pom</packaging>"),
        );
        let bom_import = dep("bom", "<type>pom</type><scope>import</scope>");
        install(&repo, "bridge", "");
        write(
            &repo.join("g/bridge/1/bridge-1.pom"),
            &project("bridge", &managed_dep, &bom_import),
        );
        write(&repo.join("g/bundle/2/bundle-2.jar"), "");
        write(
            &repo.join("g/bundle/2/bundle-2.pom"),
            &pom("g", "bundle", "").replace("<version>1</version>", "<version>2</version>"),
        );
        let jar_dep = dep("bundle", "").replace("<version>1</version>", "");
        let managed_jar = dep("bundle", "<type>jar</type>")
            .replace("<version>1</version>", "<version>2</version>");
        for (name, deps, managed, expected) in [
            (
                "explicit",
                managed_pom.clone(),
                String::new(),
                vec![("leaf", "1")],
            ),
            (
                "own",
                managed_dep.clone(),
                managed_pom.clone(),
                vec![("leaf", "1")],
            ),
            (
                "imported",
                managed_dep.clone(),
                bom_import.clone(),
                vec![("leaf", "1")],
            ),
            (
                "transitive",
                dep("bridge", ""),
                String::new(),
                vec![("bridge", "1"), ("leaf", "1")],
            ),
            (
                "different_types",
                jar_dep + &managed_dep,
                managed_pom + &managed_jar,
                vec![("bundle", "2"), ("leaf", "1")],
            ),
        ] {
            let root_pom = dir.join(name).join("pom.xml");
            write(&root_pom, &project(name, &deps, &managed));
            let (import, missing) = import_once(&[root_pom], &repo, None);
            assert!(missing.is_empty(), "{name}: {missing:?}");
            assert!(import.messages.is_empty(), "{name}: {:?}", import.messages);
            let graph = base_db::ProjectGraph {
                rules: Default::default(),
                modules: import.modules,
                libraries: import.libraries,
                jdk: None,
            };
            let jars: Vec<_> = expected
                .iter()
                .map(|(name, version)| {
                    repo.join(format!("g/{name}/{version}/{name}-{version}.jar"))
                })
                .collect();
            assert_eq!(
                graph
                    .libraries
                    .iter()
                    .map(|lib| lib.jar.clone())
                    .collect::<Vec<_>>(),
                jars,
                "{name}"
            );
            assert_eq!(
                crate::runtime_class_path(&graph, ModuleId(0), false).entries,
                jars,
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #723：本地仓库里的 POM 不是 UTF-8、也没有声明编码（描述里有 Latin-1 的重音字母）时，
    /// Maven 照样按 UTF-8 读（解不了的字节换成替换字符）。`<type>pom</type>` 的依赖、它的父 POM
    /// 或父 POM 导入的 BOM 里任何一个是这样，它带进来的依赖都不能丢。
    #[test]
    fn repository_poms_that_are_not_utf8_are_read_like_maven() {
        let leaf = "<dependency><groupId>g</groupId><artifactId>leaf</artifactId></dependency>";
        let management = |deps: String| {
            format!(
                "<dependencyManagement><dependencies>{deps}</dependencies></dependencyManagement>"
            )
        };
        let poms = [
            ("bom", format!("<packaging>pom</packaging>{}", management(dep("leaf", "")))),
            (
                "parent",
                format!(
                    "<packaging>pom</packaging>{}",
                    management(dep("bom", "<type>pom</type><scope>import</scope>"))
                ),
            ),
            (
                "bundle",
                format!(
                    "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                     </parent><packaging>pom</packaging><dependencies>{leaf}</dependencies>"
                ),
            ),
        ];
        for latin1 in ["bom", "parent", "bundle"] {
            let dir = temp_dir(&format!("latin1-{latin1}"));
            let repo = dir.join("repo");
            install(&repo, "leaf", "");
            for (artifact, body) in &poms {
                let text = format!(
                    "<project><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                     <version>1</version><description>Gesti\u{f3}n</description>{body}</project>"
                );
                let bytes = if *artifact == latin1 {
                    text.chars().map(|c| c as u8).collect()
                } else {
                    text.into_bytes()
                };
                write_bytes(
                    &repo.join(format!("g/{artifact}/1/{artifact}-1.pom")),
                    &bytes,
                );
            }
            let graph = import_graph(
                &dir,
                &repo,
                &format!(
                    "<dependencies>{}</dependencies>",
                    dep("bundle", "<type>pom</type>")
                ),
            );
            assert_eq!(
                library_scopes(&graph),
                [("g:leaf:1".to_owned(), Scope::Compile)],
                "{latin1}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    fn write_bytes(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn library_managed_exclusions() {
        let dir = temp_dir("managed-exclusions");
        let repo = dir.join("repo");
        install(&repo, "cglib", "");
        install(&repo, "digester", &dep("cglib", ""));
        // 库在自己的 dependencyManagement 里管理 digester 时排除了 cglib，依赖声明本身不写版本
        let tools_dir = repo.join("g/tools/1");
        write(
            &tools_dir.join("tools-1.pom"),
            "<project><groupId>g</groupId><artifactId>tools</artifactId><version>1</version>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>digester</artifactId><version>1</version><exclusions><exclusion>\
             <groupId>g</groupId><artifactId>cglib</artifactId></exclusion></exclusions>\
             </dependency></dependencies></dependencyManagement>\
             <dependencies><dependency><groupId>g</groupId><artifactId>digester</artifactId>\
             </dependency></dependencies></project>",
        );
        write(&tools_dir.join("tools-1.jar"), "");
        let root_pom = dir.join("app/pom.xml");
        write(&root_pom, &pom("g", "app", &dep("tools", "")));
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let names: Vec<String> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        assert_eq!(
            names,
            vec!["g:tools:1".to_owned(), "g:digester:1".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compiler_preview_and_level() {
        let dir = temp_dir("preview");
        let plugin = |config: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
                 <build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
                 <configuration>{config}</configuration></plugin></plugins></build></project>"
            )
        };
        let cases = [
            (
                "<release>25</release><enablePreview>true</enablePreview>",
                true,
            ),
            (
                "<release>25</release><compilerArgs><arg>--enable-preview</arg></compilerArgs>",
                true,
            ),
            ("<release>21</release>", false),
            ("<source>1.8</source><target>1.8</target>", false),
        ];
        for (idx, (config, preview)) in cases.into_iter().enumerate() {
            let pom_path = dir.join(format!("m{idx}/pom.xml"));
            write(&pom_path, &plugin(config));
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&pom_path, 0).unwrap();
            assert_eq!(eff.preview, preview, "{config}");
            assert!(eff.level.is_some());
            // 只有 `<release>` 限制 JDK API；只写 `<source>` 时用 JDK 的全部 API
            assert_eq!(
                eff.release.is_some(),
                config.contains("<release>"),
                "{config}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 编译主代码的参数从各处收集；只给测试代码的不算。
    #[test]
    fn main_compiler_args_from_every_level() {
        let dir = temp_dir("compiler-args");
        let args = |list: &str| {
            format!("<configuration><compilerArgs>{list}</compilerArgs></configuration>")
        };
        let execution =
            |id: &str, config: &str| format!("<execution><id>{id}</id>{config}</execution>");
        let plugins = |body: &str| {
            format!("<plugins><plugin><artifactId>maven-compiler-plugin</artifactId>{body}</plugin></plugins>")
        };
        let reads = |target: &str| format!("<arg>--add-reads</arg><arg>app={target}</arg>");
        let both = "<configuration><compilerArgument>--add-reads=app=single</compilerArgument>\
                    <testCompilerArgument>--add-reads=app=no</testCompilerArgument></configuration>";
        let executions = [("default-compile", "main"), ("default-testCompile", "no")]
            .map(|(id, target)| execution(id, &args(&reads(target))));
        let executions = format!("<executions>{}</executions>", executions.concat());
        write(
            &dir.join("pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><modules><module>app</module></modules>\
                 <properties><v>parent</v></properties>\
                 <build><pluginManagement>{}</pluginManagement>{}</build></project>",
                plugins(&args(&reads("managed"))),
                plugins(&args("<compilerArg>--add-reads=app=${v}</compilerArg>"))
            ),
        );
        write(
            &dir.join("app/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent><artifactId>app</artifactId>\
                 <properties><v>child</v></properties><build>{}</build></project>",
                plugins(&format!("{both}{executions}"))
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&dir.join("app/pom.xml"), 0).unwrap();
        let args = eff.main_compiler_args.iter();
        let found: Vec<String> = args.map(|arg| interpolate(arg, &eff.properties)).collect();
        let expected = "--add-reads=app=child --add-reads app=managed --add-reads=app=single --add-reads app=main";
        assert_eq!(found.join(" "), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toolchains_plugin_jdk_version() {
        let dir = temp_dir("toolchains");
        // 父 POM 在 pluginManagement 里用属性写版本，子模块覆盖属性
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><jdk.version>17</jdk.version></properties>\
             <build><pluginManagement><plugins><plugin>\
             <artifactId>maven-toolchains-plugin</artifactId><configuration><toolchains>\
             <jdk><version>${jdk.version}</version><vendor>temurin</vendor></jdk>\
             </toolchains></configuration></plugin></plugins></pluginManagement></build></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <properties><jdk.version>1.8</jdk.version></properties></project>",
        );
        // 写在 execution 里，版本是区间：取下界
        write(
            &dir.join("range/pom.xml"),
            "<project><groupId>g</groupId><artifactId>range</artifactId><version>1</version>\
             <build><plugins><plugin><artifactId>maven-toolchains-plugin</artifactId>\
             <executions><execution><goals><goal>toolchain</goal></goals><configuration>\
             <toolchains><jdk><version>[11,)</version></jdk></toolchains>\
             </configuration></execution></executions></plugin></plugins></build></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let toolchain = |resolver: &mut Resolver, name: &str| {
            let pom = dir.join(format!("{name}/pom.xml"));
            resolver.effective(&pom, 0).unwrap().toolchain
        };
        assert_eq!(toolchain(&mut resolver, "parent"), Some(17));
        assert_eq!(toolchain(&mut resolver, "child"), Some(8));
        assert_eq!(toolchain(&mut resolver, "range"), Some(11));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_release_and_source() {
        let dir = temp_dir("test-release");
        // 父 POM 用属性分别设置主代码和测试代码的级别，子模块覆盖主代码的
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><java.release>17</java.release>\
             <java.test.release>17</java.test.release>\
             <maven.compiler.release>${java.release}</maven.compiler.release>\
             <maven.compiler.testRelease>${java.test.release}</maven.compiler.testRelease>\
             </properties></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <properties><java.release>11</java.release></properties></project>",
        );
        // 插件配置里直接写 `<testSource>`
        write(
            &dir.join("plugin/pom.xml"),
            "<project><groupId>g</groupId><artifactId>plugin</artifactId><version>1</version>\
             <build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
             <configuration><source>1.8</source><testSource>21</testSource></configuration>\
             </plugin></plugins></build></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let child = resolver.effective(&dir.join("child/pom.xml"), 0).unwrap();
        assert_eq!(
            (
                child.level,
                child.release,
                child.test_level,
                child.test_release
            ),
            (Some(11), Some(11), Some(17), Some(17))
        );
        let plugin = resolver.effective(&dir.join("plugin/pom.xml"), 0).unwrap();
        assert_eq!(
            (
                plugin.level,
                plugin.release,
                plugin.test_level,
                plugin.test_release
            ),
            (Some(8), None, Some(21), None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_encoding_is_inherited() {
        let dir = temp_dir("encoding");
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><charset>UTF-8</charset>\
             <project.build.sourceEncoding>${charset}</project.build.sourceEncoding>\
             </properties></project>",
        );
        let child = |name: &str, extra: &str| {
            write(
                &dir.join(format!("{name}/pom.xml")),
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version><relativePath>../parent/pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId>{extra}</project>"
                ),
            );
            dir.join(format!("{name}/pom.xml"))
        };
        let inherits = child("inherits", "");
        // 子模块覆盖父 POM 里引用的属性
        let overrides = child(
            "overrides",
            "<properties><charset>GBK</charset></properties>",
        );
        // 编译器插件的 `<encoding>` 优先
        let plugin = child(
            "plugin",
            "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
             <configuration><encoding>ISO-8859-1</encoding></configuration></plugin></plugins>\
             </build>",
        );
        write(
            &dir.join("none/pom.xml"),
            "<project><groupId>g</groupId><artifactId>none</artifactId><version>1</version>\
             </project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let encoding = |resolver: &mut Resolver, pom: &Path| {
            resolver.effective(pom, 0).unwrap().encoding.clone()
        };
        assert_eq!(encoding(&mut resolver, &inherits).as_deref(), Some("UTF-8"));
        assert_eq!(encoding(&mut resolver, &overrides).as_deref(), Some("GBK"));
        assert_eq!(
            encoding(&mut resolver, &plugin).as_deref(),
            Some("ISO-8859-1")
        );
        assert_eq!(encoding(&mut resolver, &dir.join("none/pom.xml")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pom_is_decoded_with_its_declared_encoding() {
        let dir = temp_dir("pom-charset");
        let gbk = vfs::encoding_for_label("GBK").unwrap();
        // 声明了 GBK、含中文：按声明解码
        let declared = dir.join("declared/pom.xml");
        std::fs::create_dir_all(declared.parent().unwrap()).unwrap();
        let text = "<?xml version=\"1.0\" encoding=\"GBK\"?>\n<!-- 贷款模块 -->\n\
                    <project><groupId>g</groupId><artifactId>declared</artifactId>\
                    <version>1</version><name>贷款</name><properties>\
                    <project.build.sourceEncoding>GBK</project.build.sourceEncoding>\
                    </properties></project>";
        std::fs::write(&declared, gbk.encode(text).0).unwrap();
        // 没有声明、也不是 UTF-8：和以前一样读不进来，不猜编码，免得路径解成乱码
        let undeclared = dir.join("undeclared/pom.xml");
        std::fs::create_dir_all(undeclared.parent().unwrap()).unwrap();
        let text = "<project><groupId>g</groupId><artifactId>undeclared</artifactId>\
                    <version>1</version><build><sourceDirectory>src/贷款</sourceDirectory>\
                    </build></project>";
        std::fs::write(&undeclared, gbk.encode(text).0).unwrap();
        // 处理指令里的 `encoding` 不是 XML 声明
        let stylesheet = dir.join("stylesheet/pom.xml");
        std::fs::create_dir_all(stylesheet.parent().unwrap()).unwrap();
        let text = "<?xml-stylesheet href=\"pom.xsl\" encoding=\"windows-1252\"?>\
                    <project><groupId>g</groupId><artifactId>stylesheet</artifactId>\
                    <version>1</version><name>贷款</name></project>";
        std::fs::write(&stylesheet, gbk.encode(text).0).unwrap();

        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&declared, 0).unwrap();
        assert_eq!(eff.encoding.as_deref(), Some("GBK"));
        assert_eq!(pom_coordinates(&undeclared), None);
        assert_eq!(pom_coordinates(&stylesheet), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_compiler_config_uses_child_properties() {
        let dir = temp_dir("compile-source");
        // 父 POM 的插件配置引用属性，子模块覆盖这个属性
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><maven.compile.source>1.3</maven.compile.source>\
             </properties><build><pluginManagement><plugins><plugin>\
             <artifactId>maven-compiler-plugin</artifactId><configuration>\
             <source>${maven.compile.source}</source></configuration></plugin></plugins>\
             </pluginManagement></build></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <properties><maven.compile.source>1.6</maven.compile.source></properties></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let parent = resolver.effective(&dir.join("parent/pom.xml"), 0).unwrap();
        assert_eq!(parent.level, Some(3));
        let child = resolver.effective(&dir.join("child/pom.xml"), 0).unwrap();
        assert_eq!(child.level, Some(6));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn groovy_compiler_plugins_add_the_groovy_source_folders() {
        let dir = temp_dir("groovy-sources");
        for module in ["gmavenplus", "eclipse", "child", "plain", "managed"] {
            for folder in ["src/main/java", "src/main/groovy", "src/test/groovy"] {
                std::fs::create_dir_all(dir.join(module).join(folder)).unwrap();
            }
        }
        let pom = |artifact: &str, build: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>\
                 <build>{build}</build></project>"
            )
        };
        write(
            &dir.join("gmavenplus/pom.xml"),
            &pom(
                "gmavenplus",
                "<plugins><plugin><groupId>org.codehaus.gmavenplus</groupId>\
                 <artifactId>gmavenplus-plugin</artifactId></plugin></plugins>",
            ),
        );
        write(
            &dir.join("eclipse/pom.xml"),
            &pom(
                "eclipse",
                "<plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
                 <configuration><compilerId>groovy-eclipse-compiler</compilerId></configuration>\
                 </plugin></plugins>",
            ),
        );
        // A child of a POM that compiles Groovy compiles it too.
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>gmavenplus</artifactId><version>1</version>\
             <relativePath>../gmavenplus/pom.xml</relativePath></parent><artifactId>child</artifactId></project>",
        );
        write(&dir.join("plain/pom.xml"), &pom("plain", ""));
        // Only managed, not used: the folder isn't compiled.
        write(
            &dir.join("managed/pom.xml"),
            &pom(
                "managed",
                "<pluginManagement><plugins><plugin><artifactId>gmavenplus-plugin</artifactId>\
                 </plugin></plugins></pluginManagement>",
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        let mut roots = |module: &str| {
            let eff = resolver
                .effective(&dir.join(module).join("pom.xml"), 0)
                .unwrap();
            source_roots(&eff)
                .into_iter()
                .map(|r| {
                    r.path
                        .strip_prefix(dir.join(module))
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect::<Vec<_>>()
        };
        for module in ["gmavenplus", "eclipse", "child"] {
            assert_eq!(
                roots(module),
                ["src/main/java", "src/main/groovy", "src/test/groovy"],
                "{module}"
            );
        }
        for module in ["plain", "managed"] {
            assert_eq!(roots(module), ["src/main/java"], "{module}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_directories() {
        let dir = temp_dir("output");
        let pom = |build: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
                 <properties><out>gen</out></properties><build>{build}</build></project>"
            )
        };
        let cases = [
            ("", "target/classes", "target/test-classes"),
            (
                "<directory>${project.basedir}/out</directory>",
                "out/classes",
                "out/test-classes",
            ),
            (
                "<outputDirectory>${project.build.directory}/main</outputDirectory>\
                 <testOutputDirectory>${out}/test</testOutputDirectory>",
                "target/main",
                "gen/test",
            ),
        ];
        for (idx, (build, main, test)) in cases.into_iter().enumerate() {
            let module = dir.join(format!("m{idx}"));
            write(&module.join("pom.xml"), &pom(build));
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&module.join("pom.xml"), 0).unwrap();
            let dirs = output_dirs(&eff);
            assert_eq!(
                dirs.iter()
                    .map(|d| (d.path.clone(), d.kind))
                    .collect::<Vec<_>>(),
                [
                    (module.join(main), SourceRootKind::Main),
                    (module.join(test), SourceRootKind::Test)
                ],
                "{build}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 的 `<build>` 里用 basedir 别名写的目录对子模块是子模块下的目录
    /// （Maven 先继承、再按子模块插值），不是父 POM 所在的目录。
    #[test]
    fn inherited_build_directories_use_the_child_basedir() {
        let dir = temp_dir("inherited-build-dirs");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>child</module></modules>\
             <build><sourceDirectory>${pom.basedir}/src/java</sourceDirectory>\
             <testSourceDirectory>${pom.basedir}/src/test/java</testSourceDirectory>\
             <directory>${project.basedir}/custom</directory>\
             <testOutputDirectory>${basedir}/tests-out</testOutputDirectory>\
             </build></project>",
        );
        let child = dir.join("child");
        write(
            &child.join("pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><artifactId>child</artifactId></project>",
        );
        std::fs::create_dir_all(child.join("src/java")).unwrap();
        std::fs::create_dir_all(child.join("src/test/java")).unwrap();
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&child.join("pom.xml"), 0).unwrap();
        assert_eq!(
            output_dirs(&eff)
                .into_iter()
                .map(|d| d.path)
                .collect::<Vec<_>>(),
            [child.join("custom/classes"), child.join("tests-out")]
        );
        assert_eq!(
            source_roots(&eff)
                .into_iter()
                .map(|r| (r.path, r.kind))
                .collect::<Vec<_>>(),
            [
                (child.join("src/java"), SourceRootKind::Main),
                (child.join("src/test/java"), SourceRootKind::Test)
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// build-helper-maven-plugin 的 add-source / add-test-source 把非标准目录加入源码根，
    /// 父 POM 里写的目录按子模块 basedir 插值；skip / phase=none 的 execution 不生效。
    #[test]
    fn build_helper_plugin_adds_source_roots() {
        let dir = temp_dir("build-helper-sources");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>child</module></modules>\
             <properties><extra>common/src/main/java</extra></properties>\
             <build><plugins><plugin>\
             <groupId>org.codehaus.mojo</groupId><artifactId>build-helper-maven-plugin</artifactId>\
             <executions>\
             <execution><id>add-source</id><goals><goal>add-source</goal></goals>\
             <configuration><sources>\
             <source>${project.basedir}/${extra}</source>\
             <source>server/src/main/java</source>\
             </sources></configuration></execution>\
             <execution><id>add-test-source</id><goals><goal>add-test-source</goal></goals>\
             <configuration><sources><source>server/src/test/java</source></sources></configuration></execution>\
             <execution><id>skipped</id><goals><goal>add-source</goal></goals>\
             <configuration><skip>true</skip><sources><source>ignored/src/main/java</source></sources></configuration></execution>\
             <execution><id>unbound</id><phase>none</phase><goals><goal>add-source</goal></goals>\
             <configuration><sources><source>unbound/src/main/java</source></sources></configuration></execution>\
             </executions></plugin></plugins></build></project>",
        );
        let child = dir.join("child");
        write(
            &child.join("pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><artifactId>child</artifactId></project>",
        );
        for root in [
            "src/main/java",
            "src/test/java",
            "common/src/main/java",
            "server/src/main/java",
            "server/src/test/java",
            "ignored/src/main/java",
            "unbound/src/main/java",
        ] {
            std::fs::create_dir_all(child.join(root)).unwrap();
        }
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&child.join("pom.xml"), 0).unwrap();
        assert_eq!(
            source_roots(&eff)
                .into_iter()
                .map(|r| (r.path, r.kind))
                .collect::<Vec<_>>(),
            [
                (child.join("src/main/java"), SourceRootKind::Main),
                (child.join("src/test/java"), SourceRootKind::Test),
                (child.join("common/src/main/java"), SourceRootKind::Main),
                (child.join("server/src/main/java"), SourceRootKind::Main),
                (child.join("server/src/test/java"), SourceRootKind::Test),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只有确定会参与编译的目录才列进 [`ModuleData::compilations`]。
    #[test]
    fn compilations_list_only_certain_directories() {
        let dir = temp_dir("compilations");
        std::fs::create_dir_all(dir.join("shared/java")).unwrap();
        let dir = crate::canonicalize(&dir).unwrap();
        let plugin = |artifact: &str, body: &str| {
            format!("<plugin><artifactId>{artifact}</artifactId>{body}</plugin>")
        };
        let compiler = |body: &str| plugin("maven-compiler-plugin", body);
        let config = |body: &str| compiler(&format!("<configuration>{body}</configuration>"));
        let execution = |id: &str, head: &str, goal: &str, config: &str| {
            format!(
                "<execution><id>{id}</id>{head}<goals><goal>{goal}</goal></goals><configuration>\
                 <sources><source>${{project.basedir}}/../shared/java</source></sources>{config}\
                 </configuration></execution>"
            )
        };
        let helper = |executions: &str| {
            plugin(
                "build-helper-maven-plugin",
                &format!("<executions>{executions}</executions>"),
            )
        };
        let phase = |phase: &str| format!("<phase>{phase}</phase>");
        let borrow_main = helper(&execution("x", "", "add-source", ""));
        let import = |parent: &str, managed: &str, head: &str, plugins: &str| {
            let build = |managed: &str, plugins: &str| {
                format!(
                    "<build><pluginManagement><plugins>{managed}</plugins></pluginManagement>\
                     <plugins>{plugins}</plugins></build>"
                )
            };
            write(
                &dir.join("pom.xml"),
                &format!(
                    "<project><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version><packaging>pom</packaging>{}</project>",
                    build(managed, parent)
                ),
            );
            write(
                &dir.join("app/pom.xml"),
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version></parent><artifactId>app</artifactId>{head}{}</project>",
                    build("", plugins)
                ),
            );
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&dir.join("app/pom.xml"), 0).unwrap();
            compilations(&eff).map(|compilation| {
                let sources = compilation.sources.iter().map(|source| {
                    let path = source.path.strip_prefix(&dir).unwrap();
                    let mut text = path.to_string_lossy().replace('\\', "/");
                    for filter in &source.filters {
                        text += &format!(" +{:?} -{:?}", filter.includes, filter.excludes);
                    }
                    text
                });
                sources.collect::<Vec<_>>().join(", ")
            })
        };
        let (main, test) = ("app/src/main/java", "app/src/test/java");
        let borrowed = format!("{main}, shared/java");
        let test_borrowed = format!("{test}, shared/java");

        // 目录从哪里来
        assert_eq!(import("", "", "", ""), [main, test]);
        assert_eq!(import("", "", "", &borrow_main), [&*borrowed, test]);
        assert_eq!(import(&borrow_main, "", "", ""), [&*borrowed, test]);
        let borrow_test = |head: &str| helper(&execution("x", head, "add-test-source", ""));
        for head in ["", &phase("process-classes")] {
            let plugins = borrow_test(head);
            assert_eq!(import("", "", "", &plugins), [main, &*test_borrowed]);
        }
        let not_certain = [
            borrow_test(&phase("package")),
            helper(&execution("x", &phase("process-classes"), "add-source", "")),
            helper(&execution("x", &phase("none"), "add-source", "")),
            helper(&execution("x", "<phase/>", "add-source", "")),
            helper(&execution(
                "x",
                "",
                "add-source",
                "<skipAddSource>true</skipAddSource>",
            )),
            helper(&execution(
                "x",
                "<inherited>false</inherited>",
                "add-source",
                "",
            )),
            borrow_main.replace(
                "</plugin>",
                "<configuration><skip>true</skip></configuration></plugin>",
            ),
        ];
        for plugins in &not_certain {
            assert_eq!(import("", "", "", plugins), [main, test], "{plugins}");
        }
        let unbind = helper("<execution><id>x</id><phase>none</phase></execution>");
        assert_eq!(import(&borrow_main, "", "", &unbind), [main, test]);
        assert_eq!(import("", &borrow_main, "", ""), [main, test]);
        let skip = "<properties><buildhelper.addsource.skip>true</buildhelper.addsource.skip></properties>";
        assert_eq!(import("", "", skip, &borrow_main), [main, test]);
        assert_eq!(import("", "", "<packaging>pom</packaging>", ""), ["", ""]);

        // A plugin-level sources-only configuration is shared by executions
        // which have no configuration of their own. Maven applies it in the
        // declaring module and in an inheriting module, before the appropriate
        // compilation phase.
        let plugin_config = |config: &str, executions: &str| {
            format!("<plugin><groupId>org.codehaus.mojo</groupId><artifactId>build-helper-maven-plugin</artifactId>\
                     {config}<executions>{executions}</executions></plugin>")
        };
        let sources = "<configuration><sources><source>${project.basedir}/../shared/java</source></sources></configuration>";
        let goal = |name: &str, head: &str| {
            format!(
                "<execution><id>{name}</id>{head}<goals><goal>{name}</goal></goals></execution>"
            )
        };
        let plugin_main = plugin_config(sources, &goal("add-source", ""));
        let plugin_test = plugin_config(sources, &goal("add-test-source", ""));
        assert_eq!(import("", "", "", &plugin_main), [&*borrowed, test]);
        assert_eq!(import(&plugin_main, "", "", ""), [&*borrowed, test]);
        assert_eq!(import("", "", "", &plugin_test), [main, &*test_borrowed]);
        assert_eq!(import(&plugin_test, "", "", ""), [main, &*test_borrowed]);
        let both = plugin_config(
            sources,
            &(goal("add-source", "") + &goal("add-test-source", "")),
        );
        assert_eq!(import("", "", "", &both), [&*borrowed, &*test_borrowed]);

        // Do not guess configuration merging, skip properties, late lifecycle
        // phases or the activation of a managed-only plugin.
        for plugins in [
            plugin_config(
                &sources.replace(
                    "</configuration>",
                    "<skipAddSource>true</skipAddSource></configuration>",
                ),
                &goal("add-source", ""),
            ),
            plugin_config(
                &sources.replace("<sources>", "<sources combine.children=\"append\">"),
                &goal("add-source", ""),
            ),
            plugin_config(sources, &execution("add-source", "", "add-source", "")),
            plugin_config(sources, &goal("add-source", &phase("process-classes"))),
            plugin_config(sources, &goal("add-source", &phase("none"))),
            plugin_config(sources, &goal("add-source", "<inherited>false</inherited>")),
            plugin_main.replace("org.codehaus.mojo", "other.group"),
        ] {
            assert_eq!(import("", "", "", &plugins), [main, test], "{plugins}");
        }
        assert_eq!(import("", &plugin_main, "", ""), [main, test]);
        assert_eq!(import(&plugin_main, "", "", &helper("")), [main, test]);
        assert_eq!(import(&plugin_main, "", "", &borrow_main), [main, test]);
        assert_eq!(import("", "", skip, &plugin_main), [main, test]);

        // 编译其中的哪些文件
        let head = "<properties><skipped>demo/skip/**</skipped></properties>";
        let excludes = config("<excludes><exclude>${skipped}</exclude></excludes>");
        let filtered = format!("{main} +[] -[\"demo/skip/**\"]");
        assert_eq!(import("", "", head, &excludes), [&*filtered, test]);
        assert_eq!(import("", &excludes, head, &config("")), [&*filtered, test]);
        assert_eq!(import(&excludes, "", head, &excludes), [&*filtered, test]);
        let includes = config("<testIncludes><include>**/*Test.java</include></testIncludes>");
        let filtered = format!("{test} +[\"**/*Test.java\"] -[]");
        assert_eq!(import("", "", "", &includes), [main, &*filtered]);
        let other = config("<excludes><exclude>other/**</exclude></excludes>");
        assert_eq!(import(&other, "", head, &excludes), ["", test]);
        for exclude in ["${undefined}/**", "%regex[demo.*]", ""] {
            let excludes = format!("<excludes><exclude>{exclude}</exclude></excludes>");
            assert_eq!(
                import("", "", "", &config(&excludes)),
                ["", test],
                "{exclude}"
            );
        }
        for execution in ["<phase>none</phase>", "<phase/>"] {
            let execution = format!("<execution><id>default-compile</id>{execution}</execution>");
            let plugins = compiler(&format!("<executions>{execution}</executions>"));
            assert_eq!(import("", "", "", &plugins), ["", ""], "{plugins}");
        }
        let execution_excludes = compiler("<executions><execution><id>default-compile</id><configuration><excludes><exclude>demo/**</exclude></excludes></configuration></execution></executions>");
        assert_eq!(
            import("", "", "", &execution_excludes),
            [format!("{main} +[] -[\"demo/**\"]").as_str(), test],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven's embedded lifecycle bindings populate the standard compiler
    /// execution IDs even when the POM omits their goals and phases.
    #[test]
    fn compilations_use_unambiguous_default_compiler_execution_filters() {
        let dir = temp_dir("default-compiler-execution-filters");
        let shared = dir.join("shared/src/main/java");
        std::fs::create_dir_all(&shared).unwrap();
        let dir = crate::canonicalize(&dir).unwrap();
        let shared = dir.join("shared/src/main/java");
        let parent = |build: &str| {
            format!("<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version><packaging>pom</packaging>{build}</project>")
        };
        let child = |build: &str| {
            format!("<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version></parent><artifactId>app</artifactId>{build}</project>")
        };
        let main = "<execution><id>default-compile</id><configuration><includes><include>demo/**</include></includes><excludes><exclude>demo/bad/**</exclude></excludes></configuration></execution>";
        let test = "<execution><id>default-testCompile</id><configuration><testIncludes><testInclude>**/*Test.java</testInclude></testIncludes><testExcludes><testExclude>demo/bad/**</testExclude></testExcludes></configuration></execution>";
        let compiler = |head: &str, executions: &str| {
            format!("<plugin><groupId>org.apache.maven.plugins</groupId><artifactId>maven-compiler-plugin</artifactId>{head}<executions>{executions}</executions></plugin>")
        };
        let normal_build = |plugin: &str| format!("<build><plugins>{plugin}</plugins></build>");
        let managed_build = |plugin: &str| {
            format!(
                "<build><pluginManagement><plugins>{plugin}</plugins></pluginManagement></build>"
            )
        };
        let borrowed = "<plugin><groupId>org.codehaus.mojo</groupId><artifactId>build-helper-maven-plugin</artifactId><executions><execution><id>borrow</id><goals><goal>add-source</goal><goal>add-test-source</goal></goals><configuration><sources><source>../shared/src/main/java</source></sources></configuration></execution></executions></plugin>";
        let import = |parent_build: &str, child_plugins: &str| {
            write(&dir.join("pom.xml"), &parent(parent_build));
            write(
                &dir.join("app/pom.xml"),
                &child(&normal_build(&format!("{borrowed}{child_plugins}"))),
            );
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&dir.join("app/pom.xml"), 0).unwrap();
            compilations(&eff)
        };
        let assert_filters =
            |result: [Compilation; 2], main_expected: bool, test_expected: bool| {
                for (set, expected) in [main_expected, test_expected].into_iter().enumerate() {
                    let sources = &result[set].sources;
                    assert_eq!(sources.len(), 2, "set {set}: {sources:?}");
                    assert_eq!(sources[1].path, shared);
                    let filter = if expected {
                        vec![Arc::new(PathFilter {
                            includes: vec![
                                if set == 0 { "demo/**" } else { "**/*Test.java" }.to_owned()
                            ],
                            excludes: vec!["demo/bad/**".to_owned()],
                        })]
                    } else {
                        Vec::new()
                    };
                    assert_eq!(sources[0].filters, filter);
                    assert_eq!(sources[1].filters, filter);
                    let dir = shared.join("demo").to_string_lossy().replace('\\', "/");
                    let bad_dir = shared.join("demo/bad").to_string_lossy().replace('\\', "/");
                    assert!(sources[1].compiled_as(&dir, "AllowedTest.java").is_some());
                    assert_eq!(
                        sources[1].compiled_as(&dir, "Allowed.java").is_some(),
                        !expected || set == 0
                    );
                    assert_eq!(
                        sources[1].compiled_as(&bad_dir, "BadTest.java").is_some(),
                        !expected
                    );
                }
            };
        let main_plugin = compiler("", main);
        let test_plugin = compiler("", test);
        let both_plugin = compiler("", &format!("{main}{test}"));
        assert_filters(import("", &main_plugin), true, false);
        assert_filters(import("", &test_plugin), false, true);
        assert_filters(import("", &both_plugin), true, true);
        assert_filters(import(&normal_build(&both_plugin), ""), true, true);
        assert_filters(import(&managed_build(&both_plugin), ""), true, true);
        let explicit = main.replace(
            "<configuration>",
            "<phase>compile</phase><goals><goal>compile</goal></goals><configuration>",
        );
        assert_filters(
            import(
                "",
                &compiler(
                    "<configuration><release>21</release></configuration>",
                    &explicit,
                ),
            ),
            true,
            false,
        );

        // Do not guess effective execution behavior, other configurations, or
        // the result of merging multiple plugin declarations.
        for bad in [
            main_plugin.replace("default-compile", "custom"),
            main_plugin.replace("<configuration>", "<phase>package</phase><configuration>"),
            main_plugin.replace("<configuration>", "<goals><goal>testCompile</goal></goals><configuration>"),
            main_plugin.replace("<configuration>", "<inherited>false</inherited><configuration>"),
            main_plugin.replace("<includes>", "<includes combine.children=\"append\">"),
            main_plugin.replace("<includes>", "<compileSourceRoots><compileSourceRoot>other</compileSourceRoot></compileSourceRoots><includes>"),
            compiler("<configuration><excludes><exclude>other/**</exclude></excludes></configuration>", main),
            compiler("<inherited>false</inherited>", main),
            compiler("", &format!("{main}<execution><id>extra</id><goals><goal>compile</goal></goals></execution>")),
            compiler("", &format!("{main}{main}")),
        ] {
            let result = import("", &bad);
            assert!(result.iter().all(|set| set.sources.is_empty()), "{bad}");
        }
        let override_plugin = compiler("", "");
        let result = import(&normal_build(&main_plugin), &override_plugin);
        assert!(result.iter().all(|set| set.sources.is_empty()));
        let result = import(&managed_build(&main_plugin), &override_plugin);
        assert!(result.iter().all(|set| set.sources.is_empty()));
        let custom_extensions = "<build><extensions><extension><groupId>custom</groupId><artifactId>lifecycle-extension</artifactId><version>1</version></extension></extensions></build>";
        let result = import(custom_extensions, &main_plugin);
        assert!(result.iter().all(|set| set.sources.is_empty()));
        let extension_plugin = "<plugin><groupId>custom</groupId><artifactId>other-extension</artifactId><version>1</version><extensions>true</extensions></plugin>";
        let result = import("", &format!("{main_plugin}{extension_plugin}"));
        assert!(result.iter().all(|set| set.sources.is_empty()));
        let result = import(
            "<properties><maven.main.skip>true</maven.main.skip></properties>",
            &main_plugin,
        );
        assert!(result.iter().all(|set| set.sources.is_empty()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_source_root_aliases_are_canonical_before_scanning() {
        for tools in ["a-tools", "z-tools"] {
            let dir = temp_dir(tools);
            let runner = dir.join(tools).join("runner");
            let app = dir.join("app/src/main/java");
            let item = app.join("example/client/Item.java");
            write(&item, "package example.client; class Item {}\n");
            std::fs::create_dir_all(&runner).unwrap();
            std::fs::create_dir_all(dir.join("app/src/test/java")).unwrap();
            std::fs::create_dir_all(dir.join("app/src/generated")).unwrap();
            let dir = crate::canonicalize(&dir).unwrap();
            let runner = dir.join(tools).join("runner");
            let eff = Effective {
                dir: runner.clone(),
                properties: [("project.basedir".to_owned(), runner.display().to_string())]
                    .into_iter()
                    .collect(),
                source_dir: Some(
                    "${project.basedir}/../../app/src/main/java/example/client".into(),
                ),
                test_source_dir: Some("../../app/src/test/java".into()),
                extra_sources: vec![
                    "../../app/src/main/java/example/client".into(),
                    "../../app/src/generated".into(),
                ],
                extra_test_sources: vec!["../../app/src/late-test".into()],
                ..Effective::default()
            };
            let roots = source_roots(&eff);
            assert_eq!(
                roots
                    .iter()
                    .map(|r| (r.path.clone(), r.kind))
                    .collect::<Vec<_>>(),
                [
                    (
                        dir.join("app/src/main/java/example/client"),
                        SourceRootKind::Main
                    ),
                    (dir.join("app/src/test/java"), SourceRootKind::Test),
                    (dir.join("app/src/generated"), SourceRootKind::Main),
                    (dir.join("app/src/late-test"), SourceRootKind::Test),
                ],
                "{tools}"
            );
            let mut scan_roots = vec![dir.join("app/src/main/java"), roots[0].path.clone()];
            scan_roots.sort();
            let files = vfs::load_java_files(&scan_roots, &vfs::SourceEncodings::default());
            assert_eq!(files.len(), 1, "{tools}");
            assert_eq!(
                files[0].path,
                crate::canonicalize(&item).unwrap(),
                "{tools}"
            );
            std::fs::create_dir_all(dir.join("app/src/late-test")).unwrap();
            assert_eq!(source_roots(&eff)[3].path, dir.join("app/src/late-test"));
            // `<module>../app</module>`：模块目录里有 `..`，约定的和生成的源码目录也不带
            std::fs::create_dir_all(dir.join("app/target/generated-sources/api")).unwrap();
            let eff = Effective {
                dir: runner.join("../../app"),
                ..Effective::default()
            };
            assert_eq!(
                source_roots(&eff)
                    .iter()
                    .map(|root| root.path.as_path())
                    .collect::<Vec<_>>(),
                [
                    "src/main/java",
                    "src/test/java",
                    "target/generated-sources/api"
                ]
                .map(|path| dir.join("app").join(path))
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn source_ownership_and_encoding_agree_on_overlapping_roots() {
        use base_db::{
            ModuleId, ProjectGraph,
            SourceRootKind::{Generated, GeneratedTest, Main, Test},
        };

        let module = |dir: &str, encoding: &str, roots: &[(&str, SourceRootKind)]| {
            let mut module = crate::plain_graph(Path::new(dir)).modules.remove(0);
            module.encoding = Some(encoding.to_owned());
            module.source_roots = roots
                .iter()
                .map(|&(path, kind)| SourceRoot {
                    path: path.into(),
                    kind,
                })
                .collect();
            module
        };
        let graph = ProjectGraph {
            modules: vec![
                module(
                    "/workspace/runner",
                    "GBK",
                    &[
                        ("/workspace/app/src/example/client", Main),
                        ("/workspace/shared/java", Main),
                        ("/workspace/runner-only/java", Test),
                    ],
                ),
                module(
                    "/workspace/app",
                    "UTF-8",
                    &[
                        ("/workspace/app/src", Main),
                        ("/workspace/app/src/test", Test),
                        ("/workspace/app/src/generated", Generated),
                        ("/workspace/app/src/generated", Test),
                        ("/workspace/app/src/generated/tests", GeneratedTest),
                        ("/workspace/app/src/explicit", Main),
                        ("/workspace/app/src/explicit", GeneratedTest),
                    ],
                ),
                module(
                    "/workspace/app/src/nested",
                    "UTF-16LE",
                    &[("/workspace/app/src/nested/java", Main)],
                ),
                module(
                    "/workspace/other",
                    "Shift_JIS",
                    &[("/workspace/shared/java", Test)],
                ),
            ],
            ..ProjectGraph::default()
        };
        let encodings = vfs::SourceEncodings::new(graph.source_root_encodings());
        let index = graph.source_root_index();
        for (path, owner, kind) in [
            (
                "/workspace/app/src/example/client/Item.java",
                ModuleId(1),
                Main,
            ),
            ("/workspace/app/src/test/ItemTest.java", ModuleId(1), Test),
            (
                "/workspace/app/src/generated/Generated.java",
                ModuleId(1),
                Generated,
            ),
            (
                "/workspace/app/src/generated/tests/TestGenerated.java",
                ModuleId(1),
                GeneratedTest,
            ),
            (
                "/workspace/app/src/explicit/ExplicitMain.java",
                ModuleId(1),
                Main,
            ),
            (
                "/workspace/app/src/nested/java/Nested.java",
                ModuleId(2),
                Main,
            ),
            ("/workspace/shared/java/Shared.java", ModuleId(0), Main),
            (
                "/workspace/runner-only/java/External.java",
                ModuleId(0),
                Test,
            ),
        ] {
            let path = Path::new(path);
            let (module, root) = graph.source_root_of(path).unwrap();
            assert_eq!((module, root.kind), (owner, kind), "{}", path.display());
            assert_eq!(index.get(path), Some(&(owner, kind)), "{}", path.display());
            assert_eq!(
                encodings.for_path(path),
                graph
                    .module(owner)
                    .encoding
                    .as_deref()
                    .and_then(vfs::encoding_for_label),
                "{}",
                path.display()
            );
        }
    }
    #[test]
    fn missing_artifacts_are_downloadable() {
        let dir = temp_dir("fetch");
        let app_pom = dir.join("app/pom.xml");
        write(
            &app_pom,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>2</version></parent><artifactId>app</artifactId>\
             <repositories><repository><id>corp</id><url>https://repo.example/m2?a&amp;b</url></repository></repositories>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version><classifier>jdk8</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>fixtures</artifactId><version>1</version><type>test-jar</type></dependency>\
             </dependencies></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&app_pom, 0).unwrap();
        resolver.resolve_dependencies(&eff);
        let missing =
            |artifact: &str, version: &str, kind: &str, classifier: Option<&str>| MissingArtifact {
                group: "g".into(),
                artifact: artifact.into(),
                version: version.into(),
                kind: kind.into(),
                classifier: classifier.map(Into::into),
            };
        let mut found: Vec<MissingArtifact> = resolver.missing.iter().cloned().collect();
        found.sort_by(|a, b| a.artifact.cmp(&b.artifact));
        assert_eq!(
            found,
            vec![
                missing("fixtures", "1", "test-jar", None),
                missing("lib", "1", "jar", Some("jdk8")),
                missing("parent", "2", "pom", None),
            ]
        );

        let repositories = reactor_repositories(std::slice::from_ref(&app_pom));
        assert_eq!(
            repositories,
            vec![("corp".to_owned(), "https://repo.example/m2?a&b".to_owned())]
        );
        let groups = fetch_groups(&found);
        assert_eq!(groups.len(), 1);
        let pom = fetch_pom("fetch", &groups[0], &repositories);
        assert!(pom.contains("<url>https://repo.example/m2?a&amp;b</url>"));
        assert!(pom.contains(
            "<artifactId>lib</artifactId><version>1</version><type>jar</type><classifier>jdk8</classifier>"
        ));
        assert!(pom.contains("<artifactId>parent</artifactId><version>2</version><type>pom</type>"));
        assert_eq!(pom.matches("<artifactId>*</artifactId>").count(), 3);
        assert!(xml::parse(&pom).is_some());

        // 同一个构件的两个版本分到两组
        found.push(missing("lib", "2", "jar", Some("jdk8")));
        found.push(missing("lib", "3", "jar", None));
        let groups = fetch_groups(&found);
        let versions: Vec<Vec<&str>> = groups
            .iter()
            .map(|g| g.iter().map(|a| a.version.as_str()).collect())
            .collect();
        assert_eq!(versions, vec![vec!["1", "1", "2", "3"], vec!["2"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A type without a handler in Maven, such as the `exe` of `protoc`, is also the extension.
    #[test]
    fn unknown_types_are_their_own_extension() {
        let dir = temp_dir("own-extension");
        let app_pom = dir.join("app/pom.xml");
        let found = |kind: &str, classifier: &str, file: Option<&str>| {
            let version = dir.join("repo/g/tool/1");
            let _ = std::fs::remove_dir_all(&version);
            write(&version.join("tool-1.pom"), &pom("g", "tool", ""));
            if let Some(file) = file {
                write(&version.join(file), "");
            }
            let extra = format!("<type>{kind}</type>{classifier}");
            write(&app_pom, &pom("g", "app", &dep("tool", &extra)));
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&app_pom, 0).unwrap();
            let deps = resolver.resolve_dependencies(&eff);
            let is_library = |dep: &ResolvedDep| matches!(dep, ResolvedDep::Library { .. });
            (
                resolver.missing.is_empty(),
                deps.iter().filter(|dep| is_library(dep)).count(),
            )
        };
        let linux = "<classifier>linux</classifier>";
        assert_eq!(found("exe", linux, Some("tool-1-linux.exe")), (true, 0));
        assert_eq!(found("exe", "", Some("tool-1.exe")), (true, 0));
        // Not of another platform
        assert_eq!(found("exe", linux, Some("tool-1-osx.exe")), (false, 0));
        assert_eq!(found("jar", "", Some("tool-1.exe")), (false, 0));
        for kind in ["exe", "bundle", "ejb", "maven-plugin", "jar"] {
            assert_eq!(found(kind, "", Some("tool-1.jar")), (true, 1), "{kind}");
            assert_eq!(found(kind, "", None), (false, 0), "{kind}");
        }
        let tests = Some("tool-1-tests.jar");
        assert_eq!(found("test-jar", "", tests), (true, 1));
        assert_eq!(found("test-jar", "", Some("tool-1.jar")), (false, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Maven 3 keeps the last declaration at the first one's position, including
    // when another module depends on the module that declared it.
    #[test]
    fn repeated_module_dependency_uses_the_last_declaration() {
        let dir = temp_dir("repeated-module-dependency");
        let repo = dir.join("repo");
        install(&repo, "lib", &dep("helper", ""));
        install_version(&repo, "lib", "2", "");
        install(&repo, "helper", "");
        install(&repo, "other", "");
        let first = with_version(dep("lib", ""), "2");
        let core = dir.join("core/pom.xml");
        let app = dir.join("app/pom.xml");
        write(
            &core,
            &pom("g", "core", &(first + &dep("other", "") + &dep("lib", ""))),
        );
        write(&app, &pom("g", "app", &dep("core", "")));

        let (import, missing) = import_once(&[core, app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        assert_eq!(import.modules.len(), 2);
        for module in &import.modules {
            let libs: Vec<_> = module
                .dependencies
                .iter()
                .filter_map(|dep| match dep.target {
                    DependencyTarget::Library(id) if dep.scope == Scope::Compile => {
                        Some(import.libraries[id.0 as usize].name.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                libs,
                ["g:lib:1", "g:helper:1", "g:other:1"],
                "{}",
                module.name
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A POM dependency contributes its transitives, not the reactor module's Java sources.
    #[test]
    fn reactor_pom_dependencies_only_contribute_transitives() {
        let dir = temp_dir("reactor-pom-type");
        let repo = dir.join("repo");
        install(&repo, "helper", "");
        let core_pom = dir.join("core/pom.xml");
        write(&core_pom, &pom("g", "core", &dep("helper", "")));
        let app_pom = dir.join("app/pom.xml");
        let pom_dep = dep("core", "<type>pom</type>");
        for (extra, expected) in [
            ("".to_owned(), vec![]),
            (dep("core", ""), vec![false]),
            (dep("core", "<type>test-jar</type>"), vec![true]),
        ] {
            write(&app_pom, &pom("g", "app", &(pom_dep.clone() + &extra)));
            let mut resolver = resolver(repo.clone());
            resolver.index_reactor(&[core_pom.clone(), app_pom.clone()]);
            let eff = resolver.effective(&app_pom, 0).unwrap();
            let deps = resolver.resolve_dependencies(&eff);
            let modules: Vec<_> = deps
                .iter()
                .filter_map(|dep| match dep {
                    ResolvedDep::Module { pom, test_jar, .. } if pom == &core_pom => {
                        Some(*test_jar)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(modules, expected, "extra={extra}");
            assert_eq!(deps.iter().filter(|dep| matches!(dep,
                ResolvedDep::Library { name, scope: Scope::Compile, .. } if name == "g:helper:1"
            )).count(), 1, "extra={extra}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn maven_cli_pom_reactor_dependencies_do_not_add_module_sources() {
        let dir = temp_dir("listed-reactor-pom-type");
        let repo = dir.join("repo");
        install(&repo, "helper", "");
        let root = reactor(&dir, &dep("absent", ""));
        let app_pom = dir.join("app/pom.xml");
        let core_pom = dir.join("core/pom.xml");
        let helper = repo.join("g/helper/1/helper-1.jar");
        let mut poms = Vec::new();
        collect_reactor(&root, &mut poms);
        write(
            &app_pom,
            &pom(
                "g",
                "app",
                &(dep("core", "<type>pom</type>") + &dep("absent", "")),
            ),
        );
        let listing = format!(
            "   g:core:pom:1:compile:{}\n   g:helper:jar:1:compile:{}\n",
            core_pom.display(),
            helper.display()
        );
        let mut lists = DependencyLists::default();
        lists.insert(dir.join("app"), parse_dependency_list(&listing));
        let (import, _) = import_once(&poms, &repo, Some(&lists));
        let app = import.modules.iter().find(|m| m.name == "app").unwrap();
        assert_eq!(app.dependencies.len(), 1, "{:?}", app.dependencies);
        assert!(
            matches!(app.dependencies[0].target, DependencyTarget::Library(id)
            if import.libraries[id.0 as usize].jar == helper)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reactor_test_jar_dependency() {
        let dir = temp_dir("testjar");
        let core_pom = dir.join("core/pom.xml");
        write(&core_pom, &pom("g", "core", ""));
        let app_pom = dir.join("app/pom.xml");
        write(
            &app_pom,
            &pom(
                "g",
                "app",
                &(dep("core", "") + &dep("core", "<type>test-jar</type>")),
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        resolver.reactor.insert(
            Coord {
                group: "g".into(),
                artifact: "core".into(),
            },
            vec![ReactorArtifact {
                pom: core_pom.clone(),
                version: "1".into(),
            }],
        );
        let eff = resolver.effective(&app_pom, 0).unwrap();
        let modules: Vec<bool> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Module { pom, test_jar, .. } if pom == core_pom => Some(test_jar),
                _ => None,
            })
            .collect();
        assert_eq!(modules, vec![false, true]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reactor_tests_classifier_dependency() {
        let dir = temp_dir("testsclassifier");
        let kit_pom = dir.join("kit/pom.xml");
        write(&kit_pom, &pom("g", "kit", ""));
        let app_pom = dir.join("app/pom.xml");
        write(
            &app_pom,
            &pom(
                "g",
                "app",
                &dep("kit", "<classifier>tests</classifier><scope>test</scope>"),
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        resolver.reactor.insert(
            Coord {
                group: "g".into(),
                artifact: "kit".into(),
            },
            vec![ReactorArtifact {
                pom: kit_pom.clone(),
                version: "1".into(),
            }],
        );
        let eff = resolver.effective(&app_pom, 0).unwrap();
        let deps = resolver.resolve_dependencies(&eff);
        // `<classifier>tests</classifier>` 和 `<type>test-jar</type>` 一样是测试代码的 jar
        assert!(matches!(
            deps.as_slice(),
            [ResolvedDep::Module {
                test_jar: true,
                scope: Scope::Test,
                ..
            }]
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两个模块的 reactor：`app` 依赖 `core` 和 `deps` 里的构件。
    fn reactor(dir: &Path, deps: &str) -> PathBuf {
        let root = dir.join("pom.xml");
        write(
            &root,
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>core</module><module>app</module></modules></project>",
        );
        write(&dir.join("core/pom.xml"), &pom("g", "core", ""));
        write(
            &dir.join("app/pom.xml"),
            &pom("g", "app", &(dep("core", "") + deps)),
        );
        root
    }

    fn import_once(
        poms: &[PathBuf],
        repo: &Path,
        cli_lists: Option<&DependencyLists>,
    ) -> (MavenImport, FxHashSet<MissingArtifact>) {
        super::import_once(poms, repo, cli_lists, None)
    }

    /// 单独导入一个工程。
    fn import_with(
        root_pom: &Path,
        use_cli: bool,
        jdk_version: Option<&str>,
        setup: &ResolvedSetup,
    ) -> Option<MavenImport> {
        let root = MavenRoot {
            pom: root_pom.to_path_buf(),
            jdk_version: jdk_version.map(str::to_owned),
            use_cli,
            windows: Vec::new(),
        };
        super::import_with(&[root], setup).pop()?
    }

    fn maven_runs() -> usize {
        crate::maven_settings::MAVEN_RUNS.with(|runs| runs.get())
    }

    /// 代替 Maven：按 POM 所在的目录名答复单独运行；合并运行（临时 POM）时用 `combined`。
    /// 列表里的每一项是（模块目录，`dependency:list` 的内容），返回的是运行过的 POM 所在的目录名和标准输出。
    struct FakeMaven {
        runs: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    type Answer = (Vec<(PathBuf, String)>, String);

    impl FakeMaven {
        fn new(alone: Vec<(&'static str, Answer)>, combined: Answer) -> FakeMaven {
            let runs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let log = runs.clone();
            let stub = move |command: &std::process::Command| {
                let args: Vec<String> = command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect();
                if !args.contains(&"dependency:list".to_owned()) {
                    return String::new();
                }
                let pom = args.iter().skip_while(|arg| *arg != "-f").nth(1).unwrap();
                let text = std::fs::read_to_string(pom).unwrap();
                let name = Path::new(pom).parent().unwrap().file_name().unwrap();
                let name = name.to_string_lossy().into_owned();
                let (name, (lists, output)) = if text.contains("<artifactId>list</artifactId>") {
                    assert!(args.contains(&"-fn".to_owned()));
                    assert!(!args.contains(&"dependency:build-classpath".to_owned()));
                    let modules = text.matches("<module>").count();
                    for module in text.split("<module>").skip(1) {
                        let module = module.split("</module>").next().unwrap();
                        assert!(Path::new(pom).parent().unwrap().join(module).is_file());
                    }
                    let in_mvn = command.get_envs().any(|(name, _)| name == "MAVEN_BASEDIR");
                    let at = if in_mvn { " in .mvn" } else { "" };
                    (format!("combined {modules}{at}"), combined.clone())
                } else {
                    assert!(args.contains(&"dependency:build-classpath".to_owned()));
                    assert!(
                        args.contains(&format!("-Dmdep.outputFile={DEPENDENCY_CLASSPATH_FILE}"))
                    );
                    let answer = alone.iter().find(|(root, _)| *root == name);
                    let answer = answer.map(|(_, answer)| answer.clone());
                    (name, answer.unwrap_or_default())
                };
                log.borrow_mut().push(name);
                for (dir, list) in lists {
                    write(&dir.join(DEPENDENCY_LIST_FILE), &list);
                }
                output
            };
            crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = Some(Box::new(stub)));
            FakeMaven { runs }
        }

        /// 上次调用之后为解析依赖运行过的 POM。
        fn runs(&self) -> Vec<String> {
            self.runs.take()
        }
    }

    impl Drop for FakeMaven {
        fn drop(&mut self) {
            crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = None);
        }
    }

    /// Maven 3.9.16 在 `module` 找不到 `missing` 时的输出。
    fn not_found(module: &str, missing: &[&str]) -> String {
        let mut text = format!(
            "[ERROR] Failed to execute goal on project {module}: Could not resolve dependencies for project g:{module}:jar:1\n"
        );
        for artifact in missing {
            text += &format!(
                "[ERROR] dependency: g:{artifact}:jar:1 (compile)\n\
                 [ERROR] \tCould not find artifact g:{artifact}:jar:1 in central (https://repo.maven.apache.org/maven2)\n"
            );
        }
        text + "[ERROR] -> [Help 1]\n"
    }

    fn listed(repo: &Path, artifacts: &[&str]) -> String {
        let line = |artifact: &&str| {
            let (name, version) = artifact.split_once(':').unwrap();
            install_version(repo, name, version, "");
            let jar = repo.join(format!("g/{name}/{version}/{name}-{version}.jar"));
            format!("   g:{name}:jar:{version}:compile:{}\n", jar.display())
        };
        artifacts.iter().map(line).collect()
    }

    fn import_roots(dir: &Path, repo: &Path, roots: &[&str]) -> Vec<(String, Vec<String>)> {
        let roots: Vec<MavenRoot> = roots
            .iter()
            .map(|root| MavenRoot {
                pom: dir.join(root).join("pom.xml"),
                jdk_version: None,
                use_cli: true,
                windows: vec![(0, dir.to_path_buf())],
            })
            .collect();
        let setup = ResolvedSetup {
            repo: repo.to_path_buf(),
            settings: None,
            profiles: Vec::new(),
        };
        super::import_with(&roots, &setup)
            .into_iter()
            .flatten()
            .flat_map(|import| {
                let libraries = import.libraries;
                import.modules.into_iter().map(move |module| {
                    let names = module.dependencies.iter().map(|d| match d.target {
                        DependencyTarget::Library(id) => libraries[id.0 as usize].name.clone(),
                        other => format!("{other:?}"),
                    });
                    (module.name.clone(), names.collect())
                })
            })
            .collect()
    }

    /// 每个工程各自提示时，同一批缺件会出现好几次：合起来只有一条清单、一条失败的运行。
    #[test]
    fn missing_artifacts_and_failed_runs_are_one_message_each() {
        let dir = temp_dir("one-message");
        let repo = dir.join("repo");
        root(&dir, "base", "");
        root(&dir, "core", &needs(&dep("base", "")));
        root(&dir, "app", &needs(&(dep("base", "") + &dep("core", ""))));
        root(&dir, "solo", &needs(&dep("absent", "")));
        let output = not_found("core", &["base"]) + &not_found("app", &["base", "core"]);
        let solo = (Vec::new(), "[ERROR] offline\n".to_owned());
        let maven = FakeMaven::new(vec![("solo", solo)], (Vec::new(), output));
        let messages = || {
            let roots = ["app", "core", "base", "solo"].map(|root| MavenRoot {
                pom: dir.join(root).join("pom.xml"),
                jdk_version: None,
                use_cli: true,
                windows: vec![(0, dir.clone())],
            });
            let setup = ResolvedSetup {
                repo: repo.clone(),
                settings: None,
                profiles: Vec::new(),
            };
            let mut notes = MavenNotes::default();
            for import in super::import_with(&roots, &setup).into_iter().flatten() {
                assert!(import.messages.is_empty(), "{:?}", import.messages);
                notes.merge(import.notes);
            }
            notes.into_messages()
        };
        let first = messages();
        assert_eq!(
            first[0],
            "本地仓库里没有这 3 个依赖：\ng:base:1 (jar)\ng:core:1 (jar)\ng:absent:1 (jar)"
        );
        assert!(
            first[1].starts_with("调用 mvn 解析 app, core, solo 的依赖失败:\n"),
            "{}",
            first[1]
        );
        let reasons: Vec<&str> = first[1].split("Maven 报告的第一个错误：").skip(1).collect();
        // 合并运行的和单独运行的
        assert_eq!(reasons.len(), 2, "{}", first[1]);
        assert!(reasons[0].contains("project g:core:jar:1"), "{}", first[1]);
        assert!(reasons[0].ends_with("in central …\n"), "{}", first[1]);
        assert_eq!(reasons[1], "offline");
        assert_eq!(first.len(), 2);
        // 重新导入时沿用上次的结果，不再运行 Maven；那个错误可能已经改好了，不再重复
        maven.runs();
        let again = messages();
        assert_eq!(again[0], first[0]);
        assert_eq!(again[1], "调用 mvn 解析 app, core, solo 的依赖失败");
        assert!(maven.runs().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_lists_in_messages_are_shortened() {
        let names = |n: usize| (1..=n).map(|i| format!("g:a{i}:1 (jar)")).collect();
        let one = MavenNotes {
            missing: names(1),
            ..MavenNotes::default()
        };
        assert_eq!(one.into_messages(), ["本地仓库里没有 g:a1:1 (jar)"]);
        let many = MavenNotes {
            missing: names(14),
            failed: names(7),
            reasons: Vec::new(),
        };
        let messages = many.into_messages();
        assert!(messages[0].contains("14 个"), "{}", messages[0]);
        assert!(messages[0].ends_with("g:a10:1 (jar)\n……还有 4 个"));
        assert!(messages[1].contains("g:a5:1 (jar), ……还有 2 个 的依赖失败"));
    }

    fn root(dir: &Path, artifact: &str, body: &str) {
        let text = format!(
            "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>"
        );
        write(&dir.join(artifact).join("pom.xml"), &text);
    }

    fn needs(list: &str) -> String {
        format!("<dependencies>{list}</dependencies>")
    }

    fn raw_pom(artifact: &str, body: &str) -> String {
        format!("<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>")
    }

    /// 几个 BOM 导入同一个时，它缺的只记一次：否则每多一层就翻倍。
    #[test]
    fn shared_boms_report_what_they_miss_once() {
        let dir = temp_dir("shared-boms");
        let repo = dir.join("repo");
        let imports = |names: &[String]| {
            let import = |name: &String| dep(name, "<type>pom</type><scope>import</scope>");
            let list: String = names.iter().map(import).collect();
            format!(
                "<dependencyManagement><dependencies>{list}</dependencies></dependencyManagement>"
            )
        };
        let layer = |index: usize| ["a", "b"].map(|name| format!("{name}{index}"));
        for index in 0..6 {
            let next = match index {
                5 => vec!["gone".to_owned()],
                _ => layer(index + 1).to_vec(),
            };
            for name in layer(index) {
                write(
                    &repo.join(format!("g/{name}/1/{name}-1.pom")),
                    &raw_pom(&name, &imports(&next)),
                );
            }
        }
        let app = dir.join("app/pom.xml");
        write(&app, &raw_pom("app", &imports(&layer(0))));
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&app, 0).unwrap();
        assert_eq!(eff.missing_poms, ["g:gone:1 (pom)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 运行过之后：列出的依赖代替静态解析的结果，列出来但是不存在的 jar 仍然缺；没有列出的模块
    /// 带着失败的原因。
    #[test]
    fn what_maven_lists_decides_whether_a_module_is_incomplete() {
        let dir = temp_dir("incomplete-listed");
        let repo = dir.join("repo");
        let modules =
            "<packaging>pom</packaging><modules><module>fine</module><module>gone</module><module>failed</module></modules>";
        root(&dir, "agg", modules);
        let agg = dir.join("agg");
        for name in ["fine", "gone", "failed"] {
            root(&agg, name, &needs(&dep("absent", "")));
        }
        let list = |jar: &Path| {
            format!(
                "   g:absent:jar:1:compile:{}
",
                jar.display()
            )
        };
        let jar = dir.join("elsewhere/absent-1.jar");
        write(&jar, "");
        let lists = vec![
            (agg.join("fine"), list(&jar)),
            (agg.join("gone"), list(&dir.join("none.jar"))),
        ];
        let answer = (
            lists,
            "[ERROR] offline
"
            .to_owned(),
        );
        let _maven = FakeMaven::new(vec![("agg", answer)], Answer::default());
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&agg.join("pom.xml"), true, None, &setup).unwrap();
        let name = |module: ModuleId| import.modules[module.0 as usize].name.as_str();
        let incomplete = import.incomplete.iter();
        let incomplete: Vec<_> = incomplete
            .map(|missing| (name(missing.module), missing.name.as_str()))
            .collect();
        assert_eq!(incomplete, [("gone", "g:absent:1")]);
        let unresolved: Vec<_> = import
            .unresolved
            .iter()
            .map(|dep| name(dep.module))
            .collect();
        assert_eq!(unresolved, ["failed"]);
        let failure = import.failure.unwrap();
        assert!(failure.ends_with("offline"), "{failure}");
        assert!(import.unread_modules.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// issue #821：没有安装的兄弟工程让几个工程都解析不出依赖时，只运行一次 Maven 来确认；重新导入时
    /// 沿用结果。
    #[test]
    fn roots_that_miss_each_other_share_one_run() {
        let dir = temp_dir("together");
        let repo = dir.join("repo");
        root(&dir, "base", "");
        root(&dir, "core", &needs(&(dep("base", "") + &dep("extra", ""))));
        root(&dir, "app", &needs(&dep("core", "")));
        root(&dir, "web", &needs(&(dep("app", "") + &dep("core", ""))));
        listed(&repo, &["extra:1"]);
        // Maven 列出的依赖不用：它读得到别的工程的 POM
        let list = listed(&repo, &["unrelated:1"]);
        let output = not_found("core", &["base"])
            + &not_found("app", &["core"])
            + &not_found("web", &["app", "core"]);
        let maven = FakeMaven::new(Vec::new(), (vec![(dir.join("core"), list)], output));
        let roots = ["app", "core", "web", "base"];
        let imports = import_roots(&dir, &repo, &roots);
        assert_eq!(maven.runs(), ["combined 3"]);
        assert_eq!(imports[1].1, ["g:extra:1"]);
        assert_eq!(import_roots(&dir, &repo, &roots), imports);
        assert!(maven.runs().is_empty());
        // 缺的构件一样，但缺件的模块多了一个：没有为它问过 Maven
        let two =
            "<packaging>pom</packaging><modules><module>one</module><module>two</module></modules>";
        root(&dir, "agg", two);
        root(&dir.join("agg"), "one", &needs(&dep("core", "")));
        root(&dir.join("agg"), "two", "");
        let output = not_found("one", &["core"]) + &not_found("app", &["core"]);
        drop(maven);
        let maven = FakeMaven::new(Vec::new(), (Vec::new(), output));
        root(&dir, "app2", &needs(&dep("core", "")));
        import_roots(&dir, &repo, &["agg", "app2", "core"]);
        assert_eq!(maven.runs(), ["combined 2", "app2"]);
        root(&dir.join("agg"), "two", &needs(&dep("core", "")));
        import_roots(&dir, &repo, &["agg", "app2", "core"]);
        assert_eq!(maven.runs(), ["agg"]);
        // 只有一个工程时照旧在它自己的 POM 上运行
        root(&dir, "solo", &needs(&dep("core", "")));
        import_roots(&dir, &repo, &["solo"]);
        assert_eq!(maven.runs(), ["solo"]);
        // 都有 `.mvn` 时合并运行也用它；`.mvn` 不同的不放在一起，选项随目录变的单独运行
        for artifact in ["m1", "m2", "m3", "s1", "s2"] {
            let parent = if artifact < "s" { "mvn" } else { "settings" };
            root(&dir.join(parent), artifact, &needs(&dep("core", "")));
        }
        write(&dir.join("mvn/m3/.mvn/maven.config"), "");
        write(&dir.join("mvn/.mvn/maven.config"), "-Da=b\n-T4\n");
        write(&dir.join("settings/.mvn/maven.config"), "-ssettings.xml\n");
        import_roots(&dir, &repo, &["core", "mvn/m1", "mvn/m2", "mvn/m3"]);
        assert_eq!(maven.runs(), ["combined 2 in .mvn", "m1", "m2", "m3"]);
        import_roots(&dir, &repo, &["core", "settings/s1", "settings/s2"]);
        assert_eq!(maven.runs(), ["s1", "s2"]);
        // 下载缺件时用不到的代理
        root(&dir.join("proxy"), "p1", &needs(&dep("core", "")));
        root(&dir.join("proxy"), "p2", &needs(&dep("core", "")));
        write(
            &dir.join("proxy/.mvn/jvm.config"),
            "-Xmx1g -Dhttps.proxyHost=proxy",
        );
        import_roots(&dir, &repo, &["core", "proxy/p1", "proxy/p2"]);
        assert_eq!(maven.runs(), ["p1", "p2"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `other` 要 `lib:[2]`，工作区里只有 `lib:1`：Maven 选发布过的 2，没有失败，单独运行得到清单。
    #[test]
    fn root_with_a_range_that_picks_a_published_module_runs_alone() {
        let dir = temp_dir("together-range");
        let repo = dir.join("repo");
        root(&dir, "base", "");
        root(&dir, "lib", &needs(&dep("base", "")));
        root(&dir, "app", &needs(&(dep("lib", "") + &dep("other", ""))));
        let list = vec![(dir.join("app"), listed(&repo, &["lib:2", "other:1", "x:1"]))];
        let maven = FakeMaven::new(
            vec![("app", (list.clone(), String::new()))],
            (list, not_found("lib", &["base"])),
        );
        let imports = import_roots(&dir, &repo, &["app", "base", "lib"]);
        assert_eq!(maven.runs(), ["combined 2", "app"]);
        assert_eq!(imports[0].1, ["g:lib:2", "g:other:1", "g:x:1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有 `lib` 的仓库写在还没下载的父 POM 里：合并运行读的是工作区里 `lib` 的 POM，漏掉发布的 POM
    /// 带进来的 `x`。没有失败的不采信，单独重新运行。
    #[test]
    fn list_of_the_combined_run_is_not_used() {
        let dir = temp_dir("together-published");
        let repo = dir.join("repo");
        root(&dir, "base", "");
        root(&dir, "lib", &needs(&dep("base", "")));
        root(&dir, "app", &needs(&dep("lib", "")));
        root(&dir, "web", &needs(&dep("base", "")));
        let jar = |name: &str| {
            let jar = repo.join(format!("g/{name}/1/{name}-1.jar"));
            format!("   g:{name}:jar:1:compile:{}\n", jar.display())
        };
        let alone = vec![(dir.join("app"), jar("lib") + &jar("x"))];
        let maven = FakeMaven::new(
            vec![("app", (alone, String::new()))],
            (
                vec![(dir.join("app"), jar("lib"))],
                not_found("lib", &["base"]) + &not_found("web", &["base"]),
            ),
        );
        // 第一次单独运行时才下载
        let imports = import_roots(&dir, &repo, &["app", "lib", "web", "base"]);
        assert_eq!(maven.runs(), ["combined 3", "app"]);
        assert_eq!(imports[1].1.len() + imports[2].1.len(), 0);
        listed(&repo, &["x:1"]);
        write(&repo.join("g/lib/1/lib-1.jar"), "");
        let lists = DEPENDENCY_LIST_CACHE.lock().unwrap();
        let app = lists
            .iter()
            .find(|((pom, _), _)| *pom == dir.join("app/pom.xml"));
        let names: Vec<&str> = app.unwrap().1 .1[&dir.join("app")]
            .iter()
            .map(|dep| dep.artifact.as_str())
            .collect();
        assert_eq!(names, ["lib", "x"]);
        drop(lists);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 合并运行被拒绝（有 POM 读不了），或者失败的原因不是缺直接声明的、别的工程的模块：单独运行。
    #[test]
    fn roots_run_alone_when_the_combined_run_does_not_answer() {
        let rejected =
            "[ERROR] [ERROR] Some problems were encountered while processing the POMs:\n\
                        [ERROR] Non-resolvable import POM: Could not find artifact g:b:pom:1\n";
        let network = "[ERROR] Failed to execute goal on project a: Could not resolve dependencies for project g:a:jar:1\n\
                       [ERROR] dependency: g:b:jar:1 (compile)\n\
                       [ERROR] \tCould not transfer artifact g:b:jar:1 from/to central: timed out\n";
        let descriptor = "[ERROR] Failed to execute goal on project a: Could not resolve dependencies for project g:a:jar:1: \
                          Failed to collect dependencies at g:b:jar:1: Failed to read artifact descriptor for g:b:jar:1: \
                          Could not find artifact g:b:jar:1 -> [Help 1]\n";
        let tests_jar = not_found("a", &["b"]).replace("g:b:jar:1", "g:b:jar:tests:1");
        for (i, (output, runs)) in [
            (
                tests_jar + &not_found("b", &["base"]),
                vec!["combined 2", "a"],
            ),
            (rejected.to_owned(), vec!["combined 2", "a", "b"]),
            (
                network.to_owned() + &not_found("b", &["base"]),
                vec!["combined 2", "a"],
            ),
            (
                descriptor.to_owned() + &not_found("b", &["base"]),
                vec!["combined 2", "a"],
            ),
            // `far` 不是工作区的模块，`c` 不是 `a` 直接声明的
            (
                not_found("a", &["far", "c"]) + &not_found("b", &["base"]),
                vec!["combined 2", "a"],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = temp_dir(&format!("together-rejected-{i}"));
            let repo = dir.join("repo");
            root(&dir, "a", &needs(&(dep("b", "") + &dep("far", ""))));
            root(&dir, "base", "");
            root(&dir, "b", &needs(&dep("base", "")));
            root(&dir, "c", "");
            let answer = (
                vec![(dir.join("a"), listed(&repo, &["found:1"]))],
                String::new(),
            );
            let maven = FakeMaven::new(vec![("a", answer)], (Vec::new(), output));
            let imports = import_roots(&dir, &repo, &["a", "b", "c", "base"]);
            assert_eq!(maven.runs(), runs);
            assert_eq!(imports[0].1, ["g:found:1"]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 不是在等别的工程的模块、合并之后会被拒绝、或者结果会不同的工程，不放进合并运行。
    #[test]
    fn roots_that_need_other_roots_to_be_read_run_alone() {
        let bom = |artifact: &str| {
            format!(
                "<dependencyManagement><dependencies>{}</dependencies></dependencyManagement>",
                dep(artifact, "<type>pom</type><scope>import</scope>")
            )
        };
        let parent = "<parent><groupId>g</groupId><artifactId>shared</artifactId><version>1</version><relativePath/></parent>";
        let b = needs(&dep("b", ""));
        for (i, body) in [
            // 别的工程的父 POM、BOM，仓库里有没有都一样；哪里都没有的 BOM
            format!("{parent}{b}"),
            bom("shared") + &b,
            bom("nowhere") + &b,
            // 随运行 Maven 的 POM 变的目录
            format!(
                "<properties><top>${{maven.multiModuleProjectDirectory}}</top></properties>{b}"
            ),
            format!("<properties><top>${{session.topDirectory}}</top></properties>{b}"),
            format!("<properties><top>${{user.dir}}</top></properties>{b}"),
            // 单独运行时 Maven 还会去别的仓库找，写在 profile、父 POM 里的也一样
            format!("<repositories/>{b}"),
            format!("{}{b}", parent.replace("shared", "far-parent")),
            // 依赖别的工程发布过的模块；同一个工程里有两个坐标相同的模块；不是 jar
            needs(&(dep("b", "") + &dep("published", ""))),
            format!("<packaging>pom</packaging><modules><module>twin</module></modules>{b}"),
            needs(&dep("b", "<type>java-source</type>")),
            // 缺的不是别的工程的模块，单独运行时 Maven 也许能下载到
            needs(&dep("far", "")),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = temp_dir(&format!("together-excluded-{i}"));
            let repo = dir.join("repo");
            root(&dir, "a", &body);
            root(&dir, "base", "");
            root(&dir, "b", &needs(&dep("base", "")));
            root(&dir, "c", &needs(&dep("base", "")));
            root(&dir, "shared", "<packaging>pom</packaging>");
            root(&dir, "published", "");
            install_version(&repo, "published", "1", "");
            write(
                &repo.join("g/far-parent/1/far-parent-1.pom"),
                "<project><groupId>g</groupId><artifactId>far-parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><repositories/></project>",
            );
            write(
                &dir.join("a/twin/pom.xml"),
                "<project><groupId>g</groupId><artifactId>a</artifactId><version>2</version></project>",
            );
            let output = not_found("b", &["base"]) + &not_found("c", &["base"]);
            let maven = FakeMaven::new(Vec::new(), (Vec::new(), output));
            import_roots(&dir, &repo, &["a", "b", "c", "base", "shared", "published"]);
            assert_eq!(maven.runs(), ["a", "combined 2"], "{body}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The POM of another project is only used for a parent found nowhere else, and then Maven isn't
    /// run to download it.
    #[test]
    fn parent_of_another_project_is_the_last_choice() {
        let dir = temp_dir("other-parent-order");
        let repo = dir.join("repo");
        let manages = |version: &str| {
            format!(
                "<packaging>pom</packaging><dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                 <artifactId>lib</artifactId><version>{version}</version></dependency></dependencies></dependencyManagement>"
            )
        };
        let parent = |artifact: &str, relative: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>\
                 <relativePath>{relative}</relativePath></parent>"
            )
        };
        let lib =
            needs("<dependency><groupId>g</groupId><artifactId>lib</artifactId></dependency>");
        for version in ["1", "2"] {
            install_version(&repo, "lib", version, "");
        }
        // Copies with version 2 of the library in another project
        for name in ["relative", "reactor", "installed", "only", "far"] {
            root(&dir, &format!("others/{name}"), "");
            write(
                &dir.join(format!("others/{name}/pom.xml")),
                &format!(
                    "<project><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version>{}</project>",
                    manages("2")
                ),
            );
        }
        let app = |name: &str, body: &str| {
            write(
                &dir.join(name).join("pom.xml"),
                &format!("<project><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version>{body}</project>"),
            )
        };
        write(
            &dir.join("up/parent.xml"),
            &format!("<project><groupId>g</groupId><artifactId>relative</artifactId><version>1</version>{}</project>", manages("1")),
        );
        app(
            "a-relative",
            &(parent("relative", "../up/parent.xml") + &lib),
        );
        write(
            &dir.join("a-reactor/own/pom.xml"),
            &format!("<project><groupId>g</groupId><artifactId>reactor</artifactId><version>1</version>{}</project>", manages("1")),
        );
        write(
            &dir.join("a-reactor/app/pom.xml"),
            &format!(
                "<project>{}<artifactId>reactor-app</artifactId>{lib}</project>",
                parent("reactor", "")
            ),
        );
        app(
            "a-reactor",
            "<packaging>pom</packaging><modules><module>own</module><module>app</module></modules>",
        );
        install_version(&repo, "installed", "1", &manages("1"));
        app("a-installed", &(parent("installed", "") + &lib));
        app("a-only", &(parent("only", "") + &lib));
        // The parent of an installed library is not looked up in the projects
        install_version(&repo, "with-parent", "1", &(parent("far", "") + &lib));
        app("a-library", &needs(&dep("with-parent", "")));

        let runs = maven_runs();
        let roots = [
            "a-relative",
            "a-reactor",
            "a-installed",
            "a-only",
            "others/relative",
            "others/reactor",
            "others/installed",
            "others/only",
        ];
        let imported = import_roots(&dir, &repo, &roots);
        let libraries = |name: &str| {
            let found = imported.iter().find(|(module, _)| module == name);
            found.unwrap().1.clone()
        };
        assert_eq!(libraries("a-relative"), ["g:lib:1"]);
        assert_eq!(libraries("reactor-app"), ["g:lib:1"]);
        assert_eq!(libraries("a-installed"), ["g:lib:1"]);
        assert_eq!(libraries("a-only"), ["g:lib:2"]);
        assert_eq!(maven_runs(), runs);

        let _maven = FakeMaven::new(Vec::new(), (Vec::new(), String::new()));
        let imported = import_roots(&dir, &repo, &["a-library", "others/far"]);
        assert_eq!(imported[0].1, ["g:with-parent:1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A BOM of another project counts as it will be installed, and as the project that imports it says.
    #[test]
    fn bom_of_another_project_reads_as_installed() {
        let dir = temp_dir("other-bom-installed");
        let repo = dir.join("repo");
        let pom = |body: &str| format!("<packaging>pom</packaging>{body}");
        let managed = |artifact: &str, version: &str, more: &str| {
            format!(
                "<dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>{version}</version>{more}</dependency></dependencies></dependencyManagement>"
            )
        };
        let import = |artifact: &str, version: &str| {
            managed(artifact, version, "<type>pom</type><scope>import</scope>")
        };
        let project = |path: &str, body: &str| {
            write(
                &dir.join(path).join("pom.xml"),
                &format!("<project><groupId>g</groupId><artifactId>{path}</artifactId><version>1</version>{body}</project>"),
            )
        };
        let parent = |artifact: &str, path: &str| {
            format!("<parent><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{path}</parent>")
        };
        let flatten = |mode: &str| {
            format!("<build><plugins><plugin><artifactId>flatten-maven-plugin</artifactId>{mode}</plugin></plugins></build>")
        };
        let mode = |mode: &str| {
            flatten(&format!(
                "<configuration><flattenMode>{mode}</flattenMode></configuration>"
            ))
        };
        install_version(&repo, "lib", "1", "");
        install_version(&repo, "lib", "2", "");
        install_version(&repo, "uses-lib", "1", &needs(&dep("lib", "")));
        let uses = needs(&dep("uses-lib", ""));

        // flatten-maven-plugin installs a BOM without its parent, or without managed versions
        project("company", &pom(&managed("lib", "2", "")));
        let company = parent("company", "<relativePath>../company/pom.xml</relativePath>");
        let own = managed("other", "1", "");
        for (name, plugin) in [
            (
                "plain",
                "<!-- instead of flatten-maven-plugin -->".to_owned(),
            ),
            ("ci", mode("resolveCiFriendliesOnly")),
            ("bom", mode("bom")),
            ("oss", mode("oss")),
            ("default", flatten("")),
        ] {
            project(name, &(company.clone() + &pom(&own) + &plugin));
            project(&format!("app-{name}"), &(import(name, "1") + &uses));
        }
        project("alone", &(pom(&managed("lib", "2", "")) + &mode("bom")));
        project("app-alone", &(import("alone", "1") + &uses));
        // The project imports another version than its parent does
        project("old", &pom(&managed("lib", "2", "")));
        install_version(&repo, "old", "2", &pom(""));
        install_version(&repo, "imports-old", "1", &pom(&import("old", "1")));
        let inherits = parent("imports-old", "<relativePath/>") + &uses;
        project("app-again", &(inherits.clone() + &import("old", "2")));
        project("app-inherits", &inherits);

        let _maven = FakeMaven::new(Vec::new(), (Vec::new(), String::new()));
        let roots = [
            "app-plain",
            "app-ci",
            "app-bom",
            "app-oss",
            "app-default",
            "app-again",
            "app-inherits",
            "app-alone",
            "alone",
            "company",
            "plain",
            "ci",
            "bom",
            "oss",
            "default",
            "old",
        ];
        let lib = |version: &str| vec![format!("g:lib:{version}"), "g:uses-lib:1".to_owned()];
        for ((module, mut libraries), version) in import_roots(&dir, &repo, &roots)
            .into_iter()
            .zip(["2", "2", "1", "1", "1", "1", "2", "2"])
        {
            libraries.sort();
            assert_eq!(libraries, lib(version), "{module}");
        }

        // What the installed parent did not find by itself is not missing
        let runs = maven_runs();
        let roots = [
            "app-again",
            "app-inherits",
            "app-bom",
            "old",
            "bom",
            "company",
        ];
        let roots = roots.map(|root| MavenRoot {
            pom: dir.join(root).join("pom.xml"),
            jdk_version: None,
            use_cli: true,
            windows: vec![(0, dir.clone())],
        });
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        for import in super::import_with(&roots, &setup).into_iter().flatten() {
            assert!(import.incomplete.is_empty(), "{:?}", import.incomplete);
        }
        assert_eq!(maven_runs(), runs);
    }

    /// An imported BOM is looked for like a parent: the other projects are the last choice.
    #[test]
    fn bom_of_another_project_is_the_last_choice() {
        let dir = temp_dir("other-bom-order");
        let repo = dir.join("repo");
        let managed = |list: &str| {
            format!(
                "<dependencyManagement><dependencies>{list}</dependencies></dependencyManagement>"
            )
        };
        let lib = |version: &str| {
            managed(&format!(
                "<dependency><groupId>g</groupId><artifactId>lib</artifactId><version>{version}</version></dependency>"
            ))
        };
        let import = |artifact: &str, version: &str| {
            managed(&format!(
                "<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId><version>{version}</version>\
                 <type>pom</type><scope>import</scope></dependency>"
            ))
        };
        let project = |path: &str, artifact: &str, version: &str, body: &str| {
            write(
                &dir.join(path).join("pom.xml"),
                &format!("<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>{version}</version>{body}</project>"),
            )
        };
        let parent = |artifact: &str| {
            format!("<parent><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version><relativePath/></parent>")
        };
        let pom = "<packaging>pom</packaging>";
        let uses =
            needs("<dependency><groupId>g</groupId><artifactId>lib</artifactId></dependency>");
        for version in ["1", "2"] {
            install_version(&repo, "lib", version, "");
        }
        // Another repository has version 2 of the library in all of its BOMs
        for name in ["reactor", "installed", "only", "far"] {
            project(
                &format!("others/{name}"),
                name,
                "1",
                &(pom.to_owned() + &lib("2")),
            );
        }
        project(
            "others/chain",
            "chain",
            "1",
            &(pom.to_owned() + &import("only", "1")),
        );
        project(
            "others/build",
            "build",
            "${revision}",
            "<packaging>pom</packaging><properties><revision>3</revision></properties><modules><module>bom</module></modules>",
        );
        write(
            &dir.join("others/build/bom/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>build</artifactId><version>${{revision}}</version></parent>\
                 <artifactId>revision</artifactId>{pom}{}</project>",
                lib("2")
            ),
        );
        project(
            "others/first",
            "first",
            "1",
            &(pom.to_owned() + &import("second", "1")),
        );
        project(
            "others/second",
            "second",
            "1",
            &(pom.to_owned() + &import("first", "1") + &uses),
        );

        project(
            "reactor",
            "a",
            "1",
            &format!("{pom}<modules><module>bom</module><module>app</module></modules>"),
        );
        project("reactor/bom", "reactor", "1", &(pom.to_owned() + &lib("1")));
        project(
            "reactor/app",
            "a-reactor",
            "1",
            &(import("reactor", "1") + &uses),
        );
        install_version(&repo, "installed", "1", &(pom.to_owned() + &lib("1")));
        project(
            "a-installed",
            "a-installed",
            "1",
            &(import("installed", "1") + &uses),
        );
        project("a-only", "a-only", "1", &(import("only", "1") + &uses));
        project(
            "a-property",
            "a-property",
            "1",
            &format!(
                "<properties><bom>1</bom></properties>{}{uses}",
                import("only", "${bom}")
            ),
        );
        project("a-chain", "a-chain", "1", &(import("chain", "1") + &uses));
        project(
            "a-revision",
            "a-revision",
            "1",
            &(import("revision", "3") + &uses),
        );
        // The parent imports it: installed, or a parent of another project
        install_version(
            &repo,
            "importing",
            "1",
            &(pom.to_owned() + &import("only", "1")),
        );
        // An installed POM that only names another one: Maven does not look further either
        let moved = "<distributionManagement><relocation><artifactId>only</artifactId></relocation></distributionManagement>";
        install_version(&repo, "moved", "1", &(pom.to_owned() + moved));
        project("b-moved", "b-moved", "1", &(import("moved", "1") + &uses));
        project("a-parent", "a-parent", "1", &(parent("importing") + &uses));
        project(
            "others/open",
            "open",
            "1",
            &(pom.to_owned() + &import("only", "1")),
        );
        project("a-open", "a-open", "1", &(parent("open") + &uses));

        let runs = maven_runs();
        let others = [
            "others/reactor",
            "others/installed",
            "others/only",
            "others/chain",
            "others/build",
            "others/open",
        ];
        let apps = [
            ("reactor", "a-reactor", "g:lib:1"),
            ("a-installed", "a-installed", "g:lib:1"),
            ("a-only", "a-only", "g:lib:2"),
            ("a-property", "a-property", "g:lib:2"),
            ("a-chain", "a-chain", "g:lib:2"),
            ("a-revision", "a-revision", "g:lib:2"),
            ("a-parent", "a-parent", "g:lib:2"),
            ("a-open", "a-open", "g:lib:2"),
        ];
        let roots: Vec<&str> = apps.iter().map(|(root, ..)| *root).chain(others).collect();
        let imported = import_roots(&dir, &repo, &roots);
        for (_, module, expected) in apps {
            let found = imported.iter().find(|(name, _)| name == module);
            assert_eq!(found.unwrap().1, [expected], "{module}");
        }
        assert_eq!(maven_runs(), runs);

        // Another version, two copies, a cycle, and the BOM of an installed library
        let _maven = FakeMaven::new(Vec::new(), (Vec::new(), String::new()));
        project(
            "b-version",
            "b-version",
            "1",
            &(import("only", "2") + &uses),
        );
        project(
            "b-revision",
            "b-revision",
            "1",
            &(import("revision", "1") + &uses),
        );
        project("b-copies", "b-copies", "1", &(import("far", "1") + &uses));
        project("others/far-copy", "far", "1", &(pom.to_owned() + &lib("1")));
        project("b-cycle", "b-cycle", "1", &(import("first", "1") + &uses));
        install_version(&repo, "with-bom", "1", &(import("only", "1") + &uses));
        project("b-library", "b-library", "1", &needs(&dep("with-bom", "")));
        // The property set for one project says nothing about the version of another one
        project(
            "b-config",
            "b-config",
            "1",
            &(import("revision", "1") + &uses),
        );
        write(&dir.join("b-config/.mvn/maven.config"), "-Drevision=1");
        let configured = pom.to_owned() + "<properties><revision>3</revision></properties>";
        project(
            "others/set",
            "set",
            "${revision}",
            &(configured + &lib("2")),
        );
        write(&dir.join("others/set/.mvn/maven.config"), "-Drevision=4");
        project("b-set", "b-set", "1", &(import("set", "3") + &uses));
        let roots = [
            "b-moved",
            "b-config",
            "b-set",
            "b-version",
            "b-revision",
            "b-copies",
            "b-cycle",
            "b-library",
            "others/only",
            "others/build",
            "others/far",
            "others/far-copy",
            "others/first",
            "others/second",
            "others/set",
        ];
        let imported = import_roots(&dir, &repo, &roots);
        for (module, libraries) in &imported[..7] {
            assert!(libraries.is_empty(), "{module}: {libraries:?}");
        }
        assert_eq!(imported[7].1, ["g:with-bom:1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Several projects are read before the first is resolved: each keeps its own JDK, properties
    /// and profiles.
    #[test]
    fn projects_keep_their_own_settings() {
        let dir = temp_dir("own-settings");
        let setup = ResolvedSetup {
            repo: dir.join("repo"),
            settings: None,
            profiles: Vec::new(),
        };
        for (name, config) in [
            ("a", "-Drelease=11 -Pextra"),
            ("b", "-Drelease=17"),
            ("c", ""),
        ] {
            root(
                &dir,
                name,
                "<packaging>pom</packaging><properties><release>8</release>\
                 <maven.compiler.release>${release}</maven.compiler.release></properties>\
                 <profiles><profile><id>extra</id><modules><module>extra</module></modules></profile>\
                 <profile><activation><jdk>21</jdk></activation><modules><module>new</module></modules></profile></profiles>",
            );
            write(&dir.join(name).join(".mvn/maven.config"), config);
            for module in ["extra", "new"] {
                write(
                    &dir.join(name).join(module).join("pom.xml"),
                    &format!(
                        "<project><parent><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version></parent>\
                         <artifactId>{name}-{module}</artifactId></project>"
                    ),
                );
            }
        }
        let root = |name: &str, jdk: &str| MavenRoot {
            pom: dir.join(name).join("pom.xml"),
            jdk_version: Some(jdk.to_owned()),
            use_cli: false,
            windows: vec![(0, dir.clone())],
        };
        let modules = |import: Option<MavenImport>| -> Vec<(String, Option<u32>)> {
            let modules = import.unwrap().modules.into_iter();
            modules.map(|m| (m.name, m.language_level)).collect()
        };
        let roots = [
            root("a", "17.0.1"),
            root("b", "21.0.1"),
            root("c", "17.0.1"),
        ];
        let together: Vec<_> = super::import_with(&roots, &setup)
            .into_iter()
            .map(modules)
            .collect();
        let level = |name: &str, level| (name.to_owned(), Some(level));
        assert_eq!(
            together,
            [
                vec![level("a", 11), level("a-extra", 11)],
                vec![level("b", 17), level("b-new", 17)],
                vec![level("c", 8)],
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the inherited POM declares is kept when Maven, which doesn't find it, can't list the
    /// dependencies either.
    #[test]
    fn parent_of_another_project_beside_a_missing_module() {
        let dir = temp_dir("other-parent-missing");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        root(
            &dir,
            "shared",
            &format!("<packaging>pom</packaging>{}", needs(&dep("lib", ""))),
        );
        root(&dir, "b", "");
        write(
            &dir.join("a/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>shared</artifactId><version>1</version><relativePath/></parent>\
                 <artifactId>a</artifactId>{}</project>",
                needs(&dep("b", ""))
            ),
        );
        let maven = FakeMaven::new(Vec::new(), (Vec::new(), String::new()));
        let imported = import_roots(&dir, &repo, &["a", "b", "shared"]);
        assert_eq!(imported[0], ("a".to_owned(), vec!["g:lib:1".to_owned()]));
        assert_eq!(maven.runs(), ["a"]);
        import_roots(&dir, &repo, &["a", "b", "shared"]);
        assert!(maven.runs().is_empty());
        // Once the parent is installed, Maven may list them
        install(&repo, "shared", "<packaging>pom</packaging>");
        import_roots(&dir, &repo, &["a", "b", "shared"]);
        assert_eq!(maven.runs(), ["a"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个工程在另一个的 `<modules>`（也可以是 profile 里的）里：只列一次，结果两个都用。
    /// 只有一部分模块相同的单独运行。
    #[test]
    fn nested_roots_are_listed_once() {
        let dir = temp_dir("together-nested");
        let repo = dir.join("repo");
        root(
            &dir,
            "agg",
            "<packaging>pom</packaging><modules><module>one</module></modules><profiles><profile><id>p</id>\
             <activation><activeByDefault>true</activeByDefault></activation>\
             <modules><module>two</module></modules></profile></profiles>",
        );
        for module in ["one", "two"] {
            root(&dir.join("agg"), module, &needs(&dep("b", "")));
        }
        root(
            &dir,
            "part",
            "<packaging>pom</packaging><modules><module>../agg/one</module></modules>",
        );
        root(&dir, "base", "");
        root(&dir, "b", &needs(&dep("base", "")));
        let output =
            not_found("one", &["b"]) + &not_found("two", &["b"]) + &not_found("b", &["base"]);
        let maven = FakeMaven::new(Vec::new(), (Vec::new(), output));
        import_roots(&dir, &repo, &["agg/two", "agg", "part", "b", "base"]);
        assert_eq!(maven.runs(), ["combined 2", "part"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_artifacts_in_the_output_of_older_maven() {
        let output = "[ERROR] Failed to execute goal on project a: Could not resolve dependencies for project g:a:jar:1: \
                      The following artifacts could not be resolved: g:b:jar:1, g:c:jar:1: \
                      Could not find artifact g:b:jar:1 in central (https://repo.maven.apache.org/maven2) -> [Help 1]\n\
                      [ERROR] Failed to execute goal on project b: Could not resolve dependencies for project g:b:jar:1: \
                      Failure to find g:c:jar:1 in https://repo.maven.apache.org/maven2 was cached in the local repository -> [Help 1]\n\
                      [ERROR] Failed to execute goal on project c: Could not resolve dependencies for project g:c:jar:1: \
                      g:d:jar:1 was not found in https://repo.maven.apache.org/maven2 during a previous attempt. -> [Help 1]\n\
                      [ERROR] Failed to execute goal org.apache.maven.plugins:maven-dependency-plugin:3.7.0:list on project d: broken\n";
        let missing = missing_in_output(output);
        assert_eq!(missing.len(), 3);
        assert!(missing["g:a"].contains("g:b:jar:1"));
        assert!(missing["g:b"].contains("g:c:jar:1"));
        assert!(missing["g:c"].contains("g:d:jar:1"));
    }

    /// 依赖模块的 optional 依赖和依赖模块时排除掉的依赖不在运行时类路径上
    /// （mall-search 排除 mall-mbg 带来的 redis；pig 的公共模块把 webflux 声明成 optional）。
    #[test]
    fn runtime_class_path_keeps_exclusions_and_optional_dependencies_of_modules() {
        let dir = temp_dir("module-exclusions");
        let repo = dir.join("repo");
        for lib in ["kept", "excluded", "opt"] {
            install(&repo, lib, "");
        }
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>core</module><module>app</module>\
             </modules></project>",
        );
        write(
            &dir.join("core/pom.xml"),
            &pom(
                "g",
                "core",
                &(dep("kept", "")
                    + &dep("excluded", "")
                    + &dep("opt", "<optional>true</optional>")),
            ),
        );
        write(
            &dir.join("app/pom.xml"),
            &pom(
                "g",
                "app",
                &dep(
                    "core",
                    "<exclusions><exclusion><groupId>g</groupId>\
                     <artifactId>excluded</artifactId></exclusion></exclusions>",
                ),
            ),
        );
        for module in ["app", "core"] {
            std::fs::create_dir_all(dir.join(module).join("target/classes")).unwrap();
        }
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&dir.join("pom.xml"), false, None, &setup).unwrap();
        let graph = base_db::ProjectGraph {
            rules: Default::default(),
            modules: import.modules,
            libraries: import.libraries,
            jdk: None,
        };
        let id = |name: &str| {
            ModuleId(graph.modules.iter().position(|m| m.name == name).unwrap() as u32)
        };
        // `<模块>/target/classes` 和 `g/<库>/1/<库>-1.jar` 都取倒数第三级的名字
        let names = |module: &str| -> Vec<String> {
            crate::runtime_class_path(&graph, id(module), false)
                .entries
                .iter()
                .map(|p| {
                    let parent = p.parent().unwrap().parent().unwrap();
                    parent.file_name().unwrap().to_string_lossy().into_owned()
                })
                .collect()
        };
        assert_eq!(names("app"), ["app", "core", "kept"]);
        assert_eq!(names("core"), ["core", "kept", "excluded", "opt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `.mvn/maven.config` 里的 `-D` 和命令行一样：覆盖 POM 里的同名属性、补上 POM 没定义的属性，
    /// 也能激活按属性激活的 profile
    #[test]
    fn maven_config_defines_user_properties() {
        let dir = temp_dir("maven-config");
        let repo = dir.join("repo");
        install_version(&repo, "versioned", "2.0", "");
        install_version(
            &repo,
            "lib",
            "1",
            "<properties><own.version>1</own.version></properties><dependencies>\
             <dependency><groupId>g</groupId><artifactId>own</artifactId>\
             <version>${own.version}</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>filled</artifactId>\
             <version>${lib.version}</version></dependency></dependencies>",
        );
        install(&repo, "own", "");
        install(&repo, "filled", "");
        install_version(
            &repo,
            "bom",
            "1",
            "<packaging>pom</packaging><properties><managed.version>1</managed.version>\
             </properties><dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>managed</artifactId><version>${managed.version}</version>\
             </dependency></dependencies></dependencyManagement>",
        );
        install_version(&repo, "managed", "2", "");
        install(&repo, "extra", "");
        install(&repo, "fallback", "");
        write(
            &dir.join(".mvn/maven.config"),
            "-Drevision=2.0\n-Dlib.version=1 -D with.extra --define=skip=true -Down.version=2\n-Dmanaged.version=2\n",
        );
        let module = dir.join("app");
        write(
            &module.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>app</artifactId>\
             <version>${revision}</version>\
             <properties><revision>0-SNAPSHOT</revision></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>bom</artifactId><version>1</version><type>pom</type>\
             <scope>import</scope></dependency></dependencies></dependencyManagement>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>managed</artifactId></dependency>\
             <dependency><groupId>g</groupId><artifactId>versioned</artifactId>\
             <version>${project.version}</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>${lib.version}</version></dependency>\
             </dependencies><profiles>\
             <profile><id>extra</id><activation><property><name>with.extra</name></property>\
             </activation><dependencies><dependency><groupId>g</groupId>\
             <artifactId>extra</artifactId><version>1</version></dependency></dependencies></profile>\
             <profile><id>fallback</id><activation><property><name>!skip</name></property>\
             </activation><dependencies><dependency><groupId>g</groupId>\
             <artifactId>fallback</artifactId><version>1</version></dependency></dependencies></profile>\
             </profiles></project>",
        );
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&module.join("pom.xml"), false, None, &setup).unwrap();
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        // 导入的 BOM 里的 `managed.version` 被覆盖；依赖的 POM 自己定义的 `own.version` 不被覆盖，
        // 没定义的 `lib.version` 用用户属性
        assert_eq!(
            names,
            [
                "g:managed:2",
                "g:versioned:2.0",
                "g:lib:1",
                "g:own:1",
                "g:filled:1",
                "g:extra:1"
            ]
        );
        assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `.mvn/maven.config` 里的 `-P` 和命令行一样：激活 reactor 模块和父 POM 里同 id 的 profile，
    /// 同一个 POM 的 `activeByDefault` 随之失效；`!id` 停用的 profile 激活条件满足也不生效。
    /// 导入的 BOM 和依赖的 POM 里同 id 的 profile 不受影响
    #[test]
    fn maven_config_activates_profiles() {
        let dir = temp_dir("maven-config-profiles");
        let repo = dir.join("repo");
        let profile = |id: &str, activation: &str, body: &str| {
            format!("<profile><id>{id}</id>{activation}{body}</profile>")
        };
        let deps = |artifact: &str, version: &str| {
            format!(
                "<dependencies><dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>{version}</version></dependency></dependencies>"
            )
        };
        for artifact in [
            "from-module",
            "from-parent",
            "by-default",
            "conditional",
            "hidden",
        ] {
            install(&repo, artifact, "");
        }
        install_version(&repo, "managed", "1", "");
        install_version(&repo, "managed", "2", "");
        install_version(
            &repo,
            "bom",
            "1",
            &format!(
                "<packaging>pom</packaging><dependencyManagement>{}</dependencyManagement>\
                 <profiles>{}</profiles>",
                deps("managed", "1"),
                profile(
                    "dev",
                    "",
                    &format!(
                        "<dependencyManagement>{}</dependencyManagement>",
                        deps("managed", "2")
                    )
                ),
            ),
        );
        install_version(
            &repo,
            "lib",
            "1",
            &format!(
                "<profiles>{}</profiles>",
                profile("dev", "", &deps("hidden", "1"))
            ),
        );
        write(
            &dir.join(".mvn/maven.config"),
            "-P dev,!cond\n--activate-profiles=-other\n",
        );
        write(
            &dir.join("pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><modules><module>app</module></modules>\
                 <profiles>{}</profiles></project>",
                profile("dev", "", &deps("from-parent", "1")),
            ),
        );
        let always = "<activation><property><name>!undefined</name></property></activation>";
        write(
            &dir.join("app/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent><artifactId>app</artifactId>\
                 <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                 <artifactId>bom</artifactId><version>1</version><type>pom</type>\
                 <scope>import</scope></dependency></dependencies></dependencyManagement>\
                 <dependencies><dependency><groupId>g</groupId><artifactId>managed</artifactId>\
                 </dependency><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                 <version>1</version></dependency></dependencies><profiles>{}{}{}{}</profiles>\
                 </project>",
                profile("dev", "", &deps("from-module", "1")),
                profile(
                    "default",
                    "<activation><activeByDefault>true</activeByDefault></activation>",
                    &deps("by-default", "1")
                ),
                profile("cond", always, &deps("conditional", "1")),
                profile("other", always, &deps("conditional", "1")),
            ),
        );
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&dir.join("app/pom.xml"), false, None, &setup).unwrap();
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "g:managed:1",
                "g:lib:1",
                "g:from-module:1",
                "g:from-parent:1"
            ]
        );
        assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);

        // 设置里选的 profile 排在 maven.config 后面：停用了 `dev`，激活了 `cond`
        let setup = ResolvedSetup {
            profiles: vec!["!dev".to_owned(), "cond".to_owned()],
            ..setup
        };
        let import = import_with(&dir.join("app/pom.xml"), false, None, &setup).unwrap();
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["g:managed:1", "g:lib:1", "g:conditional:1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用户级和全局 `settings.xml` 的 `<activeProfiles>` 取并集，和 `-P` 一样激活 reactor 模块和父 POM 里
    /// 同 id 的 profile（包括 profile 里的 `<modules>`）；`-P !id` 优先
    #[test]
    fn settings_activate_profiles() {
        let dir = temp_dir("settings-profiles");
        let repo = dir.join("repo");
        let profile = |id: &str, activation: &str, artifact: &str| {
            format!(
                "<profile><id>{id}</id>{activation}<dependencies>{}</dependencies></profile>",
                dep(artifact, "")
            )
        };
        for artifact in ["user", "global", "off", "by-default"] {
            install(&repo, artifact, "");
        }
        let user = dir.join("home/.m2/settings.xml");
        let global = dir.join("maven/conf/settings.xml");
        write(
            &user,
            "<settings><activeProfiles><activeProfile>user</activeProfile>\
             <activeProfile>off</activeProfile></activeProfiles></settings>",
        );
        write(
            &global,
            "<settings><activeProfiles><activeProfile>global</activeProfile></activeProfiles></settings>",
        );
        let root = dir.join("w/pom.xml");
        write(
            &root,
            &format!(
                "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><profiles>{}{}\
                 <profile><id>global</id><modules><module>app</module></modules></profile>\
                 </profiles></project>",
                profile("user", "", "user"),
                profile("off", "", "off"),
            ),
        );
        write(
            &dir.join("w/app/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent><artifactId>app</artifactId><profiles>{}{}</profiles>\
                 </project>",
                profile("global", "", "global"),
                profile(
                    "default",
                    "<activation><activeByDefault>true</activeByDefault></activation>",
                    "by-default"
                ),
            ),
        );
        write(&dir.join("w/.mvn/maven.config"), "-P!off\n");
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let import = || {
            let import = import_with(&root, false, None, &setup).unwrap();
            assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);
            let names: Vec<String> = import.libraries.iter().map(|l| l.name.clone()).collect();
            (import.modules.len(), names)
        };
        assert_eq!(import(), (1, vec![]));
        crate::maven_settings::PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        assert_eq!(
            import(),
            (2, vec!["g:user:1".to_owned(), "g:global:1".to_owned()])
        );
        assert_eq!(reactor_module_dirs(&dir.join("w")).len(), 2);
        // 按路径比较：Windows 上分隔符的写法可能不同
        let sources: Vec<(String, PathBuf)> = set_user_properties(&root, &[])
            .0
            .into_iter()
            .map(|(id, source)| (id, source.into()))
            .collect();
        assert_eq!(
            sources,
            [("user".to_owned(), user), ("global".to_owned(), global)]
        );
        // 设置里选的 profile 和 `mvn -P` 一样：停用 `settings.xml` 激活的 `user`，再激活 `default`
        let selected = ResolvedSetup {
            repo: setup.repo.clone(),
            settings: None,
            profiles: vec!["!user".to_owned(), "default".to_owned()],
        };
        let with_selected = import_with(&root, false, None, &selected).unwrap();
        let names: Vec<&str> = with_selected
            .libraries
            .iter()
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(names, ["g:global:1", "g:by-default:1"]);
        let sources = set_user_properties(&root, &selected.profiles).0;
        assert_eq!(
            sources[0],
            ("default".to_owned(), "maven.profiles".to_owned())
        );
        assert_eq!(sources[1].0, "global");
        assert_eq!(sources.len(), 2);
        // 只跟着自己的 `java-analyzer.toml`：旁边的工程仍用用户级的设置
        write(&dir.join("w/other.xml"), "<settings/>");
        write(
            &dir.join("w/java-analyzer.toml"),
            "[maven]\nsettings = \"other.xml\"\n",
        );
        assert_eq!(import(), (2, vec!["g:global:1".to_owned()]));
        write(
            &dir.join("v/pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>v</artifactId><version>1</version>\
                 <profiles>{}</profiles></project>",
                profile("user", "", "user")
            ),
        );
        let beside = import_with(&dir.join("v/pom.xml"), false, None, &setup).unwrap();
        assert_eq!(beside.libraries.len(), 1);
        crate::maven_settings::PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Properties of the profiles defined in `settings.xml`. The versions are those that
    /// `mvn dependency:tree` of Maven 3.10.3 lists for the same files and options.
    #[test]
    fn settings_profile_properties() {
        let dir = temp_dir("settings-properties");
        let repo = dir.join("repo");
        for artifact in [
            "own",
            "inherited",
            "over",
            "by-default",
            "managed",
            "flagged",
        ] {
            for version in ["1", "2", "3", "4", "5"] {
                install_version(&repo, artifact, version, "");
            }
        }
        // An imported BOM doesn't see the settings
        install_version(
            &repo,
            "bom",
            "1",
            &format!(
                "<properties><own.v>4</own.v></properties><dependencyManagement><dependencies>{}\
                 </dependencies></dependencyManagement>",
                with_version(dep("managed", ""), "${own.v}")
            ),
        );
        let root = dir.join("w/pom.xml");
        write(
            &root,
            &format!(
                "<project><groupId>g</groupId><artifactId>top</artifactId><version>1</version>\
                 <packaging>pom</packaging><properties><own.v>1</own.v><inherited.v>1</inherited.v>\
                 <over.v>1</over.v><default.v>1</default.v></properties>\
                 <modules><module>app</module><module>user</module></modules>\
                 <dependencyManagement><dependencies>{}</dependencies></dependencyManagement></project>",
                dep("bom", "<type>pom</type><scope>import</scope>")
            ),
        );
        let parent = "<parent><groupId>g</groupId><artifactId>top</artifactId>\
                      <version>1</version></parent>";
        write(
            &dir.join("w/app/pom.xml"),
            &format!(
                "<project>{parent}<artifactId>app</artifactId><properties><own.v>3</own.v></properties>\
                 <dependencies>{}{}{}{}{}</dependencies><profiles><profile><id>f</id><activation>\
                 <property><name>flag</name><value>on</value></property></activation>\
                 <dependencies>{}</dependencies></profile></profiles></project>",
                with_version(dep("own", ""), "${own.v}"),
                with_version(dep("inherited", ""), "${inherited.v}"),
                with_version(dep("over", ""), "${over.v}"),
                with_version(dep("by-default", ""), "${default.v}"),
                "<dependency><groupId>g</groupId><artifactId>managed</artifactId></dependency>",
                dep("flagged", ""),
            ),
        );
        write(
            &dir.join("w/user/pom.xml"),
            &format!(
                "<project>{parent}<artifactId>user</artifactId><dependencies>{}</dependencies></project>",
                dep("app", "")
            ),
        );

        let profile = |id: &str, activation: &str, properties: &str| {
            format!(
                "<profile><id>{id}</id><activation>{activation}</activation>\
                 <properties>{properties}</properties></profile>"
            )
        };
        let settings = |profiles: &[String], active: &[&str]| {
            let active: String = active
                .iter()
                .map(|id| format!("<activeProfile>{id}</activeProfile>"))
                .collect();
            format!(
                "<settings><profiles>{}</profiles><activeProfiles>{active}</activeProfiles></settings>",
                profiles.concat()
            )
        };
        let by_default = profile(
            "d",
            "<activeByDefault>true</activeByDefault>",
            "<default.v>2</default.v>",
        );
        let corp = "<own.v>2</own.v><inherited.v>2</inherited.v><over.v>2</over.v><flag>on</flag>";
        let listed = settings(
            &[
                profile("corp", "", corp),
                profile("second", "", "<inherited.v>4</inherited.v>"),
                by_default.clone(),
            ],
            &["second", "corp"],
        );
        let only_default = settings(std::slice::from_ref(&by_default), &[]);
        let jdk = settings(
            &[
                by_default,
                profile("j", "<jdk>[1.8,)</jdk>", "<own.v>5</own.v>"),
            ],
            &[],
        );
        let inactive = settings(
            &[profile(
                "corp",
                "",
                "<own.v>5</own.v><inherited.v>5</inherited.v>",
            )],
            &[],
        );
        let global = settings(
            &[
                profile("corp", "", "<own.v>5</own.v><default.v>5</default.v>"),
                profile("second", "", "<inherited.v>5</inherited.v>"),
                profile("gl", "", "<over.v>4</over.v><inherited.v>3</inherited.v>"),
            ],
            &["gl"],
        );
        let env = settings(
            &[
                profile(
                    "e",
                    "<property><name>env.PATH</name></property>",
                    "<own.v>5</own.v>",
                ),
                profile(
                    "n",
                    "<property><name>!env.PATH</name></property>",
                    "<over.v>5</over.v>",
                ),
            ],
            &[],
        );
        let none = "<settings/>".to_owned();

        crate::maven_settings::PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        // The versions of own, inherited, over, by-default and managed, and whether `flagged` is there
        for (user, installation, option, expected) in [
            (&none, &none, "", "3 1 1 1 4"),
            (&listed, &none, "", "2 4 2 2 4 1"),
            (&listed, &none, "-Dover.v=3", "2 4 3 2 4 1"),
            (&only_default, &none, "", "3 1 1 2 4"),
            (&jdk, &none, "", "5 1 1 2 4"),
            (&env, &none, "", "5 1 1 1 4"),
            (&listed, &global, "", "2 3 4 2 4 1"),
            (&only_default, &none, "-P!d", "3 1 1 1 4"),
            (&only_default, &inactive, "-Pcorp", "5 5 1 2 4"),
            (&listed, &none, "-P!corp", "3 4 1 2 4"),
            (&only_default, &none, "-Pf", "3 1 1 2 4 1"),
        ] {
            write(&dir.join("home/.m2/settings.xml"), user);
            write(&dir.join("maven/conf/settings.xml"), installation);
            write(&dir.join("w/.mvn/maven.config"), option);
            let setup = ResolvedSetup {
                repo: repo.clone(),
                settings: None,
                profiles: Vec::new(),
            };
            let import = import_with(&root, false, Some("21.0.2"), &setup).unwrap();
            assert!(
                import.unresolved.is_empty(),
                "{option}: {:?}",
                import.unresolved
            );
            let versions = |module: usize| {
                let versions: Vec<&str> = import.modules[module]
                    .dependencies
                    .iter()
                    .filter_map(|dep| match dep.target {
                        DependencyTarget::Library(id) => {
                            import.libraries[id.0 as usize].name.rsplit(':').next()
                        }
                        _ => None,
                    })
                    .collect();
                versions.join(" ")
            };
            assert_eq!(versions(1), expected, "{option} {user} {installation}");
            // Another module that depends on it gets the same ones
            assert_eq!(versions(2), expected, "{option} {user} {installation}");
        }
        crate::maven_settings::PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 4 的模型：设置里激活的 profile 也管 `<subprojects>`（取代 `<modules>`）；只写 `relativePath` 的
    /// parent 从激活后的父 POM 补版本，并继承 profile 的依赖
    #[test]
    fn settings_profiles_in_maven4_models() {
        let dir = temp_dir("settings-profiles-maven4");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        write(
            &dir.join("home/.m2/settings.xml"),
            "<settings><activeProfiles><activeProfile>p</activeProfile></activeProfiles></settings>",
        );
        let root = dir.join("w/pom.xml");
        let model = "<project><modelVersion>4.1.0</modelVersion>";
        write(
            &root,
            &format!(
                "{model}<groupId>g</groupId><artifactId>top</artifactId><version>${{revision}}</version>\
                 <packaging>pom</packaging><properties><revision>1</revision></properties>\
                 <modules><module>old</module></modules><profiles><profile><id>p</id>\
                 <properties><revision>2</revision></properties>\
                 <subprojects><subproject>app</subproject></subprojects>\
                 <dependencies>{}</dependencies></profile></profiles></project>",
                dep("lib", "")
            ),
        );
        for name in ["old", "app"] {
            write(
                &dir.join(format!("w/{name}/pom.xml")),
                &format!(
                    "{model}<parent><relativePath>../pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId></project>"
                ),
            );
        }
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let import = || {
            let import = import_with(&root, false, None, &setup).unwrap();
            assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);
            let child = &import.modules[1];
            let version = read_raw_pom(&child.root.join("pom.xml"))
                .and_then(|pom| pom.parent)
                .unwrap()
                .version;
            (child.name.clone(), version, child.dependencies.len())
        };
        assert_eq!(import(), ("old".to_owned(), "1".to_owned(), 0));
        crate::maven_settings::PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        assert_eq!(import(), ("app".to_owned(), "2".to_owned(), 1));
        crate::maven_settings::PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_config_argument_forms() {
        let dir = temp_dir("maven-config-args");
        let pom = dir.join("a/b/pom.xml");
        write(&pom, "<project/>");
        assert!(maven_config_args(&pom).is_empty());
        write(
            &dir.join(".mvn/maven.config"),
            "# -Dcommented=1\n  -Dx=1=2  \n--define y=\n-T 4 -Dz -Dq=\"1.0\"\n-Pdev -Dx=3\n",
        );
        let args = maven_config_args(&pom);
        let mut properties: Vec<(String, String)> =
            maven_config_properties(&args).into_iter().collect();
        properties.sort();
        let expected = [("q", "1.0"), ("x", "3"), ("y", ""), ("z", "true")];
        assert_eq!(
            properties,
            expected.map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
        let profiles = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let p = maven_config_profiles(&args);
            let mut active: Vec<String> = p.active.into_iter().collect();
            let mut inactive: Vec<String> = p.inactive.into_iter().collect();
            active.sort();
            inactive.sort();
            (active, inactive)
        };
        assert_eq!(
            profiles(&args.iter().map(String::as_str).collect::<Vec<_>>()),
            (vec!["dev".to_owned()], vec![])
        );
        assert_eq!(
            profiles(&[
                "-Pa,+b",
                "-P",
                " !c ,",
                "--activate-profiles",
                "-d",
                "--activate-profiles=e",
                "-Dp=1",
                "-P?f,!?g,-,!",
                "-P!a,h",
                "-P",
                "!h,c"
            ]),
            (
                vec![
                    "b".to_owned(),
                    "c".to_owned(),
                    "e".to_owned(),
                    "f".to_owned()
                ],
                vec![
                    "a".to_owned(),
                    "d".to_owned(),
                    "g".to_owned(),
                    "h".to_owned()
                ]
            )
        );
        // `.mvn` 是离 POM 最近的那个
        write(&dir.join("a/.mvn/maven.config"), "-Dnear=1");
        assert_eq!(
            maven_config_properties(&maven_config_args(&pom))
                .into_iter()
                .collect::<Vec<_>>(),
            [("near".to_owned(), "1".to_owned())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_maven_run_when_local_repository_has_everything() {
        let dir = temp_dir("complete");
        let repo = dir.join("repo");
        install(&repo, "lib", &dep("transitive", ""));
        install(&repo, "transitive", "");
        let root = reactor(&dir, &dep("lib", ""));
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let before = maven_runs();
        let import = import_with(&root, true, None, &setup).unwrap();
        assert_eq!(maven_runs(), before);
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["g:lib:1", "g:transitive:1"]);
        assert!(import.unresolved.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 4 的 4.1.0 模型（issue #794）：中间的聚合工程用 `<subprojects>` 列出叶子模块，叶子模块的
    /// `<parent>` 只写 `relativePath`，坐标从那个本地 POM 补上，受管版本照常继承
    #[test]
    fn maven4_nested_subprojects_and_relative_path_only_parent() {
        let dir = temp_dir("maven4-subprojects");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let model = "<project xmlns=\"http://maven.apache.org/POM/4.1.0\"><modelVersion>4.1.0</modelVersion>";
        write(
            &dir.join("pom.xml"),
            &format!(
                "{model}<groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><subprojects><subproject>group</subproject></subprojects>\
                 <dependencyManagement><dependencies>{}</dependencies></dependencyManagement></project>",
                dep("lib", "")
            ),
        );
        write(
            &dir.join("group/pom.xml"),
            &format!(
                "{model}<groupId>g</groupId><artifactId>group</artifactId><version>1</version>\
                 <packaging>pom</packaging><subprojects><subproject>api</subproject></subprojects></project>"
            ),
        );
        let leaf = dir.join("group/api/pom.xml");
        write(
            &leaf,
            &format!(
                "{model}<parent><relativePath>../../pom.xml</relativePath></parent>\
                 <artifactId>api</artifactId><dependencies><dependency><groupId>g</groupId>\
                 <artifactId>lib</artifactId></dependency></dependencies></project>"
            ),
        );
        let mut poms = Vec::new();
        collect_reactor(&dir.join("pom.xml"), &mut poms);
        assert_eq!(poms.len(), 3, "{poms:?}");
        assert_eq!(
            pom_coordinates(&leaf),
            Some(("g".to_owned(), "api".to_owned()))
        );
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let api = import.modules.iter().find(|m| m.name == "api").unwrap();
        let libs: Vec<&str> = api
            .dependencies
            .iter()
            .filter_map(|d| match d.target {
                DependencyTarget::Library(id) => {
                    Some(import.libraries[id.0 as usize].name.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(libs.len(), 1, "{libs:?} {:?}", import.messages);
        assert!(libs[0].contains("g:lib:1"), "{libs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// parent 缺坐标时照 Maven 4 补全：什么都不写取 `..` 的 POM，groupId、version 可以来自祖父 POM；
    /// 写了的坐标对不上就不补；互相指向的 POM 不会无限递归
    #[test]
    fn maven4_parent_coordinates_inferred_from_local_parent() {
        let dir = temp_dir("maven4-parent-inference");
        let model = "<project><modelVersion>4.1.0</modelVersion>";
        write(
            &dir.join("pom.xml"),
            &format!(
                "{model}<groupId>g</groupId><artifactId>root</artifactId><version>${{revision}}</version>\
                 <packaging>pom</packaging><properties><revision>7</revision></properties>\
                 <subprojects><subproject>m</subproject></subprojects></project>"
            ),
        );
        write(
            &dir.join("m/pom.xml"),
            &format!(
                "{model}<parent/><artifactId>m</artifactId><packaging>pom</packaging>\
                 <subprojects><subproject>a</subproject></subprojects></project>"
            ),
        );
        write(
            &dir.join("m/a/pom.xml"),
            &format!("{model}<parent/><artifactId>a</artifactId></project>"),
        );
        write(
            &dir.join("m/other/pom.xml"),
            &format!(
                "{model}<parent><groupId>g</groupId><artifactId>elsewhere</artifactId></parent>\
                 <artifactId>other</artifactId></project>"
            ),
        );
        let parent = |path: &str| {
            read_raw_pom(&dir.join(path))
                .and_then(|pom| pom.parent)
                .map(|p| (p.group, p.artifact, p.version))
        };
        let coord = |g: &str, a: &str, v: &str| Some((g.to_owned(), a.to_owned(), v.to_owned()));
        assert_eq!(parent("m/pom.xml"), coord("g", "root", "7"));
        assert_eq!(parent("m/a/pom.xml"), coord("g", "m", "7"));
        // 写了的 artifactId 和 `..` 的 POM 不同：留给仓库解析，不补版本
        assert_eq!(parent("m/other/pom.xml"), coord("g", "elsewhere", ""));
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&dir.join("m/a/pom.xml"), 0).unwrap();
        assert_eq!((eff.group.as_str(), eff.version.as_str()), ("g", "7"));

        write(
            &dir.join("loop/x/pom.xml"),
            &format!("{model}<parent><relativePath>../y</relativePath></parent><artifactId>x</artifactId></project>"),
        );
        write(
            &dir.join("loop/y/pom.xml"),
            &format!("{model}<parent><relativePath>../x</relativePath></parent><artifactId>y</artifactId></project>"),
        );
        assert!(read_raw_pom(&dir.join("loop/x/pom.xml")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 4：profile 合并之后有 `<subprojects>` 就只用它，`<modules>` 不算；4.1.0 的聚合工程没列
    /// 子工程时不扫子目录
    #[test]
    fn maven4_subprojects_replace_modules_after_profiles() {
        let dir = temp_dir("maven4-subprojects-profiles");
        let child = |name: &str| {
            format!(
                "<project><modelVersion>4.1.0</modelVersion><groupId>g</groupId>\
                 <artifactId>{name}</artifactId><version>1</version></project>"
            )
        };
        write(
            &dir.join("mixed/pom.xml"),
            "<project><modelVersion>4.1.0</modelVersion><groupId>g</groupId><artifactId>top</artifactId>\
             <version>1</version><packaging>pom</packaging><modules><module>legacy</module></modules>\
             <profiles><profile><id>p</id><activation><activeByDefault>true</activeByDefault>\
             </activation><subprojects><subproject>real</subproject></subprojects></profile>\
             </profiles></project>",
        );
        write(&dir.join("mixed/legacy/pom.xml"), &child("legacy"));
        write(&dir.join("mixed/real/pom.xml"), &child("real"));
        write(
            &dir.join("unlisted/pom.xml"),
            "<project><modelVersion>4.1.0</modelVersion><groupId>g</groupId><artifactId>top</artifactId>\
             <version>1</version><packaging>pom</packaging></project>",
        );
        write(&dir.join("unlisted/a/pom.xml"), &child("a"));
        let reactor = |name: &str| {
            let mut poms = Vec::new();
            collect_reactor(&dir.join(name).join("pom.xml"), &mut poms);
            poms.iter()
                .map(|p| read_raw_pom(p).unwrap().artifact)
                .collect::<Vec<_>>()
        };
        assert_eq!(reactor("mixed"), ["top", "real"]);
        assert_eq!(reactor("unlisted"), ["top"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地仓库里的 POM 不补 parent 坐标（Maven 只对工作区的 POM 补）：旁边多放一个只写
    /// `relativePath` 的 POM，也照旧按坐标从仓库取父 POM
    #[test]
    fn repository_poms_do_not_infer_parent_coordinates() {
        let dir = temp_dir("maven4-repo-no-inference");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let parent_dir = repo.join("g/ancestor/1");
        write(
            &parent_dir.join("ancestor-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>ancestor</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies>{}</dependencies></project>",
                dep("lib", "")
            ),
        );
        let dep_dir = repo.join("g/described/1");
        write(
            &dep_dir.join("shadow.pom"),
            "<project><modelVersion>4.1.0</modelVersion><parent><relativePath>none.pom</relativePath>\
             </parent><groupId>other</groupId><artifactId>ancestor</artifactId><version>1</version>\
             <packaging>pom</packaging></project>",
        );
        write(&dep_dir.join("none.pom"), &pom("x", "none", ""));
        write(
            &dep_dir.join("described-1.pom"),
            "<project><parent><groupId>g</groupId><artifactId>ancestor</artifactId>\
             <version>1</version><relativePath>shadow.pom</relativePath></parent>\
             <artifactId>described</artifactId></project>",
        );
        write(&dep_dir.join("described-1.jar"), "");
        // 仓库里的 POM 用绝对 `relativePath` 指到工作区里只写 `relativePath` 的 POM，也不补
        install(&repo, "extlib", "");
        write(
            &repo.join("g/base/1/base-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>base</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies>{}</dependencies></project>",
                dep("extlib", "")
            ),
        );
        let outside = dir.join("outside");
        write(
            &outside.join("shadow.pom"),
            "<project><modelVersion>4.1.0</modelVersion><parent><relativePath>none.pom</relativePath>\
             </parent><groupId>other</groupId><artifactId>base</artifactId><version>1</version>\
             <packaging>pom</packaging></project>",
        );
        write(&outside.join("none.pom"), &pom("x", "none", ""));
        let external_dir = repo.join("g/external/1");
        write(
            &external_dir.join("external-1.pom"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>base</artifactId>\
                 <version>1</version><relativePath>{}</relativePath></parent>\
                 <artifactId>external</artifactId></project>",
                outside.join("shadow.pom").display()
            ),
        );
        write(&external_dir.join("external-1.jar"), "");
        // 仓库里只写 `relativePath` 的 parent 不补：这个 POM 读不出来，带不进 thinlib
        install(&repo, "thinlib", "");
        write(
            &repo.join("g/thinbase/1/thinbase-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>thinbase</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies>{}</dependencies></project>",
                dep("thinlib", "")
            ),
        );
        let thin_dir = repo.join("g/thin/1");
        write(
            &thin_dir.join("thin-1.pom"),
            "<project><modelVersion>4.1.0</modelVersion><parent>\
             <relativePath>../../thinbase/1/thinbase-1.pom</relativePath></parent>\
             <artifactId>thin</artifactId></project>",
        );
        write(&thin_dir.join("thin-1.jar"), "");
        let app = dir.join("app/pom.xml");
        write(
            &app,
            &pom(
                "g",
                "app",
                &(dep("described", "") + &dep("external", "") + &dep("thin", "")),
            ),
        );
        let (import, missing) = import_once(&[app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let libs: Vec<&str> = import.modules[0]
            .dependencies
            .iter()
            .filter_map(|d| match d.target {
                DependencyTarget::Library(id) => {
                    Some(import.libraries[id.0 as usize].name.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(libs.iter().any(|l| l.contains("g:lib:1")), "{libs:?}");
        assert!(libs.iter().any(|l| l.contains("g:extlib:1")), "{libs:?}");
        assert!(!libs.iter().any(|l| l.contains("g:thinlib:1")), "{libs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reactor_dependencies_match_the_requested_version() {
        // Maven 3.9.9 compiles against the requested repository version even
        // when a different version of the same artifact is in the reactor.
        let dir = temp_dir("reactor-version-matching");
        let repo = dir.join("repo");
        for version in ["7", "99", "101"] {
            install_version(&repo, "lib", version, "");
        }
        write(
            &repo.join("g/lib/maven-metadata-local.xml"),
            "<metadata><versioning><latest>101</latest><release>101</release>\
             <versions><version>7</version><version>99</version><version>101</version></versions>\
             </versioning></metadata>",
        );
        let lib99 = dir.join("lib99/pom.xml");
        let lib7 = dir.join("lib7/pom.xml");
        let module = |version: &str| {
            format!(
            "<project><groupId>g</groupId><artifactId>lib</artifactId><version>{version}</version></project>"
        )
        };
        write(
            &lib99,
            "<project><groupId>g</groupId><artifactId>lib</artifactId><version>${revision}</version>\
             <properties><revision>99</revision></properties></project>",
        );
        write(&lib7, &module("7"));
        let app = dir.join("app/pom.xml");
        let mut failures = Vec::new();
        for (label, version, duplicate, wanted) in [
            ("repository-exact", "7", false, "g:lib:7"),
            ("reactor-exact", "99", false, "lib99"),
            ("range-below", "[1,8)", false, "g:lib:7"),
            ("range-reactor", "[1,100)", false, "lib99"),
            ("range-higher-repo", "[1,200)", false, "g:lib:101"),
            ("latest", "LATEST", false, "g:lib:101"),
            ("release", "RELEASE", false, "g:lib:101"),
            ("unique-no-version", "", false, "lib99"),
            ("missing-exact", "500", false, "missing"),
            ("duplicate-7", "7", true, "lib7"),
            ("duplicate-99", "99", true, "lib99"),
        ] {
            let version_tag = if version.is_empty() {
                String::new()
            } else {
                format!("<version>{version}</version>")
            };
            write(
                &app,
                &pom(
                    "g",
                    "app",
                    &format!(
                        "<dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                     {version_tag}</dependency>"
                    ),
                ),
            );
            let mut poms = vec![lib99.clone(), app.clone()];
            if duplicate {
                // Last module used to win regardless of requested version.
                poms.insert(0, lib7.clone());
            }
            let (import, missing) = import_once(&poms, &repo, None);
            if wanted == "missing"
                && !missing.iter().any(|artifact| {
                    artifact.group == "g" && artifact.artifact == "lib" && artifact.version == "500"
                })
            {
                failures.push(format!("{label}: requested missing artifact not recorded"));
            }
            let app_module = import.modules.iter().find(|m| m.name == "app").unwrap();
            let actual: Vec<String> = app_module
                .dependencies
                .iter()
                .map(|d| match d.target {
                    DependencyTarget::Module(id) => import.modules[id.0 as usize]
                        .root
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    DependencyTarget::Library(id) => import.libraries[id.0 as usize].name.clone(),
                    _ => "other".to_owned(),
                })
                .collect();
            let expected = if wanted == "missing" {
                Vec::new()
            } else {
                vec![wanted.to_owned()]
            };
            if actual != expected {
                failures.push(format!("{label}: {actual:?} != {expected:?}"));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn reactor_version_is_resolved_for_interpolated_coordinates_and_boms() {
        let dir = temp_dir("reactor-interpolated-version");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "7", "");
        let local_bom = dir.join("bom/pom.xml");
        let repository_bom = repo.join("g/bom/7/bom-7.pom");
        let bom = |version: &str, managed: &str| {
            format!(
            "<project><groupId>g</groupId><artifactId>bom</artifactId><version>{version}</version>\
             <packaging>pom</packaging><properties><revision>99</revision></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>lib</artifactId><version>{managed}</version></dependency>\
             </dependencies></dependencyManagement></project>"
        )
        };
        write(&local_bom, &bom("${revision}", "99"));
        write(&repository_bom, &bom("7", "7"));
        let app = dir.join("app/pom.xml");
        write(
            &app,
            "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
                <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                <artifactId>bom</artifactId><version>7</version><type>pom</type><scope>import</scope>\
                </dependency></dependencies></dependencyManagement><dependencies><dependency>\
                <groupId>g</groupId><artifactId>lib</artifactId></dependency></dependencies></project>",
        );
        let (import, missing) = import_once(&[local_bom, app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        assert_eq!(
            import
                .libraries
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>(),
            ["g:lib:7"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_cli_listing_does_not_substitute_a_different_reactor_version() {
        let dir = temp_dir("reactor-version-cli-list");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "7", "");
        let lib = dir.join("lib/pom.xml");
        let app = dir.join("app/pom.xml");
        write(&lib, "<project><groupId>g</groupId><artifactId>lib</artifactId><version>99</version></project>");
        write(&app, &pom("g", "app", &dep("missing", "")));
        let jar = repo.join("g/lib/7/lib-7.jar");
        let mut lists = DependencyLists::default();
        lists.insert(
            dir.join("app"),
            parse_dependency_list(&format!("   g:lib:jar:7:compile:{}\n", jar.display())),
        );
        let (import, _) = import_once(&[lib, app], &repo, Some(&lists));
        let module = import.modules.iter().find(|m| m.name == "app").unwrap();
        assert!(
            matches!(
                module.dependencies.as_slice(),
                [Dependency { target: DependencyTarget::Library(id), .. }]
                    if import.libraries[id.0 as usize].name == "g:lib:7"
            ),
            "{:?}",
            module.dependencies
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widened_reactor_scope_keeps_the_winning_version() {
        let dir = temp_dir("reactor-version-scope-widen");
        let repo = dir.join("repo");
        install(&repo, "old-child", "");
        install(&repo, "new-child", "");
        let deps = |artifact: &str, version: &str| {
            format!(
                "<dependencies><dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>\
             <version>{version}</version></dependency></dependencies>"
            )
        };
        install_version(&repo, "lib", "7", &deps("old-child", "1"));
        install_version(&repo, "a", "1", &deps("lib", "99"));
        install_version(&repo, "b", "1", &deps("lib", "7"));
        let lib = dir.join("lib/pom.xml");
        write(&lib, &format!(
            "<project><groupId>g</groupId><artifactId>lib</artifactId><version>99</version>{}</project>",
            deps("new-child", "1")
        ));
        let app = dir.join("app/pom.xml");
        write(
            &app,
            &pom(
                "g",
                "app",
                &(dep("a", "<scope>test</scope>") + &dep("b", "")),
            ),
        );
        let (import, missing) = import_once(&[lib, app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let module = import.modules.iter().find(|m| m.name == "app").unwrap();
        let names: Vec<_> = module
            .dependencies
            .iter()
            .map(|d| match d.target {
                DependencyTarget::Module(id) => {
                    (import.modules[id.0 as usize].name.clone(), d.scope)
                }
                DependencyTarget::Library(id) => {
                    (import.libraries[id.0 as usize].name.clone(), d.scope)
                }
                _ => ("other".to_owned(), d.scope),
            })
            .collect();
        assert!(
            names.contains(&("lib".to_owned(), Scope::Compile)),
            "{names:?}"
        );
        assert!(
            names.contains(&("g:new-child:1".to_owned(), Scope::Compile)),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|(name, _)| name == "g:old-child:1"),
            "{names:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 依赖 reactor 里的模块时版本号取不到（管理它的 BOM 没算全）：照样是模块依赖，
    /// 直接依赖和传递依赖都是，不报"没有版本号"
    #[test]
    fn reactor_dependency_without_version_is_a_module_dependency() {
        let dir = temp_dir("reactor-no-version");
        let repo = dir.join("repo");
        let versionless = |artifact: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId></dependency>"
            )
        };
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>util</module><module>core</module>\
             <module>app</module></modules></project>",
        );
        write(&dir.join("util/pom.xml"), &pom("g", "util", ""));
        write(
            &dir.join("core/pom.xml"),
            &pom("g", "core", &versionless("util")),
        );
        write(
            &dir.join("app/pom.xml"),
            &pom("g", "app", &versionless("core")),
        );
        let mut poms = Vec::new();
        collect_reactor(&dir.join("pom.xml"), &mut poms);
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty());
        let name = |id: ModuleId| import.modules[id.0 as usize].name.as_str();
        let deps = |module: &str| -> Vec<&str> {
            import
                .modules
                .iter()
                .find(|m| m.name == module)
                .unwrap()
                .dependencies
                .iter()
                .map(|d| match d.target {
                    DependencyTarget::Module(id) => name(id),
                    _ => "other",
                })
                .collect()
        };
        assert_eq!(deps("app"), ["core", "util"]);
        assert_eq!(deps("core"), ["util"]);
        assert!(
            !import
                .messages
                .iter()
                .any(|m| m.contains("version") || m.contains("版本号")),
            "{:?}",
            import.messages
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // #736: Maven accepts interpolated reactor coordinates (with model warnings).
    // These must match dependency declarations, not be mistaken for repository jars.
    #[test]
    fn interpolated_reactor_coordinates_resolve_managed_dependencies() {
        let dir = temp_dir("reactor-interpolated-coordinates");
        let repo = dir.join("repo");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>
             <packaging>pom</packaging><properties><module.group>fixture</module.group>
             <module.artifact>api</module.artifact></properties>
             <modules><module>api</module><module>bom</module><module>app</module></modules></project>",
        );
        write(
            &dir.join("api/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>root</artifactId><version>1</version></parent>
             <groupId>${module.group}</groupId><artifactId>${module.artifact}</artifactId></project>",
        );
        write(
            &dir.join("bom/pom.xml"),
            "<project><groupId>${bom.group}</groupId><artifactId>bom</artifactId><version>1</version>
             <packaging>pom</packaging><properties><bom.group>fixture</bom.group></properties>
             <dependencyManagement><dependencies><dependency><groupId>fixture</groupId>
             <artifactId>api</artifactId><version>1</version><scope>provided</scope></dependency>
             </dependencies></dependencyManagement></project>",
        );
        write(
            &dir.join("app/pom.xml"),
            "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>
             <dependencyManagement><dependencies><dependency><groupId>fixture</groupId>
             <artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope>
             </dependency></dependencies></dependencyManagement><dependencies><dependency>
             <groupId>fixture</groupId><artifactId>api</artifactId></dependency></dependencies></project>",
        );
        // A stale installed artifact must not hide the sources of a reactor module.
        write(
            &repo.join("fixture/api/1/api-1.pom"),
            &pom("fixture", "api", ""),
        );
        write(&repo.join("fixture/api/1/api-1.jar"), "");
        let mut poms = Vec::new();
        collect_reactor(&dir.join("pom.xml"), &mut poms);
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty(), "{:?}", import.messages);
        assert!(import.libraries.is_empty(), "{:?}", import.messages);
        let module = |name: &str| import.modules.iter().position(|m| m.name == name).unwrap();
        let api = ModuleId(module("api") as u32);
        assert!(import.modules[module("app")]
            .dependencies
            .iter()
            .any(|d| d.target == DependencyTarget::Module(api) && d.scope == Scope::Provided));
        assert!(import.messages.is_empty(), "{:?}", import.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_downloads_are_not_retried_on_reimport() {
        let dir = temp_dir("retry");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let root = reactor(&dir, &(dep("lib", "") + &dep("absent", "")));
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        // 第一次：一次下载缺件，一次 reactor 级的 classpath，不是每个模块一次
        let before = maven_runs();
        let import = import_with(&root, true, None, &setup).unwrap();
        assert_eq!(maven_runs(), before + 2);
        assert_eq!(import.unresolved.len(), 1);
        // 重新导入：缺的还是同一个构件，不再运行 Maven
        let before = maven_runs();
        let import = import_with(&root, true, None, &setup).unwrap();
        assert_eq!(maven_runs(), before);
        assert_eq!(import.unresolved.len(), 1);
        // 不让用 CLI 时也不运行
        import_with(&root, false, None, &setup).unwrap();
        assert_eq!(maven_runs(), before);
        // 换了设置文件：重新尝试
        let other = ResolvedSetup {
            repo,
            settings: Some(dir.join("settings.xml")),
            profiles: Vec::new(),
        };
        import_with(&root, true, None, &other).unwrap();
        assert_eq!(maven_runs(), before + 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn import_deferring(
        root_pom: &Path,
        setup: &ResolvedSetup,
    ) -> (MavenImport, Option<DeferredMaven>) {
        let root = MavenRoot {
            pom: root_pom.to_path_buf(),
            jdk_version: None,
            use_cli: true,
            windows: Vec::new(),
        };
        let (mut imports, deferred) = super::import_deferring_with(vec![root], setup.clone());
        (imports.pop().unwrap().unwrap(), deferred)
    }

    /// `${session.rootDirectory}` in the project's `.mvn/maven.config` needs one.
    #[test]
    fn downloads_run_below_a_maven_root_directory() {
        let dir = temp_dir("fetch-root");
        let root = reactor(&dir, &dep("absent", ""));
        let setup = ResolvedSetup {
            repo: dir.join("repo"),
            settings: None,
            profiles: Vec::new(),
        };
        let has_root = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = has_root.clone();
        let stub = move |command: &std::process::Command| {
            let args: Vec<_> = command.get_args().collect();
            if args.contains(&std::ffi::OsStr::new("dependency:resolve")) {
                let file = args.iter().position(|arg| *arg == "-f").unwrap() + 1;
                seen.set(maven_config_dir(Path::new(args[file])).is_some());
            }
            String::new()
        };
        crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = Some(Box::new(stub)));
        import_with(&root, true, None, &setup).unwrap();
        crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = None);
        assert!(has_root.get());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only snapshots are missing, and no repository could have them.
    #[test]
    fn snapshots_that_no_repository_has_do_not_run_maven() {
        let dir = temp_dir("no-snapshots");
        let (home, maven) = (dir.join("home"), dir.join("maven"));
        write(&maven.join("conf/settings.xml"), "<settings/>");
        crate::maven_settings::PROFILE_DIRS
            .with(|dirs| *dirs.borrow_mut() = (home.clone(), Some(maven)));
        let setup = ResolvedSetup {
            repo: dir.join("repo"),
            settings: None,
            profiles: Vec::new(),
        };
        let repository = |policy: &str| {
            format!(
                "<repositories><repository><id>corp</id><url>https://repo.example</url>{policy}\
                 </repository></repositories>"
            )
        };
        let off = repository("<snapshots><enabled>false</enabled></snapshots>");
        let on = repository("<snapshots><enabled>true</enabled></snapshots>");
        let in_profile =
            |body: &str| format!("<profiles><profile><id>p</id>{body}</profile></profiles>");
        let snapshot = |artifact: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1-SNAPSHOT</version></dependency>"
            )
        };
        let app = dir.join("app/pom.xml");
        let settings = home.join(".m2/settings.xml");
        let runs_with = |deps: &str, body: &str, user: &str| {
            let text = pom("g", "app", deps).replace("</project>", &format!("{body}</project>"));
            write(&app, &text);
            write(&settings, &format!("<settings>{user}</settings>"));
            FAILED_FETCHES.lock().unwrap().clear();
            let before = maven_runs();
            let import = import_with(&app, true, None, &setup).unwrap();
            assert!(!import.unresolved.is_empty());
            maven_runs() > before
        };
        let lib = snapshot("lib");
        assert!(!runs_with(&lib, "", ""));
        assert!(!runs_with(&lib, &off, &in_profile(&off)));
        // A repository may have it: the default is that it has snapshots
        assert!(runs_with(&lib, &on, ""));
        assert!(runs_with(&lib, &repository(""), ""));
        assert!(runs_with(&lib, &in_profile(&on), ""));
        assert!(runs_with(&lib, "", &in_profile(&on)));
        // The global settings of a wrapper are those of the Maven that it has downloaded
        let wrapper = dir.join(if cfg!(windows) {
            "app/mvnw.cmd"
        } else {
            "app/mvnw"
        });
        write(&wrapper, "");
        let properties = dir.join("app/.mvn/wrapper/maven-wrapper.properties");
        write(
            &properties,
            "distributionUrl=https://x/apache-maven-3.9.16-bin.zip",
        );
        assert!(runs_with(&lib, "", ""));
        let dists = home.join(".m2/wrapper/dists");
        let of_script = dists.join("apache-maven-3.9.16/1/conf/settings.xml");
        let of_jar = dists.join("apache-maven-3.9.16-bin/2/apache-maven-3.9.16/conf/settings.xml");
        write(&of_script, "<settings/>");
        write(&of_jar, "<settings/>");
        assert!(!runs_with(&lib, "", ""));
        write(
            &of_jar,
            &format!("<settings>{}</settings>", in_profile(&on)),
        );
        assert!(runs_with(&lib, "", ""));
        std::fs::remove_file(&of_script).unwrap();
        assert!(runs_with(&lib, "", ""));
        std::fs::remove_file(&wrapper).unwrap();
        // Central has releases
        assert!(runs_with(&(lib.clone() + &dep("release", "")), "", ""));
        // An extension can add repositories
        let extensions = dir.join("app/.mvn/extensions.xml");
        write(&extensions, "<extensions/>");
        assert!(runs_with(&lib, "", ""));
        std::fs::remove_file(&extensions).unwrap();
        // So can the POM of a library that needs it
        install(&setup.repo, "library", &lib);
        assert!(runs_with(&dep("library", ""), "", ""));
        assert!(!runs_with(&lib, "", ""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_maven_runs_after_the_static_import() {
        let dir = temp_dir("deferred");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let root = reactor(
            &dir,
            &(dep("lib", "") + &dep("late", "") + &dep("absent", "")),
        );
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let stub = move |command: &std::process::Command| {
            if command.get_args().any(|arg| arg == "dependency:resolve") {
                install(&repo, "late", "");
            }
            String::new()
        };
        crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = Some(Box::new(stub)));
        let names = |import: &MavenImport| -> Vec<String> {
            import.libraries.iter().map(|l| l.name.clone()).collect()
        };

        let before = maven_runs();
        let (import, deferred) = import_deferring(&root, &setup);
        assert_eq!(maven_runs(), before);
        assert_eq!(names(&import), ["g:lib:1"]);
        assert!(import.notes.into_messages().is_empty());
        let deferred = deferred.unwrap();
        assert!(deferred.module_dirs().contains(&dir.join("app")));

        // 取消了的运行什么都不留下
        let cancel = MavenCancel::default();
        cancel.cancel();
        assert!(deferred.run(&cancel).is_none());
        assert_eq!(maven_runs(), before);

        let (_, deferred) = import_deferring(&root, &setup);
        let outcome = deferred.unwrap().run(&MavenCancel::default()).unwrap();
        assert_eq!(maven_runs(), before + 2);
        assert!(outcome.changed);
        let (dir_of_messages, (_, notes)) = &outcome.messages[0];
        assert_eq!(Some(&**dir_of_messages), root.parent());
        assert!(notes.missing[0].contains("g:absent:1"));

        // 下次导入直接用它的结果
        let (import, deferred) = import_deferring(&root, &setup);
        assert_eq!(maven_runs(), before + 2);
        assert!(deferred.is_none());
        assert_eq!(names(&import), ["g:lib:1", "g:late:1"]);
        crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Projects of one module with one dependency each, resolved as one window.
    fn deferring_roots(dir: &Path, projects: &[&str]) -> Vec<MavenRoot> {
        let root = |project: &&str| MavenRoot {
            pom: dir.join(project).join("pom.xml"),
            jdk_version: None,
            use_cli: true,
            windows: vec![(0, dir.to_path_buf())],
        };
        projects.iter().map(root).collect()
    }

    #[test]
    fn a_reused_project_still_waits_for_maven() {
        let dir = temp_dir("deferred-reused");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let write_pom = |project: &str, deps: &str| {
            write(&dir.join(project).join("pom.xml"), &pom("g", project, deps));
        };
        write_pom("one", &dep("lib", ""));
        write_pom("two", &dep("late", ""));
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let stub = move |command: &std::process::Command| {
            if command.get_args().any(|arg| arg == "dependency:resolve") {
                install(&repo, "late", "");
            }
            String::new()
        };
        crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = Some(Box::new(stub)));
        // How many projects were resolved, the libraries, and where Maven is still awaited
        let import = || {
            let before = RESOLVED.get();
            let (imports, deferred) =
                super::import_deferring_with(deferring_roots(&dir, &["one", "two"]), setup.clone());
            let names = imports.iter().flatten().flat_map(|i| &i.libraries);
            let names: Vec<_> = names.map(|lib| lib.name.clone()).collect();
            assert!(imports.iter().flatten().all(
                |i| deferred.is_none() || (i.messages.is_empty() && i.notes.missing.is_empty())
            ));
            (RESOLVED.get() - before, names.join(" "), deferred)
        };
        let two = [dir.join("two")];

        let (resolved, names, deferred) = import();
        assert_eq!((resolved, names.as_str()), (2, "g:lib:1"));
        assert_eq!(deferred.unwrap().module_dirs(), two);
        // The other project changes before Maven has finished
        write_pom("one", &(dep("lib", "") + "<!-- -->"));
        let (resolved, names, deferred) = import();
        assert_eq!((resolved, names.as_str()), (1, "g:lib:1"));
        let deferred = deferred.unwrap();
        assert_eq!(deferred.module_dirs(), two);

        let outcome = deferred.run(&MavenCancel::default()).unwrap();
        assert!(outcome.changed);
        // What was resolved before the download is not used any more
        let (_, names, deferred) = import();
        assert_eq!(names, "g:lib:1 g:late:1");
        assert!(deferred.is_none());
        let (resolved, names, _) = import();
        assert_eq!((resolved, names.as_str()), (0, "g:lib:1 g:late:1"));
        crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// It may be replaced by a newer import at any moment, which would use what it left.
    #[test]
    fn a_background_run_leaves_remembered_imports_alone() {
        let dir = temp_dir("deferred-remembered");
        let projects = ["first", "second", "newer"];
        for (project, dependency) in projects.into_iter().zip(["late", "absent", "absent"]) {
            write(
                &dir.join(project).join("pom.xml"),
                &pom("g", project, &dep(dependency, "")),
            );
        }
        let remembered = || {
            let mut imports: Vec<_> = with_remembered(|all| {
                let missing = |last: &Remembered| last.result.1.len();
                all.iter()
                    .map(|(key, last)| (key.clone(), missing(last)))
                    .collect()
            });
            imports.sort();
            imports
        };
        for cancelled in [true, false] {
            let repo = dir.join(format!("repo-{cancelled}"));
            let setup = ResolvedSetup {
                repo: repo.clone(),
                settings: None,
                profiles: Vec::new(),
            };
            let (_, deferred) =
                super::import_deferring_with(deferring_roots(&dir, &projects[..2]), setup.clone());
            // The import that replaces it has one more project
            super::import_deferring_with(deferring_roots(&dir, &projects), setup);
            let before = remembered();
            assert_eq!(before.len(), 3);

            // Cancelled while it downloads for the second project
            let cancel = MavenCancel::default();
            let (stop, mut downloads) = (cancel.clone(), 0);
            let stub = move |command: &std::process::Command| {
                if command.get_args().any(|arg| arg == "dependency:resolve") {
                    downloads += 1;
                    install(&repo, "late", "");
                    if cancelled && downloads == 2 {
                        stop.cancel();
                    }
                }
                String::new()
            };
            crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = Some(Box::new(stub)));
            let outcome = deferred.unwrap().run(&cancel);
            crate::maven_settings::MAVEN_STUB.with(|s| *s.borrow_mut() = None);
            assert_eq!(outcome.is_none(), cancelled);
            assert_eq!(remembered(), before);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_deferred_run_changes_nothing() {
        let dir = temp_dir("deferred-failed");
        let repo = dir.join("repo");
        let root = reactor(&dir, &dep("absent", ""));
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let (_, deferred) = import_deferring(&root, &setup);
        let outcome = deferred.unwrap().run(&MavenCancel::default()).unwrap();
        assert!(!outcome.changed);
        let messages = outcome.messages[0].1 .1.clone().into_messages();
        assert_eq!(messages.len(), 2, "{messages:?}");
        let (_, deferred) = import_deferring(&root, &setup);
        assert!(deferred.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Maven's WAR/EAR/RAR handlers include dependencies in the artifact itself.
    #[test]
    fn bundled_artifacts_do_not_expose_reactor_classes_or_transitives() {
        let dir = temp_dir("bundled-reactor");
        let repo = dir.join("repo");
        install(&repo, "helper", "");
        let core = dir.join("core/pom.xml");
        let app = dir.join("app/pom.xml");
        write(&core, &pom("g", "core", &dep("helper", "")));
        for kind in ["war", "ear", "rar"] {
            let archive = dep("core", &format!("<type>{kind}</type>"));
            for (dependencies, expected_modules, expected_helpers) in [
                (archive.clone(), 0, 0),
                (archive.clone() + &dep("helper", ""), 0, 1),
                (archive.clone() + &dep("core", ""), 1, 1),
                (dep("core", "") + &archive, 1, 1),
            ] {
                write(&app, &pom("g", "app", &dependencies));
                let mut resolver = resolver(repo.clone());
                resolver.index_reactor(&[core.clone(), app.clone()]);
                let eff = resolver.effective(&app, 0).unwrap();
                let deps = resolver.resolve_dependencies(&eff);
                let modules = deps
                    .iter()
                    .filter(|dep| {
                        matches!(dep,
                            ResolvedDep::Module { pom, .. } if pom == &core
                        )
                    })
                    .count();
                let helpers = deps
                    .iter()
                    .filter(|dep| {
                        matches!(dep,
                            ResolvedDep::Library { name, .. } if name == "g:helper:1"
                        )
                    })
                    .count();
                assert_eq!(
                    (modules, helpers),
                    (expected_modules, expected_helpers),
                    "type={kind}, dependencies={dependencies}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundled_repository_artifacts_do_not_propagate_dependencies() {
        let dir = temp_dir("bundled-repository");
        let repo = dir.join("repo");
        install(&repo, "helper", "");
        install(&repo, "core", &dep("helper", ""));
        let app = dir.join("app/pom.xml");
        for kind in ["war", "ear", "rar"] {
            write(&repo.join(format!("g/core/1/core-1.{kind}")), "");
            let archive = dep("core", &format!("<type>{kind}</type>"));
            install(&repo, "wrapper", &archive);
            install(&repo, "bridge", &archive);
            for (dependencies, expected) in [
                (archive.clone(), vec![]),
                (dep("wrapper", ""), vec!["g:wrapper:1"]),
                (
                    dep("wrapper", "<scope>test</scope>") + &dep("bridge", ""),
                    vec!["g:wrapper:1", "g:bridge:1"],
                ),
                (
                    archive.clone() + &dep("core", ""),
                    vec!["g:core:1", "g:helper:1"],
                ),
                (dep("core", "") + &archive, vec!["g:core:1", "g:helper:1"]),
                (archive.clone() + &dep("helper", ""), vec!["g:helper:1"]),
            ] {
                write(&app, &pom("g", "app", &dependencies));
                let mut resolver = resolver(repo.clone());
                let eff = resolver.effective(&app, 0).unwrap();
                let deps = resolver.resolve_dependencies(&eff);
                let names: Vec<_> = deps
                    .iter()
                    .filter_map(|dep| match dep {
                        ResolvedDep::Library { name, .. } => Some(name.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(names, expected, "type={kind}, dependencies={dependencies}");
                assert!(resolver.missing.is_empty());
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundled_artifacts_do_not_add_reactor_sources_from_maven_cli() {
        let dir = temp_dir("listed-bundled-reactor");
        let repo = dir.join("repo");
        let root = reactor(&dir, &dep("absent", ""));
        let app = dir.join("app/pom.xml");
        let core = dir.join("core/pom.xml");
        let mut poms = Vec::new();
        collect_reactor(&root, &mut poms);
        for kind in ["war", "ear", "rar"] {
            write(
                &app,
                &pom(
                    "g",
                    "app",
                    &(dep("core", &format!("<type>{kind}</type>")) + &dep("absent", "")),
                ),
            );
            let listing = format!("   g:core:{kind}:1:compile:{}\n", core.display());
            let mut lists = DependencyLists::default();
            lists.insert(dir.join("app"), parse_dependency_list(&listing));
            let (import, _) = import_once(&poms, &repo, Some(&lists));
            let app = import.modules.iter().find(|m| m.name == "app").unwrap();
            assert!(
                app.dependencies.is_empty(),
                "type={kind}: {:?}",
                app.dependencies
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_dependency_list_output() {
        let output = "\n\
The following files have been resolved:\n\
   org.slf4j:slf4j-api:jar:2.0.9:compile:/repo/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar -- module org.slf4j\n\
   g:core:test-jar:tests:1:test:/work/core/target/test-classes\n\
   javax.servlet:servlet-api:jar:2.5:provided:C:\\m2\\javax\\servlet\\servlet-api-2.5.jar (optional)\n\
   com.sun:tools:jar:1.8:system:null\n\
   g:native:jar:linux-x86_64:3:runtime:/repo/g/native/3/native-3-linux-x86_64.jar (optional) -- module native [auto]\n\
   none\n";
        let listed = parse_dependency_list(output);
        let summary: Vec<(String, Option<&str>, Scope, Option<PathBuf>)> = listed
            .iter()
            .map(|d| {
                (
                    format!("{}:{}:{}:{}", d.group, d.artifact, d.kind, d.version),
                    d.classifier.as_deref(),
                    d.scope,
                    d.file.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "org.slf4j:slf4j-api:jar:2.0.9".to_owned(),
                    None,
                    Scope::Compile,
                    Some(PathBuf::from(
                        "/repo/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar"
                    ))
                ),
                (
                    "g:core:test-jar:1".to_owned(),
                    Some("tests"),
                    Scope::Test,
                    Some(PathBuf::from("/work/core/target/test-classes"))
                ),
                (
                    "javax.servlet:servlet-api:jar:2.5".to_owned(),
                    None,
                    Scope::Provided,
                    Some(PathBuf::from(r"C:\m2\javax\servlet\servlet-api-2.5.jar"))
                ),
                (
                    "com.sun:tools:jar:1.8".to_owned(),
                    None,
                    Scope::Compile,
                    None
                ),
                (
                    "g:native:jar:3".to_owned(),
                    Some("linux-x86_64"),
                    Scope::Runtime,
                    Some(PathBuf::from("/repo/g/native/3/native-3-linux-x86_64.jar"))
                ),
            ]
        );
    }

    #[test]
    fn dependency_list_uses_maven_classpath_order_for_shadowed_classes() {
        let dir = temp_dir("listed-classpath");
        let repo = dir.join("repo");
        install(&repo, "external", "");
        let root = reactor(&dir, &dep("absent", ""));
        write(
            &dir.join("core/pom.xml"),
            &pom("g", "core", &dep("external", "")),
        );
        let mut poms = Vec::new();
        collect_reactor(&root, &mut poms);
        let core = dir.join("core/target/classes");
        let external = repo.join("g/external/1/external-1.jar");
        let resolved = dir.join("elsewhere/absent-2.jar");
        write(&resolved, "");
        std::fs::create_dir_all(&core).unwrap();
        let app_dir = dir.join("app");
        let listing = format!(
            "g:external:jar:1:compile:{}\ng:absent:jar:2:runtime:{}\ng:core:jar:1:compile:{}\n",
            external.display(),
            resolved.display(),
            core.display(),
        );
        write(&app_dir.join(DEPENDENCY_LIST_FILE), &listing);
        let classpath = std::env::join_paths([&core, &external, &resolved]).unwrap();
        let classpath_file = app_dir.join("target/java-analyzer-classpath.txt");
        write(&classpath_file, classpath.to_str().unwrap());
        let lists = read_dependency_lists(std::slice::from_ref(&app_dir));
        let (import, _) = import_once(&poms, &repo, Some(&lists));
        let app = import.modules.iter().find(|m| m.name == "app").unwrap();
        let deps: Vec<_> = app
            .dependencies
            .iter()
            .map(|d| {
                let name = match d.target {
                    DependencyTarget::Module(id) => import.modules[id.0 as usize].name.clone(),
                    DependencyTarget::Library(id) => import.libraries[id.0 as usize].name.clone(),
                    other => panic!("unexpected {other:?}"),
                };
                (name, d.scope)
            })
            .collect();
        assert_eq!(
            deps,
            [
                ("core".to_owned(), Scope::Compile),
                ("g:external:1".to_owned(), Scope::Compile),
                ("g:absent:2".to_owned(), Scope::Runtime),
            ]
        );
        assert!(!classpath_file.exists());
        assert!(!app_dir.join(DEPENDENCY_LIST_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependency_list_keeps_unmatched_artifacts_and_falls_back_without_classpath() {
        let dir = temp_dir("listed-partial-classpath");
        let a = dir.join("first.jar");
        let b = dir.join("second.jar");
        let c = dir.join("unknown.jar");
        let listing = format!(
            "g:b:jar:1:compile:{}\ng:c:jar:2:runtime:{}\ng:a:jar:3:test:{}\n",
            b.display(),
            c.display(),
            a.display(),
        );
        let expected = parse_dependency_list(&listing);
        let list_file = dir.join(DEPENDENCY_LIST_FILE);
        let cp_file = dir.join("target/java-analyzer-classpath.txt");
        write(&list_file, &listing);
        let classpath = std::env::join_paths([&a, &b]).unwrap();
        write(&cp_file, classpath.to_str().unwrap());
        let lists = read_dependency_lists(std::slice::from_ref(&dir));
        // An incomplete classpath is not enough to infer the relative order
        // reliably. The existing dependency:list fallback must stay intact.
        assert_eq!(lists[&dir], expected);
        assert!(!cp_file.exists());
        write(&list_file, &listing);
        assert_eq!(
            read_dependency_lists(std::slice::from_ref(&dir))[&dir],
            expected
        );
        // Duplicated paths are ambiguous even if both outputs have equal lengths.
        write(&list_file, &listing);
        let duplicate = std::env::join_paths([&a, &a, &b]).unwrap();
        write(&cp_file, duplicate.to_str().unwrap());
        assert_eq!(
            read_dependency_lists(std::slice::from_ref(&dir))[&dir],
            expected
        );
        // A stale classpath must not survive a failed Maven run or an absent listing.
        write(&cp_file, duplicate.to_str().unwrap());
        remove_dependency_lists(std::slice::from_ref(&dir));
        assert!(!cp_file.exists());
        write(&cp_file, duplicate.to_str().unwrap());
        assert!(read_dependency_lists(std::slice::from_ref(&dir)).is_empty());
        assert!(!cp_file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependency_list_from_maven_replaces_static_resolution() {
        let dir = temp_dir("listed");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let root = reactor(&dir, &(dep("lib", "") + &dep("absent", "")));
        let poms = {
            let mut poms = Vec::new();
            collect_reactor(&root, &mut poms);
            poms
        };
        let jar = |artifact: &str, version: &str| {
            let path = repo
                .join("g")
                .join(artifact)
                .join(version)
                .join(format!("{artifact}-{version}.jar"));
            write(&path, "");
            path
        };
        let lib2 = jar("lib", "2");
        // 静态解析在本地仓库里找不到它，Maven 却解析到了别处的文件
        let absent = dir.join("elsewhere/absent-1.jar");
        write(&absent, "");
        let servlet = jar("servlet", "1");
        let junit = jar("junit", "4");
        let installed_core = jar("core", "1");
        // BOM 和资源包也在列表里，但不进类路径
        let bom = dir.join("elsewhere/bom-1.pom");
        write(&bom, "<project/>");
        let assets = dir.join("elsewhere/assets-1.zip");
        write(&assets, "");
        let line = |coords: &str, path: &Path| format!("   {coords}:{}\n", path.display());
        let listing = line("g:core:jar:1:compile", &installed_core)
            + &line("g:lib:jar:2:compile", &lib2)
            + &line("g:absent:jar:1:runtime", &absent)
            + &line("g:bom:pom:1:compile", &bom)
            + &line("g:assets:zip:1:runtime", &assets)
            + &line("g:servlet:jar:1:provided", &servlet)
            + &line("g:junit:jar:4:test", &junit)
            + &line(
                "g:core:test-jar:tests:1:test",
                &dir.join("core/target/test-classes"),
            );
        let mut lists = DependencyLists::default();
        lists.insert(dir.join("app"), parse_dependency_list(&listing));

        let (import, _) = import_once(&poms, &repo, Some(&lists));
        let app = import.modules.iter().find(|m| m.name == "app").unwrap();
        let core = ModuleId(
            import
                .modules
                .iter()
                .position(|m| m.name == "core")
                .unwrap() as u32,
        );
        let deps: Vec<(String, Scope)> = app
            .dependencies
            .iter()
            .map(|d| {
                let target = match d.target {
                    DependencyTarget::Library(id) => import.libraries[id.0 as usize].name.clone(),
                    DependencyTarget::Module(id) if id == core => "module core".to_owned(),
                    DependencyTarget::ModuleTests(id) if id == core => "tests of core".to_owned(),
                    other => format!("{other:?}"),
                };
                (target, d.scope)
            })
            .collect();
        assert_eq!(
            deps,
            vec![
                ("module core".to_owned(), Scope::Compile),
                ("g:lib:2".to_owned(), Scope::Compile),
                ("g:absent:1".to_owned(), Scope::Runtime),
                ("g:servlet:1".to_owned(), Scope::Provided),
                ("g:junit:4".to_owned(), Scope::Test),
                ("tests of core".to_owned(), Scope::Test),
            ]
        );
        // 没有缺件的模块不受影响
        assert!(import
            .modules
            .iter()
            .find(|m| m.name == "core")
            .unwrap()
            .dependencies
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地仓库里放 `g:{artifact}:{version}` 的 pom 和空 jar。
    fn install_version(repo: &Path, artifact: &str, version: &str, body: &str) {
        let dir = repo.join("g").join(artifact).join(version);
        write(
            &dir.join(format!("{artifact}-{version}.pom")),
            &format!(
                "<project><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>{version}</version>{body}</project>"
            ),
        );
        write(&dir.join(format!("{artifact}-{version}.jar")), "");
    }

    /// 解析一个模块（`body` 是 `<project>` 里的内容）：返回 classpath 上的库（`g:a:v`）和解析器。
    fn resolve_root(dir: &Path, repo: PathBuf, body: &str) -> (Vec<String>, Resolver<'static>) {
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId>\
                 <version>1</version>{body}</project>"
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let libs = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, jar, .. } => {
                    assert!(jar.is_file());
                    Some(name)
                }
                _ => None,
            })
            .collect();
        (libs, resolver)
    }

    fn lib_dep(version: &str) -> String {
        format!(
            "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>{version}</version></dependency></dependencies>"
        )
    }

    /// <exclusion> 里的 ${project.groupId}、${project.artifactId} 是写它的那个 POM 的坐标；别的属性不展开。
    #[test]
    fn exclusions_expand_own_coordinates() {
        let dir = temp_dir("exclusion-coordinates");
        let repo = dir.join("repo");
        let mid = |group: &str, artifact: &str| {
            dep(
                "mid",
                &format!(
                    "<exclusions><exclusion><groupId>{group}</groupId>\
                     <artifactId>{artifact}</artifactId></exclusion></exclusions>"
                ),
            )
        };
        let deps = |deps: &str| format!("<dependencies>{deps}</dependencies>");
        let managed = |list: &str| {
            format!(
                "<dependencyManagement>{}</dependencyManagement>",
                deps(list)
            )
        };
        install(&repo, "low", "");
        install(&repo, "app-other", "");
        install(&repo, "mid", &(dep("low", "") + &dep("app-other", "")));
        install(&repo, "lib", &mid("${project.groupId}", "low"));
        install_version(
            &repo,
            "bom",
            "1",
            &managed(&mid("${project.groupId}", "low")),
        );
        // 命令行给的值：Maven 4 不用在依赖库的 POM 里
        install(&repo, "undefined", &mid("g", "${excluded}"));

        let unversioned = deps(&dep("mid", "").replace("<version>1</version>", ""));
        let import = "<type>pom</type><scope>import</scope>";
        for (name, body, expected) in [
            (
                "group",
                deps(&mid("${project.groupId}", "low")),
                &["g:mid:1", "g:app-other:1"][..],
            ),
            (
                "artifact",
                deps(&mid("g", "${project.artifactId}-other")),
                &["g:mid:1", "g:low:1"],
            ),
            (
                "managed",
                managed(&mid("${project.groupId}", "low")) + &unversioned,
                &["g:mid:1", "g:app-other:1"],
            ),
            (
                "library",
                deps(&dep("lib", "")),
                &["g:lib:1", "g:mid:1", "g:app-other:1"],
            ),
            (
                "bom",
                managed(&dep("bom", import)) + &unversioned,
                &["g:mid:1", "g:app-other:1"],
            ),
            (
                "undefined",
                deps(&dep("undefined", "")),
                &["g:undefined:1", "g:mid:1", "g:low:1", "g:app-other:1"],
            ),
        ] {
            let app = dir.join(name);
            write(&app.join("app/.mvn/maven.config"), "-Dexcluded=low\n");
            set_user_properties(&app.join("app/pom.xml"), &[]);
            let (libs, _) = resolve_root(&app, repo.clone(), &body);
            assert_eq!(libs, expected, "{name}");
        }
        USER_PROPERTIES.with(|p| p.borrow_mut().clear());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #811：Maven 忽略无效 POM 的传递依赖。哪些写法算无效和 Maven 3.9.16 的结果逐条比过。
    #[test]
    fn invalid_descriptor_brings_no_transitive_dependencies() {
        let dir = temp_dir("invalid-pom");
        let repo = dir.join("repo");
        let raw = |group: &str, artifact: &str, extra: &str| {
            format!(
                "<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 {extra}</dependency>"
            )
        };
        let managed = |deps: &str| {
            format!(
                "<dependencyManagement><dependencies>{deps}</dependencies></dependencyManagement>"
            )
        };
        let deps = |extra: &str| format!("<dependencies>{}{extra}</dependencies>", dep("t", ""));
        let parent = |name: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>{name}</artifactId>\
                 <version>1</version></parent>"
            )
        };
        let import = "<type>pom</type><scope>import</scope>";
        install(&repo, "t", "");
        let bad = managed(&raw("${nope}", "z", "<version>1</version>"));
        install_version(&repo, "bad-parent", "1", &bad);
        let late = managed(&raw("${late}", "z", "<version>1</version>"));
        install_version(&repo, "late-parent", "1", &late);

        let version = "<version>1</version>";
        let undefined = "<version>${nope}</version>";
        let cases = [
            // 有效：传递依赖照常
            ("plain", deps(""), true),
            (
                "m-version",
                managed(&raw("g", "z", undefined)) + &deps(""),
                true,
            ),
            (
                "m-no-version",
                managed(&raw("g", "z", "")) + &deps(""),
                true,
            ),
            (
                "m-scope",
                managed(&raw("g", "z", "<version>1</version><scope>${nope}</scope>")) + &deps(""),
                true,
            ),
            (
                "m-unprefixed",
                managed(&raw("${groupId}", "z", version)) + &deps(""),
                true,
            ),
            (
                "m-system",
                managed(&raw("${java.version}", "z", version)) + &deps(""),
                true,
            ),
            (
                "late-child",
                parent("late-parent") + "<properties><late>g</late></properties>" + &deps(""),
                true,
            ),
            // 导入的 BOM 不在本地仓库里：缺版本号不能说明 POM 无效
            (
                "bom-missing",
                managed(&raw("g", "no-bom", &format!("{version}{import}")))
                    + &deps(&raw("g", "z", "<optional>true</optional>")),
                true,
            ),
            // 无效：传递依赖全部忽略
            ("m-group", bad.clone() + &deps(""), false),
            (
                "m-artifact",
                managed(&raw("g", "${nope}", version)) + &deps(""),
                false,
            ),
            ("m-bom", managed(&raw("g", "z", import)) + &deps(""), false),
            (
                "bad-bom",
                managed(&raw("g", "bad-parent", &format!("{version}{import}"))) + &deps(""),
                false,
            ),
            ("bad-child", parent("bad-parent") + &deps(""), false),
            (
                "d-group",
                deps(&raw(
                    "${nope}",
                    "z",
                    "<version>1</version><optional>true</optional>",
                )),
                false,
            ),
            (
                "d-no-version",
                deps(&raw("g", "z", "<optional>true</optional>")),
                false,
            ),
        ];
        for (name, body, valid) in cases {
            install_version(&repo, name, "1", &body);
            let root = format!("<dependencies>{}</dependencies>", dep(name, ""));
            let (libs, resolver) = resolve_root(&dir, repo.clone(), &root);
            let mut expected = vec![format!("g:{name}:1")];
            if valid {
                expected.push("g:t:1".to_owned());
            }
            assert_eq!(libs, expected, "{name}");
            assert!(
                resolver.missing.is_empty(),
                "{name}: {:?}",
                resolver.missing
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间取本地仓库里落在区间内的最高版本，不是下界。
    #[test]
    fn version_range_picks_highest_installed_version() {
        let dir = temp_dir("range-highest");
        let repo = dir.join("repo");
        for v in ["0.9", "1.0", "1.1"] {
            install_version(&repo, "lib", v, "");
        }
        let libs = |spec: &str| resolve_root(&dir, repo.clone(), &lib_dep(spec)).0;
        assert_eq!(libs("[1.0,2.0)"), ["g:lib:1.1"]);
        assert_eq!(libs("[1.0,1.1)"), ["g:lib:1.0"]);
        assert_eq!(libs("(,1.0]"), ["g:lib:1.0"]);
        // 硬性的单个版本和软性版本都不看仓库里有没有更高的
        assert_eq!(libs("[1.0]"), ["g:lib:1.0"]);
        assert_eq!(libs("1.0"), ["g:lib:1.0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Local Maven 3.9.9 / Resolver 1.9.22 hard-range oracle. A hard constraint
    /// can replace a nearer soft version, move the winning dependency path,
    /// and choose a lower candidate that satisfies every active hard range.
    /// The whole selected graph (jar, classifier, scope and DFS order) is checked.
    #[test]
    fn hard_version_range_arbitration_matches_maven_graph() {
        hard_range_arbitration_matrix(false);
    }

    #[test]
    fn hard_range_collector_matches_maven_graph() {
        hard_range_arbitration_matrix(true);
    }

    fn hard_range_arbitration_matrix(use_graph: bool) {
        let dir = temp_dir(if use_graph {
            "hard-range-collector"
        } else {
            "hard-range-arbitration"
        });
        let repo = dir.join("repo");
        for version in ["1.0", "1.1", "1.2", "1.3", "2.0"] {
            install_version(&repo, "leaf", version, "");
            install_version(&repo, "other", version, "");
            install_version(&repo, "lib", version, &format!("<dependencies><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>{version}</version></dependency></dependencies>"));
            write(
                &repo.join(format!("g/lib/{version}/lib-{version}-tests.jar")),
                "",
            );
        }
        install_version(
            &repo,
            "chain",
            "1.0",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>other</artifactId><version>[1.0,1.1]</version></dependency><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>1.0</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "chain",
            "1.1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>1.1</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "chain",
            "1.2",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>1.2</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "chain",
            "1.3",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>other</artifactId><version>[1.2,2.0)</version></dependency><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>1.3</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "chain",
            "2.0",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>2.0</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "chain_range",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>chain</artifactId><version>[1.1,2.0)</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "choice",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "choice",
            "2",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "choice_wrapper",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>choice</artifactId><version>2</version></dependency></dependencies>"#,
        );
        install_version(&repo, "marker", "1", r#""#);
        install_version(
            &repo,
            "range_child_runtime",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version><scope>runtime</scope></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_child_test",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version><scope>test</scope></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_disjoint",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.0,1.1]</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_exact",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.2]</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_excluded_leaf",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version><exclusions><exclusion><groupId>g</groupId><artifactId>leaf</artifactId></exclusion></exclusions></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_hi",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_low",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.0,1.2]</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_mid",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,1.3]</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_optional",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version><optional>true</optional></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_soft",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.1</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_top",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.2,2.0)</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "range_union",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.0,1.2],[2.0,2.0]</version></dependency></dependencies>"#,
        );
        install_version(
            &repo,
            "test_range",
            "1",
            r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version><classifier>tests</classifier></dependency></dependencies>"#,
        );
        type OracleCase = (&'static str, &'static str, &'static [(&'static str, Scope)]);
        let cases: &[OracleCase] = &[
            (
                "direct_soft_range",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "direct_soft_range_reverse",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "direct_soft_satisfies",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.2</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                ],
            ),
            (
                "direct_soft_satisfies_reverse",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.2</version></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                ],
            ),
            (
                "intersect_low_high",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>range_low</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_low/1/range_low-1.jar", Scope::Compile),
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                ],
            ),
            (
                "intersect_high_low",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>range_low</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                    ("g/range_low/1/range_low-1.jar", Scope::Compile),
                ],
            ),
            (
                "union_intersection_nonmax",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>range_union</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>range_mid</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_union/1/range_union-1.jar", Scope::Compile),
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                    ("g/range_mid/1/range_mid-1.jar", Scope::Compile),
                ],
            ),
            (
                "union_intersection_nonmax_reverse",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>range_mid</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>range_union</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_mid/1/range_mid-1.jar", Scope::Compile),
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                    ("g/range_union/1/range_union-1.jar", Scope::Compile),
                ],
            ),
            (
                "exact_range_constraint",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_exact</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_exact/1/range_exact-1.jar", Scope::Compile),
                    ("g/lib/1.2/lib-1.2.jar", Scope::Compile),
                    ("g/leaf/1.2/leaf-1.2.jar", Scope::Compile),
                ],
            ),
            (
                "managed_soft_overrides_transitive_range",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies><dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency></dependencies></dependencyManagement>"#,
                &[
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                ],
            ),
            (
                "managed_hard_applies_transitive",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_soft</artifactId><version>1</version></dependency></dependencies><dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.1,2.0)</version></dependency></dependencies></dependencyManagement>"#,
                &[
                    ("g/range_soft/1/range_soft-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "exclude_hard_constraint",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version><exclusions><exclusion><groupId>g</groupId><artifactId>lib</artifactId></exclusion></exclusions></dependency></dependencies>"#,
                &[
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                ],
            ),
            (
                "exclude_leaf_on_nearest",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version><exclusions><exclusion><groupId>g</groupId><artifactId>leaf</artifactId></exclusion></exclusions></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "exclude_leaf_on_range_winner",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_excluded_leaf</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    (
                        "g/range_excluded_leaf/1/range_excluded_leaf-1.jar",
                        Scope::Compile,
                    ),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "direct_runtime_transitive_compile",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version><scope>runtime</scope></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Runtime),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Runtime),
                ],
            ),
            (
                "direct_compile_transitive_runtime",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_child_runtime</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    (
                        "g/range_child_runtime/1/range_child_runtime-1.jar",
                        Scope::Compile,
                    ),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "direct_compile_transitive_test",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_child_test</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                    (
                        "g/range_child_test/1/range_child_test-1.jar",
                        Scope::Compile,
                    ),
                ],
            ),
            (
                "direct_compile_test_parent",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version><scope>test</scope></dependency></dependencies>"#,
                &[
                    ("g/range_hi/1/range_hi-1.jar", Scope::Test),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "direct_compile_optional",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_optional</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                    ("g/range_optional/1/range_optional-1.jar", Scope::Compile),
                ],
            ),
            (
                "classifier_distinct",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>test_range</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                    ("g/test_range/1/test_range-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3-tests.jar", Scope::Compile),
                ],
            ),
            (
                "classifier_same",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version><type>test-jar</type></dependency><dependency><groupId>g</groupId><artifactId>test_range</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/test_range/1/test_range-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3-tests.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "loser_parent_range",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>choice</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>choice_wrapper</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/choice/1/choice-1.jar", Scope::Compile),
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                    ("g/choice_wrapper/1/choice_wrapper-1.jar", Scope::Compile),
                ],
            ),
            (
                "loser_parent_range_reverse",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>choice_wrapper</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>choice</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/choice_wrapper/1/choice_wrapper-1.jar", Scope::Compile),
                    ("g/choice/1/choice-1.jar", Scope::Compile),
                    ("g/lib/1.0/lib-1.0.jar", Scope::Compile),
                    ("g/leaf/1.0/leaf-1.0.jar", Scope::Compile),
                ],
            ),
            (
                "stale_transitive_hard_constraints",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>chain</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>chain_range</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>other</artifactId><version>1.0</version></dependency></dependencies>"#,
                &[
                    ("g/chain_range/1/chain_range-1.jar", Scope::Compile),
                    ("g/chain/1.3/chain-1.3.jar", Scope::Compile),
                    ("g/other/1.3/other-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "stale_transitive_hard_constraints_reverse",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>chain_range</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>chain</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>other</artifactId><version>1.0</version></dependency></dependencies>"#,
                &[
                    ("g/chain_range/1/chain_range-1.jar", Scope::Compile),
                    ("g/chain/1.3/chain-1.3.jar", Scope::Compile),
                    ("g/other/1.3/other-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
            (
                "ordering_with_marker",
                r#"<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>marker</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>range_hi</artifactId><version>1</version></dependency></dependencies>"#,
                &[
                    ("g/marker/1/marker-1.jar", Scope::Compile),
                    ("g/range_hi/1/range_hi-1.jar", Scope::Compile),
                    ("g/lib/1.3/lib-1.3.jar", Scope::Compile),
                    ("g/leaf/1.3/leaf-1.3.jar", Scope::Compile),
                ],
            ),
        ];
        let mut wrong = Vec::new();
        for (name, body, expected) in cases {
            let root = dir.join(name).join("pom.xml");
            write(&root, &format!("<project><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version>{body}</project>"));
            let mut resolver = resolver(repo.clone());
            let effective = resolver.effective(&root, 0).unwrap();
            let resolved = if use_graph {
                match range_graph::collect_and_select(&resolver, &effective) {
                    Ok(plan) => plan.dependencies,
                    Err(error) => {
                        wrong.push(format!("{name}: collector {error:?}"));
                        continue;
                    }
                }
            } else {
                resolver.resolve_dependencies(&effective)
            };
            let actual: Vec<_> = resolved
                .into_iter()
                .filter_map(|dep| match dep {
                    ResolvedDep::Library { jar, scope, .. } => Some((
                        jar.strip_prefix(&repo)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                        scope,
                    )),
                    _ => None,
                })
                .collect();
            let actual: Vec<_> = actual
                .iter()
                .map(|(path, scope)| (path.as_str(), *scope))
                .collect();
            if actual != *expected || !resolver.missing.is_empty() {
                wrong.push(format!(
                    "{name}: {actual:?}, expected {expected:?}, missing {:?}",
                    resolver.missing
                ));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The actual reactor range winner is the module's classes, not the
    /// conflicting direct dependency's installed jar or its transitive leaf.
    #[test]
    fn hard_range_can_select_a_reactor_module_over_a_nearer_repository_version() {
        hard_range_reactor_matrix(false);
    }

    #[test]
    fn hard_range_collector_can_select_reactor_module() {
        hard_range_reactor_matrix(true);
    }

    fn hard_range_reactor_matrix(use_graph: bool) {
        let dir = temp_dir(if use_graph {
            "hard-range-collector-reactor"
        } else {
            "hard-range-reactor"
        });
        let repo = dir.join("repo");
        for version in ["1.0", "1.2"] {
            install_version(&repo, "leaf", version, "");
            install_version(&repo, "lib", version, &format!("<dependencies><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>{version}</version></dependency></dependencies>"));
        }
        install_version(&repo, "range_exact", "1", &lib_dep("[1.2]"));
        let lib = dir.join("lib/pom.xml");
        write(&lib, "<project><groupId>g</groupId><artifactId>lib</artifactId><version>1.2</version><dependencies><dependency><groupId>g</groupId><artifactId>leaf</artifactId><version>1.2</version></dependency></dependencies></project>");
        let app = dir.join("app/pom.xml");
        write(&app, "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version><dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range_exact</artifactId><version>1</version></dependency></dependencies></project>");
        let mut resolver = resolver(repo);
        resolver.index_reactor(&[lib.clone(), app.clone()]);
        let effective = resolver.effective(&app, 0).unwrap();
        let resolved = if use_graph {
            range_graph::collect_and_select(&resolver, &effective)
                .unwrap()
                .dependencies
        } else {
            resolver.resolve_dependencies(&effective)
        };
        let actual: Vec<_> = resolved
            .into_iter()
            .map(|dep| match dep {
                ResolvedDep::Library { name, .. } => name,
                ResolvedDep::Module { pom, .. } if pom == lib => "reactor-lib:1.2".into(),
                _ => "unexpected".into(),
            })
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(actual, ["g:range_exact:1", "reactor-lib:1.2", "g:leaf:1.2"]);
    }

    #[test]
    fn hard_range_collector_reports_disjoint_constraints_without_import_side_effects() {
        let dir = temp_dir("hard-range-collector-disjoint");
        let repo = dir.join("repo");
        for version in ["1.0", "1.1", "1.2"] {
            install_version(&repo, "lib", version, "");
        }
        install_version(&repo, "range", "1", &lib_dep("[1.1,2.0)"));
        let root = dir.join("app/pom.xml");
        write(&root, &pom("g", "app", "<dependency><groupId>g</groupId><artifactId>lib</artifactId><version>[1.0]</version></dependency><dependency><groupId>g</groupId><artifactId>range</artifactId><version>1</version></dependency>"));
        let mut resolver = resolver(repo);
        let effective = resolver.effective(&root, 0).unwrap();
        assert!(matches!(
            range_graph::collect_and_select(&resolver, &effective),
            Err(range_graph::GraphError::Selection(
                range_graph::SelectError::Conflict { .. }
            ))
        ));
        assert!(resolver.missing.is_empty());
        assert!(resolver.repository_modules.is_empty());
        let result = resolver.resolve_dependencies(&effective);
        assert!(
            !result.is_empty(),
            "retain a best-effort classpath for editing"
        );
        assert!(
            resolver.missing.is_empty(),
            "do not fabricate a missing artifact for a range conflict"
        );
        assert_eq!(resolver.messages.len(), 1, "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_range_collector_declines_incomplete_candidates_without_import_side_effects() {
        let dir = temp_dir("hard-range-collector-incomplete");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        install_version(&repo, "lib", "1.1", "");
        std::fs::remove_file(repo.join("g/lib/1.1/lib-1.1.jar")).unwrap();
        let root = dir.join("app/pom.xml");
        write(&root, &format!("<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>{}</project>", lib_dep("[1.0,2.0)")));
        let mut resolver = resolver(repo);
        let effective = resolver.effective(&root, 0).unwrap();
        assert!(matches!(
            range_graph::collect_and_select(&resolver, &effective),
            Err(range_graph::GraphError::Incomplete)
        ));
        assert!(resolver.missing.is_empty());
        assert!(resolver.repository_modules.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_range_mediation_commits_only_selected_repository_facts() {
        let dir = temp_dir("hard-range-selected-facts");
        let repo = dir.join("repo");
        install_version(&repo, "old_child", "1", "");
        install_version(&repo, "new_child", "1", "");
        install_version(
            &repo,
            "lib",
            "1.0",
            &format!("<dependencies>{}</dependencies>", dep("old_child", "")),
        );
        install_version(
            &repo,
            "lib",
            "1.1",
            &format!("<dependencies>{}</dependencies>", dep("new_child", "")),
        );
        install_version(&repo, "range", "1", &lib_dep("[1.1,2.0)"));
        let (libs, resolver) = resolve_root(&dir, repo, "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range</artifactId><version>1</version></dependency></dependencies>");
        assert_eq!(libs, ["g:range:1", "g:lib:1.1", "g:new_child:1"]);
        let mut facts: Vec<_> = resolver
            .repository_modules
            .iter()
            .map(|coord| coord.artifact.as_str())
            .collect();
        facts.sort_unstable();
        assert_eq!(facts, ["lib", "new_child", "range"]);
        assert!(resolver.missing.is_empty());
        assert!(resolver.messages.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 3.9.9 resolves hard ranges from complete parent/BOM descriptors,
    /// including inherited dependencies, property overrides, and import order.
    #[test]
    fn hard_range_mediates_complete_parent_and_bom_descriptors() {
        let dir = temp_dir("hard-range-descriptor-models");
        let repo = dir.join("repo");
        let dependency = |name: &str, version: Option<&str>| {
            let v = version.map_or(String::new(), |v| format!("<version>{v}</version>"));
            format!(
                "<dependency><groupId>g</groupId><artifactId>{name}</artifactId>{v}</dependency>"
            )
        };
        let deps = |d: &str| format!("<dependencies>{d}</dependencies>");
        let dm = |d: &str| format!("<dependencyManagement>{}</dependencyManagement>", deps(d));
        let parent = |name: &str| {
            format!("<parent><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version><relativePath/></parent>")
        };
        let bom = |name: &str| {
            dependency(name, Some("1")).replace(
                "</dependency>",
                "<type>pom</type><scope>import</scope></dependency>",
            )
        };
        let hard = dependency("lib", Some("[1.1,2.0)"));
        let low = dependency("lib", Some("[1.0,1.2]"));
        let unversioned = deps(&dependency("lib", None));
        for v in ["1.0", "1.1", "1.2", "1.3"] {
            install_version(&repo, "leaf", v, "");
            install_version(&repo, "lib", v, &deps(&dependency("leaf", Some(v))));
        }
        for (name, body) in [
            ("parent-managed", dm(&hard)),
            ("parent-inherited", deps(&hard)),
            (
                "parent-prop",
                format!(
                    "<properties><range>[1.0,1.1]</range></properties>{}",
                    dm(&dependency("lib", Some("${range}")))
                ),
            ),
            ("bom-hi", dm(&hard)),
            ("bom-low", dm(&low)),
            ("bom-nested", dm(&bom("bom-hi"))),
            ("bom-parent", parent("parent-managed")),
            ("parent-bom", dm(&bom("bom-hi"))),
        ] {
            install_version(
                &repo,
                name,
                "1",
                &format!("<packaging>pom</packaging>{body}"),
            );
        }
        for (name, body) in [
            (
                "managed",
                format!("{}{unversioned}", parent("parent-managed")),
            ),
            ("inherited", parent("parent-inherited")),
            (
                "override",
                format!(
                    "{}<properties><range>[1.1,2.0)</range></properties>{unversioned}",
                    parent("parent-prop")
                ),
            ),
            ("bom", format!("{}{unversioned}", dm(&bom("bom-hi")))),
            ("nested", format!("{}{unversioned}", dm(&bom("bom-nested")))),
            (
                "bom-with-parent",
                format!("{}{unversioned}", dm(&bom("bom-parent"))),
            ),
            (
                "hi-first",
                format!(
                    "{}{unversioned}",
                    dm(&format!("{}{}", bom("bom-hi"), bom("bom-low")))
                ),
            ),
            (
                "low-first",
                format!(
                    "{}{unversioned}",
                    dm(&format!("{}{}", bom("bom-low"), bom("bom-hi")))
                ),
            ),
            (
                "own",
                format!("{}{unversioned}", dm(&format!("{}{hard}", bom("bom-low")))),
            ),
            (
                "inherited-bom",
                format!("{}{unversioned}", parent("parent-bom")),
            ),
        ] {
            install_version(&repo, name, "1", &body);
        }
        let mut errors = Vec::new();
        for name in [
            "managed",
            "inherited",
            "override",
            "bom",
            "nested",
            "bom-with-parent",
            "hi-first",
            "low-first",
            "own",
            "inherited-bom",
        ] {
            for reverse in [false, true] {
                // For the low-first BOM, choose a direct version outside its
                // range so that the graph must select the highest valid 1.2.
                let direct =
                    dependency("lib", Some(if name == "low-first" { "1.3" } else { "1.0" }));
                let indirect = dependency(name, Some("1"));
                let body = if reverse {
                    format!("{indirect}{direct}")
                } else {
                    format!("{direct}{indirect}")
                };
                let (actual, resolver) = resolve_root(&dir, repo.clone(), &deps(&body));
                let v = if name == "low-first" { "1.2" } else { "1.3" };
                let expected = [
                    format!("g:{name}:1"),
                    format!("g:lib:{v}"),
                    format!("g:leaf:{v}"),
                ];
                if actual != expected
                    || !resolver.messages.is_empty()
                    || !resolver.missing.is_empty()
                {
                    errors.push(format!("{name} reverse={reverse}: {actual:?}, expected {expected:?}, messages {:?}", resolver.messages));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    #[test]
    fn hard_range_descriptor_incomplete_or_dynamic_model_is_not_committed() {
        let dir = temp_dir("hard-range-descriptor-fallback");
        let repo = dir.join("repo");
        for version in ["1.0", "1.3"] {
            install_version(&repo, "lib", version, "");
        }
        install_version(&repo, "plain-range", "1", &lib_dep("[1.1,2.0)"));
        let parent = |name: &str, version: &str| {
            format!("<parent><groupId>g</groupId><artifactId>{name}</artifactId><version>{version}</version><relativePath/></parent>")
        };
        let bom = |name: &str, version: &str| {
            format!("<dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>{name}</artifactId><version>{version}</version><scope>import</scope><type>pom</type></dependency></dependencies></dependencyManagement>")
        };
        install_version(&repo, "cycle-a", "1", &bom("cycle-b", "1"));
        install_version(&repo, "cycle-b", "1", &bom("cycle-a", "1"));
        install_version(&repo, "parent", "1", "<packaging>pom</packaging>");
        install_version(&repo, "parent", "2", "<packaging>pom</packaging>");
        install_version(&repo, "relocated-bom", "1", "<distributionManagement><relocation><artifactId>parent</artifactId></relocation></distributionManagement>");
        let root = dir.join("app/pom.xml");
        for (name, body) in [
            ("missing-parent", parent("absent", "1")),
            ("missing-bom", bom("absent", "1")),
            ("cyclic-bom", bom("cycle-a", "1")),
            ("dynamic-parent", parent("parent", "[1,2]")),
            ("dynamic-bom", bom("parent", "[1,2]")),
            ("relocated-bom", bom("relocated-bom", "1")),
        ] {
            install_version(&repo, "uncertain", "1", &body);
            write(&root, &pom("g", "app", "<dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>plain-range</artifactId><version>1</version></dependency><dependency><groupId>g</groupId><artifactId>uncertain</artifactId><version>1</version></dependency>"));
            let mut resolver = resolver(repo.clone());
            let effective = resolver.effective(&root, 0).unwrap();
            assert!(
                matches!(
                    range_graph::collect_and_select(&resolver, &effective),
                    Err(range_graph::GraphError::Incomplete | range_graph::GraphError::Unsupported)
                ),
                "{name}"
            );
            assert!(resolver.repository_modules.is_empty(), "{name}");
            assert!(resolver.missing.is_empty(), "{name}");
            assert!(resolver.messages.is_empty(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_range_descriptor_facts_are_local_to_selected_occurrences() {
        let dir = temp_dir("hard-range-descriptor-facts");
        let repo = dir.join("repo");
        install_version(&repo, "bom-shared", "1", "<packaging>pom</packaging>");
        for (version, parent, bom, leaf) in [
            ("1.0", "parent-old", "bom-old", "leaf-old"),
            ("1.3", "parent-new", "bom-new", "leaf-new"),
        ] {
            install_version(&repo, leaf, "1", "");
            install_version(&repo, bom, "1", &format!("<packaging>pom</packaging><dependencyManagement><dependencies>{}</dependencies></dependencyManagement>", dep(leaf, "")));
            install_version(&repo, parent, "1", &format!("<packaging>pom</packaging><dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>{bom}</artifactId><version>1</version><scope>import</scope><type>pom</type></dependency><dependency><groupId>g</groupId><artifactId>bom-shared</artifactId><version>1</version><scope>import</scope><type>pom</type></dependency></dependencies></dependencyManagement>"));
            install_version(&repo, "lib", version, &format!("<parent><groupId>g</groupId><artifactId>{parent}</artifactId><version>1</version><relativePath/></parent><dependencies><dependency><groupId>g</groupId><artifactId>{leaf}</artifactId></dependency></dependencies>"));
        }
        install_version(&repo, "range", "1", &lib_dep("[1.1,2.0)"));
        let root = dir.join("app/pom.xml");
        write(&root, &pom("g", "app", "<dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range</artifactId><version>1</version></dependency>"));
        let mut resolver = resolver(repo);
        let effective = resolver.effective(&root, 0).unwrap();
        let plan = range_graph::collect_and_select(&resolver, &effective).unwrap();
        let mut facts: Vec<_> = plan
            .repository_modules
            .iter()
            .map(|coord| coord.artifact.as_str())
            .collect();
        facts.sort_unstable();
        assert_eq!(
            facts,
            [
                "bom-new",
                "bom-shared",
                "leaf-new",
                "lib",
                "parent-new",
                "range"
            ]
        );
        assert!(resolver.repository_modules.is_empty());
        let names: Vec<_> = plan
            .dependencies
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["g:range:1", "g:lib:1.3", "g:leaf-new:1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_hard_range_conflict_preserves_warned_best_effort_graph() {
        let dir = temp_dir("hard-range-incomplete-fallback");
        let repo = dir.join("repo");
        for version in ["1.0", "1.1", "1.2"] {
            install_version(&repo, "lib", version, "");
        }
        // Existing local import can use 1.1, but Maven might select the 1.2
        // descriptor. Do not claim a complete graph without its jar.
        std::fs::remove_file(repo.join("g/lib/1.2/lib-1.2.jar")).unwrap();
        install_version(&repo, "range", "1", &lib_dep("[1.1,2.0)"));
        let (libs, resolver) = resolve_root(&dir, repo, "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1.0</version></dependency><dependency><groupId>g</groupId><artifactId>range</artifactId><version>1</version></dependency></dependencies>");
        assert_eq!(libs, ["g:lib:1.0", "g:range:1"]);
        assert!(resolver.missing.is_empty());
        assert_eq!(resolver.messages.len(), 1, "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 元版本 `RELEASE` / `LATEST`：没有 metadata 时取本地最高的（`RELEASE` 不算 SNAPSHOT），
    /// metadata 记下的版本有构件时用它；经由传递依赖到达时也不算缺件。
    #[test]
    fn meta_versions_resolve_to_installed_versions() {
        let dir = temp_dir("meta-version");
        let repo = dir.join("repo");
        for v in ["1.0", "1.2", "2.0-SNAPSHOT"] {
            install_version(&repo, "lib", v, "");
        }
        let libs = |spec: &str| resolve_root(&dir, repo.clone(), &lib_dep(spec)).0;
        assert_eq!(libs("RELEASE"), ["g:lib:1.2"]);
        assert_eq!(libs("LATEST"), ["g:lib:2.0-SNAPSHOT"]);

        write(
            &repo.join("g/lib/maven-metadata-central.xml"),
            "<metadata><groupId>g</groupId><artifactId>lib</artifactId><versioning>\
             <latest>1.0</latest><release>1.0</release></versioning></metadata>",
        );
        assert_eq!(libs("RELEASE"), ["g:lib:1.0"]);
        assert_eq!(libs("LATEST"), ["g:lib:1.0"]);
        // metadata 记下的版本没有装进本地仓库时，退回本地的版本目录
        write(
            &repo.join("g/lib/maven-metadata-central.xml"),
            "<metadata><versioning><release>3.0</release></versioning></metadata>",
        );
        assert_eq!(libs("RELEASE"), ["g:lib:1.2"]);

        install_version(&repo, "mid", "1", &lib_dep("RELEASE"));
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:mid:1", "g:lib:1.2"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// classifier 插值后为空（属性默认值为空、只在某个 profile 里才赋值）时和 Maven 一样当作没有
    /// classifier：找的是普通 jar；传递依赖也能对上根模块里不带 classifier 的
    /// `dependencyManagement` 条目，用受管版本。
    #[test]
    fn empty_classifier_is_no_classifier() {
        let dir = temp_dir("empty-classifier");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1", "");
        install_version(&repo, "managed", "2", "");
        install_version(
            &repo,
            "mid",
            "1",
            "<properties><c></c></properties><dependencies><dependency>\
             <groupId>g</groupId><artifactId>managed</artifactId><version>3</version>\
             <classifier>${c}</classifier></dependency></dependencies>",
        );
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<properties><native.classifier></native.classifier></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>managed</artifactId><version>2</version></dependency>\
             </dependencies></dependencyManagement>\
             <dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>1</version><classifier>${native.classifier}</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:1", "g:mid:1", "g:managed:2"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 老坐标在仓库里只剩一个 `<relocation>` POM 时（`com.lowagie:itext:4.2.1`、
    /// `org.hibernate:hibernate-validator` 都是这样），和 Maven 一样按新坐标找 jar，
    /// 不能报“本地仓库里没有 …(jar)”。
    #[test]
    fn relocation_pom_resolves_the_relocated_artifact() {
        let dir = temp_dir("relocation");
        let repo = dir.join("repo");
        write(
            &repo.join("g/old/1/old-1.pom"),
            "<project><groupId>g</groupId><artifactId>old</artifactId><version>1</version>\
             <distributionManagement><relocation><groupId>h</groupId>\
             <artifactId>new</artifactId><version>2</version></relocation>\
             </distributionManagement></project>",
        );
        write(
            &repo.join("h/new/2/new-2.pom"),
            "<project><groupId>h</groupId><artifactId>new</artifactId><version>2</version></project>",
        );
        write(&repo.join("h/new/2/new-2.jar"), "");
        // 经由传递依赖到达，和项目直接声明一样走 relocation
        install_version(
            &repo,
            "mid",
            "1",
            &format!("<dependencies>{}</dependencies>", dep("old", "")),
        );
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:mid:1", "h:new:2"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// relocation 没写版本时沿用原来的版本（`org.hibernate:hibernate-validator:6.2.5.Final`
    /// 迁到 `org.hibernate.validator:hibernate-validator` 就是这种）。
    #[test]
    fn relocation_without_version_keeps_the_original_version() {
        let dir = temp_dir("relocation-version");
        let repo = dir.join("repo");
        write(
            &repo.join("g/old/1/old-1.pom"),
            "<project><groupId>g</groupId><artifactId>old</artifactId><version>1</version>\
             <distributionManagement><relocation><groupId>h</groupId>\
             <artifactId>new</artifactId></relocation></distributionManagement></project>",
        );
        write(
            &repo.join("h/new/1/new-1.pom"),
            "<project><groupId>h</groupId><artifactId>new</artifactId><version>1</version></project>",
        );
        write(&repo.join("h/new/1/new-1.jar"), "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>old</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["h:new:1"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `io.quarkus:quarkus-junit5` 这样的 POM：版本只写在 `<parent>` 里，relocation 写的是 `${project.version}`。
    fn install_relocated_to_own_version(repo: &Path) {
        write(
            &repo.join("g/old/1/old-1.pom"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><artifactId>old</artifactId>\
             <distributionManagement><relocation><artifactId>new</artifactId>\
             <version>${project.version}</version></relocation></distributionManagement></project>",
        );
        install_version(repo, "new", "1", "");
    }

    #[test]
    fn relocation_to_the_inherited_version() {
        let dir = temp_dir("relocation-own-version");
        let repo = dir.join("repo");
        install_relocated_to_own_version(&repo);
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            &format!(
                "<dependencies>{}</dependencies>",
                with_version(dep("old", ""), "1")
            ),
        );
        assert_eq!(libs, ["g:new:1"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 对新坐标再套一遍受管信息和排除项：会改变结果时仍算缺件，由 `mvn` 决定。
    #[test]
    fn managed_or_excluded_relocation_targets_are_left_to_maven() {
        let excluded = "<exclusions><exclusion><groupId>g</groupId><artifactId>new</artifactId>\
                        </exclusion></exclusions>";
        let new = |version: &str, extra: &str| with_version(dep("new", extra), version);
        let scope_only = new("1", "<scope>test</scope>").replace("<version>1</version>", "");
        for (direct, managed, exclusions, resolved) in [
            (false, new("1", ""), "", true),
            (false, new("2", ""), "", false),
            (false, scope_only, "", false),
            (false, new("1", excluded), "", false),
            (false, String::new(), excluded, false),
            // 直接依赖的版本不受管理，受管的排除项照样生效
            (true, new("2", ""), "", true),
            (true, new("1", excluded), "", false),
        ] {
            let dir = temp_dir("relocation-managed");
            let repo = dir.join("repo");
            install_relocated_to_own_version(&repo);
            install_version(&repo, "new", "2", "");
            let old = dep("old", "");
            install_version(
                &repo,
                "lib",
                "1",
                &format!("<dependencies>{old}</dependencies>"),
            );
            let own = if direct { old } else { dep("lib", exclusions) };
            let (libs, resolver) = resolve_root(
                &dir,
                repo,
                &format!(
                    "<dependencyManagement><dependencies>{managed}</dependencies>\
                     </dependencyManagement><dependencies>{own}</dependencies>"
                ),
            );
            let case = format!("{direct} {managed} {exclusions}");
            assert_eq!(libs.contains(&"g:new:1".to_owned()), resolved, "{case}");
            assert!(!libs.contains(&"g:new:2".to_owned()), "{case}");
            assert_eq!(resolver.missing.is_empty(), resolved, "{case}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 依赖直接写了时间戳快照版本：构件在基础版本 `-SNAPSHOT` 的目录里，文件名带时间戳。
    #[test]
    fn timestamped_snapshot_lives_in_the_base_version_directory() {
        let dir = temp_dir("timestamped-snapshot");
        let repo = dir.join("repo");
        let version = "21-20261109.075827-4";
        let base = repo.join("g/auth/21-SNAPSHOT");
        write(
            &base.join(format!("auth-{version}.pom")),
            &format!("<project><groupId>g</groupId><artifactId>auth</artifactId><version>{version}</version></project>"),
        );
        write(&base.join(format!("auth-{version}.jar")), "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            &format!(
                "<dependencies><dependency><groupId>g</groupId><artifactId>auth</artifactId>\
                 <version>{version}</version></dependency></dependencies>"
            ),
        );
        assert_eq!(libs, [format!("g:auth:{version}")]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        assert_eq!(snapshot_base_version("1.0-SNAPSHOT"), None);
        assert_eq!(snapshot_base_version("1.0-20240101.120000"), None);
        assert_eq!(
            snapshot_base_version("2.1.0-rc-20240101.120000-12").as_deref(),
            Some("2.1.0-rc-SNAPSHOT")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// relocation 绕成环时停下（Maven 会报错），不无限循环。
    #[test]
    fn relocation_loop_terminates() {
        let dir = temp_dir("relocation-loop");
        let repo = dir.join("repo");
        let relocate = |from: &str, to: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{from}</artifactId><version>1</version>\
                 <distributionManagement><relocation><groupId>g</groupId>\
                 <artifactId>{to}</artifactId></relocation></distributionManagement></project>"
            )
        };
        write(&repo.join("g/a/1/a-1.pom"), &relocate("a", "b"));
        write(&repo.join("g/b/1/b-1.pom"), &relocate("b", "a"));
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert!(libs.is_empty());
        assert_eq!(resolver.missing_names, ["g:a:1 (jar)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缺的构件带 classifier 时，提示里写出 classifier：同一坐标的两个 classifier 不再是两条一样的提示。
    #[test]
    fn missing_note_names_the_classifier() {
        let dir = temp_dir("missing-classifier");
        let (libs, resolver) = resolve_root(
            &dir,
            dir.join("repo"),
            "<dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version><classifier>left</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version><classifier>right</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>b</artifactId>\
             <version>1</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>c</artifactId>\
             <version>1</version><type>test-jar</type></dependency></dependencies>",
        );
        assert!(libs.is_empty());
        assert_eq!(
            resolver.missing_names,
            [
                "g:a:1:left (jar)",
                "g:a:1:right (jar)",
                "g:b:1 (jar)",
                // 和写 `<classifier>tests</classifier>` 的是同一个文件，提示也一样（多个根合并时按文字去重）
                "g:c:1:tests (jar)",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<type>pom</type>` 的依赖不在本地仓库里：它带进来的依赖全都缺，要提示出来。
    #[test]
    fn missing_pom_dependency_is_noted() {
        let dir = temp_dir("missing-pom-dep");
        let (libs, resolver) = resolve_root(
            &dir,
            dir.join("repo"),
            "<dependencies><dependency><groupId>g</groupId><artifactId>bundle</artifactId>\
             <version>1.0-SNAPSHOT</version><type>pom</type></dependency></dependencies>",
        );
        assert!(libs.is_empty());
        assert_eq!(resolver.missing_names, ["g:bundle:1.0-SNAPSHOT (pom)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 也是 relocation 时按新坐标读属性。
    #[test]
    fn relocated_parent_pom_is_followed() {
        let dir = temp_dir("relocation-parent");
        let repo = dir.join("repo");
        write(
            &repo.join("g/parent/1/parent-1.pom"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><distributionManagement><relocation>\
             <groupId>h</groupId><artifactId>parent</artifactId><version>2</version>\
             </relocation></distributionManagement></project>",
        );
        write(
            &repo.join("h/parent/2/parent-2.pom"),
            "<project><groupId>h</groupId><artifactId>parent</artifactId><version>2</version>\
             <packaging>pom</packaging><properties><v>2</v></properties></project>",
        );
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version><relativePath/></parent><artifactId>app</artifactId></project>",
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        assert_eq!(eff.properties.get("v").map(String::as_str), Some("2"));
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 下载失败只留下 `*.lastUpdated` 的版本目录不是候选，即使它是区间里最高的
    /// （guava 经由 equinox.preferences 依赖 `org.osgi.service.prefs:[1.1.0,1.2.0)` 时就有这样的目录）。
    #[test]
    fn version_range_skips_versions_without_artifacts() {
        let dir = temp_dir("range-osgi");
        let repo = dir.join("repo");
        let lib = repo.join("g/lib");
        write(&lib.join("1.1.9/lib-1.1.9.jar.lastUpdated"), "");
        write(&lib.join("1.1.9/lib-1.1.9.pom.lastUpdated"), "");
        install_version(&repo, "lib", "1.1.1", "");
        install_version(&repo, "lib", "1.1.2", "");
        // 和 guava 一样经由传递依赖到达
        install_version(&repo, "mid", "1", &lib_dep("[1.1.0,1.2.0)"));
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:mid:1", "g:lib:1.1.2"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 候选版本得有依赖要用的那个文件：只有 pom 的 3.8.2 不能顶掉有 jar 的 3.8.1；
    /// test-jar 依赖要的是 `-tests.jar`。
    #[test]
    fn version_range_requires_the_dependency_file() {
        let dir = temp_dir("range-pom-only");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "3.8.1", "");
        install_version(&repo, "lib", "3.8.2", "");
        std::fs::remove_file(repo.join("g/lib/3.8.2/lib-3.8.2.jar")).unwrap();
        write(&repo.join("g/lib/3.8.1/lib-3.8.1-tests.jar"), "");
        let (libs, resolver) = resolve_root(&dir, repo.clone(), &lib_dep("[3.8.1,3.8.3)"));
        assert_eq!(libs, ["g:lib:3.8.1"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        install_version(&repo, "lib", "3.8.2", "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>[3.8.1,3.8.3)</version><type>test-jar</type></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:3.8.1"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.0 有 pom 和 jar，1.1 只有 pom（别的工程留下的）：区间 `[1.0,2.0)` 选已有 jar 的 1.0，
    /// 不选只有 pom 的 1.1，不报缺件。
    #[test]
    fn version_range_skips_pom_only_higher_version() {
        let dir = temp_dir("range-pom-only-1-1");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        install_version(&repo, "lib", "1.1", "");
        std::fs::remove_file(repo.join("g/lib/1.1/lib-1.1.jar")).unwrap();
        let (libs, resolver) = resolve_root(&dir, repo, &lib_dep("[1.0,2.0)"));
        assert_eq!(libs, ["g:lib:1.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间也用在 zip 这类不是 jar 的依赖上：候选按 `.zip` 判断，只有 pom 的更高版本不算；
    /// 选中 1.2 后不报缺件，照样读它的 pom、展开传递依赖。
    #[test]
    fn version_range_on_non_jar_type() {
        let dir = temp_dir("range-zip");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        install_version(&repo, "dist", "1.2", &lib_dep("1.0"));
        std::fs::remove_file(repo.join("g/dist/1.2/dist-1.2.jar")).unwrap();
        write(&repo.join("g/dist/1.2/dist-1.2.zip"), "");
        install_version(&repo, "dist", "1.3", "");
        std::fs::remove_file(repo.join("g/dist/1.3/dist-1.3.jar")).unwrap();
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>dist</artifactId>\
             <version>[1.0,2.0)</version><type>zip</type></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:1.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间里没有任何版本有 jar、但有已安装的 pom 时，退而选中最高版本的 pom：
    /// 展开它已安装的传递依赖，同时仍把缺的 jar 报给 Maven 补下载。
    #[test]
    fn version_range_pom_only_fallback_expands_transitives() {
        let dir = temp_dir("range-pom-only-transitives");
        let repo = dir.join("repo");
        install_version(&repo, "child", "1.0", "");
        install_version(
            &repo,
            "lib",
            "1.0",
            "<dependencies><dependency><groupId>g</groupId><artifactId>child</artifactId>\
             <version>1.0</version></dependency></dependencies>",
        );
        std::fs::remove_file(repo.join("g/lib/1.0/lib-1.0.jar")).unwrap();
        let (libs, resolver) = resolve_root(&dir, repo, &lib_dep("[1.0,2.0)"));
        assert_eq!(libs, ["g:child:1.0"]);
        let missing: Vec<_> = resolver
            .missing
            .iter()
            .map(|m| format!("{}:{}:{}", m.artifact, m.version, m.kind))
            .collect();
        assert_eq!(missing, ["lib:1.0:jar"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 自定义打包类型（如 `hk2-jar`）在本地仓库里仍然是 `.jar`，固定版本不能被误报缺件。
    #[test]
    fn custom_jar_type_resolves_jar() {
        let dir = temp_dir("custom-hk2-jar");
        let repo = dir.join("repo");
        install_version(&repo, "custom", "1.0", "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>custom</artifactId>\
             <version>1.0</version><type>hk2-jar</type></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:custom:1.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同时声明 `java-source` 和普通 jar 时，不论先后顺序，都保留正常的二进制 jar。
    #[test]
    fn java_source_type_does_not_shadow_jar() {
        let dir = temp_dir("java-source-order");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        write(&repo.join("g/lib/1.0/lib-1.0-sources.jar"), "");
        let src_dep = "<dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                       <version>1.0</version><type>java-source</type></dependency>";
        let jar_dep = "<dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                       <version>1.0</version></dependency>";
        let expected_jar = repo.join("g/lib/1.0/lib-1.0.jar");
        for deps in [format!("{src_dep}{jar_dep}"), format!("{jar_dep}{src_dep}")] {
            let root_pom = dir.join("app/pom.xml");
            write(
                &root_pom,
                &format!(
                    "<project><groupId>g</groupId><artifactId>app</artifactId>\
                     <version>1</version><dependencies>{deps}</dependencies></project>"
                ),
            );
            let mut r = resolver(repo.clone());
            let eff = r.effective(&root_pom, 0).unwrap();
            let jars: Vec<PathBuf> = r
                .resolve_dependencies(&eff)
                .into_iter()
                .filter_map(|dep| match dep {
                    ResolvedDep::Library { jar, .. } => Some(jar),
                    _ => None,
                })
                .collect();
            assert_eq!(jars, std::slice::from_ref(&expected_jar));
            assert!(r.missing.is_empty(), "{:?}", r.missing);
            assert!(r.messages.is_empty(), "{:?}", r.messages);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间的并集：每一段都要看，取所有段里的最高版本。
    #[test]
    fn version_range_union() {
        let dir = temp_dir("range-union");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "2", "");
        install_version(&repo, "lib", "2.5", "");
        let (libs, _) = resolve_root(&dir, repo, &lib_dep("[1,2),(2,3)"));
        assert_eq!(libs, ["g:lib:2.5"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间里一个版本都没有：原样报缺件，交给 Maven 自己按区间下载，不退回下界。
    #[test]
    fn unsatisfied_version_range_stays_missing() {
        let dir = temp_dir("range-missing");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        let (libs, resolver) = resolve_root(&dir, repo, &lib_dep("(1.0,2.0)"));
        assert!(libs.is_empty(), "{libs:?}");
        let missing: Vec<&str> = resolver
            .missing
            .iter()
            .map(|m| m.version.as_str())
            .collect();
        assert_eq!(missing, ["(1.0,2.0)"]);
        assert!(
            resolver
                .missing_names
                .iter()
                .any(|m| m.contains("g:lib:(1.0,2.0)")),
            "{:?}",
            resolver.missing_names
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 导入 BOM 时版本写成区间：导入区间内最高的那个 BOM。
    #[test]
    fn bom_import_with_version_range() {
        let dir = temp_dir("range-bom");
        let repo = dir.join("repo");
        for v in ["1.0", "1.1"] {
            install_version(&repo, "lib", v, "");
            install_version(
                &repo,
                "bom",
                v,
                &format!(
                    "<packaging>pom</packaging><dependencyManagement><dependencies>\
                     <dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                     <version>{v}</version></dependency></dependencies></dependencyManagement>"
                ),
            );
            // BOM 只有 pom，没有 jar
            std::fs::remove_file(repo.join(format!("g/bom/{v}/bom-{v}.jar"))).unwrap();
        }
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>bom</artifactId><version>[1.0,2.0)</version><type>pom</type>\
             <scope>import</scope></dependency></dependencies></dependencyManagement>\
             <dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             </dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:1.1"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_ranges_and_exclusions() {
        use std::cmp::Ordering::{Equal, Less};
        assert_eq!(compare_versions("1.9", "1.10"), Less);
        assert_eq!(compare_versions("1.0", "1.0.0"), Equal);
        assert_eq!(compare_versions("1.0-rc1", "1.0"), Less);
        assert_eq!(compare_versions("1.0-SNAPSHOT", "1.0"), Less);
        assert_eq!(compare_versions("1.0-alpha", "1.0-beta-2"), Less);
        assert_eq!(compare_versions("1.0-rc", "1.0-snapshot"), Less);
        assert_eq!(compare_versions("1.0", "1.0-sp1"), Less);
        assert_eq!(compare_versions("1.0-rc", "1-rc"), Equal);
        assert_eq!(
            compare_versions("1.0.1", "1.0-rc"),
            std::cmp::Ordering::Greater
        );
        let bound = |v: &str, inclusive| Some((v.to_owned(), inclusive));
        assert_eq!(parse_range("1.2.3"), None);
        assert_eq!(
            parse_range("[1.2,2.0)"),
            Some(vec![(bound("1.2", true), bound("2.0", false))])
        );
        assert_eq!(
            parse_range("(,1.0]"),
            Some(vec![(None, bound("1.0", true))])
        );
        assert_eq!(
            parse_range("[1.0,)"),
            Some(vec![(bound("1.0", true), None)])
        );
        assert_eq!(
            parse_range("[1.0]"),
            Some(vec![(bound("1.0", true), bound("1.0", true))])
        );
        assert_eq!(
            parse_range("[1,2), (2,3)"),
            Some(vec![
                (bound("1", true), bound("2", false)),
                (bound("2", false), bound("3", false))
            ])
        );
        let ex = vec![Coord {
            group: "g".into(),
            artifact: "*".into(),
        }];
        assert!(is_excluded(
            &ex,
            &Coord {
                group: "g".into(),
                artifact: "a".into()
            }
        ));
        assert!(!is_excluded(
            &ex,
            &Coord {
                group: "h".into(),
                artifact: "a".into()
            }
        ));
    }

    /// Maven puts a module's own dependencies before the ones it inherits. At the same depth the
    /// first declaration decides the version, so `near` (-> `shared` 2) wins over the parent's `far`
    /// (-> `shared` 1). A dependency the child redeclares stays at the child's position.
    #[test]
    fn own_dependencies_come_before_inherited_ones() {
        let dir = temp_dir("own-deps-first");
        let repo = dir.join("repo");
        let shared = |version: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>shared</artifactId>\
                 <version>{version}</version></dependency>"
            )
        };
        for artifact in ["grand", "both", "own"] {
            install(&repo, artifact, "");
        }
        install_version(&repo, "shared", "1", "");
        install_version(&repo, "shared", "2", "");
        install(&repo, "far", &shared("1"));
        install(&repo, "near", &shared("2"));
        let parent = |artifact: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version></parent>"
            )
        };
        let pom = |parent: &str, artifact: &str, deps: String| {
            format!(
                "<project>{parent}<groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version><dependencies>{deps}</dependencies></project>"
            )
        };
        write(
            &dir.join("pom.xml"),
            &pom("", "top", dep("grand", "") + &dep("both", "")),
        );
        write(
            &dir.join("mid/pom.xml"),
            &pom(&parent("top"), "mid", dep("far", "")),
        );
        let app = dir.join("mid/app/pom.xml");
        write(
            &app,
            &pom(
                &parent("mid"),
                "app",
                dep("near", "") + &dep("both", "") + &dep("own", ""),
            ),
        );
        let (import, missing) = import_once(&[app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let names: Vec<&str> = import.modules[0]
            .dependencies
            .iter()
            .filter_map(|dep| match dep.target {
                DependencyTarget::Library(id) => {
                    Some(import.libraries[id.0 as usize].name.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            [
                "g:near:1",
                "g:shared:2",
                "g:both:1",
                "g:own:1",
                "g:far:1",
                "g:grand:1"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #673: a child module must be able to override an inherited dependency (version,
    /// scope, exclusions). Maven's effective POM uses the child's declaration.
    #[test]
    fn child_overrides_inherited_dependency() {
        let dir = temp_dir("child-dep-override");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1", "");
        install_version(&repo, "lib", "2", "");
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version></dependency>\
             </dependencies></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>2</version>\
             <scope>runtime</scope></dependency>\
             </dependencies></project>",
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&dir.join("child/pom.xml"), 0).unwrap();
        let resolved = resolver.resolve_dependencies(&eff);
        let libs: Vec<_> = resolved
            .iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name.as_str(), *scope)),
                _ => None,
            })
            .collect();
        assert_eq!(libs, [("g:lib:2", Scope::Runtime)], "{libs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unprefixed_coordinates_name_the_current_project() {
        let dir = temp_dir("unprefixed-coordinates");
        let repo = dir.join("repo");
        let dep = |group: &str, artifact: &str, version: &str| {
            format!(
                "<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 {version}</dependency>"
            )
        };
        let version = "<version>${version}</version>";
        install_version(&repo, "managed", "2", "");
        install_version(&repo, "lib-x", "2", "");
        install_version(&repo, "explicit", "9", "");
        // 父 POM 里的 `${version}` 按继承它的子项目插值，不是父 POM 自己的版本
        let managed = dep("${groupId}", "managed", version);
        install_version(
            &repo,
            "parent",
            "1",
            &format!(
                "<packaging>pom</packaging><dependencyManagement><dependencies>{managed}\
                 </dependencies></dependencyManagement>"
            ),
        );
        let parent = "<parent><groupId>g</groupId><artifactId>parent</artifactId>\
                      <version>1</version></parent>";
        let deps = dep("g", "managed", "") + &dep("${groupId}", "${artifactId}-x", version);
        install_version(
            &repo,
            "lib",
            "2",
            &format!("{parent}<dependencies>{deps}</dependencies>"),
        );
        // 显式属性优先于同名的坐标
        let deps = dep("g", "explicit", version);
        install_version(
            &repo,
            "override",
            "2",
            &format!(
                "<properties><version>9</version></properties><dependencies>{deps}</dependencies>"
            ),
        );

        let two = "<version>2</version>";
        let deps = dep("g", "lib", two) + &dep("g", "override", two);
        let (libs, resolver) =
            resolve_root(&dir, repo, &format!("<dependencies>{deps}</dependencies>"));
        assert_eq!(
            libs,
            [
                "g:lib:2",
                "g:managed:2",
                "g:lib-x:2",
                "g:override:2",
                "g:explicit:9"
            ]
        );
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_properties_interpolate_own_and_dependency_versions() {
        let dir = temp_dir("parent-props");
        let repo = dir.join("repo");
        install_version(&repo, "parent", "2.11.2", "<packaging>pom</packaging>");
        install_version(&repo, "child-a", "2.11.2", "");
        install_version(&repo, "child-b", "2.11.2", "");
        write(
            &repo.join("g/bundle/2.11.2/bundle-2.11.2.pom"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>2.11.2</version></parent><groupId>${parent.groupId}</groupId>\
             <artifactId>bundle</artifactId><version>${parent.version}</version>\
             <properties><b.ver>${project.parent.version}</b.ver></properties>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>child-a</artifactId><version>${project.version}</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>child-b</artifactId><version>${b.ver}</version></dependency>\
             </dependencies></project>",
        );
        write(&repo.join("g/bundle/2.11.2/bundle-2.11.2.jar"), "");

        // 再测父 POM 用 ${revision} 时，子模块通过 ${project.parent.version} / ${pom.parent.version} 引用
        write(
            &dir.join("ci/pom.xml"),
            "<project><groupId>g</groupId><artifactId>ci-parent</artifactId>\
             <version>${revision}</version><packaging>pom</packaging>\
             <properties><revision>3.0</revision></properties>\
             <modules><module>child</module></modules></project>",
        );
        install_version(&repo, "ci-dep", "3.0", "");
        let ci_child_pom = dir.join("ci/child/pom.xml");
        write(
            &ci_child_pom,
            "<project><parent><groupId>g</groupId><artifactId>ci-parent</artifactId>\
             <version>${revision}</version></parent><artifactId>ci-child</artifactId>\
             <version>${project.parent.version}</version>\
             <dependencies><dependency><groupId>g</groupId><artifactId>ci-dep</artifactId>\
             <version>${pom.parent.version}</version></dependency></dependencies></project>",
        );

        let (libs, first_resolver) = resolve_root(
            &dir,
            repo.clone(),
            "<dependencies>\
             <dependency><groupId>g</groupId><artifactId>bundle</artifactId><version>2.11.2</version></dependency>\
             </dependencies>",
        );
        assert_eq!(
            libs,
            ["g:bundle:2.11.2", "g:child-a:2.11.2", "g:child-b:2.11.2"]
        );
        assert!(
            first_resolver.missing.is_empty(),
            "{:?}",
            first_resolver.missing
        );
        assert!(
            first_resolver.messages.is_empty(),
            "{:?}",
            first_resolver.messages
        );

        let mut ci_resolver = resolver(repo);
        let eff = ci_resolver.effective(&ci_child_pom, 0).unwrap();
        let ci_libs: Vec<String> = ci_resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(ci_libs, ["g:ci-dep:3.0"]);
        assert!(ci_resolver.missing.is_empty(), "{:?}", ci_resolver.missing);
        assert!(
            ci_resolver.messages.is_empty(),
            "{:?}",
            ci_resolver.messages
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_prerequisites_interpolate_dependency_version() {
        let dir = temp_dir("maven-prerequisites");
        let repo = dir.join("repo");
        let descriptor = format!(
            "<prerequisites><maven>3.0</maven></prerequisites>{}",
            lib_dep("${project.prerequisites.maven}")
        );
        install_version(&repo, "a", "1", &descriptor);
        install_version(&repo, "lib", "3.0", "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            &format!("<dependencies>{}</dependencies>", dep("a", "")),
        );
        assert_eq!(libs, ["g:a:1", "g:lib:3.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_prerequisites_are_not_inherited() {
        let dir = temp_dir("prerequisites-not-inherited");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "3.0", "");
        install_version(&repo, "lib", "3.1", "");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging>\
             <properties><project.prerequisites.maven>3.1</project.prerequisites.maven></properties>\
             <prerequisites><maven>3.0</maven></prerequisites></project>",
        );
        let child = |version| {
            let body = format!(
                "<parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent>{}",
                lib_dep(version)
            );
            resolve_root(&dir, repo.clone(), &body)
        };
        let (libs, resolver) = child("${pom.prerequisites.maven}");
        assert!(libs.is_empty(), "{libs:?}");
        assert!(resolver
            .missing
            .iter()
            .any(|m| m.version == "${pom.prerequisites.maven}"));
        let (libs, _) = child("${project.prerequisites.maven}");
        assert_eq!(libs, ["g:lib:3.1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_prerequisites_default_when_section_is_present() {
        let dir = temp_dir("prerequisites-default");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "2.0", "");
        let body = format!("<prerequisites/>{}", lib_dep("${pom.prerequisites.maven}"));
        let (libs, _) = resolve_root(&dir, repo, &body);
        assert_eq!(libs, ["g:lib:2.0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
