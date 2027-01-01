//! 服务器的全部可变状态和主循环。
//!
//! 主线程只做三件事：收消息、应用变更、分发任务。所有分析都在线程池里对着不可变快照做，
//! 结果经 `Task` 通道送回主线程再发给客户端。新的编辑到来时，数据库会取消仍在进行的查询，
//! 对应的请求以 `ContentModified` 回复，由客户端重发。

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Context;
use base_db::{
    DependencyTarget, ModuleId, ProjectGraph, SourceRootKind, WindowFiles, WindowProject,
    WindowScope,
};
use classfile::{ClassContainer as _, CompiledFrom, FileStamp};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use ide::{Analysis, AnalysisHost, Change, FileChange, FileId, FileKind};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{notification::Notification as _, request::Request as _, Url};
use project_model::LoadedProject;
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::{ChangeKind, ChangedFile, LoadedFile, Vfs};

use crate::{
    config::Config,
    declared_roots, handlers,
    library_files::LibraryFiles,
    library_snapshot, library_usages, lsp_ext, project_classpath,
    proto::{self, Doc},
    server_capabilities,
    task_pool::{TaskPool, Tier},
    transport::{ClientId, ClientMap, Inbound},
};

/// 每个范围都相对于前一处修改后的文本。只为下一处修改更新行索引和语法树。
fn apply_content_changes(
    current: &Arc<str>,
    mut changes: Vec<lsp_types::TextDocumentContentChangeEvent>,
    encoding: crate::config::PositionEncoding,
    mut tracker: Option<&mut ide::SignatureTracker>,
    analysis: &Analysis,
    file_id: FileId,
) -> String {
    // 最后一次全量替换会清空签名记录，之前的修改可以跳过。
    let reset = changes.iter().rposition(|c| c.range.is_none());
    let mut text = if let Some(last) = reset {
        if let Some(tracker) = tracker.as_deref_mut() {
            tracker.clear();
        }
        changes.drain(..=last).next_back().unwrap().text
    } else {
        current.to_string()
    };
    if changes.is_empty() {
        return text;
    }
    let in_db = reset.is_none()
        && analysis
            .file_text(file_id)
            .ok()
            .flatten()
            .is_some_and(|old| Arc::ptr_eq(&old, current) || old == *current);
    let mut index = if in_db {
        analysis.line_index(file_id).ok().flatten()
    } else {
        None
    }
    .unwrap_or_else(|| Arc::new(ide::LineIndex::new(&text)));
    let mut parsed = if in_db && tracker.is_some() {
        analysis.parse_for_edits(file_id).ok().flatten()
    } else {
        None
    };
    let mut changes = changes.into_iter();
    while let Some(change) = changes.next() {
        let range = change.range.unwrap();
        let offset = |pos| proto::offset(&text, &index, encoding, pos);
        let start = offset(range.start);
        let range = syntax::TextRange::new(start, offset(range.end).max(start));
        if let Some(tracker) = tracker.as_deref_mut() {
            let tree = parsed.get_or_insert_with(|| syntax::ast::CompilationUnit::parse(&text));
            tracker.record_edit(
                &tree.syntax_node(),
                range,
                syntax::TextSize::of(change.text.as_str()),
            );
        }
        text.replace_range(
            usize::from(range.start())..usize::from(range.end()),
            &change.text,
        );
        if changes.len() != 0 {
            Arc::make_mut(&mut index).apply_edit(range, &text);
            parsed = parsed.and_then(|tree| tree.reparse(range, &text));
        }
    }
    text
}

/// 工作线程送回主线程的结果。
pub enum Task {
    Response(ClientId, Response),
    Diagnostics {
        url: Url,
        version: Option<i32>,
        diagnostics: Vec<lsp_types::Diagnostic>,
        client: ClientId,
    },
    ProjectLoaded(Box<ProjectLoad>),
    /// 后台运行的 Maven 结束了；取消了时没有结果
    MavenFinished {
        generation: u64,
        outcome: Option<project_model::MavenOutcome>,
    },
    Primed {
        files: usize,
        symbols: usize,
        millis: u128,
    },
    /// 预热被编辑打断，需要重新开始
    PrimeCancelled,
    /// 自带的文件监听发现磁盘上的文件变了
    FilesChanged(Vec<PathBuf>),
    /// `findUsages` 的库类扫描结束：载入这些库文件再回答请求（`None`：没有要载入的）
    LibraryUsagesPlanned {
        client: ClientId,
        request: Request,
        plan: Option<library_usages::Plan>,
    },
    /// 依赖库的源码包下载结束（`None` 表示没下载到）
    SourcesDownloaded {
        jar: PathBuf,
        sources: Option<PathBuf>,
    },
    /// `gradleReload` 在后台跑完：响应请求，刷新成功的根触发重新导入
    GradleReloaded {
        client: ClientId,
        id: RequestId,
        outcomes: Vec<lsp_ext::GradleReloadOutcome>,
    },
    /// The class path was built again after jars on it had changed
    ClassPathReloaded {
        /// `class_path_reload` and `library_build_generation` when it was started
        reload: u64,
        generation: u64,
        class_path: base_db::ClassPaths,
        archive_stamps: ArchiveStamps,
    },
    /// `replaceLibraries` 的新类路径在后台建好了
    LibrariesBuilt {
        client: ClientId,
        id: RequestId,
        /// 发起构建时的 `library_build_generation`：对不上说明被更新的快照或重新导入取代了
        generation: u64,
        snapshot: library_snapshot::Snapshot,
        graph: Arc<ProjectGraph>,
        class_path: Arc<base_db::ClassPaths>,
        archive_stamps: ArchiveStamps,
        fingerprint: u64,
        path_changed: u32,
        missing: Vec<String>,
        unresolved: Vec<Url>,
    },
}

/// Only stat the archives already on the class path. Watching entire external
/// Maven/Gradle repositories (or registering thousands of native watches) is
/// unnecessary, and client watchers are usually limited to the workspace.
pub(crate) type JarStamps = FxHashMap<PathBuf, Option<FileStamp>>;

pub(crate) struct ArchiveStamps {
    jars: JarStamps,
    outputs: Vec<OutputStamps>,
    /// The index of the output directory to check next
    next_output: usize,
}

impl ArchiveStamps {
    /// A check stops after the output directory with which it has looked at this many files and
    /// directories, and the next one goes on: large projects have thousands, and most never have a class
    /// that counts.
    const CHECKED: usize = 1000;

    /// Adds the files in the output directories that `class_path` was read from.
    fn add_files(&mut self, class_path: &base_db::ClassPaths) {
        let outputs = self.outputs.iter_mut();
        let mut outputs: FxHashMap<PathBuf, &mut OutputStamps> =
            outputs.map(|output| (output.dir.clone(), output)).collect();
        for (dir, file, stamp) in class_path.watched_files() {
            if let Some(output) = outputs.get_mut(dir) {
                output.files.insert(file, Some(stamp));
            }
        }
    }

    /// The output directories that changed, among the ones whose turn it is.
    pub(crate) fn changed_outputs(&mut self) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        let mut checked = 0;
        let count = self.outputs.len();
        for _ in 0..count {
            let output = &mut self.outputs[self.next_output];
            self.next_output = (self.next_output + 1) % count;
            if output.update() {
                changed.push(output.dir.clone());
            }
            checked += output.packages.len() + output.files.len();
            if checked >= Self::CHECKED {
                break;
            }
        }
        changed
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    FileStamp::new(&std::fs::metadata(path).ok()?)
}

/// `None` also for a directory that has just changed, to read it again at the next check: the clock of a
/// file system has steps, up to 16 ms on Windows, so its time can stay the same when more is added.
fn dir_stamp(meta: &std::fs::Metadata) -> Option<FileStamp> {
    let age = meta.modified().ok()?.elapsed();
    let is_new = age.is_ok_and(|age| age < DIR_TIME_STEP);
    (!is_new).then(|| FileStamp::new(meta))?
}

const DIR_TIME_STEP: Duration = Duration::from_millis(100);

/// What tells whether a build changed the classes of other languages in an output directory.
#[derive(Clone)]
pub(crate) struct OutputStamps {
    dir: PathBuf,
    /// `dir`, which may not exist yet, and the directories of the packages in it that were found so far
    packages: Vec<PackageStamp>,
    /// The files of the classes on the class path. A build can write one again in place
    files: JarStamps,
    /// The class path was read after this
    since: SystemTime,
}

#[derive(Clone)]
struct PackageStamp {
    dir: PathBuf,
    stamp: Option<FileStamp>,
    /// Not checked yet, and there when the class path was read unless it changed later
    is_initial: bool,
}

impl OutputStamps {
    /// Made before the class path is read. Only looks at the directories when they are first checked, so
    /// it costs an import nothing.
    pub(crate) fn new(dir: PathBuf) -> OutputStamps {
        let root = PackageStamp {
            dir: dir.clone(),
            stamp: None,
            is_initial: true,
        };
        OutputStamps {
            dir,
            packages: vec![root],
            files: JarStamps::default(),
            since: SystemTime::now(),
        }
    }

    /// Whether the class path may have to change. Java classes do not count.
    pub(crate) fn update(&mut self) -> bool {
        let replace = |previous: &mut Option<FileStamp>, current| {
            std::mem::replace(previous, current) != current
        };
        let mut changed = false;
        for (file, stamp) in &mut self.files {
            changed |= replace(stamp, file_stamp(file));
        }
        let mut next = 0;
        while next < self.packages.len() {
            let package = &mut self.packages[next];
            next += 1;
            let meta = std::fs::metadata(&package.dir).ok();
            let is_initial = std::mem::take(&mut package.is_initial);
            if !replace(&mut package.stamp, meta.as_ref().and_then(dir_stamp)) {
                continue;
            }
            // Then its classes were read with the class path
            let is_unchanged = is_initial
                && meta
                    .and_then(|meta| meta.modified().ok())
                    .is_some_and(|time| {
                        let before = self.since.duration_since(time);
                        before.is_ok_and(|before| before > DIR_TIME_STEP)
                    });
            for entry in std::fs::read_dir(&package.dir)
                .into_iter()
                .flatten()
                .flatten()
            {
                let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
                if is_unchanged && !is_dir {
                    continue;
                }
                let path = entry.path();
                if is_dir {
                    if is_unchanged || !self.packages.iter().any(|known| known.dir == path) {
                        // Without a stamp, to look into it next
                        self.packages.push(PackageStamp {
                            dir: path,
                            stamp: None,
                            is_initial: is_unchanged,
                        });
                    }
                } else if !changed && !self.files.contains_key(&path) {
                    let name = entry.file_name();
                    let name = name.to_str().and_then(|name| name.strip_suffix(".class"));
                    // A nested class counts when its top level class does
                    let may_count = name.is_some_and(|name| match name.split_once('$') {
                        Some((outer, _)) => {
                            let outer = path.with_file_name(format!("{outer}.class"));
                            self.files.contains_key(&outer)
                        }
                        None => true,
                    });
                    changed = may_count
                        && classfile::compiled_from(&self.dir, &path) != CompiledFrom::Java;
                }
            }
        }
        changed
    }
}

fn archive_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    FileStamp::new(&meta)
}

fn archive_stamps(graph: &ProjectGraph) -> ArchiveStamps {
    let repackaged = graph.modules.iter().flat_map(|m| &m.repackaged_jars);
    let libraries = graph.libraries.iter().map(|lib| &lib.jar);
    let artifacts = graph
        .modules
        .iter()
        .flat_map(|m| graph.artifacts_used_by(m));
    let jars: FxHashSet<&Path> = libraries
        .chain(repackaged.map(|(jar, _)| jar))
        .map(PathBuf::as_path)
        .chain(artifacts)
        .collect();
    let jars = jars.into_iter().filter(|jar| !jar.is_dir());
    let outputs = graph.modules.iter().flat_map(|m| &m.output_dirs);
    let outputs: FxHashSet<&PathBuf> = outputs.map(|dir| &dir.path).collect();
    ArchiveStamps {
        jars: jars
            .map(|jar| (jar.to_owned(), archive_stamp(jar)))
            .collect(),
        outputs: outputs
            .into_iter()
            .map(|dir| OutputStamps::new(dir.clone()))
            .collect(),
        next_output: 0,
    }
}

/// Without the jars that hold only classes of the modules: they are not on the class path, and every
/// build writes them. A jar that does not exist yet, or is only half written, may be a repackaged one.
pub(crate) fn watched_archives(
    mut stamps: JarStamps,
    class_paths: &base_db::ClassPaths,
) -> JarStamps {
    let on_class_path: FxHashSet<&Path> = (0..class_paths.container_count() as u32)
        .filter_map(|container| class_paths.container_path_at(container))
        .collect();
    let has_classes = |jar: &Path| {
        !classfile::JarContainer::new(jar.to_owned())
            .class_names()
            .is_empty()
    };
    stamps.retain(|jar, stamp| {
        stamp.is_none() || on_class_path.contains(jar.as_path()) || !has_classes(jar)
    });
    stamps
}

/// 依赖库和 JDK 的源码包的标记（见 [`classfile::file_key`]）：查询读它们的内容，类路径的比较
/// （[`base_db::ClassPaths::same_files`]）不看。
fn source_archive_keys(
    graph: &ProjectGraph,
    class_paths: &base_db::ClassPaths,
) -> Vec<Option<u64>> {
    let libraries = graph
        .libraries
        .iter()
        .filter_map(|lib| lib.sources.as_ref());
    let jdks = class_paths
        .jdks(graph)
        .filter_map(|jdk| jdk.src_zip.as_ref());
    libraries
        .chain(jdks)
        .map(|archive| classfile::file_key(archive))
        .collect()
}

/// The sender is the lifetime of the polling thread. Polling compares the same
/// stamps as the classfile index cache and opens no archive handles (important
/// when Maven renames a SNAPSHOT on Windows).
fn watch_archives(mut stamps: ArchiveStamps, tx: Sender<Task>) -> Option<Sender<()>> {
    if stamps.jars.is_empty() && stamps.outputs.is_empty() {
        return None;
    }
    let (stop, stopped) = crossbeam_channel::bounded::<()>(0);
    match std::thread::Builder::new()
        .name("ja-archive-watch".to_owned())
        .spawn(move || {
            while matches!(
                stopped.recv_timeout(Duration::from_secs(2)),
                Err(crossbeam_channel::RecvTimeoutError::Timeout)
            ) {
                let mut changed = stamps.changed_outputs();
                for (path, previous) in &mut stamps.jars {
                    let current = archive_stamp(path);
                    if current != *previous {
                        *previous = current;
                        changed.push(path.clone());
                    }
                }
                if !changed.is_empty() && tx.send(Task::FilesChanged(changed)).is_err() {
                    return;
                }
            }
        }) {
        Ok(_) => Some(stop),
        Err(err) => {
            tracing::warn!("无法启动依赖包监听: {err}");
            None
        }
    }
}

pub struct ProjectLoad {
    pub project: LoadedProject,
    /// 开始导入时各个窗口的根
    windows: Vec<(ClientId, Vec<PathBuf>)>,
    pub class_path: base_db::ClassPaths,
    archive_stamps: ArchiveStamps,
    pub files: Vec<LoadedFile>,
    pub linked_dirs: vfs::LinkedDirs,
    /// Spring 配置文件
    pub configs: Vec<LoadedFile>,
    /// 发起这次导入的客户端配置里的源码兜底编码
    pub fallback_encoding: Option<&'static vfs::Encoding>,
    /// 见 [`vfs::load_lombok_configs`]
    pub lombok_configs: Vec<String>,
    /// 这次导入排除的目录
    pub excluded_folders: Vec<PathBuf>,
}

/// 导入完成之后在后台运行的 Maven。释放时结束它。
struct MavenRun {
    generation: u64,
    cancel: project_model::MavenCancel,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MavenRun {
    /// 结果不要了：不等它收尾。
    fn abandon(mut self) {
        self.thread = None;
    }
}

impl Drop for MavenRun {
    fn drop(&mut self) {
        self.cancel.cancel();
        // 进程要退出了：等它删掉临时文件
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// 类路径还在等 Maven 的模块：里面解析不到的名字可能来自还没下载的依赖。
#[derive(Default)]
pub struct AwaitingMaven {
    project: Arc<ProjectGraph>,
    modules: FxHashSet<ModuleId>,
}

impl AwaitingMaven {
    /// `dirs` 是等 Maven 的模块的目录；依赖它们的模块也算。
    fn new(project: &Arc<ProjectGraph>, dirs: &[PathBuf]) -> AwaitingMaven {
        let dirs: FxHashSet<&PathBuf> = dirs.iter().collect();
        let mut users: FxHashMap<ModuleId, Vec<ModuleId>> = FxHashMap::default();
        let mut queue = Vec::new();
        for (i, module) in project.modules.iter().enumerate() {
            let id = ModuleId(i as u32);
            if dirs.contains(&module.root) {
                queue.push(id);
            }
            for dependency in &module.dependencies {
                if let DependencyTarget::Module(on) | DependencyTarget::ModuleTests(on) =
                    dependency.target
                {
                    users.entry(on).or_default().push(id);
                }
            }
        }
        let mut modules = FxHashSet::default();
        while let Some(id) = queue.pop() {
            if modules.insert(id) {
                queue.extend(users.get(&id).into_iter().flatten());
            }
        }
        AwaitingMaven {
            project: project.clone(),
            modules,
        }
    }

    fn contains(&self, path: &Path) -> bool {
        !self.modules.is_empty()
            && self
                .project
                .source_root_of(path)
                .is_some_and(|(module, _)| self.modules.contains(&module))
    }
}

/// 排除的目录里最近请求过的文件的数据库，见 [`Snapshot::isolate`]。
struct IsolatedFile {
    file: Option<(FileId, Arc<str>)>,
    configs: Vec<(PathBuf, Arc<str>)>,
    class_paths: Arc<base_db::ClassPaths>,
    analysis: ide::Analysis,
}

/// 发到工作线程上的只读视图。
pub struct Snapshot {
    pub analysis: Analysis,
    pub config: Arc<Config>,
    pub lang: base_db::Lang,
    pub vfs: Arc<RwLock<Vfs>>,
    /// 编辑器里打开着的文件：文本是客户端的，开头的 BOM 占一列（见 [`Doc::on_disk`]）
    pub open_files: Vec<FileId>,
    /// Only a Move request may opt into deleting its saved, versioned source.
    /// Never use a document version belonging to another client/window.
    pub move_delete_source: Option<(FileId, i32)>,
    pub libraries: Arc<LibraryFiles>,
    pub semantic_tokens: Arc<proto::SemanticTokensCache>,
    pub signatures: Arc<RwLock<Signatures>>,
    /// 请求的是排除的目录里的文件：`analysis` 里只有它自己和 JDK、依赖库
    pub excluded: bool,
    awaiting_maven: Arc<AwaitingMaven>,
    pending_roots: Option<Arc<vfs::SourceRootIndex<bool>>>,
    isolated: Arc<Mutex<Option<IsolatedFile>>>,
}

/// 打开的文件里签名被改过的声明（见 [`ide::SignatureTracker`]）。
pub type Signatures = FxHashMap<FileId, ide::SignatureTracker>;

impl Snapshot {
    /// 排除的目录里的文件不进工程的数据库：换成一个只有它的，两边互相看不到。
    /// 同一份内容接连的请求共用一个。
    fn isolate(
        &mut self,
        project: Arc<ProjectGraph>,
        class_paths: Arc<base_db::ClassPaths>,
        path: &Path,
    ) {
        self.excluded = true;
        let state = self.vfs.clone();
        let vfs = state.read().unwrap_or_else(|e| e.into_inner());
        let file = vfs
            .file_id(path)
            .and_then(|id| Some((id, vfs.file_contents(id)?.clone())));
        // 拿着锁读：编辑器里的配置此时被存盘并关闭，也不会读到存盘前的
        let dir = path.parent().map(Path::to_path_buf);
        let configs: Vec<(PathBuf, Arc<str>)> = vfs::load_dir_configs(dir.as_slice(), &[])
            .into_iter()
            .map(|config| {
                // 编辑器里还没存盘的配置也算
                let open = vfs
                    .file_id(&config.path)
                    .filter(|id| self.open_files.contains(id))
                    .and_then(|id| vfs.file_contents(id).cloned());
                (config.path, open.unwrap_or_else(|| config.text.into()))
            })
            .collect();
        drop(vfs);
        let isolated = self.isolated.clone();
        let mut isolated = isolated.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = isolated.as_ref().filter(|last| {
            last.file == file
                && last.configs == configs
                && Arc::ptr_eq(&last.class_paths, &class_paths)
        }) {
            self.analysis = last.analysis.clone();
            return;
        }
        // 有几个 JDK 时按最近的模块选（见 hir 的 loose_platform），只留下模块的位置
        let modules = match class_paths.plan().jdks.is_empty() {
            true => Vec::new(),
            false => project
                .modules
                .iter()
                .map(|module| base_db::ModuleData {
                    source_roots: Vec::new(),
                    dependencies: Vec::new(),
                    ..module.clone()
                })
                .collect(),
        };
        let kind = FileKind::Workspace {
            module: None,
            root: SourceRootKind::Main,
        };
        let resources = configs.iter().enumerate().map(|(i, (path, text))| {
            base_db::ResourceFile {
                // 不会和这个库里唯一的文件相同
                file_id: FileId(u32::MAX - i as u32),
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into())
                    .unwrap_or_default(),
                dir: base_db::file_dir(&path.to_string_lossy()),
                module: None,
                text: text.clone(),
            }
        });
        let mut host = AnalysisHost::new();
        host.apply_change(Change {
            files: file
                .iter()
                .map(|(id, text)| {
                    let file = FileChange::at_path(&path.to_string_lossy(), text.clone(), kind);
                    (*id, Some(file))
                })
                .collect(),
            resources: Some(Arc::new(resources.collect())),
            project: Some(Arc::new(ProjectGraph {
                modules,
                jdk: project.jdk.clone(),
                ..ProjectGraph::default()
            })),
            class_paths: Some(class_paths.clone()),
            ..Change::default()
        });
        self.analysis = host.analysis(WindowScope::All);
        *isolated = Some(IsolatedFile {
            file,
            configs,
            class_paths,
            analysis: self.analysis.clone(),
        });
    }

    pub fn file_id(&self, url: &Url) -> anyhow::Result<FileId> {
        let path = proto::url_to_path(url)?;
        let file_id = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_id(&path).with_context(|| {
                base_db::tr!("未知的文件: {}", "Unknown file: {}", path.display())
            })?
        };
        // Not an unknown file when cancelled: the caller's next query reports the cancellation
        Ok(self.analysis.semantic_file(file_id).unwrap_or(file_id))
    }

    fn vfs_path(&self, file_id: FileId) -> PathBuf {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        vfs.file_path(file_id).to_path_buf()
    }

    /// 新打开的目录还没导入时只查语法。等 Maven 补全类路径时，先不报解析不到的名字。
    pub fn diagnostics(
        &self,
        file_id: FileId,
        config: &ide::DiagnosticsConfig,
    ) -> anyhow::Result<Vec<ide::Diagnostic>> {
        let path = self.vfs_path(file_id);
        if self.excluded
            || self
                .pending_roots
                .as_ref()
                .is_some_and(|roots| roots.get(&path) == Some(&true))
        {
            let syntax_only = ide::DiagnosticsConfig {
                semantic: false,
                unused_imports: false,
                unused_symbols: false,
                inspections: false,
            };
            return Ok(self.analysis.diagnostics(file_id, &syntax_only)?);
        }
        let mut diagnostics = self.analysis.diagnostics(file_id, config)?;
        if self.awaiting_maven.contains(&path) {
            diagnostics.retain(|d| !d.code.as_str().starts_with("unresolved-"));
        }
        Ok(diagnostics)
    }

    pub fn url(&self, file_id: FileId) -> Option<Url> {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        proto::path_to_url(vfs.file_path(file_id)).ok()
    }

    pub fn doc(&self, file_id: FileId) -> anyhow::Result<Doc> {
        if self.analysis.file_text(file_id)?.is_none() {
            // 不归分析器管的文件（客户端交过来的其他 YAML 等）：按 VFS 里的文本回空结果
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            if let Some(text) = vfs.file_contents(file_id) {
                return Ok(Doc::new(text.clone(), self.config.encoding));
            }
        }
        let text = self.analysis.file_text(file_id)?.context(base_db::trs!(
            "文件不在数据库里",
            "The file is not in the database"
        ))?;
        let index = self.analysis.line_index(file_id)?.context(base_db::trs!(
            "文件不在数据库里",
            "The file is not in the database"
        ))?;
        let doc = Doc {
            text,
            index,
            encoding: self.config.encoding,
        };
        if !doc.text.starts_with('\u{feff}') || self.open_files.contains(&file_id) {
            return Ok(doc);
        }
        let path = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_path(file_id).to_path_buf()
        };
        // 其他编码（如 GB18030）解出来的 U+FEFF，客户端不一定去掉：照旧占一列
        let java = path.extension() == Some("java".as_ref());
        Ok(if java && vfs::starts_with_utf8_bom(&path) {
            doc.on_disk()
        } else {
            doc
        })
    }

    /// 物化出来的库源码，按磁盘上的内容。
    pub fn library_doc(&self, path: &Path) -> anyhow::Result<Doc> {
        let text = std::fs::read_to_string(path)
            .with_context(|| base_db::tr!("读取 {}", "Reading {}", path.display()))?;
        let doc = Doc::new(Arc::from(text), self.config.encoding);
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        let file_id = vfs.file_id(path);
        drop(vfs);
        if let Some(file_id) = file_id.filter(|id| self.open_files.contains(id)) {
            let text = self.analysis.file_text(file_id)?;
            if text.is_some_and(|text| text.starts_with('\u{feff}')) {
                return Ok(doc);
            }
        }
        Ok(doc.on_disk())
    }
}

type ResponseHandler = fn(&mut GlobalState, Response);

type Resources = Arc<Vec<base_db::ResourceFile>>;

/// [`GlobalState::take_file_changes`] 的结果：文件变更、上次调用之后打开的文件、资源文件的新全集、
/// 是否有客户端没打开的文件变了。
type FileChanges = (
    Vec<(FileId, Option<FileChange>)>,
    Vec<FileId>,
    Option<Resources>,
    bool,
);

/// [`GlobalState::after_class_path_replaced`] 的结果：文件角色、文件变更、打开的文件、
/// 资源文件的新全集。
type ClassPathChanges = (
    Vec<(FileId, FileKind)>,
    Vec<(FileId, Option<FileChange>)>,
    Vec<FileId>,
    Option<Resources>,
);

/// 合并 `java-analyzer/springBeanMarkersChanged`、`java-analyzer/springAopMarkersChanged`、
/// `java-analyzer/springEventMarkersChanged`、`java-analyzer/springConfigAssociationsChanged`、
/// `workspace/diagnostic/refresh` 和类路径重建的时间窗口。测试里放宽，免得负载高时测试连发的几次修改被拆到两个窗口里。
pub(crate) const BEAN_MARKERS_CHANGED_DELAY: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_millis(300)
};
/// 还有请求在用快照、暂时不能释放旧缓存时，隔多久再试。
const RELEASE_REPLACED_RETRY: Duration = Duration::from_millis(200);
const LOAD_TOKEN: &str = "java-analyzer/load";
const INDEX_TOKEN: &str = "java-analyzer/index";
const MAVEN_TOKEN: &str = "java-analyzer/maven";

/// 这些文件变化后需要重新导入工程。
fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "gradle.properties"
            | "libs.versions.toml"
            | "java-analyzer.toml"
    ) || name == "maven.config" && path.parent().and_then(Path::file_name) == Some(".mvn".as_ref())
}

/// 作为资源文件交给分析器的文件，包括 `lombok.config` 导入的。
fn is_resource_file(path: &Path, lombok_imports: &FxHashSet<PathBuf>) -> bool {
    vfs::is_resource_file(path) || lombok_imports.contains(path)
}

/// 各个 `lombok.config` 直接或间接导入的文件，同时按磁盘上的内容更新它们。
fn load_lombok_imports(vfs: &mut Vfs) -> FxHashSet<PathBuf> {
    let mut pending: Vec<PathBuf> = vfs
        .iter()
        .filter(|(_, path)| vfs::is_lombok_config(path))
        .map(|(_, path)| path.to_owned())
        .collect();
    let mut imports = FxHashSet::default();
    while let Some(path) = pending.pop() {
        let Some(text) = vfs.file_id(&path).and_then(|id| vfs.file_contents(id)) else {
            continue;
        };
        for import in vfs::lombok_import_paths(&path, text) {
            if !imports.insert(import.clone()) {
                continue;
            }
            let is_file = import.is_file();
            let contents = is_file.then(|| vfs::read_file_lossy(&import)).flatten();
            if contents.is_some() || vfs.file_id(&import).is_some() {
                vfs.set_disk_contents(&import, contents);
            }
            pending.push(import);
        }
    }
    imports
}

/// 重新导入之后 VFS 里不再属于新工程的文件：新加载的源文件、配置文件和依赖库物化出来的文件
/// 除外。打开着的文件也会列出来：调用方只清掉它的磁盘内容，覆盖层保留，编辑器关闭时按删除处理。
fn stale_paths(
    vfs: &Vfs,
    loaded: &FxHashSet<PathBuf>,
    is_library_path: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    vfs.iter()
        .filter(|(_, path)| !loaded.contains(*path) && !is_library_path(path))
        .map(|(_, path)| path.to_path_buf())
        .collect()
}

pub struct GlobalState {
    /// 所有客户端：编号 → 发回通道。stdio 模式下 0 号是主连接，daemon 模式下从 1 号起。
    clients: ClientMap,
    /// 当前正在处理哪个客户端的消息（后台任务没有当前客户端时为 `None`）
    current_client: Option<ClientId>,
    /// 每个客户端自己的配置：来自各自的 `initialize`/`initializationOptions`，可再被
    /// `didChangeConfiguration` 修改。共享 daemon 时不同窗口的选项互不影响。
    client_configs: FxHashMap<ClientId, Arc<Config>>,
    /// 每个客户端的界面语言
    client_langs: FxHashMap<ClientId, base_db::Lang>,
    /// 独立 daemon 模式：没有 stdio 主客户端，最后一个客户端断开后延迟退出
    daemon: bool,
    /// 引擎/后台任务使用的配置：stdio 模式是主客户端配置，daemon 模式是首个客户端的配置。
    /// 导入工程需要所有根共用的选项（例如 maven/gradle 开关），后台任务也用它。
    engine_config: Arc<Config>,
    /// daemon 中提供 `engine_config` 的客户端；该客户端改配置时同步引擎配置
    engine_client: Option<ClientId>,
    /// daemon 空闲多久后退出
    idle_timeout: Duration,
    /// daemon 当前空闲截止时间；有客户端在线时为 `None`
    idle_deadline: Option<Instant>,
    /// 代码/工作区变化发生在导入进行中时，记下触发重载的客户端配置
    reload_config: Option<Arc<Config>>,
    /// 每个客户端各自的请求队列：请求 id 由客户端生成，可能冲突
    req_queues: FxHashMap<ClientId, lsp_server::ReqQueue<(String, Instant), ResponseHandler>>,
    task_tx: Sender<Task>,
    task_rx: Receiver<Task>,
    pool: TaskPool,
    host: AnalysisHost,
    vfs: Arc<RwLock<Vfs>>,
    pub(crate) config: Arc<Config>,
    libraries: Arc<LibraryFiles>,
    semantic_tokens: Arc<proto::SemanticTokensCache>,
    /// 打开的文件里签名被改过的声明：按新签名更新用法时用来知道旧签名
    signatures: Arc<RwLock<Signatures>>,
    /// 工作区根目录；可以有多个（多根工作区）
    roots: Vec<PathBuf>,
    /// 每个客户端声明的根目录：某个根不再被任何客户端引用时卸载它对应的工程
    client_roots: FxHashMap<ClientId, Vec<PathBuf>>,
    /// 每个窗口里，哪些目录还在等第一次导入。
    pending_roots: FxHashMap<ClientId, Arc<vfs::SourceRootIndex<bool>>>,
    /// 各个窗口的范围，见 [`Self::update_scopes`]
    windows: FxHashMap<ClientId, (Arc<WindowProject>, WindowFiles)>,
    /// 每个打开的文件由哪些客户端打开：最后一个关闭或断开时才放掉编辑器里的文本
    open_by: FxHashMap<PathBuf, FxHashSet<ClientId>>,
    /// 已经从工作区移除、等下一次工程导入完成后清掉的根
    unload_roots: Vec<PathBuf>,
    /// 换工程用 [`Self::set_project`]：`source_roots` 要一起换
    project: Arc<ProjectGraph>,
    source_roots: vfs::SourceRootIndex<(base_db::ModuleId, SourceRootKind)>,
    /// 各个打开的根带来 `project` 里的哪些模块
    root_modules: project_model::RootModules,
    /// 导入得到的工程模型，不含 `library_snapshot` 里的外部库
    base_project: Arc<ProjectGraph>,
    /// 客户端通过 `java-analyzer/replaceLibraries` 提供的外部库
    library_snapshot: library_snapshot::Snapshot,
    /// 外部库容器内容的指纹：路径没变但目录重新编译过时用来判断是否需要重建类路径
    managed_fingerprint: Option<u64>,
    /// `replaceLibraries` 类路径构建的代号：新请求或重新导入后，旧的后台构建结果作废
    library_build_generation: u64,
    /// Counts the background builds of [`Self::reload_class_path`]: only the last one counts
    class_path_reload: u64,
    class_path: Arc<base_db::ClassPaths>,
    source_archive_keys: Vec<Option<u64>>,
    /// 各源码根的源文件编码：从磁盘读没在编辑器里打开的源文件时用
    source_encodings: vfs::SourceEncodings,
    linked_dirs: vfs::LinkedDirs,
    build_files: Vec<PathBuf>,
    /// 排除的目录，原样的和规范化过的写法都有。重新导入期间新旧两份都算
    excluded_folders: Vec<PathBuf>,
    /// 上一次导入时选项里的 `excludedFolders`
    excluded_option: Vec<PathBuf>,
    /// 正在进行的导入用的 `excludedFolders` 和上一次的不一样
    exclusions_changed: bool,
    isolated: Arc<Mutex<Option<IsolatedFile>>>,
    /// 编辑器里打开着的文件及其版本号
    open_files: FxHashMap<FileId, i32>,
    /// 刚在编辑器里打开、还没告诉分析层的 Java 文件（见 [`ide::Change::opened`]）
    pending_opens: Vec<FileId>,
    /// 没放进数据库的文件：见 [`Vfs::duplicate_spellings`]
    duplicate_spellings: FxHashSet<FileId>,
    /// `lombok.config` 直接或间接导入的文件，包括还不存在的。名字不限，也作为资源文件交给分析器
    lombok_imports: FxHashSet<PathBuf>,
    loading: bool,
    reload_requested: bool,
    /// 上次导入先用了静态解析的结果，Maven 还在后台运行
    maven_run: Option<MavenRun>,
    maven_generation: u64,
    awaiting_maven: Arc<AwaitingMaven>,
    /// 每个窗口已经看过的提示说的问题（[`project_model::Warning::about`]）
    told: FxHashMap<ClientId, FxHashSet<(PathBuf, String)>>,
    priming: bool,
    /// 已经发过 `shutdown` 的客户端：只拒绝它自己的后续请求，不影响其他窗口
    shutting_down: FxHashSet<ClientId>,
    /// 什么时候发 `java-analyzer/springBeanMarkersChanged`：这之前的修改合并成一次通知
    bean_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springAopMarkersChanged`：这之前的修改合并成一次通知
    aop_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springEventMarkersChanged`：这之前的修改合并成一次通知
    event_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springConfigAssociationsChanged`：这之前的修改合并成一次通知
    config_associations_changed_at: Option<Instant>,
    /// 什么时候发 `workspace/diagnostic/refresh`：自带的监听器每个文件一个事件，合并成一次请求
    diagnostic_refresh_at: Option<Instant>,
    /// 什么时候重建类路径：构建工具一次会覆盖很多依赖包，合并成一次重建
    class_path_refresh_at: Option<Instant>,
    /// 什么时候再试着释放被取代的旧缓存（见 [`Self::release_replaced_results`]）
    release_replaced_at: Option<Instant>,
    /// 客户端不支持动态注册文件监听时的兜底监听器
    watcher: Option<notify::RecommendedWatcher>,
    archive_watcher: Option<Sender<()>>,
    /// 打开时为空、等工程导入完再填初始内容的 `.java` 文件，以及打开它的客户端
    /// （初始内容模板/applyEdit 能力按该客户端的配置来）
    pending_skeletons: Vec<(PathBuf, ClientId)>,
    /// 已经填过初始内容的文件（清空后重新打开不再填）
    skeleton_done: rustc_hash::FxHashSet<PathBuf>,
    /// 排队下载源码包的 jar；一次只下载一个
    source_downloads: Vec<PathBuf>,
    downloading_sources: bool,
    /// 客户端用 `java-analyzer/attachSources` 挂上的源码包：jar → 源码包，重新导入工程后再挂上
    attached_sources: FxHashMap<PathBuf, PathBuf>,
    /// 工程导入期间收到、要等导入完成再处理的请求（结果依赖完整的类路径）；
    /// 记录发起它的客户端，shutdown 时只拒绝该客户端自己的延迟请求
    deferred_requests: Vec<(ClientId, Request)>,
    /// 为 `findUsages` 临时载入数据库的库文件：请求回答之后卸掉
    library_scans: FxHashMap<(ClientId, RequestId), LibraryScan>,
    /// 临时载入的库文件被几个搜索用着
    library_loads: FxHashMap<PathBuf, usize>,
}

/// 一次 `findUsages` 搜索临时载入的库文件。
struct LibraryScan {
    loaded: Vec<PathBuf>,
    /// 库类都载入了（没有超过上限）
    complete: bool,
}

impl GlobalState {
    fn empty(config: Arc<Config>, clients: ClientMap) -> GlobalState {
        let (task_tx, task_rx) = unbounded();
        GlobalState {
            clients,
            current_client: None,
            client_configs: FxHashMap::default(),
            client_langs: FxHashMap::default(),
            daemon: false,
            engine_config: config.clone(),
            engine_client: None,
            idle_timeout: Duration::ZERO,
            idle_deadline: None,
            reload_config: None,
            req_queues: FxHashMap::default(),
            task_tx,
            task_rx,
            pool: TaskPool::new(),
            host: AnalysisHost::new(),
            vfs: Arc::new(RwLock::new(Vfs::default())),
            config,
            libraries: Arc::new(LibraryFiles::new()),
            semantic_tokens: Arc::default(),
            signatures: Arc::default(),
            roots: Vec::new(),
            client_roots: FxHashMap::default(),
            pending_roots: FxHashMap::default(),
            windows: FxHashMap::default(),
            open_by: FxHashMap::default(),
            unload_roots: Vec::new(),
            project: Arc::new(ProjectGraph::default()),
            source_roots: ProjectGraph::default().source_root_index(),
            root_modules: Default::default(),
            base_project: Arc::new(ProjectGraph::default()),
            library_snapshot: library_snapshot::Snapshot::default(),
            managed_fingerprint: None,
            library_build_generation: 0,
            class_path_reload: 0,
            class_path: Arc::new(base_db::ClassPaths::default()),
            source_archive_keys: Vec::new(),
            source_encodings: vfs::SourceEncodings::default(),
            linked_dirs: vfs::LinkedDirs::default(),
            build_files: Vec::new(),
            excluded_folders: Vec::new(),
            excluded_option: Vec::new(),
            exclusions_changed: false,
            isolated: Arc::default(),
            open_files: FxHashMap::default(),
            pending_opens: Vec::new(),
            duplicate_spellings: FxHashSet::default(),
            lombok_imports: FxHashSet::default(),
            loading: false,
            reload_requested: false,
            maven_run: None,
            maven_generation: 0,
            awaiting_maven: Arc::default(),
            told: FxHashMap::default(),
            priming: false,
            shutting_down: FxHashSet::default(),
            bean_markers_changed_at: None,
            aop_markers_changed_at: None,
            event_markers_changed_at: None,
            config_associations_changed_at: None,
            diagnostic_refresh_at: None,
            class_path_refresh_at: None,
            release_replaced_at: None,
            watcher: None,
            archive_watcher: None,
            pending_skeletons: Vec::new(),
            skeleton_done: Default::default(),
            source_downloads: Vec::new(),
            downloading_sources: false,
            attached_sources: FxHashMap::default(),
            deferred_requests: Vec::new(),
            library_scans: FxHashMap::default(),
            library_loads: FxHashMap::default(),
        }
    }

    pub fn new(
        sender: Sender<Message>,
        config: Config,
        roots: Vec<PathBuf>,
        clients: ClientMap,
    ) -> GlobalState {
        // 0 号客户端就是当前 stdio 连接本身
        clients.lock().unwrap().insert(ClientId(0), sender);
        let config = Arc::new(config);
        let mut state = Self::empty(config.clone(), clients);
        state.current_client = Some(ClientId(0));
        state.engine_client = Some(ClientId(0));
        state.client_langs.insert(ClientId(0), base_db::lang());
        state.client_configs.insert(ClientId(0), config);
        state.client_roots.insert(ClientId(0), roots.clone());
        state.roots = roots;
        state.update_scopes();
        state
    }

    /// 独立 daemon：没有任何 stdio 主客户端，等窗口通过 socket 接入。
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn new_daemon(config: Config, clients: ClientMap, idle_timeout: Duration) -> GlobalState {
        let config = Arc::new(config);
        let mut state = Self::empty(config, clients);
        state.daemon = true;
        state.idle_timeout = idle_timeout;
        state.idle_deadline = Some(Instant::now() + idle_timeout);
        state
    }

    fn snapshot_in(&self, scope: WindowScope) -> Snapshot {
        Snapshot {
            analysis: self.host.analysis(scope),
            config: self.config.clone(),
            lang: base_db::lang(),
            vfs: self.vfs.clone(),
            open_files: self.open_files.keys().copied().collect(),
            move_delete_source: None,
            libraries: self.libraries.clone(),
            semantic_tokens: self.semantic_tokens.clone(),
            signatures: self.signatures.clone(),
            excluded: false,
            awaiting_maven: self.awaiting_maven.clone(),
            pending_roots: None,
            isolated: self.isolated.clone(),
        }
    }

    /// 请求针对的文件：参数里的文档、调用和类型层次的条目、要改名的那一个文件，或者补全项所在的文件。
    fn requested_path(&self, params: &serde_json::Value) -> Option<PathBuf> {
        let uri = [&params["textDocument"]["uri"], &params["item"]["uri"]]
            .into_iter()
            .find_map(|uri| uri.as_str());
        if let Some(uri) = uri {
            return proto::url_to_path(&Url::parse(uri).ok()?).ok();
        }
        if let Some([file]) = params["files"].as_array().map(Vec::as_slice) {
            return proto::url_to_path(&Url::parse(file["oldUri"].as_str()?).ok()?).ok();
        }
        let from = proto::def_key_from_json(&params["data"])?.1?;
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        // 编号来自客户端，可能不是这个进程给的
        let path = vfs.iter().find(|(id, _)| *id == from)?.1;
        Some(path.to_path_buf())
    }

    /// 排除的目录里的 Java 文件要在单独的数据库里回答：在工作线程上把快照换过去。
    fn isolation_of(&self, path: PathBuf) -> Option<impl FnOnce(&mut Snapshot) + Send + 'static> {
        let excluded = !self.excluded_folders.is_empty()
            && path.extension().is_some_and(|ext| ext == "java")
            && self.file_kind(&path).is_none();
        excluded.then(|| {
            let project = self.project.clone();
            let class_paths = self.class_path.clone();
            move |snap: &mut Snapshot| snap.isolate(project, class_paths, &path)
        })
    }

    /// 针对某个客户端生成的快照：配置和界面语言都取该客户端自己的。
    fn snapshot_for(&self, client: ClientId) -> Snapshot {
        let mut snapshot = self.snapshot_in(self.scope_of(Some(client)));
        if let Some(config) = self.client_configs.get(&client) {
            snapshot.config = config.clone();
        }
        if self.loading {
            snapshot.pending_roots = self.pending_roots.get(&client).cloned();
        }
        snapshot.lang = self
            .client_langs
            .get(&client)
            .copied()
            .unwrap_or_else(base_db::lang);
        snapshot
    }

    /// 客户端 `client` 看得到的范围。不是 daemon 时进程只属于一个窗口，不用筛。
    fn scope_of(&self, client: Option<ClientId>) -> WindowScope {
        if !self.daemon {
            return WindowScope::All;
        }
        client.map_or(WindowScope::Nothing, |client| {
            self.host.window_scope(client.0)
        })
    }

    /// 按各个窗口现在的根更新它们的范围。根变了当场就更新，不等重新导入：
    /// 别的窗口已经导入的根马上看得到，移除的根马上看不到。
    fn update_scopes(&mut self) {
        self.pending_roots.clear();
        for (&client, roots) in &self.client_roots {
            let pending = |root: &PathBuf| {
                let mut imports = self.root_modules.projects_of(std::slice::from_ref(root));
                imports.next().is_none()
            };
            if !roots.iter().any(pending) {
                continue;
            }
            // 已导入的源码根优先，其余文件按最近的工作区目录判断。
            let imported = self
                .root_modules
                .projects_of(roots)
                .flat_map(|project| &project.modules)
                .flat_map(|module| &self.project.module(*module).source_roots)
                .map(|root| (root.path.clone(), true, false));
            let folders = roots
                .iter()
                .map(|root| (root.clone(), false, pending(root)));
            let index = vfs::SourceRootIndex::new(imported.chain(folders));
            self.pending_roots.insert(client, Arc::new(index));
        }
        if !self.daemon {
            return;
        }
        let windows = self.client_roots.iter().map(|(client, roots)| {
            let own = self.window_project(roots);
            let files = WindowFiles {
                roots: roots.iter().map(|root| base_db::root_dir(root)).collect(),
                open: self.open_outside(*client, &own),
            };
            (*client, (Arc::new(own), files))
        });
        self.windows = windows.collect();
        self.apply_windows();
    }

    /// 当前窗口打开（`open`）或关闭了 `path`。只看这一个文件：上千个模块时整个重算要几十毫秒。
    fn update_open_file(&mut self, path: &Path, open: bool) {
        let window = self.current_client.and_then(|id| self.windows.get(&id));
        let Some((own, _)) = window else {
            return;
        };
        let outside = open && self.is_outside(path, own);
        let file_id = self
            .vfs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_id(path);
        let window = self.current_client.and_then(|id| self.windows.get_mut(&id));
        let (Some((_, files)), Some(file_id)) = (window, file_id) else {
            return;
        };
        let changed = match outside {
            true => files.open.insert(file_id),
            false => files.open.remove(&file_id),
        };
        if changed {
            self.apply_windows();
        }
    }

    fn apply_windows(&mut self) {
        let mut windows: Vec<_> = self
            .windows
            .iter()
            .map(|(client, (own, files))| (client.0, own.clone(), files.clone()))
            .collect();
        windows.sort_by_key(|(client, ..)| *client);
        self.host.set_windows(windows);
    }

    /// 打开了 `roots` 的窗口的工程。
    fn window_project(&self, roots: &[PathBuf]) -> WindowProject {
        let mut own = WindowProject::default();
        for project in self.root_modules.projects_of(roots) {
            own.modules.extend(&project.modules);
            own.libraries
                .extend(project.libraries.iter().map(|library| library.0));
        }
        for project in self.root_modules.projects_of(roots) {
            let shared = project.shared_roots.iter();
            let shared = shared.filter(|(module, _)| !own.modules.contains(module));
            own.shared_roots
                .extend(shared.map(|(_, dir)| base_db::root_dir(dir)));
        }
        // `replaceLibraries` 的库追加在模块原来的依赖后面
        for module in &own.modules {
            let imported = self.base_project.module(*module).dependencies.len();
            let added = &self.project.module(*module).dependencies[imported..];
            for dependency in added {
                if let DependencyTarget::Library(library) = dependency.target {
                    own.libraries.insert(library.0);
                }
            }
        }
        // 库在平台 0 上的容器编号就是它的 `LibraryId`
        let libraries = own.libraries.iter();
        own.libraries = libraries
            .filter_map(|library| self.class_path.library_of(*library))
            .collect();
        // 重新打包的 jar 排在库后面，只在用到它的平台上有路径
        let repackaged: FxHashSet<&Path> = own
            .modules
            .iter()
            .flat_map(|module| &self.project.module(*module).repackaged_jars)
            .map(|(jar, _)| jar.as_path())
            .chain(own.modules.iter().flat_map(|module| {
                let data = self.project.module(*module);
                let outputs = self.project.outputs_seen_by(*module, true);
                self.project.artifacts_used_by(data).chain(outputs)
            }))
            .collect();
        if !repackaged.is_empty() {
            let first = self.project.libraries.len() as u32;
            for platform in 0..self.class_path.platform_count() as u32 {
                let slots = first..self.class_path.view(platform).container_count() as u32;
                for container in slots.map(|slot| self.class_path.global(platform, slot)) {
                    let path = self.class_path.container_path_at(container);
                    if path.is_some_and(|path| repackaged.contains(path)) {
                        own.libraries.extend(self.class_path.library_of(container));
                    }
                }
            }
        }
        own
    }

    /// 有窗口的根只对应一个工程，它的兄弟模块还没有导入。
    fn lacks_siblings(&mut self) -> bool {
        let mut windows = self.client_roots.values();
        windows.any(|roots| self.root_modules.lacks_siblings(roots))
    }

    /// `client` 开着的、不在自己模块里的 Java 文件。
    fn open_outside(&self, client: ClientId, own: &WindowProject) -> FxHashSet<FileId> {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        self.open_by
            .iter()
            .filter(|(path, owners)| owners.contains(&client) && self.is_outside(path, own))
            .filter_map(|(path, _)| vfs.file_id(path))
            .collect()
    }

    /// `path` 是不在 `own` 的模块里的 Java 文件。和别的窗口共用的源码目录里的不算：不开着也看得到。
    fn is_outside(&self, path: &Path, own: &WindowProject) -> bool {
        path.extension().is_some_and(|ext| ext == "java")
            && !self.libraries.is_library_path(path)
            && self
                .project
                .source_root_of(path)
                .is_none_or(|(module, _)| !own.modules.contains(&module))
            && {
                let dir = base_db::file_dir(&path.to_string_lossy());
                let mut shared = own.shared_roots.iter();
                !shared.any(|root| base_db::dir_is_within(&dir, root))
            }
    }

    pub fn run(
        mut self,
        connection: Option<Connection>,
        inbound_rx: Option<Receiver<Inbound>>,
    ) -> anyhow::Result<()> {
        self.register_watchers();
        self.start_project_load(None);
        // 共享模式下才有第 1 个及以后的连接；原模式用一个永不触发的通道占位。
        let never_rx = crossbeam_channel::never::<Inbound>();
        let inbound = inbound_rx.as_ref().unwrap_or(&never_rx);
        // 主连接（第一个窗口的 stdin）断开后，只要还有共享连接就继续服务。
        let never_msg = crossbeam_channel::never::<Message>();
        let mut primary_alive = connection.is_some();

        loop {
            if self.daemon {
                if self.clients.lock().unwrap().is_empty() {
                    // 最后一个客户端断开后开始空闲倒计时；有新客户端连上会取消
                    if self.idle_deadline.is_none() {
                        self.idle_deadline = Some(Instant::now() + self.idle_timeout);
                    }
                } else {
                    self.idle_deadline = None;
                }
            }
            let primary = match (&connection, primary_alive) {
                (Some(connection), true) => &connection.receiver,
                _ => &never_msg,
            };
            let bean_markers_timer = match self.bean_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let aop_markers_timer = match self.aop_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let event_markers_timer = match self.event_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let config_associations_timer = match self.config_associations_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let diagnostic_refresh_timer = match self.diagnostic_refresh_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let class_path_refresh_timer = match self.class_path_refresh_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let release_replaced_timer = match self.release_replaced_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let idle_timer = match self.idle_deadline {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            select! {
                recv(primary) -> message => {
                    let Ok(message) = message else {
                        primary_alive = false;
                        self.remove_client(ClientId(0));
                        if self.clients.lock().unwrap().is_empty() {
                            return Ok(());
                        }
                        continue;
                    };
                    match message {
                        Message::Request(request) => self.on_request(request),
                        Message::Notification(notification) => {
                            if notification.method == lsp_types::notification::Exit::METHOD {
                                // 主窗口退出：其他共享窗口还活着就继续服务
                                primary_alive = false;
                                self.remove_client(ClientId(0));
                                if self.clients.lock().unwrap().is_empty() {
                                    return Ok(());
                                }
                                continue;
                            }
                            self.on_notification(notification);
                        }
                        Message::Response(response) => self.on_client_response(response),
                    }
                }
                recv(inbound) -> message => {
                    if let Ok(inbound) = message {
                        self.dispatch_inbound(inbound);
                        if !self.daemon
                            && !primary_alive
                            && inbound_rx.is_some()
                            && self.clients.lock().unwrap().is_empty()
                        {
                            return Ok(());
                        }
                    }
                }
                recv(self.task_rx) -> task => {
                    if let Ok(task) = task {
                        self.on_task(task);
                    }
                }
                recv(bean_markers_timer) -> _ => {
                    self.bean_markers_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringBeanMarkersChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_bean_markers_changed,
                    );
                }
                recv(aop_markers_timer) -> _ => {
                    self.aop_markers_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringAopMarkersChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_aop_markers_changed,
                    );
                }
                recv(event_markers_timer) -> _ => {
                    self.event_markers_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringEventMarkersChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_event_markers_changed,
                    );
                }
                recv(config_associations_timer) -> _ => {
                    self.config_associations_changed_at = None;
                    self.notify_clients_where::<lsp_ext::SpringConfigAssociationsChanged>(
                        serde_json::json!({}),
                        |cfg| cfg.spring_config_associations_changed,
                    );
                }
                recv(diagnostic_refresh_timer) -> _ => {
                    self.diagnostic_refresh_at = None;
                    self.request_clients_where::<lsp_types::request::WorkspaceDiagnosticRefresh>(
                        (),
                        |cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh,
                    );
                }
                recv(class_path_refresh_timer) -> _ => {
                    self.class_path_refresh_at = None;
                    self.reload_class_path();
                }
                recv(release_replaced_timer) -> _ => self.release_replaced_results(),
                recv(idle_timer) -> _ => {
                    if self.clients.lock().unwrap().is_empty() {
                        tracing::info!(
                            "daemon 空闲超时（{} ms），退出",
                            self.idle_timeout.as_millis()
                        );
                        return Ok(());
                    }
                    self.idle_deadline = None;
                }
            }
            self.process_changes();
            self.download_wanted_sources();
        }
    }

    /// 按所有客户端声明的根重算工作区根：返回是否有新增根、以及不再被引用的根。
    fn sync_roots(&mut self) -> (bool, Vec<PathBuf>) {
        let mut clients: Vec<ClientId> = self.client_roots.keys().copied().collect();
        clients.sort();
        let mut union: Vec<PathBuf> = Vec::new();
        for client in clients {
            for root in &self.client_roots[&client] {
                if !union.contains(root) {
                    union.push(root.clone());
                }
            }
        }
        let added = union.iter().any(|root| !self.roots.contains(root));
        let removed: Vec<PathBuf> = self
            .roots
            .iter()
            .filter(|root| !union.contains(root))
            .cloned()
            .collect();
        self.roots.retain(|root| union.contains(root));
        for root in union {
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
        }
        (added, removed)
    }

    /// 根被移除后先停掉旧监听器，等下一次工程导入完成再清理；免得旧监听器把已移除根下的文件又加回来。
    fn queue_unload(&mut self, roots: Vec<PathBuf>) {
        if roots.is_empty() {
            return;
        }
        self.watcher = None;
        self.archive_watcher = None;
        for root in roots {
            if !self.unload_roots.contains(&root) {
                self.unload_roots.push(root);
            }
        }
    }

    /// 一个客户端不再打开这个文件；没有别的客户端开着它时，放掉编辑器里的文本，回到磁盘内容。
    fn release_open(&mut self, path: &Path, client: ClientId) {
        if let Some(owners) = self.open_by.get_mut(path) {
            owners.remove(&client);
            if !owners.is_empty() {
                return;
            }
            self.open_by.remove(path);
        }
        // 源码目录里的文件回到磁盘上的当前内容。VFS 的磁盘侧可能是旧的：打开之后才建的文件
        // 不一定有监听事件，磁盘侧还是空的，关闭会被当成删除。
        if self.source_roots.get(path).is_some() {
            let contents = self.read_from_disk(path);
            self.vfs_mut().set_disk_contents(path, contents);
        } else if self.exclusions_of(path).next().is_some() {
            self.vfs_mut().set_disk_contents(path, None);
        }
        *self.isolated.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let file_id = self.vfs_mut().set_overlay(path, None);
        self.open_files.remove(&file_id);
        self.signatures
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&file_id);
        if let Ok(url) = proto::path_to_url(path) {
            self.semantic_tokens.remove(&url);
        }
    }

    /// 移除一个已断开的客户端及其会话状态；它声明的根不再被引用时触发卸载并重载剩余工程。
    fn remove_client(&mut self, client: ClientId) {
        let open: Vec<PathBuf> = self
            .open_by
            .iter()
            .filter(|(_, owners)| owners.contains(&client))
            .map(|(path, _)| path.clone())
            .collect();
        for path in open {
            self.release_open(&path, client);
        }
        self.clients.lock().unwrap().remove(&client);
        self.req_queues.remove(&client);
        self.shutting_down.remove(&client);
        self.client_configs.remove(&client);
        self.client_langs.remove(&client);
        self.told.remove(&client);
        let mut engine_reload = false;
        if self.engine_client == Some(client) {
            // 提供引擎配置的窗口断开了：改由仍在线的一个窗口提供，全部断开时等新窗口
            // initialize 重新指定。否则新窗口沿用旧窗口的 JDK/编码等设置。
            let previous_engine = self.engine_config.clone();
            // 只从已 initialize、有自己配置的在线客户端中选下一个引擎。刚连上但还没
            // initialize 的窗口不算：否则它会被误记为 engine，等它 initialize 时不再
            // 触发引擎配置切换和工程重载，新窗口会沿用旧窗口的 JDK / Maven 设置。
            let next = {
                let clients = self.clients.lock().unwrap();
                self.client_configs
                    .keys()
                    .copied()
                    .filter(|client| clients.contains_key(client))
                    .min()
            };
            self.engine_client = next;
            if let Some(next) = next {
                if let Some(config) = self.client_configs.get(&next).cloned() {
                    self.engine_config = config.clone();
                    // 当前正在处理的是离开窗口的消息，先切到新引擎的配置和语言，
                    // 这样随后触发的工程重载会用新引擎的设置。
                    self.config = config.clone();
                    config.apply_project_model_settings();
                    if let Some(&lang) = self.client_langs.get(&next) {
                        base_db::set_lang(lang);
                    }
                    engine_reload = config.project_model_differs_from(&previous_engine);
                }
            } else {
                self.config = self.engine_config.clone();
            }
        }
        let had_roots = self.client_roots.remove(&client).is_some();
        self.update_scopes();
        if self.daemon && self.clients.lock().unwrap().is_empty() {
            // daemon 先留着：等空闲超时再退出。期间重开的窗口（同一根）可直接复用已导入
            // 工程；只有新客户端声明不同根时，`sync_roots` 才会把旧根卸载。
            return;
        }
        let mut reload = engine_reload;
        if had_roots {
            let (_added, removed) = self.sync_roots();
            if !removed.is_empty() {
                self.queue_unload(removed);
                reload = true;
            }
        }
        if reload && !self.clients.lock().unwrap().is_empty() {
            if engine_reload {
                self.reload_config = Some(self.engine_config.clone());
            }
            self.start_project_load(None);
        }
    }

    /// 某个客户端自己的配置。
    fn client_config(&self, client: ClientId) -> Option<&Config> {
        self.client_configs
            .get(&client)
            .map(|config| config.as_ref())
    }

    /// 是否至少有一个（或 stdio 模式下只有一个）客户端满足配置条件。
    fn any_client_config(&self, predicate: impl Fn(&Config) -> bool) -> bool {
        let clients = self.clients.lock().unwrap();
        if clients.is_empty() {
            return !self.daemon && predicate(&self.config);
        }
        clients
            .keys()
            .any(|client| self.client_config(*client).is_some_and(&predicate))
    }

    /// 处理来自共享连接（daemon 下所有连接都是共享连接）的消息。
    fn dispatch_inbound(&mut self, inbound: Inbound) {
        let Inbound::Message(client, message) = inbound else {
            if let Inbound::Closed(client) = inbound {
                self.remove_client(client);
            }
            return;
        };
        // 处理这条消息期间，按该客户端自己的配置/语言运行；结束后恢复原状。
        let previous_client = self.current_client;
        let previous_config = self.config.clone();
        let previous_lang = base_db::lang();
        self.current_client = Some(client);
        if let Some(config) = self.client_configs.get(&client) {
            self.config = config.clone();
        }
        if let Some(&lang) = self.client_langs.get(&client) {
            base_db::set_lang(lang);
        }
        match message {
            Message::Request(request) => {
                if request.method == lsp_types::request::Initialize::METHOD {
                    self.on_secondary_initialize(client, request);
                } else {
                    self.on_request(request);
                }
            }
            Message::Notification(notification) => {
                if notification.method == lsp_types::notification::Exit::METHOD {
                    self.remove_client(client);
                } else {
                    self.on_notification(notification);
                }
            }
            Message::Response(response) => self.on_client_response(response),
        }
        self.current_client = previous_client;
        let mut restore_lang = previous_lang;
        if self.daemon && previous_client.is_none() {
            // 空闲时或处理完客户端消息后，回到在线引擎客户端（或仍保留的引擎配置）的配置/语言
            self.config = self.engine_config.clone();
            if let Some(lang) = self
                .engine_client
                .and_then(|client| self.client_langs.get(&client).copied())
            {
                restore_lang = lang;
            }
        } else {
            self.config = previous_config;
        }
        base_db::set_lang(restore_lang);
    }

    /// 后加入的窗口的 `initialize`：不新建分析状态，只把自己的根并入共享工作区，
    /// 同时读取并保存该客户端自己的 capabilities / initializationOptions / locale。
    fn on_secondary_initialize(&mut self, client: ClientId, request: Request) {
        let request_id = request.id.clone();
        let result = self.initialize_secondary(client, request);
        let response = match result {
            Ok(result) => Response {
                id: request_id,
                result: Some(result),
                error: None,
            },
            Err(err) => Response {
                id: request_id,
                result: None,
                error: Some(lsp_server::ResponseError {
                    code: ErrorCode::InternalError as i32,
                    message: format!("{err:#}"),
                    data: None,
                }),
            },
        };
        let sender = self.clients.lock().unwrap().get(&client).cloned();
        tracing::info!(
            "次级 initialize 回复: client={client:?}, sender_found={}, id={:?}",
            sender.is_some(),
            response.id
        );
        if let Some(sender) = sender {
            let _ = sender.send(Message::Response(response));
        }
        // 该客户端支持动态注册文件监听时，请它监听工作区变化（每个客户端各自注册）
        if self
            .client_config(client)
            .is_some_and(|c| c.dynamic_watchers)
        {
            self.register_watchers_for(client);
        }
    }

    fn initialize_secondary(
        &mut self,
        client: ClientId,
        request: Request,
    ) -> anyhow::Result<serde_json::Value> {
        let raw_caps = request
            .params
            .get("capabilities")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let params: lsp_types::InitializeParams = serde_json::from_value(request.params)?;
        let mut config = Config::new(
            &params.capabilities,
            &raw_caps,
            params.initialization_options.clone(),
        );
        config.client_name = params.client_info.as_ref().map(|info| info.name.clone());
        let capabilities = server_capabilities(&config)?;
        let config = Arc::new(config);
        let lang = base_db::lang_of_locale(params.locale.as_deref());
        base_db::set_lang(lang);
        self.client_langs.insert(client, lang);
        self.client_configs.insert(client, config.clone());
        self.config = config.clone();
        // 引擎配置提供者（daemon 里首个在线的窗口）决定全进程共用的工程导入选项。
        // 空闲后重连时如果它换了一组导入选项（JDK/编码/Maven/Gradle），旧工程要按新配置重载。
        let was_engine = self.engine_client.is_none();
        let previous_engine = self.engine_config.clone();
        if was_engine {
            self.engine_client = Some(client);
            self.engine_config = config.clone();
            config.apply_project_model_settings();
        }
        let engine_reload = was_engine && config.project_model_differs_from(&previous_engine);
        // 没有声明根的窗口不带来工程：daemon 的当前目录是最早那个窗口的，和它无关
        self.client_roots.insert(client, declared_roots(&params));
        let lacks_siblings = !self.loading && self.lacks_siblings();
        self.update_scopes();
        let (added, removed) = self.sync_roots();
        let changed = added || !removed.is_empty() || lacks_siblings;
        if !removed.is_empty() {
            self.queue_unload(removed);
        }
        if changed || engine_reload {
            if engine_reload {
                self.reload_config = Some(config.clone());
            }
            // 首次导入会把 begin 广播给所有窗口，导入完成时 end 也广播。
            let was_loading = self.loading;
            self.start_project_load(None);
            if was_loading {
                // 这次根只是并进了正在进行的导入：新窗口错过了 begin，补一条给它。
                self.start_progress_for(
                    client,
                    LOAD_TOKEN,
                    base_db::trs!("导入工程", "Importing project"),
                );
            }
        } else if self.loading {
            // 别的窗口已经触发了全量导入：让这个窗口也看到正在导入，避免它一直等。
            self.start_progress_for(
                client,
                LOAD_TOKEN,
                base_db::trs!("导入工程", "Importing project"),
            );
        } else if config.work_done_progress {
            // 工程早已导入完成：补一对 begin/end，让窗口的导入提示能收尾。
            self.start_progress_for(
                client,
                LOAD_TOKEN,
                base_db::trs!("导入工程", "Importing project"),
            );
            self.notify_to::<lsp_types::notification::Progress>(
                client,
                lsp_types::ProgressParams {
                    token: lsp_types::NumberOrString::String(LOAD_TOKEN.to_owned()),
                    value: lsp_types::ProgressParamsValue::WorkDone(
                        lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                            message: None,
                        }),
                    ),
                },
            );
        }
        if self.maven_run.is_some() {
            self.start_progress_for(client, MAVEN_TOKEN, maven_progress_title());
        }
        Ok(serde_json::json!({
            "capabilities": capabilities,
            "serverInfo": { "name": "java-analyzer", "version": env!("CARGO_PKG_VERSION") },
        }))
    }

    // ------------------------------------------------------------------
    // 发送
    // ------------------------------------------------------------------

    fn send(&self, message: Message) {
        // 优先发给当前正在处理的客户端；客户端断开后发送会失败。stdio 模式下最后回退到
        // 0 号主连接；daemon 模式下后台任务没有当前客户端，就不发给任何人（需要广播的
        // 调用方会显式用 notify_all / notify_clients_where）。
        let sender = {
            let clients = self.clients.lock().unwrap();
            self.current_client
                .and_then(|client| clients.get(&client))
                .or_else(|| clients.get(&ClientId(0)))
                .cloned()
        };
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
    }

    /// 当前客户端的请求队列。请求 id 是客户端本地的，多个窗口之间可能重复。
    fn req_queue(&mut self) -> &mut lsp_server::ReqQueue<(String, Instant), ResponseHandler> {
        let client = self.current_client.unwrap_or(ClientId(0));
        self.req_queues.entry(client).or_default()
    }

    pub(crate) fn notify<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        self.send(Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        }));
    }

    /// 定向通知：只发给指定客户端。
    fn notify_to<N: lsp_types::notification::Notification>(
        &self,
        client: ClientId,
        params: N::Params,
    ) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        self.send_to(
            client,
            Message::Notification(Notification {
                method: N::METHOD.to_owned(),
                params,
            }),
        );
    }

    fn request<R: lsp_types::request::Request>(
        &mut self,
        params: R::Params,
        handler: ResponseHandler,
    ) {
        let request = self
            .req_queue()
            .outgoing
            .register(R::METHOD.to_owned(), params, handler);
        self.send(Message::Request(request));
    }

    /// 定向请求：发给指定客户端，响应回到该客户端的 outgoing 队列。
    fn request_to<R: lsp_types::request::Request>(
        &mut self,
        client: ClientId,
        params: R::Params,
        handler: ResponseHandler,
    ) {
        let request = self
            .req_queues
            .entry(client)
            .or_default()
            .outgoing
            .register(R::METHOD.to_owned(), params, handler);
        self.send_to(client, Message::Request(request));
    }

    /// 回复一个请求。已经被取消（并回复过）的请求不再回复。
    fn respond(&mut self, response: Response) {
        let completed = self.req_queue().incoming.complete(&response.id);
        if let Some((method, start)) = completed {
            tracing::debug!("{method} 耗时 {:?}", start.elapsed());
            self.send(Message::Response(response));
        }
    }

    /// 把响应发回发起请求的客户端（工作线程的回复用这个，避免误发到当前客户端）。
    fn respond_to(&mut self, client: ClientId, response: Response) {
        let completed = self
            .req_queues
            .entry(client)
            .or_default()
            .incoming
            .complete(&response.id);
        if let Some((method, start)) = completed {
            tracing::debug!("{method} 耗时 {:?}", start.elapsed());
            self.send_to(client, Message::Response(response));
        }
    }

    /// 向指定客户端发送消息。客户端断开后发送会失败，主循环随后因接收端关闭而退出。
    fn send_to(&self, client: ClientId, message: Message) {
        // 严格按目标客户端发送；客户端已断开就丢弃，不能回退到 0 号主连接，
        // 否则 stdio+shared 混合模式下会把次级窗口的响应/通知错发给主窗口。
        let sender = self.clients.lock().unwrap().get(&client).cloned();
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
    }

    /// 通知所有客户端，不能只发给主窗口。
    fn notify_all<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        let message = Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        });
        let senders: Vec<Sender<Message>> =
            self.clients.lock().unwrap().values().cloned().collect();
        for sender in senders {
            let _ = sender.send(message.clone());
        }
    }

    /// 只发给满足配置条件的客户端（各客户端 capabilities/options 可能不同）。
    fn notify_clients_where<N: lsp_types::notification::Notification>(
        &self,
        params: N::Params,
        allowed: impl Fn(&Config) -> bool,
    ) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        let message = Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        });
        let senders: Vec<Sender<Message>> = {
            let clients = self.clients.lock().unwrap();
            clients
                .iter()
                .filter(|(client, _)| self.client_config(**client).is_some_and(&allowed))
                .map(|(_, sender)| sender.clone())
                .collect()
        };
        for sender in senders {
            let _ = sender.send(message.clone());
        }
    }

    pub(crate) fn show_message(&self, typ: lsp_types::MessageType, message: String) {
        if self.current_client.is_some() {
            self.notify::<lsp_types::notification::ShowMessage>(lsp_types::ShowMessageParams {
                typ,
                message,
            });
        } else {
            // daemon 空闲或后台导入期间没有当前客户端：广播给在线窗口
            self.notify_all::<lsp_types::notification::ShowMessage>(lsp_types::ShowMessageParams {
                typ,
                message,
            });
        }
    }

    fn begin_progress(&mut self, token: &str, title: &str) {
        let clients: Vec<ClientId> = self.clients.lock().unwrap().keys().copied().collect();
        for client in clients {
            self.start_progress_for(client, token, title);
        }
    }

    /// 给指定客户端开一条进度（多窗口共享时每个窗口各自一条）。
    fn start_progress_for(&mut self, client: ClientId, token: &str, title: &str) {
        if !self
            .client_config(client)
            .is_some_and(|cfg| cfg.work_done_progress)
        {
            return;
        }
        let token = lsp_types::NumberOrString::String(token.to_owned());
        self.request_to::<lsp_types::request::WorkDoneProgressCreate>(
            client,
            lsp_types::WorkDoneProgressCreateParams {
                token: token.clone(),
            },
            |_, _| {},
        );
        self.notify_to::<lsp_types::notification::Progress>(
            client,
            lsp_types::ProgressParams {
                token,
                value: lsp_types::ProgressParamsValue::WorkDone(
                    lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                        title: title.to_owned(),
                        cancellable: Some(false),
                        message: None,
                        percentage: None,
                    }),
                ),
            },
        );
    }

    fn end_progress(&self, token: &str, message: Option<String>) {
        let token = lsp_types::NumberOrString::String(token.to_owned());
        let clients: Vec<ClientId> = self.clients.lock().unwrap().keys().copied().collect();
        for client in clients {
            if !self
                .client_config(client)
                .is_some_and(|cfg| cfg.work_done_progress)
            {
                continue;
            }
            self.notify_to::<lsp_types::notification::Progress>(
                client,
                lsp_types::ProgressParams {
                    token: token.clone(),
                    value: lsp_types::ProgressParamsValue::WorkDone(
                        lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                            message: message.clone(),
                        }),
                    ),
                },
            );
        }
    }

    /// 请支持动态注册监听的客户端监听源码和构建文件的变化。
    fn register_watchers(&mut self) {
        let Some(client) = self.current_client else {
            return;
        };
        self.register_watchers_for(client);
    }

    fn register_watchers_for(&mut self, client: ClientId) {
        if !self
            .client_config(client)
            .is_some_and(|cfg| cfg.dynamic_watchers)
        {
            return;
        }
        let globs = [
            "**/*.java",
            "**/pom.xml",
            "**/.mvn/maven.config",
            "**/*.gradle",
            "**/*.gradle.kts",
            "**/gradle.properties",
            "**/libs.versions.toml",
            "**/java-analyzer.toml",
            "**/application*.properties",
            "**/application*.yml",
            "**/application*.yaml",
            "**/bootstrap*.properties",
            "**/bootstrap*.yml",
            "**/bootstrap*.yaml",
            // `lombok.config` 和它导入的文件
            "**/*.config",
            "**/.editorconfig",
            "**/META-INF/*spring-configuration-metadata.json",
        ];
        let watchers = globs
            .iter()
            .map(|glob| lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::String((*glob).to_owned()),
                kind: None,
            })
            .collect();
        let options = lsp_types::DidChangeWatchedFilesRegistrationOptions { watchers };
        let registration = lsp_types::Registration {
            id: "java-analyzer-watched-files".to_owned(),
            method: lsp_types::notification::DidChangeWatchedFiles::METHOD.to_owned(),
            register_options: serde_json::to_value(options).ok(),
        };
        self.request_to::<lsp_types::request::RegisterCapability>(
            client,
            lsp_types::RegistrationParams {
                registrations: vec![registration],
            },
            |_, _| {},
        );
    }

    /// 向满足配置条件的每个客户端各发一条请求（各客户端 capabilities 可能不同）。
    fn request_clients_where<R: lsp_types::request::Request>(
        &mut self,
        params: R::Params,
        allowed: impl Fn(&Config) -> bool,
    ) where
        R::Params: Clone,
    {
        let clients: Vec<ClientId> = self.clients.lock().unwrap().keys().copied().collect();
        for client in clients {
            if self.client_config(client).is_some_and(&allowed) {
                self.request_to::<R>(client, params.clone(), |_, _| {});
            }
        }
    }

    // ------------------------------------------------------------------
    // 请求
    // ------------------------------------------------------------------

    fn on_request(&mut self, request: Request) {
        let client = self.current_client.unwrap_or(ClientId(0));
        self.req_queue()
            .incoming
            .register(request.id.clone(), (request.method.clone(), Instant::now()));

        if self.shutting_down.contains(&client) {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InvalidRequest as i32,
                base_db::tr!("服务器正在关闭", "The server is shutting down"),
            ));
            return;
        }
        if request.method == lsp_types::request::Shutdown::METHOD {
            // 每个窗口的生命周期互相独立：只把发起 shutdown 的客户端记为关闭，
            // 并且只拒绝它自己的延迟请求，不能波及其他共享窗口
            self.shutting_down.insert(client);
            let deferred = std::mem::take(&mut self.deferred_requests);
            let (mine, others) = deferred
                .into_iter()
                .partition(|(owner, _)| *owner == client);
            self.deferred_requests = others;
            for (_, deferred) in mine {
                self.respond_to(
                    client,
                    Response::new_err(
                        deferred.id,
                        ErrorCode::InvalidRequest as i32,
                        base_db::tr!("服务器正在关闭", "The server is shutting down"),
                    ),
                );
            }
            self.respond(Response::new_ok(request.id, serde_json::Value::Null));
            return;
        }
        // 命令改的是主线程上的状态，直接在这里处理
        if request.method == lsp_types::request::ExecuteCommand::METHOD {
            let result = serde_json::from_value::<lsp_types::ExecuteCommandParams>(request.params)
                .map_err(anyhow::Error::from)
                .and_then(|params| self.execute_command(params));
            let response = match result {
                Ok(()) => Response::new_ok(request.id, serde_json::Value::Null),
                Err(err) => {
                    Response::new_err(request.id, ErrorCode::InvalidParams as i32, err.to_string())
                }
            };
            self.respond(response);
            return;
        }
        // 运行、调试用的类路径要等 Maven 补全
        if self.maven_run.is_some() && request.method == project_classpath::METHOD {
            self.deferred_requests.push((client, request));
            return;
        }
        // 导入完成前类路径和工程模型不完整，答案可能是错的：先存起来
        if self.loading
            && (request.method == lsp_ext::ClassFile::METHOD
                || request.method == lsp_ext::SpringBeanMarkers::METHOD
                || request.method == lsp_ext::SpringAopMarkers::METHOD
                || request.method == lsp_ext::SpringAopAdvised::METHOD
                || request.method == lsp_ext::SpringEventMarkers::METHOD
                || request.method == lsp_ext::SpringConfigAssociations::METHOD
                || request.method == lsp_ext::ExtractInterfaceInfo::METHOD
                || request.method == lsp_ext::ExtractInterface::METHOD
                || request.method == lsp_ext::ChangeSignatureInfo::METHOD
                || request.method == lsp_ext::ChangeSignature::METHOD
                || request.method == lsp_ext::InvertBooleanInfo::METHOD
                || request.method == lsp_ext::InvertBoolean::METHOD
                || request.method == lsp_ext::IntroduceParameterObjectInfo::METHOD
                || request.method == lsp_ext::IntroduceParameterObject::METHOD
                || request.method == lsp_ext::ExtractSuperclassInfo::METHOD
                || request.method == lsp_ext::ExtractSuperclass::METHOD
                || request.method == lsp_ext::PullUpInfo::METHOD
                || request.method == lsp_ext::PullUp::METHOD
                || request.method == lsp_ext::PushDownInfo::METHOD
                || request.method == lsp_ext::PushDown::METHOD
                || request.method == lsp_ext::MoveInfo::METHOD
                || request.method == lsp_ext::Move::METHOD
                || request.method == lsp_ext::ReplaceLibraries::METHOD
                || request.method == project_classpath::METHOD)
        {
            self.deferred_requests.push((client, request));
            return;
        }
        self.dispatch(request);
    }

    /// 把请求交给对应的处理函数（在线程池上执行）。
    fn dispatch(&mut self, request: Request) {
        // 搜依赖库的用法：先在后台找出要载入的库类，载入之后再回答
        if request.method == lsp_ext::FindUsages::METHOD {
            if let Some(params) =
                serde_json::from_value::<lsp_ext::FindUsagesParams>(request.params.clone())
                    .ok()
                    .filter(|params| params.scope == lsp_ext::UsagesScope::All)
            {
                let client = self.current_client.unwrap_or(ClientId(0));
                let snap = self.snapshot_for(client);
                let lang = snap.lang;
                let tx = self.task_tx.clone();
                self.pool.spawn(Tier::Background, move || {
                    // 后台任务不在消息处理线程上：带上发起请求的客户端语言
                    base_db::set_lang(lang);
                    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        library_usages::plan(&snap, &params)
                    }));
                    let plan = match plan {
                        Ok(Ok(plan)) => plan,
                        // The plan can be cancelled by another overlapping
                        // search loading or unloading library files. Dispatching
                        // without a plan would return an incomplete result as
                        // success, so ask the original client to retry.
                        Ok(Err(err)) if err.is::<ide::Cancelled>() => {
                            let _ = tx.send(Task::Response(
                                client,
                                Response::new_err(
                                    request.id,
                                    ErrorCode::ContentModified as i32,
                                    "content modified".to_owned(),
                                ),
                            ));
                            return;
                        }
                        Ok(Err(err)) => {
                            tracing::warn!("无法为 findUsages 载入库类: {err:#}");
                            None
                        }
                        Err(payload) if payload.is::<ide::Cancelled>() => {
                            let _ = tx.send(Task::Response(
                                client,
                                Response::new_err(
                                    request.id,
                                    ErrorCode::ContentModified as i32,
                                    "content modified".to_owned(),
                                ),
                            ));
                            return;
                        }
                        Err(_) => None,
                    };
                    let _ = tx.send(Task::LibraryUsagesPlanned {
                        client,
                        request,
                        plan,
                    });
                });
                return;
            }
        }
        self.dispatch_now(request);
    }

    /// 把临时要搜索的库文件载入数据库。已经在数据库里的（用户打开的）不动。
    fn load_library_files(&mut self, id: &RequestId, plan: library_usages::Plan) {
        let client = self.current_client.unwrap_or(ClientId(0));
        let mut loaded = Vec::new();
        for path in plan.files {
            // A second overlapping scan must hold its own reference to a
            // temporarily loaded file until its own response is delivered.
            if let Some(count) = self.library_loads.get_mut(&path) {
                *count += 1;
                loaded.push(path);
                continue;
            }
            let known = self
                .vfs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .file_id(&path)
                .is_some_and(|file_id| self.open_files.contains_key(&file_id));
            if known {
                continue;
            }
            let Some(text) = vfs::read_file(&path, None) else {
                continue;
            };
            self.vfs_mut().set_disk_contents(&path, Some(text));
            *self.library_loads.entry(path.clone()).or_default() += 1;
            loaded.push(path);
        }
        self.apply_file_changes();
        self.library_scans.insert(
            (client, id.clone()),
            LibraryScan {
                loaded,
                complete: plan.complete,
            },
        );
    }

    /// 回答了 `findUsages`：结果的 `complete` 以库类扫描是否完整为准，再卸掉临时载入的文件。
    fn finish_library_scan(&mut self, client: ClientId, response: &mut Response) {
        let Some(scan) = self.library_scans.remove(&(client, response.id.clone())) else {
            return;
        };
        if let Some(result) = response.result.as_mut().and_then(|r| r.as_object_mut()) {
            result.insert("complete".to_owned(), scan.complete.into());
        }
        for path in scan.loaded {
            let Some(count) = self.library_loads.get_mut(&path) else {
                continue;
            };
            *count -= 1;
            if *count > 0 {
                continue;
            }
            self.library_loads.remove(&path);
            let open = self
                .vfs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .file_id(&path)
                .is_some_and(|file_id| self.open_files.contains_key(&file_id));
            if !open {
                self.vfs_mut().set_disk_contents(&path, None);
            }
        }
        self.apply_file_changes();
    }

    /// 把 VFS 里累积的变更写进数据库，不推送诊断也不发通知：
    /// 临时载入的库文件不是用户的编辑。
    fn apply_file_changes(&mut self) {
        let (files, opened, resources, _) = self.take_file_changes();
        if files.is_empty() && opened.is_empty() && resources.is_none() {
            return;
        }
        self.host.apply_change(Change {
            files,
            opened,
            resources,
            ..Change::default()
        });
    }

    fn dispatch_now(&mut self, request: Request) {
        // 只读工程模型，直接在主线程上回答
        if request.method == project_classpath::METHOD {
            self.answer_project_classpath(request);
            return;
        }
        // 改工程模型和缓存文件，在主线程上做
        if request.method == lsp_ext::AttachSources::METHOD {
            self.answer_attach_sources(request);
            return;
        }
        if request.method == lsp_ext::ReplaceLibraries::METHOD {
            self.answer_replace_libraries(request);
            return;
        }
        // 后台跑 Gradle 刷新模型缓存，跑完再响应（Task::GradleReloaded）
        if request.method == lsp_ext::GradleReload::METHOD {
            self.answer_gradle_reload(request);
            return;
        }
        use lsp_types::request as req;
        // An editor asks for the counts of a whole page at once, as for references
        let counts = request.params["skipUnrelatedModules"] == true;
        let usages_tier = if counts {
            Tier::Background
        } else {
            Tier::Normal
        };
        let mut dispatcher = Dispatcher {
            state: self,
            request: Some(request),
        };
        dispatcher
            .on::<req::Completion>(Tier::High, handlers::completion)
            .on::<req::ResolveCompletionItem>(Tier::High, handlers::completion_resolve)
            .on::<req::SignatureHelpRequest>(Tier::High, handlers::signature_help)
            .on::<req::HoverRequest>(Tier::Normal, handlers::hover)
            .on::<req::GotoDefinition>(Tier::Normal, handlers::goto_definition)
            .on::<req::GotoDeclaration>(Tier::Normal, handlers::goto_declaration)
            .on::<req::GotoTypeDefinition>(Tier::Normal, handlers::goto_type_definition)
            .on::<req::GotoImplementation>(Tier::Background, handlers::goto_implementation)
            .on::<req::References>(Tier::Background, handlers::references)
            .on::<req::DocumentHighlightRequest>(Tier::Normal, handlers::document_highlight)
            .on::<req::DocumentSymbolRequest>(Tier::Normal, handlers::document_symbol)
            .on::<req::WorkspaceSymbolRequest>(Tier::Normal, handlers::workspace_symbol)
            .on::<req::FoldingRangeRequest>(Tier::Normal, handlers::folding_range)
            .on::<req::SelectionRangeRequest>(Tier::Normal, handlers::selection_range)
            .on::<req::DocumentLinkRequest>(Tier::Normal, handlers::document_link)
            .on::<req::SemanticTokensFullRequest>(Tier::Normal, handlers::semantic_tokens_full)
            .on::<req::SemanticTokensFullDeltaRequest>(
                Tier::Normal,
                handlers::semantic_tokens_full_delta,
            )
            .on::<req::SemanticTokensRangeRequest>(Tier::Normal, handlers::semantic_tokens_range)
            .on::<req::DocumentDiagnosticRequest>(Tier::Normal, handlers::document_diagnostic)
            .on::<req::WorkspaceDiagnosticRequest>(Tier::Background, handlers::workspace_diagnostic)
            .on::<req::CallHierarchyPrepare>(Tier::Normal, handlers::call_hierarchy_prepare)
            .on::<req::CallHierarchyIncomingCalls>(Tier::Background, handlers::incoming_calls)
            .on::<req::CallHierarchyOutgoingCalls>(Tier::Normal, handlers::outgoing_calls)
            .on::<req::TypeHierarchyPrepare>(Tier::Normal, handlers::type_hierarchy_prepare)
            .on::<req::TypeHierarchySupertypes>(Tier::Normal, handlers::supertypes)
            .on::<req::TypeHierarchySubtypes>(Tier::Background, handlers::subtypes)
            .on::<req::PrepareRenameRequest>(Tier::Normal, handlers::prepare_rename)
            .on::<req::Rename>(Tier::Background, handlers::rename)
            .on::<req::CodeActionRequest>(Tier::Normal, handlers::code_action)
            .on::<req::CodeActionResolveRequest>(Tier::Normal, handlers::code_action_resolve)
            .on::<req::Formatting>(Tier::High, handlers::formatting)
            .on::<req::RangeFormatting>(Tier::High, handlers::range_formatting)
            .on::<req::OnTypeFormatting>(Tier::High, handlers::on_type_formatting)
            .on::<req::InlayHintRequest>(Tier::Normal, handlers::inlay_hint)
            .on::<req::CodeLensRequest>(Tier::Normal, handlers::code_lens)
            .on::<req::WillRenameFiles>(Tier::Normal, handlers::will_rename_files)
            .on::<req::CodeLensResolve>(Tier::Background, handlers::code_lens_resolve)
            .on::<lsp_ext::ClassFile>(Tier::Normal, handlers::class_file)
            .on::<lsp_ext::SpringBeanMarkers>(Tier::Background, handlers::spring_bean_markers)
            .on::<lsp_ext::SpringAopMarkers>(Tier::Background, handlers::spring_aop_markers)
            .on::<lsp_ext::SpringAopAdvised>(Tier::Background, handlers::spring_aop_advised)
            .on::<lsp_ext::SpringEventMarkers>(Tier::Background, handlers::spring_event_markers)
            .on::<lsp_ext::SpringConfigAssociations>(
                Tier::Background,
                handlers::spring_config_associations,
            )
            .on::<lsp_ext::SourceOrigin>(Tier::Normal, handlers::source_origin)
            .on::<lsp_ext::ExtractInterfaceInfo>(Tier::Normal, handlers::extract_interface_info)
            .on::<lsp_ext::ExtractInterface>(Tier::Normal, handlers::extract_interface)
            .on::<lsp_ext::ChangeSignatureInfo>(Tier::Normal, handlers::change_signature_info)
            .on::<lsp_ext::ChangeSignature>(Tier::Normal, handlers::change_signature)
            .on::<lsp_ext::InvertBooleanInfo>(Tier::Normal, handlers::invert_boolean_info)
            .on::<lsp_ext::InvertBoolean>(Tier::Normal, handlers::invert_boolean)
            .on::<lsp_ext::IntroduceParameterObjectInfo>(
                Tier::Normal,
                handlers::introduce_parameter_object_info,
            )
            .on::<lsp_ext::IntroduceParameterObject>(
                Tier::Normal,
                handlers::introduce_parameter_object,
            )
            .on::<lsp_ext::ExtractSuperclassInfo>(Tier::Normal, handlers::extract_superclass_info)
            .on::<lsp_ext::ExtractSuperclass>(Tier::Normal, handlers::extract_superclass)
            .on::<lsp_ext::PullUpInfo>(Tier::Normal, handlers::pull_up_info)
            .on::<lsp_ext::PullUp>(Tier::Normal, handlers::pull_up)
            .on::<lsp_ext::PushDownInfo>(Tier::Normal, handlers::push_down_info)
            .on::<lsp_ext::PushDown>(Tier::Normal, handlers::push_down)
            .on::<lsp_ext::MoveInfo>(Tier::Normal, handlers::move_info)
            .on::<lsp_ext::Move>(Tier::Normal, handlers::move_edit)
            .on::<lsp_ext::FindUsages>(usages_tier, handlers::find_usages)
            .finish();
    }

    fn execute_command(&mut self, params: lsp_types::ExecuteCommandParams) -> anyhow::Result<()> {
        if params.command != handlers::ACCEPT_SIGNATURE_COMMAND {
            anyhow::bail!(base_db::tr!(
                "不认识的命令: {}",
                "Unknown command: {}",
                params.command
            ));
        }
        // 参数：[文件, 记录编号, 计算这个操作时下一条记录的编号]
        let args = &params.arguments;
        let url: Url = serde_json::from_value(args.first().cloned().unwrap_or_default())?;
        let entry = args.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
        let since = args.get(2).and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        let file_id = proto::url_to_path(&url)
            .ok()
            .and_then(|path| self.vfs_mut().file_id(&path));
        let mut signatures = self.signatures.write().unwrap_or_else(|e| e.into_inner());
        if let Some(tracker) = file_id.and_then(|id| signatures.get_mut(&id)) {
            tracker.accept(entry);
        }
        // 应用这次修改时改到的其它签名（覆写方法的形参列表）不算用户的修改
        for tracker in signatures.values_mut() {
            tracker.forget_since(since);
        }
        Ok(())
    }

    fn answer_project_classpath(&mut self, request: Request) {
        let response =
            match project_classpath::handle(&self.project, &self.class_path, request.params) {
                Ok(result) => Response::new_ok(request.id, result),
                Err((code, message)) => Response::new_err(request.id, code as i32, message),
            };
        self.respond(response);
    }

    fn answer_attach_sources(&mut self, request: Request) {
        let result = (|| -> anyhow::Result<lsp_ext::AttachSourcesResult> {
            let params: lsp_ext::AttachSourcesParams = serde_json::from_value(request.params)?;
            let jar = handlers::archive_path(&params.archive)?;
            let sources = match &params.sources {
                Some(sources) => Some(handlers::archive_path(sources)?).filter(|p| p.is_file()),
                None => project_model::local_sources(&jar),
            };
            let Some(sources) = sources else {
                return Ok(lsp_ext::AttachSourcesResult {
                    attached: false,
                    sources: None,
                });
            };
            self.attached_sources.insert(jar.clone(), sources.clone());
            self.use_downloaded_sources(&jar, sources.clone(), true);
            Ok(lsp_ext::AttachSourcesResult {
                attached: true,
                sources: proto::path_to_url(&sources).ok(),
            })
        })();
        let response = match result {
            Ok(result) => Response::new_ok(request.id, result),
            Err(err) => {
                Response::new_err(request.id, ErrorCode::InvalidParams as i32, err.to_string())
            }
        };
        self.respond(response);
    }

    /// 显式刷新 Gradle 工程（`java-analyzer/gradleReload`）：Gradle 在后台跑（可能几十秒），
    /// 跑完响应请求并让刷新成功的根重新导入。失败的根保留上次的模型，错误放在结果里。
    fn answer_gradle_reload(&mut self, request: Request) {
        let params: lsp_ext::GradleReloadParams =
            match serde_json::from_value(request.params.clone()) {
                Ok(params) => params,
                Err(err) => {
                    self.respond(Response::new_err(
                        request.id,
                        ErrorCode::InvalidParams as i32,
                        err.to_string(),
                    ));
                    return;
                }
            };
        let client = self.current_client.unwrap_or(ClientId(0));
        let id = request.id.clone();
        let tx = self.task_tx.clone();
        let lang = base_db::lang();
        let spawned = std::thread::Builder::new()
            .name("gradle-reload".to_owned())
            .spawn(move || {
                base_db::set_lang(lang);
                let outcomes = params
                    .roots
                    .iter()
                    .map(|root| lsp_ext::GradleReloadOutcome {
                        root: root.clone(),
                        message: project_model::gradle_reload(root).err(),
                    })
                    .collect();
                let _ = tx.send(Task::GradleReloaded {
                    client,
                    id,
                    outcomes,
                });
            });
        if spawned.is_err() {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InternalError as i32,
                "failed to spawn the gradle-reload thread".to_owned(),
            ));
        }
    }

    fn answer_replace_libraries(&mut self, request: Request) {
        // 每个请求都让之前的后台构建作废：只有最新请求的结果可能被应用
        self.library_build_generation += 1;
        let generation = self.library_build_generation;
        let id = request.id.clone();
        let result = (|| -> anyhow::Result<()> {
            let params: lsp_ext::ReplaceLibrariesParams = serde_json::from_value(request.params)?;
            let (snapshot, missing) = library_snapshot::parse(params)?;
            let path_changed =
                library_snapshot::changed(&self.library_snapshot, &snapshot, &self.base_project);
            let (mut graph, unresolved) = library_snapshot::apply(&self.base_project, &snapshot);
            self.attach_sources_to_libraries(&mut graph);
            if snapshot.is_empty() && path_changed == 0 {
                let result = library_snapshot::result(&snapshot, &graph, missing, unresolved);
                self.library_snapshot = snapshot;
                self.managed_fingerprint = None;
                self.respond(Response::new_ok(id, result));
                return Ok(());
            }
            // 目录没有磁盘缓存：每次请求都重新索引（客户端的构建会写回同一个目录），
            // 再用指纹判断类的内容是否真的变了；没变就不重建类路径、不刷新诊断。
            // 目录容器要读并解析每个 class 文件，放到后台做，主循环才能继续处理编辑和取消。
            let client = self.current_client.unwrap_or(ClientId(0));
            let lang = base_db::lang();
            let tx = self.task_tx.clone();
            // 加库不改变模块，各模块用的 JDK 也就不变
            let plan = self.class_path.plan().clone();
            self.pool.spawn(Tier::Background, move || {
                base_db::set_lang(lang);
                let archive_stamps = archive_stamps(&graph);
                let class_path = Arc::new(project_model::build_class_paths(&graph, &plan));
                let managed = library_snapshot::managed_library_ids(&graph, &snapshot);
                let fingerprint = class_path.fingerprint_of(&managed);
                let _ = tx.send(Task::LibrariesBuilt {
                    client,
                    id,
                    generation,
                    snapshot,
                    graph: Arc::new(graph),
                    class_path,
                    archive_stamps,
                    fingerprint,
                    path_changed,
                    missing,
                    unresolved,
                });
            });
            Ok(())
        })();
        if let Err(err) = result {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InvalidParams as i32,
                err.to_string(),
            ));
        }
    }

    fn on_client_response(&mut self, response: Response) {
        let handler = self.req_queue().outgoing.complete(response.id.clone());
        if let Some(handler) = handler {
            handler(self, response);
        }
    }

    // ------------------------------------------------------------------
    // 通知
    // ------------------------------------------------------------------

    fn on_notification(&mut self, notification: Notification) {
        use lsp_types::notification as notif;

        fn params<N: lsp_types::notification::Notification>(
            notification: Notification,
        ) -> Option<N::Params> {
            match serde_json::from_value(notification.params) {
                Ok(params) => Some(params),
                Err(err) => {
                    tracing::error!("{} 的参数无法解析: {err}", N::METHOD);
                    None
                }
            }
        }

        match notification.method.as_str() {
            notif::Cancel::METHOD => {
                let Some(p) = params::<notif::Cancel>(notification) else {
                    return;
                };
                let id: RequestId = match p.id {
                    lsp_types::NumberOrString::Number(id) => id.into(),
                    lsp_types::NumberOrString::String(id) => id.into(),
                };
                // 立刻回复"已取消"；任务稍后算完时发现请求已不在队列里，结果被丢弃
                let cancelled = self.req_queue().incoming.cancel(id);
                if let Some(response) = cancelled {
                    self.send(Message::Response(response));
                }
            }
            notif::DidOpenTextDocument::METHOD => {
                let Some(p) = params::<notif::DidOpenTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                let opened_here = self
                    .open_by
                    .entry(path.clone())
                    .or_default()
                    .insert(self.current_client.unwrap_or(ClientId(0)));
                let empty = p.text_document.text.trim().is_empty();
                let file_id = self
                    .vfs_mut()
                    .set_overlay(&path, Some(p.text_document.text));
                self.open_files.insert(file_id, p.text_document.version);
                // 内容和磁盘上一致时 VFS 不记变更；打开本身要告诉分析层（ide::Change::opened）。
                // 同一个文件在另一个窗口打开时，文本没变也要给它推送诊断。
                if opened_here && path.extension().is_some_and(|ext| ext == "java") {
                    self.pending_opens.push(file_id);
                }
                self.signatures
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(file_id, ide::SignatureTracker::new());
                self.update_open_file(&path, true);
                if empty {
                    self.fill_new_file(path);
                }
            }
            notif::DidChangeTextDocument::METHOD => {
                let Some(p) = params::<notif::DidChangeTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                let encoding = self.config.encoding;
                let mut vfs = self.vfs_mut();
                let Some(file_id) = vfs.file_id(&path) else {
                    return;
                };
                let Some(current) = vfs.file_contents(file_id).cloned() else {
                    return;
                };
                let analysis = self.host.analysis(self.scope_of(self.current_client));
                let mut signatures = self.signatures.write().unwrap_or_else(|e| e.into_inner());
                let text = apply_content_changes(
                    &current,
                    p.content_changes,
                    encoding,
                    signatures.get_mut(&file_id),
                    &analysis,
                    file_id,
                );
                drop(signatures);
                drop(analysis);
                vfs.set_overlay(&path, Some(text));
                drop(vfs);
                self.open_files.insert(file_id, p.text_document.version);
            }
            notif::DidCloseTextDocument::METHOD => {
                let Some(p) = params::<notif::DidCloseTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                self.release_open(&path, self.current_client.unwrap_or(ClientId(0)));
                self.update_open_file(&path, false);
                self.semantic_tokens.remove(&p.text_document.uri);
                if !self.config.pull_diagnostics {
                    self.notify::<notif::PublishDiagnostics>(lsp_types::PublishDiagnosticsParams {
                        uri: p.text_document.uri,
                        diagnostics: Vec::new(),
                        version: None,
                    });
                }
            }
            notif::DidSaveTextDocument::METHOD => {
                let Some(p) = params::<notif::DidSaveTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                // 保存之后磁盘上就是编辑器里的文本：记进 VFS 的磁盘侧。否则关闭文件时会回落到
                // 打开前的旧内容；新建的文件磁盘侧还是 None，关闭会被当成删除。
                let current = {
                    let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
                    vfs.file_id(&path)
                        .and_then(|id| vfs.file_contents(id).cloned())
                };
                let text = p.text.or_else(|| current.map(|text| text.to_string()));
                if let Some(text) = text.filter(|_| !self.is_misspelled(&path)) {
                    self.vfs_mut().set_disk_contents(&path, Some(text));
                }
                for copy in self.changed_copies(path.clone()) {
                    if copy != path {
                        let contents = self.read_from_disk(&copy);
                        self.vfs_mut().set_disk_contents(&copy, contents);
                    }
                }
                if is_build_file(&path) || self.linked_dirs.is_stale() {
                    self.start_project_load(self.windows_of(&[path]));
                }
            }
            notif::DidChangeWatchedFiles::METHOD => {
                let Some(p) = params::<notif::DidChangeWatchedFiles>(notification) else {
                    return;
                };
                let paths = p
                    .changes
                    .iter()
                    .filter_map(|event| proto::url_to_path(&event.uri).ok())
                    .collect();
                self.on_paths_changed(paths);
            }
            notif::DidChangeWorkspaceFolders::METHOD => {
                let Some(p) = params::<notif::DidChangeWorkspaceFolders>(notification) else {
                    return;
                };
                let removed: Vec<PathBuf> = p
                    .event
                    .removed
                    .iter()
                    .filter_map(|f| proto::url_to_path(&f.uri).ok())
                    .collect();
                let client = self.current_client.unwrap_or(ClientId(0));
                let roots = self.client_roots.entry(client).or_default();
                roots.retain(|root| !removed.contains(root));
                for folder in &p.event.added {
                    if let Ok(path) = proto::url_to_path(&folder.uri) {
                        if !roots.contains(&path) {
                            roots.push(path);
                        }
                    }
                }
                let lacks_siblings = !self.loading && self.lacks_siblings();
                self.update_scopes();
                let (added, removed_roots) = self.sync_roots();
                if !removed_roots.is_empty() {
                    self.queue_unload(removed_roots.clone());
                }
                if added || !removed_roots.is_empty() || lacks_siblings {
                    self.start_project_load(self.current_client);
                }
            }
            notif::DidChangeConfiguration::METHOD => {
                let Some(p) = params::<notif::DidChangeConfiguration>(notification) else {
                    return;
                };
                let client = self.current_client.unwrap_or(ClientId(0));
                let mut config = (*self.config).clone();
                let reload = config.update(p.settings);
                let config = Arc::new(config);
                self.config = config.clone();
                // 只改发起配置变更的客户端；daemon 中首个客户端同时是引擎配置的来源
                if let Some(existing) = self.client_configs.get_mut(&client) {
                    *existing = config.clone();
                }
                if self.engine_client == Some(client) {
                    self.engine_config = config.clone();
                }
                if reload && self.engine_client == Some(client) {
                    self.reload_config = Some(config);
                    self.start_project_load(self.current_client);
                }
            }
            _ => {}
        }
    }

    /// 磁盘上的文件变了（来自客户端的通知或自带的监听器）。以磁盘的当前状态为准，
    /// 不依赖事件类型：监听器的事件可能合并、乱序。
    fn on_paths_changed(&mut self, paths: Vec<PathBuf>) {
        // 文件是经链接加载的，链接变了就要重新加载。变更不一定按链接的路径报告
        let mut reload = self.linked_dirs.is_stale();
        let mut changed = if reload { paths.clone() } else { Vec::new() };
        let mut class_path_changed = false;
        for path in paths {
            if is_build_file(&path) || self.build_files.contains(&path) {
                reload = true;
                changed.push(path);
            } else if self.is_class_path_entry(&path) {
                class_path_changed = true;
            } else if path.extension().is_some_and(|ext| ext == "java")
                || is_resource_file(&path, &self.lombok_imports)
                || self.is_linked_lombok_import(&path)
            {
                for path in self.changed_copies(path) {
                    let excluded = || match is_resource_file(&path, &self.lombok_imports) {
                        true => self.is_excluded_resource(&path),
                        false => is_excluded_source(
                            &self.project,
                            &self.excluded_folders,
                            &self.roots,
                            &path,
                        ),
                    };
                    if !self.excluded_folders.is_empty()
                        && !self.open_by.contains_key(&path)
                        && excluded()
                    {
                        continue;
                    }
                    let contents = self.read_from_disk(&path);
                    // 从未见过、现在也不存在的文件不必登记
                    if contents.is_none() && self.vfs_mut().file_id(&path).is_none() {
                        continue;
                    }
                    self.vfs_mut().set_disk_contents(&path, contents);
                }
            }
        }
        if class_path_changed && self.class_path_refresh_at.is_none() {
            self.class_path_refresh_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if reload {
            self.start_project_load(self.windows_of(&changed));
        }
    }

    /// `path` 就是某个 `lombok.config` 经目录链接、按别的路径导入的文件。
    fn is_linked_lombok_import(&self, path: &Path) -> bool {
        !self.lombok_imports.is_empty()
            && self
                .linked_dirs
                .spellings(path)
                .iter()
                .any(|(copy, _)| self.lombok_imports.contains(copy))
    }

    /// `paths` 是哪些窗口的：打开的目录里有它的，和报告它的。自带的监听器看到的没有窗口报告。
    fn windows_of(&self, paths: &[PathBuf]) -> Vec<ClientId> {
        let dirs: FxHashSet<&Path> = paths.iter().flat_map(|path| path.ancestors()).collect();
        let windows = self.client_roots.iter().filter(|(client, roots)| {
            let has = roots.iter().any(|root| dirs.contains(root.as_path()));
            has || Some(**client) == self.current_client
        });
        windows.map(|(client, _)| *client).collect()
    }

    /// `path` 变了以后要更新的文件：`path` 自己，以及同一个文件经链接从别的路径已经加载的每一份。
    fn changed_copies(&self, path: PathBuf) -> Vec<PathBuf> {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        let refresh = |copy: &Path, imported: bool| {
            vfs.file_id(copy)
                .is_some_and(|id| match vfs.is_overlaid(id) {
                    // 源码根以外的文件关闭时不留，见 [`Self::release_open`]
                    true => self.project.source_root_of(copy).is_some(),
                    // 导入时加载的那一份删除之后又建了，要恢复
                    false => vfs.exists(id) || imported,
                })
        };
        let copies = self.linked_dirs.spellings(&path).into_iter();
        copies
            .filter(|(copy, imported)| *copy != path && refresh(copy, *imported))
            .map(|(copy, _)| copy)
            .chain([path.clone()])
            .collect()
    }

    /// 源码根以下的部分和磁盘上的名字只差大小写：目录改过名，编辑器用的还是旧路径。
    /// 源码根本身的写法以工程模型为准，不检查。
    fn is_misspelled(&self, path: &Path) -> bool {
        self.source_roots
            .find(path)
            .and_then(|(root, _)| path.strip_prefix(root).ok())
            .is_some_and(|relative| {
                vfs::misspelled_components(path, relative.components().count()) > 0
            })
    }

    /// 磁盘上的当前内容，按文件所在模块的编码解码；文件不存在、或者磁盘上不是这个写法
    /// （见 [`Self::is_misspelled`]）时为 `None`。
    fn read_from_disk(&self, path: &Path) -> Option<String> {
        (path.is_file() && !self.is_misspelled(path))
            .then(|| vfs::read_file(path, self.source_encodings.for_path(path)))
            .flatten()
    }

    fn watch_class_path(&mut self, mut stamps: ArchiveStamps) {
        // An editor that sends an output directory as a library also sends its changes
        let libraries: FxHashSet<&Path> = (0..self.class_path.container_count() as u32)
            .filter(|container| !self.class_path.is_repackaged_container(*container))
            .filter_map(|container| self.class_path.container_path_at(container))
            .collect();
        let is_library = |output: &OutputStamps| libraries.contains(output.dir.as_path());
        stamps.outputs.retain(|output| !is_library(output));
        stamps.add_files(&self.class_path);
        // An artifact with nothing but the classes of its module may get more in the next build
        let modules = self.project.modules.iter();
        let artifacts: FxHashSet<&Path> = modules.filter_map(|m| m.artifact.as_deref()).collect();
        let (artifacts, others): (JarStamps, JarStamps) = std::mem::take(&mut stamps.jars)
            .into_iter()
            .partition(|(jar, _)| artifacts.contains(jar.as_path()));
        stamps.jars = watched_archives(others, &self.class_path);
        stamps.jars.extend(artifacts);
        self.archive_watcher = watch_archives(stamps, self.task_tx.clone());
    }

    /// 路径是不是类路径上的某个容器（依赖 jar 等）。
    fn is_class_path_entry(&self, path: &Path) -> bool {
        if self.class_path.container_index(path).is_some() {
            return true;
        }
        // The first class of another language may be new
        if path.extension().is_none_or(|ext| ext != "java") {
            let mut outputs = self.project.modules.iter().flat_map(|m| &m.output_dirs);
            if outputs.any(|dir| dir.path == path) {
                return true;
            }
        }
        // A repackaged jar may be new. The list is long, and most of the changed files are sources
        if path.extension().is_some_and(|ext| ext == "jar") {
            let modules = &self.project.modules;
            let mut repackaged = modules.iter().flat_map(|m| &m.repackaged_jars);
            let mut artifacts = modules.iter().filter_map(|m| m.artifact.as_deref());
            if repackaged.any(|(jar, _)| jar == path) || artifacts.any(|jar| jar == path) {
                return true;
            }
        }
        // 客户端给的路径可能没有解析符号链接
        project_model::canonicalize(path)
            .ok()
            .is_some_and(|path| self.class_path.container_index(&path).is_some())
    }

    /// 类路径上的容器在磁盘上换了内容（构建工具覆盖了同一个 jar）：重建类路径并写进数据库。
    ///
    /// 类文件的读取本身会按包的时间戳重新打开，但 `ClassData` 等按类缓存的查询和文件的诊断
    /// 不会知道依赖包变了。把新的类路径写进输入，依赖它的查询才会重新执行。
    fn reload_class_path(&mut self) {
        // A change may arrive after the import thread already indexed the
        // archive. Defer the refresh, rather than dropping the event.
        if self.loading {
            self.class_path_refresh_at = Some(Instant::now() + Duration::from_secs(2));
            return;
        }
        self.class_path_reload += 1;
        let (reload, generation) = (self.class_path_reload, self.library_build_generation);
        let (project, previous) = (self.project.clone(), self.class_path.clone());
        let tx = self.task_tx.clone();
        self.pool.spawn(Tier::Background, move || {
            let archive_stamps = archive_stamps(&project);
            let plan = previous.plan();
            let class_path = project_model::rebuild_class_paths(Some(&previous), &project, plan);
            let _ = tx.send(Task::ClassPathReloaded {
                reload,
                generation,
                class_path,
                archive_stamps,
            });
        });
    }

    fn on_class_path_reloaded(
        &mut self,
        class_path: base_db::ClassPaths,
        archive_stamps: ArchiveStamps,
    ) {
        // Every build writes the jars of the modules, most of them with nothing that is used here
        if class_path.same_files(&self.class_path) {
            self.watch_class_path(archive_stamps);
            return;
        }
        let class_path = Arc::new(class_path);
        self.set_class_path(class_path.clone());
        self.watch_class_path(archive_stamps);
        // 物化过的库源码桩来自旧的类，重新打开时再生成
        self.libraries.clear();
        // The containers behind one that appeared or disappeared have another index
        let kinds = self.file_kinds(|path| self.libraries.is_library_path(path));
        self.host.apply_change(Change {
            kinds,
            class_paths: Some(class_path),
            ..Change::default()
        });
        self.update_scopes();
        self.refresh_client();
    }

    /// 客户端不能替我们监听文件时，自己监听工作区和各源码根。
    fn start_fallback_watcher(&mut self) {
        use notify::Watcher;

        if !self.any_client_config(|cfg| !cfg.dynamic_watchers) {
            return;
        }
        let tx = self.task_tx.clone();
        let class_path = self.class_path.clone();
        let linked_dirs = self.linked_dirs.clone();
        let handler = move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            let paths: Vec<PathBuf> = event
                .paths
                .into_iter()
                .filter(|path| {
                    let in_git = path.components().any(|c| c.as_os_str() == ".git");
                    !in_git
                        && (is_build_file(path)
                            || vfs::is_resource_file(path)
                            // `lombok.config` 可能导入的文件，收到后再看是不是
                            || path.extension().is_some_and(|ext| ext == "config")
                            || path.extension().is_some_and(|ext| ext == "java")
                            || class_path.container_index(path).is_some()
                            || linked_dirs.contains(path))
                })
                .collect();
            if !paths.is_empty() {
                let _ = tx.send(Task::FilesChanged(paths));
            }
        };
        let mut watcher = match notify::recommended_watcher(handler) {
            Ok(watcher) => watcher,
            Err(err) => {
                tracing::warn!("无法启动文件监听: {err}");
                return;
            }
        };
        let mut roots = self.roots.clone();
        for source_root in self.project.all_source_roots() {
            if !self.roots.iter().any(|root| source_root.starts_with(root)) {
                roots.push(source_root);
            }
        }
        for root in roots {
            if let Err(err) = watcher.watch(&root, notify::RecursiveMode::Recursive) {
                tracing::warn!("无法监听 {}: {err}", root.display());
            }
        }
        // 替换掉旧的监听器（工程重新导入后源码根可能变了）
        self.watcher = Some(watcher);
    }

    fn vfs_mut(&self) -> std::sync::RwLockWriteGuard<'_, Vfs> {
        self.vfs.write().unwrap_or_else(|e| e.into_inner())
    }

    /// 把客户端通过 `attachSources` 挂上的源码包应用到工程模型：重新导入、替换快照之后也要保留。
    fn attach_sources_to_libraries(&self, graph: &mut ProjectGraph) {
        for library in &mut graph.libraries {
            if let Some(sources) = self.attached_sources.get(&library.jar) {
                library.sources = Some(sources.clone());
            }
        }
    }

    /// 类路径换掉之后要放进 [`Change`] 的两部分：
    ///
    /// - 快照里撤掉的库：把打开着的库文件从 VFS 删掉，分析层随之丢弃它们的声明
    ///   （否则 `library_source_index` 还会索引它们，`lookup_class_from` 也会接受）；
    /// - 重算 VFS 里文件的角色：库文件的容器下标可能因为快照顺序变化而变了。
    ///
    /// 返回 `(kinds, files, opened, resources)`。调用前要先换好 `project` / `class_path`。
    fn after_class_path_replaced(&mut self) -> ClassPathChanges {
        let withdrawn: Vec<FileId> = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.iter()
                .filter(|(_, path)| self.libraries.is_library_path(path))
                .filter(|(_, path)| {
                    // 容器还在类路径里（工程自己的依赖、快照里的其它库）就保留
                    self.libraries.container_of(path).is_some_and(|(jar, jdk)| {
                        self.class_path
                            .container_of_jdk(&self.project, &jar, jdk.as_deref())
                            .is_none()
                    })
                })
                .map(|(id, _)| id)
                .collect()
        };
        if !withdrawn.is_empty() {
            let mut vfs = self.vfs_mut();
            for id in &withdrawn {
                let path = vfs.file_path(*id).to_path_buf();
                // 先删磁盘内容再删覆盖层：只记一次删除，而不是先修改再删除
                vfs.set_disk_contents(&path, None);
                vfs.set_overlay(&path, None);
            }
            drop(vfs);
            for id in &withdrawn {
                self.open_files.remove(id);
            }
            self.signatures
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !withdrawn.contains(id));
        }
        let kinds = self.file_kinds(|path| !vfs::is_resource_file(path));
        let (files, opened, resources, _) = self.take_file_changes();
        (kinds, files, opened, resources)
    }

    /// The current roles of the files whose path is `wanted`.
    fn file_kinds(&self, wanted: impl Fn(&Path) -> bool) -> Vec<(FileId, FileKind)> {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        vfs.iter()
            .filter(|(_, path)| wanted(path))
            .filter_map(|(id, path)| Some((id, self.file_kind(path)?)))
            .collect()
    }

    // ------------------------------------------------------------------
    // 变更
    // ------------------------------------------------------------------

    fn set_project(&mut self, project: Arc<ProjectGraph>) {
        self.source_roots = project.source_root_index();
        self.project = project;
    }

    fn exclusions_of(&self, path: &Path) -> impl Iterator<Item = &PathBuf> {
        exclusions_of(&self.excluded_folders, &self.roots, path)
    }

    /// 文件在工程里的角色。在排除的目录里又不属于导入的工程时为 `None`：不进数据库。
    fn file_kind(&self, path: &Path) -> Option<FileKind> {
        if self.libraries.is_library_path(path) {
            let class_paths = &self.class_path;
            let container = match self.libraries.container_of(path) {
                Some((jar, jdk)) => {
                    class_paths.container_of_jdk(&self.project, &jar, jdk.as_deref())
                }
                // 重启后本次运行还没物化过这个文件（编辑器恢复的标签页），用磁盘上记下的来源。
                // 多个 jar 共用一个源码包时目录里只记着最后一个，所以还要确认那个 jar 里有这个类。
                None => self
                    .libraries
                    .recorded_class(path, |jar| class_paths.sources_of(&self.project, jar))
                    .and_then(|((jar, jdk), class)| {
                        let idx =
                            class_paths.container_of_jdk(&self.project, &jar, jdk.as_deref())?;
                        let (platform, _) = class_paths.locate(idx)?;
                        // 模块描述符不在类索引里；没有容器的文件用工作区的 JDK，别的平台上的要指明
                        let is_module = platform > 0 && class.ends_with("module-info");
                        (is_module
                            || class_paths
                                .containers_of(platform, &class)
                                .any(|c| c == idx))
                        .then_some(idx)
                    }),
            };
            return Some(FileKind::Library { container });
        }
        if is_excluded_source(&self.project, &self.excluded_folders, &self.roots, path) {
            return None;
        }
        Some(match self.source_roots.get(path) {
            Some(&(module, root)) => FileKind::Workspace {
                module: Some(module),
                root,
            },
            None => FileKind::Workspace {
                module: None,
                root: SourceRootKind::Main,
            },
        })
    }

    /// 排除的目录里没有导入的工程的配置文件。模块自己的资源目录被排除时照旧算它的。
    fn is_excluded_resource(&self, path: &Path) -> bool {
        if self.excluded_folders.is_empty() {
            return false;
        }
        let module = self.module_containing(path);
        let module = module.map(|id| self.project.module(id).root.as_path());
        self.exclusions_of(path).any(|dir| {
            path.ancestors()
                .skip(1)
                .take_while(|parent| parent.starts_with(dir) && Some(*parent) != module)
                .any(project_model::is_project_dir)
        })
    }

    /// 把 VFS 里累积的文件变更整理成数据库变更。依次是：文件变更、上次调用之后打开的文件
    /// （[`ide::Change::opened`]）、Spring 配置文件有变化时资源文件的新全集。
    fn take_file_changes(&mut self) -> FileChanges {
        let mut vfs = self.vfs_mut();
        let mut changes = vfs.take_changes();
        let lombok_config_changed = changes.iter().any(|changed| {
            let path = vfs.file_path(changed.file_id);
            vfs::is_lombok_config(path) || self.lombok_imports.contains(path)
        });
        let lombok_imports = if lombok_config_changed {
            let imports = load_lombok_imports(&mut vfs);
            changes.extend(vfs.take_changes());
            imports
        } else {
            self.lombok_imports.clone()
        };
        // 同一个磁盘文件只有一种写法进数据库；换了留下的那个时，两边都要更新
        let duplicates = vfs.duplicate_spellings();
        if !duplicates.is_empty() || !self.duplicate_spellings.is_empty() {
            changes.retain(|changed| !duplicates.contains(&changed.file_id));
            let hidden = duplicates.difference(&self.duplicate_spellings);
            changes.extend(hidden.map(|&file_id| ChangedFile {
                file_id,
                kind: ChangeKind::Delete,
            }));
            for &file_id in self.duplicate_spellings.difference(&duplicates) {
                if changes.iter().any(|changed| changed.file_id == file_id) {
                    continue;
                }
                if let Some(text) = vfs.file_contents(file_id) {
                    changes.push(ChangedFile {
                        file_id,
                        kind: ChangeKind::Create(text.clone()),
                    });
                }
            }
        }
        let unseen = changes.iter().any(|changed| {
            let path = vfs.file_path(changed.file_id);
            !self.open_files.contains_key(&changed.file_id)
                // `.editorconfig` 只影响格式化；源码根以外的 Java 文件只在打开时属于工程
                && !vfs::is_editorconfig(path)
                && (is_resource_file(path, &lombok_imports) || self.source_roots.get(path).is_some())
                // 关闭从没读过磁盘的文件（刚保存、监听事件还没到）也记成删除，那不是磁盘上的改动
                && !(matches!(changed.kind, ChangeKind::Delete) && path.exists())
        });
        let (configs, changes): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .partition(|changed| is_resource_file(vfs.file_path(changed.file_id), &lombok_imports));
        let configs_changed = !configs.is_empty();
        let files = changes
            .into_iter()
            // 编辑器里打开的其他文件（客户端把 YAML 等文件类型也交给了服务器）不进数据库
            .filter(|changed| {
                vfs.file_path(changed.file_id)
                    .extension()
                    .is_some_and(|ext| ext == "java")
            })
            .map(|changed| {
                let change = match changed.kind {
                    ChangeKind::Create(text) | ChangeKind::Modify(text) => {
                        let path = vfs.file_path(changed.file_id);
                        let kind = self.file_kind(path);
                        kind.map(|kind| FileChange::at_path(&path.to_string_lossy(), text, kind))
                    }
                    ChangeKind::Delete => None,
                };
                (changed.file_id, change)
            })
            .collect();
        drop(vfs);
        self.duplicate_spellings = duplicates;
        self.lombok_imports = lombok_imports;
        let opened = std::mem::take(&mut self.pending_opens);
        let resources = configs_changed.then(|| self.all_resources());
        (files, opened, resources, unseen)
    }

    /// VFS 里全部 Spring 配置文件和配置元数据。
    fn all_resources(&self) -> Resources {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        let list = vfs
            .iter()
            .filter(|(id, path)| {
                is_resource_file(path, &self.lombok_imports)
                    && !self.duplicate_spellings.contains(id)
                    && !self.is_excluded_resource(path)
            })
            .filter_map(|(file_id, path)| {
                Some(base_db::ResourceFile {
                    file_id,
                    name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into())
                        .unwrap_or_default(),
                    dir: base_db::file_dir(&path.to_string_lossy()),
                    module: self.module_containing(path),
                    text: vfs.file_contents(file_id)?.clone(),
                })
            })
            .collect();
        Arc::new(list)
    }

    /// 路径所在的模块：模块根是它的最长前缀的那个。
    fn module_containing(&self, path: &Path) -> Option<base_db::ModuleId> {
        self.project
            .modules
            .iter()
            .enumerate()
            .filter(|(_, module)| path.starts_with(&module.root))
            .max_by_key(|(_, module)| module.root.components().count())
            .map(|(i, _)| base_db::ModuleId(i as u32))
    }

    fn process_changes(&mut self) {
        let (files, opened, resources, unseen) = self.take_file_changes();
        if files.is_empty() && opened.is_empty() && resources.is_none() {
            return;
        }
        // 只是打开了文件、内容没变时分析层什么也不写，仍然要为刚打开的文件推送诊断
        let changed = !files.is_empty() || resources.is_some();
        self.host.apply_change(Change {
            files,
            opened,
            resources,
            ..Change::default()
        });
        self.push_diagnostics();
        // 客户端只在自己编辑文件时重新拉取诊断；磁盘上的改动（git、外部工具、自带的监听器）
        // 和关闭时丢弃的编辑它不知道，依赖这些文件的已打开文件要请它重新拉取
        if unseen
            && self.any_client_config(|cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh)
            && self.diagnostic_refresh_at.is_none()
        {
            self.diagnostic_refresh_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if changed {
            self.notify_markers_changed();
        }
    }

    /// push 模型：只推给打开着该文件且不支持拉取的客户端。
    fn push_diagnostics(&mut self) {
        if !self.any_client_config(|cfg| !cfg.pull_diagnostics) {
            return;
        }
        for (&file_id, &version) in &self.open_files {
            let owners = {
                let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
                self.open_by.get(vfs.file_path(file_id))
            };
            let Some(owners) = owners else { continue };
            for &client in owners {
                if self
                    .client_config(client)
                    .is_none_or(|cfg| cfg.pull_diagnostics)
                {
                    continue;
                }
                let mut snap = self.snapshot_for(client);
                let isolate = (!self.excluded_folders.is_empty())
                    .then(|| self.isolation_of(snap.vfs_path(file_id)))
                    .flatten();
                let tx = self.task_tx.clone();
                self.pool.spawn(Tier::Normal, move || {
                    base_db::set_lang(snap.lang);
                    if let Some(isolate) = isolate {
                        isolate(&mut snap);
                    }
                    // 被取消时什么都不发：打断它的那次编辑会触发下一轮
                    if let Ok(Some((url, diagnostics))) =
                        handlers::compute_diagnostics(&snap, file_id)
                    {
                        let _ = tx.send(Task::Diagnostics {
                            url,
                            version: Some(version),
                            diagnostics,
                            client,
                        });
                    }
                });
            }
        }
    }

    /// 输入或导入时修改接连到达：第一次修改之后等一小段时间再发，期间的修改都算在这一次里。
    fn notify_markers_changed(&mut self) {
        if self.any_client_config(|cfg| cfg.spring_bean_markers_changed)
            && self.bean_markers_changed_at.is_none()
        {
            self.bean_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.any_client_config(|cfg| cfg.spring_aop_markers_changed)
            && self.aop_markers_changed_at.is_none()
        {
            self.aop_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.any_client_config(|cfg| cfg.spring_event_markers_changed)
            && self.event_markers_changed_at.is_none()
        {
            self.event_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.any_client_config(|cfg| cfg.spring_config_associations_changed)
            && self.config_associations_changed_at.is_none()
        {
            self.config_associations_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
    }

    /// 语义结果整体变了（工程重新导入、索引完成）：让客户端重新取。
    fn refresh_client(&mut self) {
        self.push_diagnostics();
        self.notify_markers_changed();
        if self.any_client_config(|cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh) {
            self.diagnostic_refresh_at = None;
            self.request_clients_where::<lsp_types::request::WorkspaceDiagnosticRefresh>(
                (),
                |cfg| cfg.pull_diagnostics && cfg.diagnostic_refresh,
            );
        }
        if self.any_client_config(|cfg| cfg.semantic_tokens_refresh) {
            self.request_clients_where::<lsp_types::request::SemanticTokensRefresh>((), |cfg| {
                cfg.semantic_tokens_refresh
            });
        }
    }

    // ------------------------------------------------------------------
    // 工程导入与索引
    // ------------------------------------------------------------------

    /// 在独立线程上导入工程（可能要跑 mvn / gradle，耗时不可控）。
    ///
    /// `changed`：引起导入的是哪些窗口自己的改动。还有的问题再提示一遍，不管正在做什么。
    fn start_project_load(&mut self, changed: impl IntoIterator<Item = ClientId>) {
        for client in changed {
            self.told.remove(&client);
        }
        // 工程可能变了，还在运行的 Maven 的结果不能再用
        if let Some(run) = self.maven_run.take() {
            run.abandon();
            self.end_progress(MAVEN_TOKEN, None);
        }
        if self.loading {
            self.reload_requested = true;
            return;
        }
        if self.roots.is_empty() {
            // 独立 daemon 在第一个窗口接入前没有工作区；等 initialize 之后再导入。
            self.reload_requested = false;
            self.reload_config = None;
            self.dispatch_deferred_now();
            return;
        }
        self.loading = true;
        self.begin_progress(LOAD_TOKEN, base_db::trs!("导入工程", "Importing project"));

        // 每个窗口的根单独一组；没有窗口在线时（空闲期间的重新导入）留着的根算一组
        let mut windows: Vec<(ClientId, Vec<PathBuf>)> = self
            .client_roots
            .iter()
            .map(|(client, roots)| (*client, roots.clone()))
            .collect();
        windows.sort_by_key(|(client, _)| *client);
        let opened = windows.clone();
        let mut windows: Vec<Vec<PathBuf>> = windows.into_iter().map(|(_, roots)| roots).collect();
        if windows.iter().all(|roots| roots.is_empty()) {
            windows = vec![self.roots.clone()];
        }
        // 工程导入始终以引擎客户端的配置/语言为准；其他窗口改根或断开只触发重载，
        // 不能把自己的 JDK/Maven/编码等选项带进共享工程。
        let load_config = self
            .reload_config
            .take()
            .unwrap_or_else(|| self.engine_config.clone());
        load_config.apply_project_model_settings();
        let options = load_config.load_options();
        let fallback_encoding = load_config.fallback_encoding();
        let excluded_folders = project_model::excluded_folders(&self.roots, &options);
        if options.excluded_folders != self.excluded_option {
            self.exclusions_changed = true;
            self.excluded_option = options.excluded_folders.clone();
        }
        if excluded_folders != self.excluded_folders {
            self.excluded_folders
                .extend(excluded_folders.iter().cloned());
        }
        let load_lang = self.import_lang();
        let tx = self.task_tx.clone();
        let previous = self.class_path.clone();
        let spawned = std::thread::Builder::new()
            .name("ja-project-load".to_owned())
            .spawn(move || {
                base_db::set_lang(load_lang);
                let mut project = project_model::load_window_projects(&windows, &options);
                let archive_stamps = archive_stamps(&project.graph);
                let class_path = project_model::rebuild_class_paths(
                    Some(&previous),
                    &project.graph,
                    &project.platforms,
                );
                drop(previous);
                let encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings())
                    .with_fallback(fallback_encoding);
                let (mut files, linked_dirs) =
                    vfs::load_sources(&project.graph.all_source_roots(), &encodings);
                project.graph.add_linked_dirs(&linked_dirs);
                if !excluded_folders.is_empty() {
                    let roots = windows.concat();
                    files.retain(|file| {
                        !is_excluded_source(&project.graph, &excluded_folders, &roots, &file.path)
                    });
                }
                let module_roots: Vec<PathBuf> = project
                    .graph
                    .modules
                    .iter()
                    .map(|m| m.root.clone())
                    .collect();
                let mut configs = vfs::load_spring_configs(&module_roots);
                configs.extend(vfs::load_dir_configs(
                    &module_roots,
                    &project.graph.all_source_roots(),
                ));
                let loaded: Vec<PathBuf> = configs.iter().map(|file| file.path.clone()).collect();
                let lombok_configs =
                    vfs::load_lombok_configs(&project.graph.all_source_roots(), &loaded);
                let _ = tx.send(Task::ProjectLoaded(Box::new(ProjectLoad {
                    project,
                    windows: opened,
                    class_path,
                    archive_stamps,
                    files,
                    linked_dirs,
                    configs,
                    fallback_encoding,
                    lombok_configs,
                    excluded_folders,
                })));
            });
        if let Err(err) = spawned {
            self.loading = false;
            self.end_progress(LOAD_TOKEN, None);
            self.show_message(
                lsp_types::MessageType::ERROR,
                base_db::tr!(
                    "无法启动工程导入: {err}",
                    "Failed to start the project import: {err}"
                ),
            );
        }
    }

    fn import_lang(&self) -> base_db::Lang {
        self.engine_client
            .and_then(|client| self.client_langs.get(&client).copied())
            .unwrap_or_else(base_db::lang)
    }

    /// 工程已经用静态解析的结果导入，在独立线程上运行还没有运行的 Maven。
    fn start_maven(&mut self, deferred: project_model::DeferredMaven) {
        self.maven_generation += 1;
        let generation = self.maven_generation;
        let cancel = project_model::MavenCancel::default();
        let lang = self.import_lang();
        let tx = self.task_tx.clone();
        let thread_cancel = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("ja-maven".to_owned())
            .spawn(move || {
                base_db::set_lang(lang);
                let outcome = deferred.run(&thread_cancel);
                let _ = tx.send(Task::MavenFinished {
                    generation,
                    outcome,
                });
            });
        match spawned {
            Ok(thread) => {
                self.maven_run = Some(MavenRun {
                    generation,
                    cancel,
                    thread: Some(thread),
                });
                self.begin_progress(MAVEN_TOKEN, maven_progress_title());
            }
            Err(err) => {
                self.awaiting_maven = Arc::default();
                self.dispatch_deferred_now();
                self.show_message(
                    lsp_types::MessageType::ERROR,
                    base_db::tr!("无法运行 Maven: {err}", "Failed to run Maven: {err}"),
                );
            }
        }
    }

    fn on_maven_finished(&mut self, generation: u64, outcome: Option<project_model::MavenOutcome>) {
        // 被更新的导入取代了的结果不用
        if self.maven_run.as_ref().map(|run| run.generation) != Some(generation) {
            return;
        }
        self.maven_run = None;
        self.end_progress(MAVEN_TOKEN, None);
        let changed = outcome.as_ref().is_some_and(|outcome| outcome.changed);
        if let Some(outcome) = outcome {
            self.root_modules.add_maven(outcome);
        }
        self.show_warnings(&[]);
        if changed {
            // 结果已经在缓存里，重新导入一次用上它
            self.start_project_load(None);
        } else {
            self.awaiting_maven = Arc::default();
            self.dispatch_deferred_now();
            self.refresh_client();
        }
    }

    /// 告诉每个窗口它自己的工程现在有、它还没有看过的问题。`opened` 是开始导入时各个窗口的根：
    /// 之后移除了的也算。
    fn show_warnings(&mut self, opened: &[(ClientId, Vec<PathBuf>)]) {
        let mut messages = Vec::new();
        for (&client, roots) in &self.client_roots {
            let opened = opened.iter().filter(|(window, _)| *window == client);
            let opened = opened.flat_map(|(_, roots)| roots);
            let roots: Vec<PathBuf> = roots.iter().chain(opened).cloned().collect();
            let told = self.told.entry(client).or_default();
            let seen = std::mem::take(told);
            // Maven 运行完才知道解决了没有
            let unknown = seen
                .iter()
                .filter(|(dir, _)| self.root_modules.awaits_maven(dir));
            told.extend(unknown.cloned());
            let rules = self.root_modules.projects_of(&roots).flat_map(|project| {
                let config = project.root.join(project_model::CONFIG_FILE_NAME);
                let problems = ide::rule_problems(&config, &project.rules).into_iter();
                problems.map(|text| project_model::Warning {
                    about: vec![(project.root.clone(), text.clone())],
                    text,
                })
            });
            for warning in self.root_modules.warnings(&roots).into_iter().chain(rules) {
                if warning.about.iter().any(|about| !seen.contains(about)) {
                    messages.push((client, warning.text));
                }
                told.extend(warning.about);
            }
        }
        for (client, message) in messages {
            let typ = lsp_types::MessageType::WARNING;
            self.notify_to::<lsp_types::notification::ShowMessage>(
                client,
                lsp_types::ShowMessageParams { typ, message },
            );
        }
    }

    fn dispatch_deferred_now(&mut self) {
        let deferred = std::mem::take(&mut self.deferred_requests);
        self.dispatch_deferred(deferred);
    }

    /// 处理存起来的请求；客户端已经取消、关闭或发起过 shutdown 的不再处理，
    /// 按发起请求的客户端逐个派发（响应要回到对应的窗口）
    fn dispatch_deferred(&mut self, deferred: Vec<(ClientId, Request)>) {
        for (client, request) in deferred {
            if self.shutting_down.contains(&client)
                || !self.clients.lock().unwrap().contains_key(&client)
            {
                continue;
            }
            let previous_client = self.current_client.replace(client);
            let previous_config = self.config.clone();
            let previous_lang = base_db::lang();
            if let Some(config) = self.client_configs.get(&client) {
                self.config = config.clone();
            }
            if let Some(&lang) = self.client_langs.get(&client) {
                base_db::set_lang(lang);
            }
            if !self.req_queue().incoming.is_completed(&request.id) {
                self.dispatch(request);
            }
            self.current_client = previous_client;
            self.config = previous_config;
            base_db::set_lang(previous_lang);
        }
    }

    /// 新建的空 `.java` 文件：填上 package 声明和同名的类（`workspace/applyEdit`）。
    /// 工程还没导入完时先记下来，导入完再填（那时才知道源码根）。
    fn fill_new_file(&mut self, path: PathBuf) {
        let enabled = self.config.apply_edit && self.config.user.new_file_template.unwrap_or(true);
        if !enabled
            || path.extension().is_none_or(|e| e != "java")
            || self.skeleton_done.contains(&path)
        {
            return;
        }
        // 磁盘上已经有内容的文件（比如被清空了还没保存）不动
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            return;
        }
        if self.loading && self.project.modules.is_empty() {
            let owner = self.current_client.unwrap_or(ClientId(0));
            if !self
                .pending_skeletons
                .iter()
                .any(|(pending, _)| pending == &path)
            {
                self.pending_skeletons.push((path, owner));
            }
            return;
        }
        // 文件仍然开着并且还是空的
        let still_empty = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_id(&path).is_some_and(|id| {
                self.open_files.contains_key(&id)
                    && vfs.file_contents(id).is_some_and(|t| t.trim().is_empty())
            })
        };
        if !still_empty {
            return;
        }
        let mut source_roots = self.project.all_source_roots();
        if self.exclusions_of(&path).next().is_some() {
            // 那里的工程没有导入，只能按约定猜
            source_roots.extend(
                path.ancestors()
                    .filter(|dir| dir.ends_with("src/main/java") || dir.ends_with("src/test/java"))
                    .map(Path::to_path_buf),
            );
        }
        let Some(package) = handlers::package_for_new_file(&path, &source_roots) else {
            return;
        };
        let Some(text) = handlers::new_file_skeleton(&path, &package) else {
            return;
        };
        let Ok(uri) = Url::from_file_path(&path) else {
            return;
        };
        self.skeleton_done.insert(path);
        let start = lsp_types::Position::new(0, 0);
        let edit = lsp_types::TextEdit {
            range: lsp_types::Range::new(start, start),
            new_text: text,
        };
        let mut changes = std::collections::HashMap::new();
        changes.insert(uri, vec![edit]);
        self.request::<lsp_types::request::ApplyWorkspaceEdit>(
            lsp_types::ApplyWorkspaceEditParams {
                label: Some(base_db::trs!("新建 Java 文件", "New Java file").to_owned()),
                edit: lsp_types::WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                },
            },
            |_, _| {},
        );
    }

    /// 后台下载跳转时发现缺少的源码包（一次一个，按请求顺序）。
    fn download_wanted_sources(&mut self) {
        self.source_downloads
            .extend(self.libraries.take_wanted_sources());
        if self.downloading_sources || self.source_downloads.is_empty() {
            return;
        }
        let jar = self.source_downloads.remove(0);
        let root = self
            .roots
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."));
        let tx = self.task_tx.clone();
        let lang = base_db::lang();
        self.downloading_sources = true;
        let spawned = std::thread::Builder::new()
            .name("download-sources".to_owned())
            .spawn(move || {
                base_db::set_lang(lang);
                let sources = project_model::download_sources(&jar, &root);
                let _ = tx.send(Task::SourcesDownloaded { jar, sources });
            });
        if spawned.is_err() {
            self.downloading_sources = false;
        }
    }

    /// 源码包下载好了（或者客户端挂上了源码包）：记进工程模型（悬停的文档、参数名随之更新），
    /// 已经生成的桩文件就地换成源码。`replace`：已经有源码包时也换成这一个。
    fn use_downloaded_sources(&mut self, jar: &Path, sources: PathBuf, replace: bool) {
        let mut base = (*self.base_project).clone();
        let mut base_changed = false;
        for library in &mut base.libraries {
            if library.jar == jar
                && (library.sources.is_none() || replace)
                && library.sources.as_ref() != Some(&sources)
            {
                library.sources = Some(sources.clone());
                base_changed = true;
            }
        }
        if base_changed {
            self.base_project = Arc::new(base);
        }
        // 只在快照里的库不在 base_project 里：合并之后也要挂上源码包
        let (mut graph, _) = library_snapshot::apply(&self.base_project, &self.library_snapshot);
        let mut graph_changed = false;
        for library in &mut graph.libraries {
            let candidate = self
                .attached_sources
                .get(&library.jar)
                .cloned()
                .or_else(|| {
                    (library.jar == jar && (library.sources.is_none() || replace))
                        .then(|| sources.clone())
                });
            if let Some(candidate) = candidate {
                if library.sources.as_ref() != Some(&candidate) {
                    library.sources = Some(candidate);
                    graph_changed = true;
                }
            }
        }
        if base_changed || graph_changed {
            self.set_project(Arc::new(graph));
            self.host.apply_change(Change {
                project: Some(self.project.clone()),
                ..Default::default()
            });
            // 查询从现在起可能读到新的源码包，上次导入时的标记不再作数，下次导入照旧重算
            self.source_archive_keys.clear();
        }
        self.libraries.clear();
        let replaced = self.libraries.replace_stubs(
            jar,
            &sources,
            self.class_path
                .jdks(&self.project)
                .map(|jdk| jdk.home.as_path()),
        );
        tracing::info!(
            "{} 用上了源码包，替换了 {} 个桩文件",
            jar.display(),
            replaced.len()
        );
        // 开着的桩文件：磁盘内容变了，按文件变更处理（客户端也会重新加载）
        if !replaced.is_empty() {
            self.on_paths_changed(replaced);
        }
    }

    /// 换上新建的类路径，依赖它的结果都会重算。
    fn set_class_path(&mut self, class_path: Arc<base_db::ClassPaths>) {
        self.source_archive_keys = source_archive_keys(&self.project, &class_path);
        self.class_path = class_path;
    }

    /// 重新导入后换上新建的类路径。依赖包和源码包都没变时沿用原来那份，依赖它的结果才不用重算。
    fn replace_class_path(&mut self, class_path: base_db::ClassPaths) {
        let sources = source_archive_keys(&self.project, &class_path);
        if sources == self.source_archive_keys
            && sources.iter().all(Option::is_some)
            && self.class_path.same_files(&class_path)
        {
            // 十几万个类的索引释放起来要好几毫秒，不占用主循环
            self.pool.spawn(Tier::Background, move || drop(class_path));
        } else {
            self.class_path = Arc::new(class_path);
            self.source_archive_keys = sources;
        }
    }

    fn on_project_loaded(&mut self, load: ProjectLoad) {
        self.loading = false;
        // 重新导入会重建类路径：还在后台跑的 replaceLibraries 构建结果作废
        self.library_build_generation += 1;
        let ProjectLoad {
            mut project,
            windows,
            class_path,
            mut archive_stamps,
            files,
            linked_dirs,
            configs,
            fallback_encoding,
            lombok_configs,
            excluded_folders,
        } = load;
        self.linked_dirs = linked_dirs;
        let deferred_maven = project.deferred_maven.take();
        tracing::info!(
            "工程导入完成: {:?}, {} 个模块, {} 个依赖, {} 个源文件, {} 个二进制类",
            project.kind,
            project.graph.modules.len(),
            project.graph.libraries.len(),
            files.len(),
            class_path.class_count(),
        );
        self.source_encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings())
            .with_fallback(fallback_encoding);
        let mut graph = project.graph;
        self.attach_sources_to_libraries(&mut graph);
        self.base_project = Arc::new(graph);
        let (mut graph, _) = library_snapshot::apply(&self.base_project, &self.library_snapshot);
        // 快照里的库不在 base_project 里：挂上的源码包在合并之后也要应用
        self.attach_sources_to_libraries(&mut graph);
        self.set_project(Arc::new(graph));
        self.awaiting_maven = Arc::new(
            deferred_maven
                .as_ref()
                .map_or_else(AwaitingMaven::default, |deferred| {
                    AwaitingMaven::new(&self.project, deferred.module_dirs())
                }),
        );
        self.root_modules = project.root_modules;
        // 导入期间窗口的根变了、并集没变：这次导入没有替它找兄弟模块
        self.reload_requested |= self.lacks_siblings();
        // 马上还要再导入一次时留到那次之后：读到的可能是改动之前的
        if !self.reload_requested || self.roots.is_empty() {
            self.show_warnings(&windows);
        }
        // 没有外部库时沿用导入线程已经建好的类路径，避免重新索引一遍依赖
        if self.library_snapshot.is_empty() {
            self.replace_class_path(class_path);
            self.managed_fingerprint = None;
        } else {
            archive_stamps = self::archive_stamps(&self.project);
            let class_path = project_model::rebuild_class_paths(
                Some(&self.class_path),
                &self.project,
                class_path.plan(),
            );
            self.replace_class_path(class_path);
            let managed =
                library_snapshot::managed_library_ids(&self.project, &self.library_snapshot);
            self.managed_fingerprint = Some(self.class_path.fingerprint_of(&managed));
        }
        self.build_files = project.build_files;
        self.excluded_folders = excluded_folders;
        *self.isolated.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.libraries.clear();

        // 不再打开的根、改过的排除的目录：清掉没了的文件，并换一个新的分析库，salsa 不会释放
        // 已删除文件的输入和结果。其余的重新导入沿用原来的分析库，没有变的文件不用重新解析。
        let removed_roots = std::mem::take(&mut self.unload_roots);
        let reset = std::mem::take(&mut self.exclusions_changed) || !removed_roots.is_empty();
        if reset {
            let pruned: Vec<(FileId, PathBuf)> = {
                let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
                vfs.iter()
                    .filter(|(_, path)| {
                        removed_roots.iter().any(|root| path.starts_with(root))
                            && !self.roots.iter().any(|root| path.starts_with(root))
                            // 别的窗口可以打开自己的根之外的文件：它还开着，编辑器里的文本不能丢
                            && !self.open_by.contains_key(*path)
                    })
                    .map(|(id, path)| (id, path.to_path_buf()))
                    .collect()
            };
            let pruned_ids: FxHashSet<FileId> = pruned.iter().map(|(id, _)| *id).collect();
            let pruned_paths: FxHashSet<PathBuf> =
                pruned.iter().map(|(_, path)| path.clone()).collect();
            {
                let mut vfs = self.vfs_mut();
                for path in &pruned_paths {
                    vfs.set_disk_contents(path, None);
                    vfs.set_overlay(path, None);
                }
            }
            for path in &pruned_paths {
                if let Ok(url) = proto::path_to_url(path) {
                    self.semantic_tokens.remove(&url);
                }
            }
            self.open_files.retain(|id, _| !pruned_ids.contains(id));
            self.open_by.retain(|path, _| !pruned_paths.contains(path));
            self.pending_opens.retain(|id| !pruned_ids.contains(id));
            self.signatures
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !pruned_ids.contains(id));
            self.pending_skeletons
                .retain(|(path, _)| !pruned_paths.contains(path));
            self.skeleton_done
                .retain(|path| !pruned_paths.contains(path));
            self.priming = false;
            self.host = AnalysisHost::new();
        }

        let kinds: Vec<(FileId, FileKind)> = {
            let loaded: FxHashSet<PathBuf> = files
                .iter()
                .chain(&configs)
                .map(|file| file.path.clone())
                .collect();
            let mut vfs = self.vfs_mut();
            for file in files.into_iter().chain(configs) {
                vfs.set_disk_contents(&file.path, Some(file.text));
            }
            // 新工程里没有的旧文件：清掉磁盘内容，让删除进入数据库。已关闭的文件立即删除；
            // 打开着的文件只剩覆盖层（请求还要用），编辑器关闭时再按删除处理。
            // 依赖库物化出来的文件来自类路径、不在导入的源文件列表里，不能删。
            for path in stale_paths(&vfs, &loaded, |path| self.libraries.is_library_path(path)) {
                vfs.set_disk_contents(&path, None);
            }
            vfs.iter()
                .filter(|(_, path)| !vfs::is_resource_file(path))
                .filter_map(|(id, path)| Some((id, self.file_kind(path)?)))
                .collect()
        };
        let (mut files, mut opened, _, _) = self.take_file_changes();
        if reset {
            // 新的分析库是空的：留下的文件都要重新进库，打开的文件带上编辑器的当前内容
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            files = vfs
                .iter()
                .filter(|(id, path)| {
                    path.extension().is_some_and(|ext| ext == "java")
                        && !self.duplicate_spellings.contains(id)
                })
                .filter_map(|(id, path)| {
                    let text = vfs.file_contents(id)?.clone();
                    let kind = self.file_kind(path)?;
                    Some((
                        id,
                        Some(FileChange::at_path(&path.to_string_lossy(), text, kind)),
                    ))
                })
                .collect();
            opened = self.open_files.keys().copied().collect();
        }
        // 打开着的文件进出数据库时文本可能没有变，不在上面的变更里
        if !reset && !self.excluded_folders.is_empty() {
            let analysis = self.host.analysis(WindowScope::All);
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            for &id in self.open_files.keys() {
                let path = vfs.file_path(id);
                if path.extension().is_none_or(|ext| ext != "java")
                    || self.duplicate_spellings.contains(&id)
                    || self.file_kind(path).is_some()
                        == analysis.file_text(id).ok().flatten().is_some()
                {
                    continue;
                }
                let change = self.file_kind(path).and_then(|kind| {
                    let text = vfs.file_contents(id)?.clone();
                    Some(FileChange::at_path(&path.to_string_lossy(), text, kind))
                });
                files.push((id, change));
            }
        }
        let change = Change {
            files,
            opened,
            kinds,
            project: Some(self.project.clone()),
            class_paths: Some(self.class_path.clone()),
            // 模块编号可能变了：资源文件总是整体重建
            resources: Some(self.all_resources()),
            lombok_configs: Some(Arc::new(
                lombok_configs.into_iter().map(Arc::from).collect(),
            )),
        };
        self.host.apply_change(change);
        self.update_scopes();
        self.end_progress(LOAD_TOKEN, None);
        // 导入期间存起来的请求。马上还要再导入一次时（例如导入期间又有窗口接入）留到那次之后：现在的工程里还没有它的根
        let deferred = if self.reload_requested && !self.roots.is_empty() {
            Vec::new()
        } else {
            let requests = std::mem::take(&mut self.deferred_requests);
            let (waiting, ready) = requests.into_iter().partition(|(_, request)| {
                deferred_maven.is_some() && request.method == project_classpath::METHOD
            });
            self.deferred_requests = waiting;
            ready
        };
        self.dispatch_deferred(deferred);
        for (path, client) in std::mem::take(&mut self.pending_skeletons) {
            if self.shutting_down.contains(&client)
                || !self.clients.lock().unwrap().contains_key(&client)
            {
                continue;
            }
            let previous_client = self.current_client.replace(client);
            let previous_config = self.config.clone();
            let previous_lang = base_db::lang();
            if let Some(config) = self.client_configs.get(&client) {
                self.config = config.clone();
            }
            if let Some(&lang) = self.client_langs.get(&client) {
                base_db::set_lang(lang);
            }
            self.fill_new_file(path);
            self.current_client = previous_client;
            self.config = previous_config;
            base_db::set_lang(previous_lang);
        }

        if self.reload_requested {
            self.reload_requested = false;
            self.start_project_load(None);
        } else if let Some(deferred) = deferred_maven {
            self.start_maven(deferred);
        }
        self.watch_class_path(archive_stamps);
        self.start_fallback_watcher();
        self.start_priming();
        self.refresh_client();
    }

    /// 索引建好之后释放被取代的旧缓存。重新导入换掉了类路径和工程结构，旧的一整代结果
    /// （包括旧的类路径）按 salsa 的做法要等到下一次编辑才释放，在那之前多占一份内存。
    /// 还有请求在用快照时不打断它们，稍后再试。
    fn release_replaced_results(&mut self) {
        self.release_replaced_at = None;
        if self.host.release_replaced_results() {
            // 旧结果在这个线程上释放，空出来的页大多属于当初分配它们的 rayon/任务线程
            crate::release_idle_worker_memory(&self.pool);
        } else {
            self.release_replaced_at = Some(Instant::now() + RELEASE_REPLACED_RETRY);
        }
    }

    /// 后台预热：解析全部源文件、建立符号索引。
    fn start_priming(&mut self) {
        if self.priming {
            return;
        }
        self.priming = true;
        self.begin_progress(INDEX_TOKEN, base_db::trs!("建立索引", "Indexing"));
        // 整个进程只预热一次，只建各个窗口共用的索引
        let analysis = self.host.analysis(WindowScope::All);
        let lang = base_db::lang();
        let tx = self.task_tx.clone();
        self.pool.spawn(Tier::Background, move || {
            base_db::set_lang(lang);
            let start = Instant::now();
            let task = match analysis.prime_caches() {
                Ok((files, symbols)) => Task::Primed {
                    files,
                    symbols,
                    millis: start.elapsed().as_millis(),
                },
                Err(_) => Task::PrimeCancelled,
            };
            // 先放掉快照：收到 Primed 时要释放旧缓存（见 release_replaced_results）
            drop(analysis);
            let _ = tx.send(task);
        });
    }

    fn on_task(&mut self, task: Task) {
        match task {
            Task::Response(client, mut response) => {
                self.finish_library_scan(client, &mut response);
                self.respond_to(client, response);
            }
            Task::LibraryUsagesPlanned {
                client,
                request,
                plan,
            } => {
                // A detached daemon has no stdio client. Check the original
                // client's queue, without recreating it after disconnection.
                if self
                    .req_queues
                    .get(&client)
                    .is_none_or(|queue| queue.incoming.is_completed(&request.id))
                {
                    return;
                }
                let previous_client = self.current_client.replace(client);
                let previous_config = self.config.clone();
                let previous_lang = base_db::lang();
                if let Some(config) = self.client_configs.get(&client) {
                    self.config = config.clone();
                }
                if let Some(&lang) = self.client_langs.get(&client) {
                    base_db::set_lang(lang);
                }
                if let Some(plan) = plan {
                    self.load_library_files(&request.id, plan);
                }
                self.dispatch_now(request);
                self.current_client = previous_client;
                self.config = previous_config;
                base_db::set_lang(previous_lang);
            }
            Task::Diagnostics {
                url,
                version,
                diagnostics,
                client,
            } => {
                // 计算期间这个窗口可能已经关掉文件，另一个窗口还开着同一版本。
                let Ok(path) = proto::url_to_path(&url) else {
                    return;
                };
                let current = self
                    .vfs
                    .read()
                    .ok()
                    .and_then(|vfs| vfs.file_id(&path))
                    .and_then(|id| self.open_files.get(&id).copied());
                if current != version
                    || !self
                        .open_by
                        .get(&path)
                        .is_some_and(|owners| owners.contains(&client))
                    || self.shutting_down.contains(&client)
                    || self
                        .client_config(client)
                        .is_none_or(|cfg| cfg.pull_diagnostics)
                {
                    return;
                }
                self.notify_to::<lsp_types::notification::PublishDiagnostics>(
                    client,
                    lsp_types::PublishDiagnosticsParams {
                        uri: url,
                        diagnostics,
                        version,
                    },
                );
            }
            Task::ProjectLoaded(load) => self.on_project_loaded(*load),
            Task::MavenFinished {
                generation,
                outcome,
            } => self.on_maven_finished(generation, outcome),
            Task::GradleReloaded {
                client,
                id,
                outcomes,
            } => {
                let refreshed = outcomes.iter().any(|o| o.message.is_none());
                self.respond_to(client, Response::new_ok(id, outcomes));
                if refreshed {
                    self.start_project_load(Some(client));
                }
            }
            Task::SourcesDownloaded { jar, sources } => {
                self.downloading_sources = false;
                if let Some(sources) = sources {
                    self.use_downloaded_sources(&jar, sources, false);
                }
                self.download_wanted_sources();
            }
            Task::Primed {
                files,
                symbols,
                millis,
            } => {
                self.priming = false;
                crate::release_idle_worker_memory(&self.pool);
                self.release_replaced_results();
                tracing::info!("索引完成: {files} 个文件, {symbols} 个符号, {millis} ms");
                self.end_progress(
                    INDEX_TOKEN,
                    Some(base_db::tr!(
                        "{files} 个文件, {symbols} 个符号",
                        "{files} files, {symbols} symbols"
                    )),
                );
            }
            Task::FilesChanged(paths) => self.on_paths_changed(paths),
            Task::ClassPathReloaded {
                reload,
                generation,
                class_path,
                archive_stamps,
            } => {
                if reload != self.class_path_reload {
                    return;
                }
                if self.loading || generation != self.library_build_generation {
                    // Built for a project or libraries that were replaced meanwhile
                    self.class_path_refresh_at = Some(Instant::now());
                    return;
                }
                self.on_class_path_reloaded(class_path, archive_stamps);
            }
            Task::LibrariesBuilt {
                client,
                id,
                generation,
                snapshot,
                graph,
                class_path,
                archive_stamps,
                fingerprint,
                path_changed,
                missing,
                unresolved,
            } => {
                // 请求已被取消（`$/cancelRequest` 已经回复过）：结果不再回复
                if self
                    .req_queues
                    .entry(client)
                    .or_default()
                    .incoming
                    .is_completed(&id)
                {
                    return;
                }
                let mut result = library_snapshot::result(&snapshot, &graph, missing, unresolved);
                if generation != self.library_build_generation {
                    // 更新的快照或重新导入取代了这次构建：不应用，changed 保持 0
                    self.respond_to(client, Response::new_ok(id, result));
                    return;
                }
                let contents_changed = self
                    .managed_fingerprint
                    .is_some_and(|previous| previous != fingerprint);
                result.changed = if path_changed > 0 {
                    path_changed
                } else if contents_changed {
                    1
                } else {
                    0
                };
                self.library_snapshot = snapshot;
                if path_changed > 0 || contents_changed {
                    // A `ClassPathReloaded` on its way was built without the new libraries
                    self.library_build_generation += 1;
                    self.managed_fingerprint = Some(fingerprint);
                    self.set_project(graph);
                    self.set_class_path(class_path);
                    self.watch_class_path(archive_stamps);
                    self.libraries.clear();
                    let (kinds, files, opened, resources) = self.after_class_path_replaced();
                    self.host.apply_change(Change {
                        files,
                        opened,
                        kinds,
                        resources,
                        lombok_configs: None,
                        project: Some(self.project.clone()),
                        class_paths: Some(self.class_path.clone()),
                    });
                    self.update_scopes();
                    self.refresh_client();
                }
                self.respond_to(client, Response::new_ok(id, result));
            }
            Task::PrimeCancelled => {
                // 已解析的部分留在缓存里，重来的代价只是剩余的文件
                self.priming = false;
                self.end_progress(INDEX_TOKEN, None);
                self.start_priming();
            }
        }
    }
}

fn maven_progress_title() -> &'static str {
    base_db::trs!("用 Maven 解析依赖", "Resolving Maven dependencies")
}

/// `path` 所在的排除的目录。直接打开了排除的目录里面的工程时，那个工程里的文件不算。
fn exclusions_of<'a>(
    folders: &'a [PathBuf],
    roots: &'a [PathBuf],
    path: &Path,
) -> impl Iterator<Item = &'a PathBuf> {
    let real = (!folders.is_empty())
        .then(|| project_model::canonicalize(path).ok())
        .flatten();
    let path = path.to_path_buf();
    folders.iter().filter(move |dir| {
        (path.starts_with(dir) || real.as_ref().is_some_and(|real| real.starts_with(dir)))
            && !roots
                .iter()
                .any(|root| root.starts_with(dir) && path.starts_with(root))
    })
}

/// Java 文件在排除的目录里，又不属于导入的工程。
fn is_excluded_source(
    project: &ProjectGraph,
    folders: &[PathBuf],
    roots: &[PathBuf],
    path: &Path,
) -> bool {
    // 先看目录：模块多时 source_root_of 慢
    if exclusions_of(folders, roots, path).next().is_none() {
        return false;
    }
    match project.source_root_of(path) {
        // 没有构建文件时猜的源码根是整个目录，排除的目录也在里面
        Some((module, root)) if root.path == project.module(module).root => {
            exclusions_of(folders, roots, path).any(|dir| !root.path.starts_with(dir))
        }
        Some(_) => false,
        // 经排除的目录里的链接打开的可能是工程自己的文件
        None => !project_model::canonicalize(path)
            .is_ok_and(|real| project.source_root_of(&real).is_some()),
    }
}

/// 对排除的目录里的文件不回答的请求。那里的其他文件没有加载，改名和重构会漏改它们；调用、类型
/// 层次和代码镜头的后续请求只带着符号，会在工程里找到同名的另一份。
fn refuse_excluded(method: &str) -> Option<Result<serde_json::Value, String>> {
    use lsp_types::request as req;
    match method {
        req::CodeActionRequest::METHOD
        | req::CodeLensRequest::METHOD
        | req::CallHierarchyPrepare::METHOD
        | req::CallHierarchyIncomingCalls::METHOD
        | req::CallHierarchyOutgoingCalls::METHOD
        | req::TypeHierarchyPrepare::METHOD
        | req::TypeHierarchySupertypes::METHOD
        | req::TypeHierarchySubtypes::METHOD => Some(Ok(serde_json::Value::Null)),
        req::PrepareRenameRequest::METHOD
        | req::Rename::METHOD
        | lsp_ext::ExtractInterfaceInfo::METHOD
        | lsp_ext::ExtractInterface::METHOD
        | lsp_ext::ChangeSignatureInfo::METHOD
        | lsp_ext::ChangeSignature::METHOD
        | lsp_ext::InvertBooleanInfo::METHOD
        | lsp_ext::InvertBoolean::METHOD
        | lsp_ext::IntroduceParameterObjectInfo::METHOD
        | lsp_ext::IntroduceParameterObject::METHOD
        | lsp_ext::ExtractSuperclassInfo::METHOD
        | lsp_ext::ExtractSuperclass::METHOD
        | lsp_ext::PullUpInfo::METHOD
        | lsp_ext::PullUp::METHOD
        | lsp_ext::PushDownInfo::METHOD
        | lsp_ext::PushDown::METHOD
        | lsp_ext::MoveInfo::METHOD
        | lsp_ext::Move::METHOD => Some(Err(base_db::tr!(
            "这个文件在排除的目录里，那里的其他文件没有加载，不能重构",
            "This file is in an excluded folder. The other files there are not loaded, so it cannot be refactored"
        ))),
        _ => None,
    }
}

/// 按方法名把请求路由到处理函数，并安排到线程池上执行。
struct Dispatcher<'a> {
    state: &'a mut GlobalState,
    request: Option<Request>,
}

impl Dispatcher<'_> {
    fn on<R>(
        &mut self,
        tier: Tier,
        handler: fn(Snapshot, R::Params) -> anyhow::Result<R::Result>,
    ) -> &mut Self
    where
        R: lsp_types::request::Request + 'static,
        R::Params: serde::de::DeserializeOwned + Send + 'static,
        R::Result: serde::Serialize,
    {
        let Some(request) = self.request.take_if(|request| request.method == R::METHOD) else {
            return self;
        };
        let id = request.id;
        let isolate = (!self.state.excluded_folders.is_empty())
            .then(|| self.state.requested_path(&request.params))
            .flatten()
            .and_then(|path| self.state.isolation_of(path));
        if isolate.is_some() {
            if let Some(refusal) = refuse_excluded(R::METHOD) {
                self.state.respond(match refusal {
                    Ok(empty) => Response::new_ok(id, empty),
                    Err(message) => Response::new_err(id, ErrorCode::RequestFailed as i32, message),
                });
                return self;
            }
        }
        let delete_path = (R::METHOD == lsp_ext::Move::METHOD
            && request.params["kind"] == "type"
            && request.params["destination"]["kind"] == "class")
            .then(|| self.state.requested_path(&request.params))
            .flatten();
        let params: R::Params = match serde_json::from_value(request.params) {
            Ok(params) => params,
            Err(err) => {
                self.state.respond(Response::new_err(
                    id,
                    ErrorCode::InvalidParams as i32,
                    err.to_string(),
                ));
                return self;
            }
        };

        let client = self.state.current_client.unwrap_or(ClientId(0));
        let mut snap = self.state.snapshot_for(client);
        if snap.config.delete_file_ops {
            snap.move_delete_source = delete_path.and_then(|path| {
                let owners = self.state.open_by.get(&path)?;
                if owners.len() != 1 || !owners.contains(&client) {
                    return None;
                }
                let vfs = self.state.vfs.read().unwrap_or_else(|e| e.into_inner());
                let file = vfs.file_id(&path)?;
                // Semantic aliases and multiple opens can share a file id.
                // A version from such an alias is not safe for deletion.
                if vfs.file_path(file) != path
                    || self
                        .state
                        .open_by
                        .keys()
                        .any(|other| other != &path && vfs.file_id(other) == Some(file))
                {
                    return None;
                }
                Some((file, *self.state.open_files.get(&file)?))
            });
        }
        let tx = self.state.task_tx.clone();
        self.state.pool.spawn(tier, move || {
            base_db::set_lang(snap.lang);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(isolate) = isolate {
                    isolate(&mut snap);
                }
                handler(snap, params)
            }));
            let response = match outcome {
                Ok(Ok(result)) => match serde_json::to_value(result) {
                    Ok(value) => Response::new_ok(id, value),
                    Err(err) => {
                        Response::new_err(id, ErrorCode::InternalError as i32, err.to_string())
                    }
                },
                // 查询被新的编辑取消：让客户端重发
                Ok(Err(err)) if err.is::<ide::Cancelled>() => Response::new_err(
                    id,
                    ErrorCode::ContentModified as i32,
                    "content modified".to_owned(),
                ),
                // 操作本身不成立（重命名冲突等）：消息原样交给用户
                Ok(Err(err)) if err.is::<handlers::UserError>() => {
                    Response::new_err(id, ErrorCode::RequestFailed as i32, err.to_string())
                }
                Ok(Err(err)) => {
                    Response::new_err(id, ErrorCode::InternalError as i32, format!("{err:#}"))
                }
                Err(_) => Response::new_err(
                    id,
                    ErrorCode::InternalError as i32,
                    base_db::tr!(
                        "处理请求时发生内部错误",
                        "Internal error while handling the request"
                    ),
                ),
            };
            let _ = tx.send(Task::Response(client, response));
        });
        self
    }

    fn finish(&mut self) {
        if let Some(request) = self.request.take() {
            self.state.respond(Response::new_err(
                request.id,
                ErrorCode::MethodNotFound as i32,
                base_db::tr!(
                    "不支持的请求: {}",
                    "Unsupported request: {}",
                    request.method
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rustc_hash::FxHashSet;
    use vfs::{ChangeKind, Vfs};

    use super::*;

    #[test]
    fn batched_edits_use_intermediate_text_and_signatures() {
        use crate::config::PositionEncoding;
        let host = AnalysisHost::new();
        let analysis = host.analysis(WindowScope::All);
        for (encoding, column) in [(PositionEncoding::Utf8, 15), (PositionEncoding::Utf16, 13)] {
            let changes = serde_json::from_value(serde_json::json!([
                {"text": "class A {\r\nvoid f(){/*😀*/}\r\nvoid g(){}\r\n}"},
                {"range":{"start":{"line":1,"character":column},"end":{"line":1,"character":column}}, "text":"!"},
                {"range":{"start":{"line":1,"character":9},"end":{"line":1,"character":9}}, "text":"\n"},
                {"range":{"start":{"line":3,"character":7},"end":{"line":3,"character":7}}, "text":"int n"},
                {"range":{"start":{"line":3,"character":12},"end":{"line":3,"character":12}}, "text":", int m"}
            ])).unwrap();
            let mut tracker = ide::SignatureTracker::new();
            let text = apply_content_changes(
                &Arc::from("class Old {}"),
                changes,
                encoding,
                Some(&mut tracker),
                &analysis,
                FileId(0),
            );
            assert_eq!(
                text,
                "class A {\r\nvoid f(){\n/*😀!*/}\r\nvoid g(int n, int m){}\r\n}"
            );
            assert_eq!(tracker.entries().len(), 1);
            let entry = &tracker.entries()[0];
            assert_eq!(entry.old_header, "void g()");
            assert_eq!(
                &text[usize::from(entry.range.start())..usize::from(entry.range.end())],
                "void g(int n, int m)"
            );
        }
    }

    #[test]
    fn maven_config_is_a_build_file_only_under_dot_mvn() {
        assert!(is_build_file("/w/.mvn/maven.config".as_ref()));
        assert!(!is_build_file("/w/conf/maven.config".as_ref()));
        assert!(!is_build_file("/w/.mvn/jvm.config".as_ref()));
    }

    /// 重新导入后：新工程之外、已关闭的文件要删掉；打开着的文件留到编辑器关闭时；
    /// 依赖库物化出来的文件不参与。
    #[test]
    fn reimport_removes_files_that_left_the_project() {
        let mut vfs = Vfs::default();
        let kept = PathBuf::from("/w/src/app/Kept.java");
        let removed = PathBuf::from("/w/extra/src/app/Removed.java");
        let open_removed = PathBuf::from("/w/extra/src/app/OpenRemoved.java");
        let library = PathBuf::from("/cache/java-analyzer/sources/src/abc/java/util/List.java");
        for path in [&kept, &removed, &open_removed, &library] {
            vfs.set_disk_contents(path, Some("class C {}".into()));
        }
        vfs.set_overlay(&open_removed, Some("class OpenRemoved { int x; }".into()));
        vfs.take_changes();

        let loaded = FxHashSet::from_iter([kept]);
        let stale = stale_paths(&vfs, &loaded, |path| path.starts_with("/cache"));
        assert_eq!(stale, vec![removed.clone(), open_removed.clone()]);

        for path in &stale {
            vfs.set_disk_contents(path, None);
        }
        let changes = vfs.take_changes();
        let removed_id = vfs.file_id(&removed).unwrap();
        assert!(changes.iter().any(
            |change| change.file_id == removed_id && matches!(change.kind, ChangeKind::Delete)
        ));

        // 打开着的文件还在：覆盖层不受影响，编辑器关闭时才按删除处理
        let open_id = vfs.file_id(&open_removed).unwrap();
        assert!(vfs.exists(open_id));
        assert_eq!(
            &**vfs.file_contents(open_id).unwrap(),
            "class OpenRemoved { int x; }"
        );
        assert!(!changes.iter().any(|change| change.file_id == open_id));
        vfs.set_overlay(&open_removed, None);
        assert!(vfs
            .take_changes()
            .iter()
            .any(|change| change.file_id == open_id && matches!(change.kind, ChangeKind::Delete)));
    }

    /// 依赖包和源码包都没变时重新导入沿用原来的类路径；任何一个文件变了就换。
    #[test]
    fn reimport_keeps_the_class_path_until_an_archive_changes() {
        let dir = std::env::temp_dir().join(format!("ja-same-class-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (jar, sources) = (dir.join("a.jar"), dir.join("a-sources.jar"));
        crate::tests::write_jar(&jar, &[]);
        crate::tests::write_jar(&sources, &[]);
        let config = Arc::new(Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        ));
        let mut state = GlobalState::empty(config, Default::default());
        state.project = Arc::new(ProjectGraph {
            libraries: vec![base_db::LibraryData {
                name: "a".to_owned(),
                jar: jar.clone(),
                sources: Some(sources.clone()),
            }],
            ..ProjectGraph::default()
        });
        let mut reimport = || {
            let plan = base_db::PlatformPlan::default();
            let class_path =
                project_model::rebuild_class_paths(Some(&state.class_path), &state.project, &plan);
            state.replace_class_path(class_path);
            state.class_path.clone()
        };
        // 索引刚建好的那一份在下次导入时换掉，见 [`classfile::ClassPath::same_files`]
        let indexed = reimport();
        let mut kept = reimport();
        assert!(!Arc::ptr_eq(&indexed, &kept));
        assert!(Arc::ptr_eq(&kept, &reimport()));
        for (archive, text) in [(&jar, "x"), (&sources, "y"), (&sources, "longer")] {
            crate::tests::write_jar(archive, &[(text, text.into())]);
            assert!(!Arc::ptr_eq(&kept, &reimport()), "{archive:?}");
            let replaced = reimport();
            assert!(Arc::ptr_eq(&replaced, &reimport()));
            kept = replaced;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 挂上源码包之后又删掉：和上次导入时一样没有源码包，但中间读过它，不能当成没有变。
    #[test]
    fn reimport_after_attaching_sources_replaces_the_class_path() {
        let dir = std::env::temp_dir().join(format!("ja-attached-sources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (jar, sources) = (dir.join("a.jar"), dir.join("custom.jar"));
        crate::tests::write_jar(&jar, &[]);
        let config = Arc::new(Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        ));
        let mut state = GlobalState::empty(config, Default::default());
        let graph = |sources: Option<PathBuf>| {
            Arc::new(ProjectGraph {
                libraries: vec![base_db::LibraryData {
                    name: "a".to_owned(),
                    jar: jar.clone(),
                    sources,
                }],
                ..ProjectGraph::default()
            })
        };
        state.base_project = graph(None);
        state.project = graph(Some(sources.clone()));
        let reimport = |state: &mut GlobalState| {
            let plan = base_db::PlatformPlan::default();
            let class_path =
                project_model::rebuild_class_paths(Some(&state.class_path), &state.project, &plan);
            state.replace_class_path(class_path);
            state.class_path.clone()
        };
        reimport(&mut state);
        let missing = reimport(&mut state);
        crate::tests::write_jar(&sources, &[("A.java", "class A {}".into())]);
        state.use_downloaded_sources(&jar, sources.clone(), true);
        std::fs::remove_file(&sources).unwrap();
        let after = reimport(&mut state);
        assert!(!Arc::ptr_eq(&missing, &after));
        assert!(Arc::ptr_eq(&after, &reimport(&mut state)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 先让第一个目录导入完，再打开第二个。暂不处理第二次导入的结果，确保能检查导入期间的诊断。
    fn check_import(
        other: ClientId,
        files: &[(&str, &str)],
        (first, added, file): (&str, &str, &str),
        during: &[&str],
        after: &[&str],
    ) {
        if std::env::var_os("JAVA_HOME").is_none() {
            return;
        }
        let project = crate::tests::TempProject::new(files);
        let config = Config::new(&Default::default(), &serde_json::Value::Null, None);
        let mut state =
            GlobalState::new_daemon(config, Default::default(), Duration::from_secs(60));
        let add = |state: &mut GlobalState, client, root| {
            state.current_client = Some(client);
            let uri = proto::path_to_url(&project.path(root)).unwrap();
            state.on_notification(Notification::new(
                lsp_types::notification::DidChangeWorkspaceFolders::METHOD.to_owned(),
                serde_json::json!({"event": {"added": [{"uri": uri, "name": root}], "removed": []}}),
            ));
            assert!(state.loading);
        };
        let finish = |state: &mut GlobalState| {
            while state.loading {
                let task = state.task_rx.recv_timeout(Duration::from_secs(60)).unwrap();
                state.on_task(task);
            }
        };
        let codes = |state: &GlobalState, client, path: &str| -> Vec<_> {
            let snap = state.snapshot_for(client);
            let url = proto::path_to_url(&project.path(path)).unwrap();
            let file = snap.file_id(&url).unwrap();
            snap.diagnostics(file, &Default::default())
                .unwrap()
                .iter()
                .map(|d| d.code.as_str())
                .collect()
        };
        add(&mut state, ClientId(1), "one");
        finish(&mut state);
        let original = codes(&state, ClientId(1), first);
        add(&mut state, other, added);
        let path = project.path(file);
        let text = std::fs::read_to_string(&path).unwrap();
        state.vfs_mut().set_overlay(&path, Some(text));
        state.process_changes();
        assert_eq!(codes(&state, ClientId(1), first), original);
        assert_eq!(codes(&state, other, file), during);
        finish(&mut state);
        assert_eq!(codes(&state, other, file), after);
        assert_eq!(codes(&state, ClientId(1), first), original);
    }

    const IMPORT_CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";

    const IMPORT_PATHS: (&str, &str, &str) = ("one/src/app/A.java", "two", "two/src/app/Use.java");

    #[test]
    fn unresolved_names_wait_for_the_windows_first_import() {
        check_import(
            ClientId(2),
            &[
                ("one/java-analyzer.toml", IMPORT_CONFIG),
                ("one/src/app/A.java", "package app; class A { Unknown x; }"),
                ("two/java-analyzer.toml", IMPORT_CONFIG),
                (
                    "two/src/app/Use.java",
                    "package app; class Use { Local value; Missing other; }",
                ),
                ("two/src/app/Local.java", "package app; class Local {}"),
            ],
            IMPORT_PATHS,
            &[],
            &["unresolved-type"],
        );
    }

    #[test]
    fn another_checkout_cannot_supply_types_during_import() {
        check_import(
            ClientId(2),
            &[
                ("one/java-analyzer.toml", IMPORT_CONFIG),
                (
                    "one/src/app/Api.java",
                    "package app; public interface Api { int old(); }",
                ),
                (
                    "one/src/app/A.java",
                    "package app; class A implements Api { public int old() { return 1; } }",
                ),
                ("two/java-analyzer.toml", IMPORT_CONFIG),
                (
                    "two/src/app/Api.java",
                    "package app; public interface Api { String fresh(); }",
                ),
                (
                    "two/src/app/Use.java",
                    r#"package app; class Use implements Api { @Override public String fresh() { return ""; } }"#,
                ),
            ],
            IMPORT_PATHS,
            &[],
            &[],
        );
    }

    #[test]
    fn adding_a_folder_only_delays_its_own_semantic_diagnostics() {
        check_import(
            ClientId(1),
            &[
                ("one/java-analyzer.toml", IMPORT_CONFIG),
                ("one/src/app/A.java", "package app; class A { Unknown x; }"),
                ("two/java-analyzer.toml", IMPORT_CONFIG),
                (
                    "two/src/app/Use.java",
                    "package app; class Use { Local value; int n = ; }",
                ),
                ("two/src/app/Local.java", "package app; class Local {}"),
            ],
            IMPORT_PATHS,
            &["syntax-error"],
            &["syntax-error"],
        );
    }

    #[test]
    fn adding_an_imported_maven_module_keeps_its_diagnostics() {
        let file = "one/app/src/main/java/app/Use.java";
        check_import(
            ClientId(1),
            &[
                (
                    "one/pom.xml",
                    "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>
                     <artifactId>root</artifactId><version>1</version><packaging>pom</packaging>
                     <modules><module>app</module></modules></project>",
                ),
                (
                    "one/app/pom.xml",
                    "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>
                     <artifactId>app</artifactId><version>1</version></project>",
                ),
                (file, "package app; class Use { Missing x; }"),
            ],
            (file, "one/app", file),
            &["unresolved-type"],
            &["unresolved-type"],
        );
    }

    #[test]
    fn gradle_reload_responses_keep_their_detached_client_and_request_id() {
        let config = Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        );
        let clients: ClientMap = Default::default();
        let (first_tx, first_rx) = crossbeam_channel::unbounded();
        let (second_tx, second_rx) = crossbeam_channel::unbounded();
        clients.lock().unwrap().insert(ClientId(1), first_tx);
        clients.lock().unwrap().insert(ClientId(2), second_tx);
        let mut state = GlobalState::new_daemon(config, clients, Duration::from_secs(60));
        let id = RequestId::from(7);
        for client in [ClientId(1), ClientId(2)] {
            state.current_client = Some(client);
            state.on_request(Request::new(
                id.clone(),
                lsp_ext::GradleReload::METHOD.to_owned(),
                serde_json::json!({"roots":[]}),
            ));
        }
        state.current_client = None;
        for _ in 0..2 {
            let task = state.task_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            state.on_task(task);
        }
        for rx in [first_rx, second_rx] {
            let Message::Response(response) = rx
                .try_recv()
                .expect("each originating client receives a response")
            else {
                panic!("expected a response");
            };
            assert_eq!(response.id, id);
            assert!(response.error.is_none());
            assert_eq!(response.result, Some(serde_json::json!([])));
        }
    }

    #[test]
    fn temporary_library_scans_are_client_scoped_and_reference_counted() {
        let config = Arc::new(Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        ));
        let clients: ClientMap = Default::default();
        let (first_tx, first_rx) = crossbeam_channel::unbounded();
        let (second_tx, second_rx) = crossbeam_channel::unbounded();
        clients.lock().unwrap().insert(ClientId(1), first_tx);
        clients.lock().unwrap().insert(ClientId(2), second_tx);
        let mut state = GlobalState::empty(config, clients);
        let path = std::env::temp_dir().join(format!(
            "java-analyzer-shared-library-{}.java",
            std::process::id()
        ));
        std::fs::write(&path, "class SharedLibrary {}").unwrap();
        let id = RequestId::from(8);
        for (client, complete) in [(ClientId(1), false), (ClientId(2), true)] {
            state.current_client = Some(client);
            state.req_queue().incoming.register(
                id.clone(),
                ("java-analyzer/findUsages".to_owned(), Instant::now()),
            );
            state.load_library_files(
                &id,
                library_usages::Plan {
                    files: vec![path.clone()],
                    complete,
                },
            );
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(state.library_scans.len(), 2);
        assert_eq!(state.library_loads.get(&path), Some(&2));

        state.current_client = None;
        let response =
            || Response::new_ok(id.clone(), serde_json::json!({"usages":[],"complete":true}));
        state.on_task(Task::Response(ClientId(1), response()));
        assert_eq!(state.library_loads.get(&path), Some(&1));
        let Message::Response(first) = first_rx.try_recv().unwrap() else {
            panic!("expected response");
        };
        assert_eq!(first.result.unwrap()["complete"], false);
        state.on_task(Task::Response(ClientId(2), response()));
        assert!(state.library_loads.is_empty());
        assert!(state.library_scans.is_empty());
        let Message::Response(second) = second_rx.try_recv().unwrap() else {
            panic!("expected response");
        };
        assert_eq!(second.result.unwrap()["complete"], true);
    }

    /// 重建类路径后库的编号可能变（两个 jar 变成了同一个文件）：范围要跟着换。
    #[cfg(unix)]
    #[test]
    fn scopes_follow_a_rebuilt_class_path() {
        let dir = std::env::temp_dir().join(format!("ja-rebuilt-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = ["one", "two"].map(|name| dir.join(name));
        for root in &roots {
            let class = crate::tests::class_bytes("p/FreshInJar");
            crate::tests::write_jar(&root.join("lib.jar"), &[("p/FreshInJar.class", class)]);
            let config = "[[module]]\nname = \"app\"\nclasspath = [\"lib.jar\"]\n";
            std::fs::write(root.join("java-analyzer.toml"), config).unwrap();
        }
        let windows = roots.clone().map(|root| vec![root]);
        let options = project_model::LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..Default::default()
        };
        let loaded = project_model::load_window_projects(&windows, &options);
        // 几个平台时才认同一个文件的 jar
        let plan = base_db::PlatformPlan {
            jdks: vec![base_db::JdkInfo {
                home: dir.join("jdk"),
                version: 21,
                java_version: "21".to_owned(),
                src_zip: None,
            }],
            api_releases: vec![None, None],
            ..Default::default()
        };
        let config = Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        );
        let mut state = GlobalState::new_daemon(config, Default::default(), Duration::ZERO);
        state.project = Arc::new(loaded.graph);
        state.base_project = state.project.clone();
        state.root_modules = loaded.root_modules;
        state.class_path = Arc::new(project_model::build_class_paths(&state.project, &plan));
        state.client_roots.insert(ClientId(1), windows[1].clone());
        state.host.apply_change(Change {
            project: Some(state.project.clone()),
            class_paths: Some(state.class_path.clone()),
            ..Change::default()
        });
        state.update_scopes();
        let found = |state: &GlobalState| {
            let analysis = state.host.analysis(state.scope_of(Some(ClientId(1))));
            let symbols = analysis.workspace_symbols("FreshInJar", 10).unwrap();
            symbols.len()
        };
        assert_eq!(found(&state), 1);
        std::fs::remove_file(roots[1].join("lib.jar")).unwrap();
        std::os::unix::fs::symlink(roots[0].join("lib.jar"), roots[1].join("lib.jar")).unwrap();
        // Other libraries arrive while the class path is built: that build is not used, but made again
        let before = state.class_path.clone();
        state.reload_class_path();
        state.library_build_generation += 1;
        let task = state.task_rx.recv().unwrap();
        state.on_task(task);
        assert!(Arc::ptr_eq(&before, &state.class_path));
        assert!(state.class_path_refresh_at.is_some());
        state.reload_class_path();
        let task = state.task_rx.recv().unwrap();
        state.on_task(task);
        assert!(!Arc::ptr_eq(&before, &state.class_path));
        assert_eq!(found(&state), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A check looks at some of the output directories, and the next one goes on. A nested class counts when
    /// its top level class is on the class path.
    #[test]
    fn output_directories_are_checked_in_turn() {
        let dir = std::env::temp_dir().join(format!("ja-output-turns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let class = |name: &str| crate::tests::other_languages::class(name, "a", Some("A.kt"));
        let outputs = [0, 1, 2].map(|output| {
            let output = dir.join(output.to_string());
            for package in 0..ArchiveStamps::CHECKED * 6 / 10 {
                std::fs::create_dir_all(output.join(format!("p{package}"))).unwrap();
            }
            std::fs::write(output.join("p0/A.class"), class("p0/A")).unwrap();
            output
        });
        std::thread::sleep(Duration::from_millis(200));
        let mut stamps = ArchiveStamps {
            jars: JarStamps::default(),
            outputs: outputs.iter().cloned().map(OutputStamps::new).collect(),
            next_output: 0,
        };
        for output in &mut stamps.outputs {
            let file = output.dir.join("p0/A.class");
            let stamp = file_stamp(&file);
            output.files.insert(file, stamp);
        }
        for name in ["A$In", "B$In"] {
            let file = format!("p0/{name}.class");
            std::fs::write(outputs[2].join(file), class(&format!("p0/{name}"))).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            let checks = [(); 3].map(|()| stamps.changed_outputs());
            let expected = [outputs[2].clone()];
            let expected = if name == "A$In" { &expected[..] } else { &[] };
            assert_eq!(checks.concat(), expected);
            // Read again: it is on the class path now
            let nested = outputs[2].join("p0/A$In.class");
            let stamp = file_stamp(&nested);
            stamps.outputs[2].files.insert(nested, stamp);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The first check looks at what the class path was read from: only what a build wrote since counts.
    #[test]
    fn first_check_of_an_output_directory_only_finds_later_builds() {
        let dir = std::env::temp_dir().join(format!("ja-first-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let output = dir.join("out");
        let write = |name: &str| {
            let file = output.join(format!("{name}.class"));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let class = crate::tests::other_languages::class(name, "a", Some("A.kt"));
            std::fs::write(file, class).unwrap();
        };
        // Also has a Java source, for example: it is not on the class path, and that is no change
        write("p/q/A");
        std::thread::sleep(Duration::from_millis(300));
        let before = OutputStamps::new(output.clone());
        assert!(!before.clone().update());
        write("p/q/B");
        std::thread::sleep(Duration::from_millis(200));
        let mut later = before.clone();
        assert!(later.update());
        assert!(!later.update());
        std::fs::remove_file(output.join("p/q/B.class")).unwrap();
        // A package that is moved here keeps its old time
        std::thread::sleep(Duration::from_millis(300));
        let moved = OutputStamps::new(output.clone());
        assert!(!moved.clone().update());
        std::fs::rename(output.join("p/q"), output.join("p/r")).unwrap();
        let class = crate::tests::other_languages::class("p/r/A", "a", Some("A.kt"));
        std::fs::write(output.join("p/r/A.class"), class).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(moved.clone().update());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 重新打包的 jar 和输出目录里别的语言的类不在库的编号里：有用到它的模块的窗口才看得到里面的类。
    #[test]
    fn scopes_include_the_repackaged_jars_of_their_modules() {
        let dir = std::env::temp_dir().join(format!("ja-repackaged-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = ["one", "two"].map(|name| dir.join(name));
        for root in &roots {
            std::fs::create_dir_all(root.join("src")).unwrap();
            let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";
            std::fs::write(root.join("java-analyzer.toml"), config).unwrap();
        }
        let jar = roots[0].join("all.jar");
        let class = crate::tests::class_bytes("shaded/OnlyRepackaged");
        crate::tests::write_jar(&jar, &[("shaded/OnlyRepackaged.class", class)]);
        let windows = roots.clone().map(|root| vec![root]);
        let options = project_model::LoadOptions {
            jdk_home: None,
            maven_use_cli: false,
            gradle_allow_run: false,
            ..Default::default()
        };
        let mut loaded = project_model::load_window_projects(&windows, &options);
        loaded.graph.modules[0].repackaged_jars = vec![(jar, base_db::Scope::Compile)];
        let output = roots[0].join("out");
        std::fs::create_dir_all(output.join("lib")).unwrap();
        let class = crate::tests::other_languages::class("lib/OnlyKotlin", "make", Some("A.kt"));
        std::fs::write(output.join("lib/OnlyKotlin.class"), class).unwrap();
        loaded.graph.modules[0].output_dirs = vec![base_db::SourceRoot {
            path: output,
            kind: base_db::SourceRootKind::Main,
        }];
        let config = Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        );
        let mut state = GlobalState::new_daemon(config, Default::default(), Duration::ZERO);
        state.project = Arc::new(loaded.graph);
        state.base_project = state.project.clone();
        state.root_modules = loaded.root_modules;
        let plan = base_db::PlatformPlan::default();
        state.class_path = Arc::new(project_model::build_class_paths(&state.project, &plan));
        state.host.apply_change(Change {
            project: Some(state.project.clone()),
            class_paths: Some(state.class_path.clone()),
            ..Change::default()
        });
        for (client, window) in windows.into_iter().enumerate() {
            state.client_roots.insert(ClientId(client as u64), window);
        }
        state.update_scopes();
        for (client, expected) in [(0, 1), (1, 0)] {
            let analysis = state.host.analysis(state.scope_of(Some(ClientId(client))));
            for class in ["OnlyRepackaged", "OnlyKotlin"] {
                let symbols = analysis.workspace_symbols(class, 10).unwrap();
                assert_eq!(symbols.len(), expected, "{client} {class}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The folder of another window lies in the sources of this one: opening a file there does not
    /// show this window anything new.
    #[test]
    fn files_of_shared_source_roots_are_not_outside() {
        let dir = std::env::temp_dir().join(format!("ja-shared-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let outer = dir.join("outer");
        let inner = outer.join("src/p");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(
            outer.join("java-analyzer.toml"),
            "[[module]]\nname = \"app\"\nsources = [\"src\"]\n",
        )
        .unwrap();
        std::fs::write(inner.join("A.java"), "package p;\nclass A {}\n").unwrap();
        let windows = [vec![outer.clone()], vec![inner.clone()]];
        let options = project_model::LoadOptions {
            maven_use_cli: false,
            gradle_allow_run: false,
            ..Default::default()
        };
        let loaded = project_model::load_window_projects(&windows, &options);
        let config = Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        );
        let mut state = GlobalState::new_daemon(config, Default::default(), Duration::ZERO);
        state.project = Arc::new(loaded.graph);
        state.base_project = state.project.clone();
        state.root_modules = loaded.root_modules;
        let own = state.window_project(&windows[0]);
        let file = inner.join("A.java");
        let owner = state.project.source_root_of(&file).unwrap().0;
        assert!(!own.modules.contains(&owner), "the other window owns it");
        assert!(!state.is_outside(&file, &own));
        assert!(state.is_outside(&outer.join("examples/B.java"), &own));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_to_does_not_fall_back_to_primary_client() {
        let config = Arc::new(Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        ));
        let clients: ClientMap = Default::default();
        let (primary_tx, primary_rx) = crossbeam_channel::unbounded();
        clients.lock().unwrap().insert(ClientId(0), primary_tx);
        let state = GlobalState::empty(config, clients);
        state.send_to(
            ClientId(9),
            Message::Notification(Notification {
                method: "test/stale".to_owned(),
                params: serde_json::Value::Null,
            }),
        );
        assert!(
            primary_rx.try_recv().is_err(),
            "发给已断开客户端的消息不能回退给 0 号主客户端"
        );
    }

    /// 类路径上的 jar 按客户端给的路径找，找不到再按解析符号链接之后的路径找。
    #[test]
    #[cfg(unix)]
    fn class_path_entries_are_found_through_symlinks() {
        // 用目录代替 jar：目录不写索引缓存
        let project = crate::tests::TempProject::new(&[
            ("real/a.jar/entry", ""),
            ("real/other.jar/entry", ""),
        ]);
        std::os::unix::fs::symlink(project.path("real"), project.path("link")).unwrap();
        let config = Arc::new(Config::new(
            &lsp_types::ClientCapabilities::default(),
            &serde_json::Value::Null,
            None,
        ));
        let entries = |on_class_path: &str| {
            let mut state = GlobalState::empty(config.clone(), Default::default());
            let container = classfile::DirContainer::new(project.path(on_class_path));
            state.class_path = Arc::new(base_db::ClassPaths::single(classfile::ClassPath::build(
                vec![Arc::new(container)],
            )));
            ["real/a.jar", "link/a.jar", "link/other.jar"]
                .map(|path| state.is_class_path_entry(&project.path(path)))
        };
        assert_eq!(entries("real/a.jar"), [true, true, false]);
        // 类路径本身写的是链接时，只有原样的路径对得上
        assert_eq!(entries("link/a.jar"), [false, true, false]);
    }
}
