//! `java-analyzer check`：导入工程，列出错误和警告，给 CI 用。

use std::{
    collections::HashSet,
    ffi::OsString,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use base_db::{DependencyTarget, ModuleId, ProjectGraph, SourceRoot};
use ide::{DiagnosticsConfig, FileKind, Severity};
use project_model::{ImportProblem, LoadOptions};
use rayon::prelude::*;

use super::{on_analysis_pool, Workspace};

/// `java-analyzer check <工程>...`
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
    let _ = writeln!(io::stderr(), "{error}{problem}");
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
            "check 需要至少一个工程目录",
            "check needs at least one project directory"
        )
    );
    let roots = args.iter().map(|arg| project_dir(Path::new(arg)));
    let roots = roots.collect::<anyhow::Result<Vec<PathBuf>>>()?;

    let mut project = project_model::load_projects(&roots, &LoadOptions::default());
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
    for problem in &problems {
        report(&describe(problem, &project.graph));
    }
    // 类路径不完整的模块报的多半是找不到名字
    let skipped: HashSet<ModuleId> = problems
        .iter()
        .flat_map(ImportProblem::modules)
        .copied()
        .collect();
    let mut code = if problems.is_empty() { 0 } else { 2 };

    let sources_of = |root: &PathBuf| -> Vec<PathBuf> {
        let imports = project.root_modules.projects_of(std::slice::from_ref(root));
        imports
            .flat_map(|import| &import.modules)
            .flat_map(|module| &project.graph.modules[module.0 as usize].source_roots)
            .map(|source_root| source_root.path.clone())
            .collect()
    };
    let sources: Vec<Vec<PathBuf>> = roots.iter().map(sources_of).collect();
    leave_shared_sources(&mut project.graph, &skipped);
    let encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings());
    let (files, linked_dirs) = vfs::load_sources(&project.graph.all_source_roots(), &encodings);
    project.graph.add_linked_dirs(&linked_dirs);
    for (root, sources) in roots.iter().zip(&sources) {
        let in_root = |file: &vfs::LoadedFile| sources.iter().any(|dir| file.path.starts_with(dir));
        // 多半是目录写错了。两个工程共用的源码只按其中一个的路径加载，要再找一次
        if !files.iter().any(in_root) && vfs::load_sources(sources, &encodings).0.is_empty() {
            report(&base_db::tr!(
                "{} 下没有 .java 文件",
                "No .java files under {}",
                root.display()
            ));
            code = 2;
        }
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
        .map(|(file, _)| (shown(workspace.vfs.file_path(*file)), *file))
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

fn project_dir(path: &Path) -> anyhow::Result<PathBuf> {
    let dir = project_model::canonicalize(path).with_context(|| path.display().to_string())?;
    anyhow::ensure!(
        dir.is_dir(),
        base_db::tr!("{} 不是目录", "{} is not a directory", path.display())
    );
    Ok(dir)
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
