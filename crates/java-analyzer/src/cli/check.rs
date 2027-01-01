//! `java-analyzer check`：导入工程，列出错误和警告，给 CI 用。

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs::File,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use base_db::{DependencyTarget, ModuleId, ProjectGraph, SourceRoot};
use ide::{DiagnosticsConfig, FileKind, Severity};
use project_model::{ImportProblem, LoadOptions, LoadedProject, ProjectKind};
use rayon::prelude::*;

use super::{on_analysis_pool, Workspace};

/// `java-analyzer check <路径>...`
///
/// 导入各个路径所在的工程，只列出路径里的文件的；工程的根就是整个工程。
///
/// 返回退出码：0 没有错误；1 有错误；2 参数不对或者有检查不了的（优先于 1）。
pub fn check(args: &[OsString]) -> i32 {
    on_analysis_pool(|| run(args)).unwrap_or_else(|err| {
        report(&format!("{err:#}"));
        2
    })
}

// 输出写不出去时不能 panic：退出码照样说明结果
fn report(problem: &str) {
    let error = base_db::trs!("错误: ", "error: ");
    note(&format!("{error}{problem}"));
}

fn note(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}

fn run(args: &[OsString]) -> anyhow::Result<i32> {
    if let Some(option) = args
        .iter()
        .find(|arg| arg.as_encoded_bytes().starts_with(b"-"))
    {
        let option = option.display();
        anyhow::bail!(base_db::tr!(
            "check 不认识选项 `{option}`",
            "check does not know the option `{option}`"
        ));
    }
    anyhow::ensure!(
        !args.is_empty(),
        base_db::trs!(
            "check 需要至少一个工程、目录或文件",
            "check needs at least one project, directory or file"
        )
    );
    let mut targets = Target::all(args)?;
    if targets.is_empty() {
        return Ok(2);
    }
    let (all, mut project) = loop {
        let wanted = roots_to_import(&targets);
        let project = project_model::load_projects(&wanted, &LoadOptions::default());
        settle(&mut targets, &project);
        // 换过候选的要重新导入
        let settled = targets.iter().all(|target| target.candidates.is_empty());
        if settled && roots_to_import(&targets) == wanted {
            break (wanted, project);
        }
    };
    let mut named = HashSet::new();
    for target in &targets {
        for (_, problem) in target
            .failed
            .iter()
            .filter(|(root, _)| !target.roots.contains(root))
        {
            if named.insert(problem.clone()) {
                note(problem);
            }
        }
        for root in target.roots.iter().filter(|_| !target.is_project()) {
            let root = root.display().to_string();
            if named.insert(root.clone()) {
                note(&base_db::tr!(
                    "{} 所在的工程: {root}",
                    "{} belongs to the project {root}",
                    target.given.display()
                ));
            }
        }
    }

    let class_path = project_model::build_class_paths(&project.graph, &project.platforms);
    // 找到的 JDK 也可能是坏的
    let has_jdk = (0..class_path.platform_count() as u32).all(|platform| {
        let classes = class_path.view(platform);
        let mut containers = classes.containers_of("java/lang/Object");
        containers.any(|container| classes.is_jdk_container(container))
    });
    anyhow::ensure!(
        project.graph.jdk.is_some() && has_jdk,
        base_db::trs!(
            "没有找到可用的 JDK。请设置 JAVA_HOME，或在 java-analyzer.toml 里配置 [jdk] home",
            "no usable JDK found. Set JAVA_HOME, or configure [jdk] home in java-analyzer.toml"
        )
    );

    let mut problems = std::mem::take(&mut project.problems);
    problems.extend(unreadable_jars(&project.graph));
    // 类路径不完整的模块报的多半是找不到名字
    let skipped: HashSet<ModuleId> = problems
        .iter()
        .flat_map(ImportProblem::modules)
        .copied()
        .collect();
    // 下面会去掉一部分源码根
    let mut modules_of: HashMap<Vec<PathBuf>, Vec<Module>> = HashMap::new();
    for Target { roots, .. } in &targets {
        if !modules_of.contains_key(roots) {
            modules_of.insert(roots.clone(), own_modules(&project, roots));
        }
    }
    leave_shared_sources(&mut project.graph, &skipped);
    let encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings());
    let (files, linked_dirs) = vfs::load_sources(&project.graph.all_source_roots(), &encodings);
    project.graph.add_linked_dirs(&linked_dirs);

    let imported = &project.root_modules;
    // 平铺的 Maven 模块，兄弟模块也导入了，但是不检查
    let opened: Vec<PathBuf> = targets.iter().flat_map(|t| t.roots.clone()).collect();
    let has_siblings = imported.projects_of(&all).count() > imported.own_projects(&opened).len();
    let whole = targets.iter().all(Target::is_project) && !has_siblings;
    let selected: Vec<Selection> = targets
        .iter()
        .map(|target| Selection::new(target, &modules_of[&target.roots]))
        .collect();
    let owners = project.graph.source_root_index();
    let mut chosen: HashSet<PathBuf> = HashSet::new();
    let mut found = vec![false; targets.len()];
    let mut wanted: Vec<HashSet<ModuleId>> = selected.iter().map(|s| s.modules.clone()).collect();
    let mut real_dirs: HashMap<PathBuf, PathBuf> = HashMap::new();
    for file in &files {
        let Some(dir) = file.path.parent() else {
            continue;
        };
        let real_dir = real_dirs.entry(dir.to_path_buf());
        let real_dir = real_dir.or_insert_with(|| disk_path(dir));
        for (index, selection) in selected.iter().enumerate() {
            if selection.has(&file.path, real_dir) {
                found[index] = true;
                wanted[index].extend(owners.get(&file.path).map(|(module, _)| *module));
                chosen.insert(file.path.clone());
            }
        }
    }

    // 用到不完整的模块的模块，自己也有一条
    let concerns =
        |problem: &ImportProblem| {
            whole
                || targets.iter().zip(&selected).zip(&wanted).any(
                    |((target, selection), wanted)| match problem {
                        ImportProblem::Unresolved { module, .. } => wanted.contains(module),
                        ImportProblem::NotImported { path, root, .. } => {
                            let mut projects = imported.own_projects(&target.roots).into_iter();
                            projects.any(|project| project.root == *root)
                                && (target.is_project()
                                    || target.roots.contains(root) && build_dir(path) == *root
                                    || selection.touches(&build_dir(path)))
                        }
                    },
                )
        };
    for problem in problems.iter().filter(|problem| concerns(problem)) {
        report(&describe(problem, &project.graph));
    }
    let mut code = if problems.iter().any(concerns) { 2 } else { 0 };
    for project in imported.own_projects(&opened) {
        let is_checked = |module| wanted.iter().any(|wanted| wanted.contains(module));
        if !project.modules.iter().any(is_checked) {
            continue;
        }
        let config = project.root.join(project_model::CONFIG_FILE_NAME);
        for problem in ide::rule_problems(&config, &project.rules) {
            report(&problem);
            code = 2;
        }
    }
    for (target, _) in targets.iter().zip(&found).filter(|(_, found)| !**found) {
        if target.is_project() {
            // 多半是目录写错了
            report(&base_db::tr!(
                "{} 下没有 .java 文件",
                "No .java files under {}",
                target.real.display()
            ));
            code = 2;
        } else if let Err(err) =
            std::fs::metadata(&target.real).and_then(|kind| match kind.is_file() {
                true => File::open(&target.real).map(drop),
                false => Ok(()),
            })
        {
            report(&format!("{}: {err}", target.given.display()));
            code = 2;
        } else {
            // 测试资源、模板之类：提交钩子会把改过的文件都传进来
            note(&base_db::tr!(
                "跳过 {}：不在工程的源码根里",
                "skipped {}: it is in no source root of the project",
                target.given.display()
            ));
        }
    }
    if !found.contains(&true) {
        code = 2;
    }

    let workspace = Workspace::new(project.graph, class_path, files);
    let analysis = workspace.host.analysis(ide::WindowScope::All);
    analysis.prime_caches()?;
    let current_dir = std::env::current_dir().and_then(|dir| project_model::canonicalize(&dir));
    let config = DiagnosticsConfig::default();
    let shown = |path: &Path| -> PathBuf {
        let dir = current_dir.as_ref().ok();
        let relative = dir.and_then(|dir| path.strip_prefix(dir).ok());
        relative.unwrap_or(path).to_path_buf()
    };
    let mut files: Vec<(PathBuf, ide::FileId)> = workspace
        .file_kinds
        .iter()
        .filter(|(_, kind)| {
            !matches!(kind, FileKind::Workspace { module: Some(module), .. } if skipped.contains(module))
        })
        .map(|(file, _)| (workspace.vfs.file_path(*file), *file))
        .filter(|(path, _)| whole || chosen.contains(*path))
        .map(|(path, file)| (shown(path), file))
        .collect();
    files.sort();
    let reports = files
        .par_iter()
        .map_with(analysis, |analysis, (path, file)| {
            let mut diagnostics = analysis.diagnostics(*file, &config)?;
            diagnostics.retain(|diagnostic| diagnostic.severity != Severity::Hint);
            // 同一处的几条也要有固定的顺序
            diagnostics.sort_by(|a, b| {
                let key = |d: &ide::Diagnostic| (d.range.start(), d.range.end(), d.code.as_str());
                key(a).cmp(&key(b)).then_with(|| a.message.cmp(&b.message))
            });
            let index = analysis.line_index(*file)?;
            let mut index = index.context("no line index")?;
            // 位置从 BOM 后面算起，和编辑器一样
            if vfs::starts_with_utf8_bom(path) {
                index = Arc::new(index.after_bom());
            }
            let lines = diagnostics.iter().map(|diagnostic| {
                let position = index.line_col(diagnostic.range.start());
                let severity = match diagnostic.severity {
                    Severity::Error => "error",
                    _ => "warning",
                };
                format!(
                    "{}:{}:{}: {severity}[{}] {}\n",
                    path.display(),
                    position.line + 1,
                    position.col + 1,
                    diagnostic.code.as_str(),
                    diagnostic.message.replace('\n', " ")
                )
            });
            let failed = diagnostics.iter().any(|d| d.severity == Severity::Error);
            Ok((lines.collect::<String>(), failed))
        })
        .collect::<anyhow::Result<Vec<(String, bool)>>>()?;
    for (lines, failed) in reports {
        let _ = io::stdout().write_all(lines.as_bytes());
        code = code.max(failed.into());
    }
    Ok(code)
}

/// 命令行上的一个路径。
struct Target {
    /// 规范化过的
    real: PathBuf,
    given: PathBuf,
    /// 要导入的工程；是它自己时检查整个工程
    roots: Vec<PathBuf>,
    /// 还没有试过的候选和还没有找到所在工程的构建，见 [`project_model::PathBuilds`]
    candidates: VecDeque<PathBuf>,
    builds: Vec<PathBuf>,
    is_container: bool,
    /// 没有导入成功的候选和原因
    failed: Vec<(PathBuf, String)>,
}

impl Target {
    /// 不在任何工程里的文件跳过，目录当成工程。
    fn all(args: &[OsString]) -> anyhow::Result<Vec<Target>> {
        let current_dir = std::env::current_dir()?;
        let mut paths = Vec::new();
        for arg in args {
            let path = Path::new(arg);
            let context = || path.display().to_string();
            let real = project_model::canonicalize(path).with_context(context)?;
            paths.push((real, std::path::absolute(path).with_context(context)?));
        }
        // 工程里可以有指向外面的链接，先按写的路径找
        let is_plain = |path: &Path| path.components().all(|part| part != Component::ParentDir);
        let written = paths
            .iter()
            .map(|(real, given)| if is_plain(given) { given } else { real });
        let written: Vec<PathBuf> = written.cloned().collect();
        let around = project_model::builds_around(&written, &current_dir);
        let mut targets = Vec::new();
        for ((real, given), mut around) in paths.into_iter().zip(around) {
            if around.candidates.is_empty() && !around.is_container && real != given {
                let real = std::slice::from_ref(&real);
                around = project_model::builds_around(real, &current_dir).remove(0);
            }
            let mut target = Target {
                roots: Vec::new(),
                candidates: around.candidates.into(),
                builds: around.builds,
                is_container: around.is_container,
                failed: Vec::new(),
                real,
                given,
            };
            if target.candidates.is_empty() {
                if !target.real.is_dir() {
                    note(&base_db::tr!(
                        "跳过 {}：不在任何工程里",
                        "skipped {}: it is in no project",
                        target.given.display()
                    ));
                    continue;
                }
                target.roots.push(target.real.clone());
            } else if target.candidates.len() == 1 && !target.is_container {
                target.roots.extend(target.candidates.pop_front());
            }
            targets.push(target);
        }
        Ok(targets)
    }

    fn is_project(&self) -> bool {
        self.roots == [self.real.as_path()]
    }

    /// 试过了最前面的候选：它的模块，没有导入成功时还有原因。
    fn tried(&mut self, modules: &[Module], failure: Option<&String>) {
        let Some(candidate) = self.candidates.pop_front() else {
            return;
        };
        let before = self.builds.len();
        let mut builds = std::mem::take(&mut self.builds);
        builds.retain(|build| !modules.iter().any(|module| self.is_in(build, module)));
        self.builds = builds;
        if self.builds.len() < before {
            self.roots.push(candidate.clone());
        } else if let Some(problem) = failure {
            self.failed.push((candidate.clone(), problem.clone()));
        }
        if self.builds.is_empty() {
            self.candidates.clear();
        } else if self.candidates.is_empty() {
            let left = std::mem::take(&mut self.builds);
            match (self.is_container, self.roots.is_empty()) {
                // 和没有外层的工程时一样
                (true, true) => self.roots.push(self.real.clone()),
                (true, false) => self.roots.extend(left),
                (false, _) => {
                    let failed = self.failed.first().map(|(root, _)| root.clone());
                    self.roots.push(failed.unwrap_or(candidate));
                }
            }
        }
    }

    /// `module` 就是 `build`，或者编译这个路径里的源码。
    fn is_in(&self, build: &Path, module: &Module) -> bool {
        module.root == build
            || module.sources.iter().any(|source| match self.is_container {
                true => source.starts_with(build),
                false => {
                    source.starts_with(&self.real)
                        || [&self.real, &self.given]
                            .iter()
                            .any(|path| path.starts_with(source))
                }
            })
    }
}

/// 各个路径选定的工程和下一个要试的候选。
fn roots_to_import(targets: &[Target]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    targets
        .iter()
        .flat_map(|target| target.roots.iter().chain(target.candidates.front()))
        .filter(|root| seen.insert(root.as_path()))
        .cloned()
        .collect()
}

/// 按导入的结果，看各个路径最前面的候选有没有它。
fn settle(targets: &mut [Target], project: &LoadedProject) {
    let mut results: HashMap<PathBuf, (Vec<Module>, Option<String>)> = HashMap::new();
    for target in targets {
        let Some(candidate) = target.candidates.front() else {
            continue;
        };
        let (modules, failure) = results.entry(candidate.clone()).or_insert_with(|| {
            let root = std::slice::from_ref(candidate);
            let mut modules = own_modules(project, root);
            let mut imports = project.root_modules.own_projects(root).into_iter();
            // 没有导入成功或者没有构建的目录，源码根是猜的
            if imports.all(|import| import.kind == ProjectKind::Plain) {
                modules.iter_mut().for_each(|module| module.sources.clear());
            }
            let failure = project.problems.iter().find(|problem| match problem {
                ImportProblem::NotImported { path, root, .. } => {
                    root == candidate && build_dir(path) == *candidate
                }
                ImportProblem::Unresolved { .. } => false,
            });
            (
                modules,
                failure.map(|problem| describe(problem, &project.graph)),
            )
        });
        target.tried(modules, failure.as_ref());
    }
}

/// 一个模块的规范路径。
struct Module {
    id: ModuleId,
    root: PathBuf,
    sources: Vec<PathBuf>,
}

/// `roots` 自己的模块。
fn own_modules(project: &LoadedProject, roots: &[PathBuf]) -> Vec<Module> {
    let imports = project.root_modules.own_projects(roots).into_iter();
    let ids: BTreeSet<u32> = imports
        .flat_map(|import| &import.modules)
        .map(|id| id.0)
        .collect();
    ids.into_iter()
        .map(|id| {
            let module = &project.graph.modules[id as usize];
            let sources = module.source_roots.iter();
            Module {
                id: ModuleId(id),
                root: real_path(&module.root),
                sources: sources.map(|source| real_path(&source.path)).collect(),
            }
        })
        .collect()
}

/// 一个路径要检查的文件。
struct Selection {
    /// 指定的文件：[`disk_path`] 和原样的写法
    file: Option<[PathBuf; 2]>,
    /// 文件所在的目录，写法同 [`disk_path`]
    dirs: HashSet<PathBuf>,
    /// 整个检查的模块
    modules: HashSet<ModuleId>,
    path: PathBuf,
    /// 指定的是有源码的模块：不含它的目录里别的模块
    is_module: bool,
}

impl Selection {
    fn new(target: &Target, modules: &[Module]) -> Selection {
        let is_dir = target.real.is_dir();
        let is_own = |module: &&Module| module.root == target.real && !module.sources.is_empty();
        let is_module = !target.is_project() && modules.iter().any(|module| is_own(&module));
        let within = modules.iter().filter(|module| {
            target.is_project()
                || match is_module {
                    true => is_own(module),
                    false => is_dir && module.root.starts_with(&target.real),
                }
        });
        let within: Vec<&Module> = within.collect();
        let mut dirs: Vec<PathBuf> = within.iter().flat_map(|m| m.sources.clone()).collect();
        if is_dir && !is_module && !target.is_project() {
            dirs.push(target.real.clone());
        }
        Selection {
            file: (!is_dir).then(|| [disk_path(&target.real), target.given.clone()]),
            dirs: vfs::source_dirs(&dirs),
            modules: within.iter().map(|module| module.id).collect(),
            path: target.real.clone(),
            is_module,
        }
    }

    /// `real_dir`：文件所在目录的 [`disk_path`]。
    fn has(&self, file: &Path, real_dir: &Path) -> bool {
        match &self.file {
            Some([real, given]) => {
                file == given
                    || file.file_name() == real.file_name() && real.parent() == Some(real_dir)
            }
            None => self.dirs.contains(real_dir),
        }
    }

    /// `build` 的构建没有导入，关系到这个路径。
    fn touches(&self, build: &Path) -> bool {
        self.path.starts_with(build) || (!self.is_module && build.starts_with(&self.path))
    }
}

fn real_path(path: &Path) -> PathBuf {
    project_model::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 规范路径，写法同 [`vfs::source_dirs`]：在 Windows 上和 [`real_path`] 的不同。
fn disk_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 没有导入的构建文件或者目录所在的目录。列出的模块可以没有 POM，甚至没有目录。
fn build_dir(path: &Path) -> PathBuf {
    let is_file = path.is_file() || path.ends_with("pom.xml");
    real_path(path.parent().filter(|_| is_file).unwrap_or(path))
}

/// 几个模块编译同一个目录时，里面的文件只归一个模块。`skipped` 里的模块不检查，让给别的。
fn leave_shared_sources(graph: &mut ProjectGraph, skipped: &HashSet<ModuleId>) {
    let is_skipped = |index: usize| skipped.contains(&ModuleId(index as u32));
    let real = |root: &SourceRoot| project_model::canonicalize(&root.path).ok();
    let modules = graph.modules.iter().enumerate();
    let checked: HashSet<PathBuf> = modules
        .filter(|(index, _)| !skipped.is_empty() && !is_skipped(*index))
        .flat_map(|(_, module)| module.source_roots.iter().filter_map(real))
        .collect();
    for (index, module) in graph.modules.iter_mut().enumerate() {
        if is_skipped(index) {
            let is_shared =
                |root: &SourceRoot| real(root).is_some_and(|dir| checked.contains(&dir));
            module.source_roots.retain(|root| !is_shared(root));
        }
    }
}

/// 用到打不开的 jar（例如没有下载完）的模块。
fn unreadable_jars(graph: &ProjectGraph) -> Vec<ImportProblem> {
    let is_broken = |jar: &Path| {
        jar.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
            && !jar.is_dir()
            && !File::open(jar).is_ok_and(|file| zip::ZipArchive::new(file).is_ok())
    };
    let broken: Vec<bool> = graph
        .libraries
        .par_iter()
        .map(|library| is_broken(&library.jar))
        .collect();
    let modules = graph.modules.iter().enumerate();
    modules
        .filter_map(|(id, module)| {
            let targets = module.dependencies.iter();
            let dependencies: Vec<String> = targets
                .filter_map(|dependency| match dependency.target {
                    DependencyTarget::Library(library) if broken[library.0 as usize] => {
                        let jar = &graph.libraries[library.0 as usize].jar;
                        Some(jar.display().to_string())
                    }
                    _ => None,
                })
                .collect();
            (!dependencies.is_empty()).then_some(ImportProblem::Unresolved {
                module: ModuleId(id as u32),
                dependencies,
                reason: None,
            })
        })
        .collect()
}

fn describe(problem: &ImportProblem, graph: &ProjectGraph) -> String {
    match problem {
        ImportProblem::NotImported { path, reason, .. } => base_db::tr!(
            "没有导入 {}：{reason}",
            "{} was not imported: {reason}",
            path.display()
        ),
        ImportProblem::Unresolved {
            module,
            dependencies,
            reason,
        } => {
            let module = &graph.modules[module.0 as usize];
            let mut text = base_db::tr!(
                "没有检查模块 {}（{}），这些依赖没有解析成功：{}",
                "module {} ({}) was not checked, its dependencies could not be resolved: {}",
                module.name,
                module.root.display(),
                dependencies.join(", ")
            );
            if let Some(reason) = reason {
                text.push('\n');
                text.push_str(reason);
            }
            text
        }
    }
}
