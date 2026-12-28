//! 共享 daemon（`--shared`）里一个窗口看得到的范围。
//!
//! 几个窗口共用一个数据库，工作区的输入是它们的并集。按名字列出很多结果的查询要按范围筛，而且在
//! 截断之前：别的窗口的结果不能占掉名额。范围只用参数传给查询，不能从数据库上读"当前窗口"：
//! 缓存会把一个窗口的结果给另一个窗口。

use std::sync::Arc;

use rustc_hash::FxHashSet;
use smol_str::SmolStr;

use crate::{dir_is_within, file_entry, workspace, Db, FileId, FileKind, ModuleId};

/// 窗口自己的工程。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowProject {
    pub modules: FxHashSet<ModuleId>,
    /// 单独打开时类路径上的库（[`crate::ClassPaths::library_of`] 的编号）
    pub libraries: FxHashSet<u32>,
    /// 和别的窗口的模块共用的源码目录：文件只记着其中一个模块
    pub shared_roots: FxHashSet<SmolStr>,
}

/// 不在 [`WindowProject::modules`] 里、但也属于这个窗口的文件。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowFiles {
    /// 打开的根（[`crate::file_dir`] 的形式）：下面不属于任何模块的文件都算
    pub roots: Vec<SmolStr>,
    /// 这个窗口开着的
    pub open: FxHashSet<FileId>,
}

/// 一个范围的内容。和 [`crate::Workspace`] 分开：名字解析、类型推断不读它，窗口加入、离开不会让
/// 它们失效。`files` 随着开关文件变，用低耐久度。
#[salsa::input(debug)]
pub struct ScopeContents {
    #[returns(ref)]
    pub project: Arc<WindowProject>,
    #[returns(ref)]
    pub files: Arc<WindowFiles>,
}

/// 一次请求看得到的范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowScope {
    /// 整个数据库：不加 `--shared` 的进程，和 daemon 里整个进程只做一份的预热
    All,
    Window(ScopeContents),
    /// daemon 里没有声明过根的连接
    Nothing,
}

impl WindowScope {
    /// 工作区源码文件 `file_id` 是否在范围里。
    pub fn has_file(self, db: &dyn Db, file_id: FileId) -> bool {
        let contents = match self {
            WindowScope::All => return true,
            WindowScope::Window(contents) => contents,
            WindowScope::Nothing => return false,
        };
        let Some(entry) = file_entry(db, file_id) else {
            return false;
        };
        let FileKind::Workspace { module, .. } = entry.kind else {
            return false;
        };
        // 自己的模块的文件不必读 `files`：它随着开关文件变
        let project = contents.project(db);
        if module.is_some_and(|module| project.modules.contains(&module)) {
            return true;
        }
        let within = |root: &SmolStr| dir_is_within(entry.source.dir(db), root);
        if project.shared_roots.iter().any(within) {
            return true;
        }
        let files = contents.files(db);
        files.open.contains(&file_id) || (module.is_none() && files.roots.iter().any(within))
    }

    /// 文件 `file_id` 里的用法要不要列出：范围里的源码，和类路径上的库打开着的源码。
    /// 认不出来自哪个库的库源码也列出。
    pub fn has_usages_in(self, db: &dyn Db, file_id: FileId) -> bool {
        if self == WindowScope::All {
            return true;
        }
        match file_entry(db, file_id).map(|entry| entry.kind) {
            Some(FileKind::Library { container }) => match container {
                Some(container) => self.has_container(db, container),
                None => self != WindowScope::Nothing,
            },
            _ => self.has_file(db, file_id),
        }
    }

    /// 平台 `platform` 是不是范围里的模块用的：别的窗口的 JDK 可以是另一个版本。没有模块时用工作区的。
    pub fn has_platform(self, db: &dyn Db, platform: u32) -> bool {
        match self {
            WindowScope::All => true,
            WindowScope::Window(contents) => {
                let modules = &contents.project(db).modules;
                let plan = workspace(db).platforms(db);
                (modules.is_empty() && platform == 0)
                    || modules
                        .iter()
                        .any(|module| plan.platform(*module) == platform)
            }
            WindowScope::Nothing => false,
        }
    }

    /// 类路径容器 `container`（全局编号）里的类是否在范围里。JDK 的都在：按名字列类时
    /// 只看 [`Self::has_platform`] 的平台。
    pub fn has_container(self, db: &dyn Db, container: u32) -> bool {
        match self {
            WindowScope::All => true,
            WindowScope::Window(contents) => workspace(db)
                .class_paths(db)
                .library_of(container)
                .is_none_or(|library| contents.project(db).libraries.contains(&library)),
            WindowScope::Nothing => false,
        }
    }
}
