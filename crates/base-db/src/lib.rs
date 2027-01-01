//! 增量计算的地基：salsa 输入、数据库 trait、解析查询。
//!
//! 整个分析层只有一个数据库 trait [`Db`]，各层的查询都是以 `&dyn Db` 为参数的 tracked 函数。
//! 输入只有三类：
//! - [`SourceFile`]：每个源码文件一份，字段是文本；
//! - [`Workspace`]（单例）：文件集合、工程图、类路径索引；
//! - 以及不走 salsa 的 [`Interner`]（纯函数式的字符串驻留，不影响增量正确性）。

mod class_paths;
mod evictable;
mod interner;
#[path = "line_index.rs"]
mod line_idx;
mod parse_cache;
mod project;
mod window_scope;

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{ast, Parse};

pub use salsa;
pub use vfs::{lombok_config_imports, FileId};

pub use crate::{
    class_paths::{ClassPaths, ModulePlatforms, PlatformPlan},
    evictable::{free_in_background, Evictable},
    interner::Interner,
    line_idx::{LineCol, LineIndex},
    parse_cache::{IdentifierCounts, ParseCache},
    project::{
        Compilation, CompiledDir, Dependency, DependencyTarget, JdkInfo, LibraryData, LibraryId,
        ModuleData, ModuleId, PathFilter, ProjectGraph, ReplacedJar, Rules, Scope, SourceRoot,
        SourceRootKind, SourceSet,
    },
    window_scope::{
        Place, ScopeContents, WindowFiles, WindowGroup, WindowGroups, WindowProject, WindowScope,
    },
};

#[salsa::db]
pub trait Db: salsa::Database {
    /// 进程级的字符串驻留器。同一个字符串永远得到同一个 id，因此在查询里使用是安全的。
    fn interner(&self) -> &Interner;

    /// 每个文件上一次的解析结果，供块级增量重解析使用。
    /// 增量结果与整文件解析等价，因此不影响查询的确定性。
    fn parse_cache(&self) -> &ParseCache;

    /// 建过类的键的文件，离开工作区时要释放它们。
    fn keyed_files(&self) -> &Mutex<FxHashSet<SourceFile>>;

    /// 共享同一份存储的另一个句柄，交给别的线程并行查询（例如在很多文件里找引用）。
    /// 不支持时为 `None`，调用方退回单线程。
    fn fork_for_thread(&self) -> Option<Box<dyn Db + Send>> {
        None
    }
}

/// 一个源码文件。
#[salsa::input(debug)]
pub struct SourceFile {
    #[returns(copy)]
    pub file_id: FileId,
    #[returns(ref)]
    pub text: Arc<str>,
    /// 去掉 `.java` 的文件名。紧凑源文件的隐式类以它命名
    #[returns(ref)]
    pub name: smol_str::SmolStr,
    /// 所在的目录（见 [`file_dir`]）。按目录生效的配置（`lombok.config`）用它
    #[returns(ref)]
    pub dir: smol_str::SmolStr,
    /// The text as of the last edit that other files can see, which the item tree is computed from: an edit
    /// inside a method body leaves it. Change the text with `hir::edit_text` only, as `set_text` alone
    /// makes this stale.
    #[returns(ref)]
    pub declared: Arc<str>,
}

/// 路径的文件名去掉 `.java` 后缀：`/a/b/Main.java` → `Main`。
pub fn file_stem(path: &str) -> smol_str::SmolStr {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    smol_str::SmolStr::new(name.strip_suffix(".java").unwrap_or(name))
}

/// 路径所在的目录，统一用 `/` 分隔、不带结尾的 `/`：`/a/b/Main.java` → `/a/b`，
/// `/lombok.config` → `""`（根目录），`C:\x\A.java` → `C:/x`。
pub fn file_dir(path: &str) -> smol_str::SmolStr {
    let path = path.replace('\\', "/");
    match path.rfind('/') {
        Some(idx) => smol_str::SmolStr::new(path[..idx].trim_end_matches('/')),
        None => smol_str::SmolStr::default(),
    }
}

/// 目录 `root` 本身写成 [`file_dir`] 的形式。
pub fn root_dir(root: &std::path::Path) -> smol_str::SmolStr {
    file_dir(&root.join("_").to_string_lossy())
}

/// 目录 `dir` 是否就是 `ancestor` 或在它下面（两者都是 [`file_dir`] 的形式）。
pub fn dir_is_within(dir: &str, ancestor: &str) -> bool {
    ancestor.is_empty()
        || dir
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// 工作区文件相对于它所在源码根的目录（`/` 分隔、不带首尾 `/`），以及源码根的种类。
///
/// 文件不属于任何已知源码根（散落文件、库源码、没有工程信息）时返回 `None`。
pub fn source_root_package_dir(db: &dyn Db, file: SourceFile) -> Option<(SourceRootKind, String)> {
    let entry = file_entry(db, file.file_id(db))?;
    let FileKind::Workspace {
        module: Some(module),
        ..
    } = entry.kind
    else {
        return None;
    };
    let project = workspace(db).project(db);
    let module = project.modules.get(module.0 as usize)?;
    // file_dir 会把文件系统根的末尾分隔符去掉（`/` 或 `C:/`）。
    let dir = format!("{}/", file.dir(db));
    let dir = Path::new(&dir);
    let root = vfs::select_source_root(dir, module.source_root_candidates())?;
    let relative = dir.strip_prefix(&root.path).ok()?.to_string_lossy();
    Some((
        root.kind,
        relative.trim_end_matches(['/', '\\']).replace('\\', "/"),
    ))
}

/// 文件在工程里的角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// 工作区源码。`module` 为 `None` 表示它不在任何已知的源码根下（散落的单文件）。
    Workspace {
        module: Option<ModuleId>,
        root: SourceRootKind,
    },
    /// 依赖库附带的源码（跳转到定义时打开），不参与工作区的类索引。
    /// `container` 是它对应的类路径容器下标（未知时为 `None`）。
    Library { container: Option<u32> },
}

#[derive(Clone, Copy)]
pub struct FileEntry {
    pub source: SourceFile,
    pub kind: FileKind,
}

impl std::fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileEntry")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// 当前已知的全部源码文件。
#[derive(Debug, Default, Clone)]
pub struct FileSet {
    files: FxHashMap<FileId, FileEntry>,
}

impl FileSet {
    pub fn insert(&mut self, file_id: FileId, entry: FileEntry) {
        self.files.insert(file_id, entry);
    }

    pub fn remove(&mut self, file_id: FileId) -> Option<FileEntry> {
        self.files.remove(&file_id)
    }

    pub fn get(&self, file_id: FileId) -> Option<FileEntry> {
        self.files.get(&file_id).copied()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (FileId, FileEntry)> + '_ {
        self.files.iter().map(|(id, entry)| (*id, *entry))
    }

    /// 工作区源码文件，按 `FileId` 排序（保证依赖它的查询结果是确定的）。
    pub fn workspace_files(&self) -> Vec<(FileId, SourceFile)> {
        let mut res: Vec<_> = self
            .files
            .iter()
            .filter(|(_, entry)| matches!(entry.kind, FileKind::Workspace { .. }))
            .map(|(id, entry)| (*id, entry.source))
            .collect();
        res.sort_by_key(|(id, _)| *id);
        res
    }
}

/// 全局单例输入：文件集合、工程结构、二进制类路径。
#[salsa::input(singleton)]
pub struct Workspace {
    #[returns(ref)]
    pub files: Arc<FileSet>,
    #[returns(ref)]
    pub project: Arc<ProjectGraph>,
    #[returns(ref)]
    pub class_paths: Arc<ClassPaths>,
    /// 非 Java 的资源文件（Spring 的 `application.properties` / `.yml` 等），不参与解析和索引
    #[returns(ref)]
    pub resources: Arc<Vec<ResourceFile>>,
    /// `class_paths` 里的 [`PlatformPlan::modules`]，和它一起设置，只在变了的时候
    #[returns(ref)]
    pub platforms: ModulePlatforms,
    /// 对源码生效的 `lombok.config` 的文本，包括没有作为资源文件读入的（工程外面的、符号链接）。
    /// 只用来判断生成的构造器是否确定
    #[returns(ref)]
    pub lombok_configs: Arc<Vec<Arc<str>>>,
    /// 哪些窗口打开了各个模块、目录。名字解析、类型推断里只有说不准属于谁的内容才读它
    #[returns(ref)]
    pub window_groups: WindowGroups,
    /// 从不改变，只有耐久度有意义，见 [`rely_on_edited_sources`]
    pub edited_sources: (),
    /// The same for [`rely_on_edited_text`]
    pub edited_text: (),
}

/// 一个资源文件：配置文件的文本和它所属的模块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceFile {
    pub file_id: FileId,
    /// 文件名（不含目录），如 `application-dev.yml`
    pub name: smol_str::SmolStr,
    /// 所在的目录（见 [`file_dir`]）
    pub dir: smol_str::SmolStr,
    pub module: Option<ModuleId>,
    pub text: Arc<str>,
}

pub fn resource_file(db: &dyn Db, file_id: FileId) -> Option<ResourceFile> {
    workspace(db)
        .resources(db)
        .iter()
        .find(|r| r.file_id == file_id)
        .cloned()
}

/// 取得工作区单例。宿主必须在启动时先调用一次 [`init_workspace`]。
pub fn workspace(db: &dyn Db) -> Workspace {
    Workspace::get(db)
}

/// 创建空的工作区单例（已存在则直接返回）。
pub fn init_workspace(db: &dyn Db) -> Workspace {
    match Workspace::try_get(db) {
        Some(ws) => ws,
        // 工作区的各项很少变：高耐久度，编辑源码文件后依赖它们的缓存不必逐个核对
        None => Workspace::builder(
            Arc::new(FileSet::default()),
            Arc::new(ProjectGraph::default()),
            Arc::new(ClassPaths::default()),
            Arc::new(Vec::new()),
            PlatformPlan::default().modules(),
            Arc::new(Vec::new()),
            WindowGroups::default(),
            (),
            (),
        )
        .durability(salsa::Durability::HIGH)
        .edited_sources_durability(salsa::Durability::MEDIUM)
        .edited_text_durability(salsa::Durability::LOW)
        .new(db),
    }
}

/// 让当前查询从一开始就是中等耐久度，供依赖源码声明、又被别的文件的方法体直接读取的查询使用。
///
/// 大工程里导入的源码是高耐久度，打开或编辑一个文件时把它的声明降为中等。耐久度下降的结果就算相等，
/// salsa 也当作变了：不先降下来，第一次打开文件会让推断过的方法体全部重算。
pub fn rely_on_edited_sources(db: &dyn Db) {
    workspace(db).edited_sources(db);
}

/// [`rely_on_edited_sources`] for queries that read the text itself, which has low durability once the file
/// is open.
pub fn rely_on_edited_text(db: &dyn Db) {
    workspace(db).edited_text(db);
}

pub fn file_entry(db: &dyn Db, file_id: FileId) -> Option<FileEntry> {
    workspace(db).files(db).get(file_id)
}

pub fn source_file(db: &dyn Db, file_id: FileId) -> Option<SourceFile> {
    file_entry(db, file_id).map(|entry| entry.source)
}

/// 暂停（`true`）或恢复 [`parse`] 的 LRU 上限（和下面属性里的值一致），
/// 见 `ide::AnalysisHost::release_replaced_results`。
pub fn suspend_parse_lru(db: &mut dyn Db, suspend: bool) {
    tracked::set_parse_capacity(db, if suspend { usize::MAX } else { 256 });
}

/// 解析一个文件。语法树占内存较多，只保留最近使用的一批，其余按需重算。
pub fn parse(db: &dyn Db, file: SourceFile) -> Parse<ast::CompilationUnit> {
    (**tracked::parse(db, file)).clone()
}

mod tracked {
    use super::*;

    #[salsa::tracked(returns(ref), lru = 256)]
    pub(super) fn parse(db: &dyn Db, file: SourceFile) -> Evictable<Parse<ast::CompilationUnit>> {
        Evictable::new(parse_file(db, file))
    }

    pub(super) fn set_parse_capacity(db: &mut dyn Db, capacity: usize) {
        parse::set_lru_capacity(db, capacity);
    }
}

fn parse_file(db: &dyn Db, file: SourceFile) -> Parse<ast::CompilationUnit> {
    let text = file.text(db);
    let file_id = file.file_id(db);
    let cache = db.parse_cache();

    // 在方法体里敲字是最常见的编辑：只重新解析被改动的那个块
    let incremental =
        cache.get(file_id).and_then(|(old_text, old_parse)| {
            match syntax::diff_range(&old_text, text) {
                None => Some(old_parse),
                Some(edit) => old_parse.reparse(edit, text),
            }
        });
    let parse = incremental.unwrap_or_else(|| ast::CompilationUnit::parse(text));
    cache.put(file_id, text.clone(), parse.clone());
    parse
}

/// 解析一个文件，语法树用完即丢。给只从语法树里提取摘要、不返回语法节点的逐文件扫描用
/// （预热时的条目树、全工程的接口 / 连接点扫描）：[`parse`] 的结果要到下一个 revision 才按 LRU
/// 淘汰，一次扫过整个工作区会把所有文件的语法树同时留在内存里。
///
/// 最近解析过的文件（正在编辑的）仍然走 [`parse`]，复用块级增量重解析和已有的结果。两种方式
/// 得到的树完全相同，走哪一条不影响查询结果。
pub fn parse_uncached(db: &dyn Db, file: SourceFile) -> Parse<ast::CompilationUnit> {
    if db.parse_cache().contains(file.file_id(db)) {
        return parse(db, file);
    }
    let text = file.text(db);
    shared_parse(file, text).unwrap_or_else(|| ast::CompilationUnit::parse(text))
}

type SharedParse = (SourceFile, Option<(Arc<str>, Parse<ast::CompilationUnit>)>);

thread_local! {
    static SHARED: std::cell::RefCell<Option<SharedParse>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f`, in which [`parse_uncached`] and [`parse_shared`] parse `file` at most once on this
/// thread. The tree is dropped afterwards, and not built when nothing in `f` needs it.
pub fn sharing_parse<T>(file: SourceFile, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<SharedParse>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SHARED.set(self.0.take());
        }
    }
    let _restore = Restore(SHARED.replace(Some((file, None))));
    f()
}

/// The tree shared by [`sharing_parse`] if it is for `file`, else [`parse`].
pub fn parse_shared(db: &dyn Db, file: SourceFile) -> Parse<ast::CompilationUnit> {
    if db.parse_cache().contains(file.file_id(db)) {
        return parse(db, file);
    }
    shared_parse(file, file.text(db)).unwrap_or_else(|| parse(db, file))
}

/// `text` is read from the database by every caller, so that a query served from the shared tree still
/// depends on it.
fn shared_parse(file: SourceFile, text: &Arc<str>) -> Option<Parse<ast::CompilationUnit>> {
    SHARED.with_borrow_mut(|shared| {
        let (_, tree) = shared.as_mut().filter(|(of, _)| *of == file)?;
        // A tree of another text, after an edit or from another database, is of no use
        if let Some((_, parse)) = tree.as_ref().filter(|(of, _)| Arc::ptr_eq(of, text)) {
            return Some(parse.clone());
        }
        let parse = ast::CompilationUnit::parse(text);
        *tree = Some((text.clone(), parse.clone()));
        Some(parse)
    })
}

/// Parses [`SourceFile::declared`], or takes the tree of an equal text parsed just before. As with
/// [`parse_uncached`] the tree is not kept.
pub fn parse_declared(db: &dyn Db, file: SourceFile) -> Parse<ast::CompilationUnit> {
    let text = file.declared(db);
    match db.parse_cache().get(file.file_id(db)) {
        Some((parsed, parse)) if Arc::ptr_eq(&parsed, text) => parse,
        _ => shared_parse(file, text).unwrap_or_else(|| ast::CompilationUnit::parse(text)),
    }
}

#[salsa::tracked(returns(clone))]
pub fn line_index(db: &dyn Db, file: SourceFile) -> Arc<LineIndex> {
    Arc::new(LineIndex::new(file.text(db)))
}

// ---------------------------------------------------------------------------
// 界面语言
// ---------------------------------------------------------------------------

/// 面向用户的文案（诊断、代码操作的名字、提示）用哪种语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Zh,
    En,
    ZhHant,
}

pub use zh_hant::convert as to_zh_hant;
pub use zh_hant_macros::{zh_format, zh_hant};

/// 进程的界面语言：线程没有自己设过时用它。
static DEFAULT_LANG: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

thread_local! {
    static LANG: std::cell::Cell<Option<Lang>> = const { std::cell::Cell::new(None) };
}

/// 当前线程的界面语言。共享 daemon 里不同窗口可能用不同 `locale`，请求和后台任务
/// 各自在处理线程上设置自己的语言；没有设置的线程用 [`set_default_lang`] 定下的。
pub fn lang() -> Lang {
    LANG.with(|lang| lang.get()).unwrap_or_else(|| {
        match DEFAULT_LANG.load(std::sync::atomic::Ordering::Relaxed) {
            0 => Lang::Zh,
            1 => Lang::En,
            _ => Lang::ZhHant,
        }
    })
}

/// 设置当前线程的界面语言。
pub fn set_lang(lang: Lang) {
    LANG.with(|current| current.set(Some(lang)));
}

/// 设置整个进程的界面语言。命令行、调试适配器和标准输入输出上的语言服务器只有一个客户端，
/// 它们的工作线程（rayon 等）不必逐个设置。
pub fn set_default_lang(lang: Lang) {
    DEFAULT_LANG.store(lang as u8, std::sync::atomic::Ordering::Relaxed);
}

/// 客户端在 `initialize` 里声明的 `locale`（或 `LANG` 这类环境变量）对应的界面语言：`zh` 开头的用中文，
/// 其余（包括没有声明的）用英文。中文里写明 `Hant`，或没写字体而地区是台湾、香港、澳门的用繁体。
pub fn lang_of_locale(locale: Option<&str>) -> Lang {
    let locale = locale.unwrap_or_default().to_ascii_lowercase();
    if !locale.starts_with("zh") {
        return Lang::En;
    }
    // 单个字符的一段（zh-CN-x-tw 的 x）后面是扩展，不是字体或地区
    let has = |tag: &str| {
        locale
            .split(|c: char| !c.is_ascii_alphanumeric())
            .take_while(|part| part.len() > 1)
            .any(|part| part == tag)
    };
    let hant = has("hant") || ["tw", "hk", "mo"].into_iter().any(has) && !has("hans");
    if hant {
        Lang::ZhHant
    } else {
        Lang::Zh
    }
}

/// 按界面语言格式化一条文案：`tr!("无法解析符号 `{}`", "Cannot resolve symbol `{}`", name)`。
/// 两种语言的占位符必须一一对应。繁体由简体文案转换（词汇表在 `zh-hant`），填进去的内容不变。
#[macro_export]
macro_rules! tr {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        match $crate::lang() {
            $crate::Lang::En => format!($en $(, $arg)*),
            _ => $crate::zh_format!(($crate::chinese) $zh $(, $arg)*),
        }
    };
}

/// 中文文案里填进去的内容的边界：`zh_format!` 在每个占位符前后各放一个，它什么都不输出，只记下现在写的是
/// 文案本身还是填进去的内容。简体和繁体因此共用一份格式化代码，只有文案本身会转换成繁体。
#[derive(Default)]
pub struct Filled(std::cell::Cell<bool>);

impl std::fmt::Display for Filled {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.set(!self.0.get());
        Ok(())
    }
}

/// 格式化一次，写出简体和繁体两份。
struct ChineseWriter<'a> {
    filled: &'a Filled,
    zh: String,
    zh_hant: String,
}

impl std::fmt::Write for ChineseWriter<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.zh.push_str(text);
        if self.filled.0.get() {
            self.zh_hant.push_str(text);
        } else {
            self.zh_hant.push_str(&to_zh_hant(text));
        }
        Ok(())
    }
}

/// [`tr!`] 的中文：当前线程是繁体时转换文案，否则原样。
pub fn chinese(filled: &Filled, text: std::fmt::Arguments<'_>) -> String {
    if lang() == Lang::ZhHant {
        chinese_both(filled, text).1
    } else {
        std::fmt::format(text)
    }
}

/// [`tr_both!`] 的简体和繁体。
pub fn chinese_both(filled: &Filled, text: std::fmt::Arguments<'_>) -> (String, String) {
    let mut out = ChineseWriter {
        filled,
        zh: String::new(),
        zh_hant: String::new(),
    };
    std::fmt::Write::write_fmt(&mut out, text).expect("a formatting trait returned an error");
    (out.zh, out.zh_hant)
}

/// 同一条文案的简体、英文和繁体三份，供不能依赖当前线程语言的缓存结果使用。
/// 构造时各种语言都准备好，展示时再按界面语言取用。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocalizedText {
    zh: String,
    en: String,
    zh_hant: String,
}

impl LocalizedText {
    pub fn new(zh: impl Into<String>, en: impl Into<String>, zh_hant: impl Into<String>) -> Self {
        Self {
            zh: zh.into(),
            en: en.into(),
            zh_hant: zh_hant.into(),
        }
    }

    /// 按当前线程的界面语言取文案。
    pub fn localize(&self) -> &str {
        match lang() {
            Lang::Zh => &self.zh,
            Lang::En => &self.en,
            Lang::ZhHant => &self.zh_hant,
        }
    }
}

/// 同时生成各种语言的文案，返回 [`LocalizedText`]。用于会随查询结果缓存、之后在别的
/// 界面语言下复用的文本，不能在这里读取当前线程语言。
#[macro_export]
macro_rules! tr_both {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {{
        let (zh, zh_hant) = $crate::zh_format!(($crate::chinese_both) $zh $(, $arg)*);
        $crate::LocalizedText::new(zh, format!($en $(, $arg)*), zh_hant)
    }};
}

/// 不带参数的文案，结果是 `&'static str`。
#[macro_export]
macro_rules! trs {
    ($zh:literal, $en:literal) => {
        match $crate::lang() {
            $crate::Lang::Zh => $zh,
            $crate::Lang::En => $en,
            $crate::Lang::ZhHant => $crate::zh_hant!($zh),
        }
    };
}

/// 语法错误的文案。解析器（不依赖界面语言）产出中文，界面语言是英文时在这里翻译。
/// 语言服务器的语法诊断和调试器的表达式求值共用。
pub fn syntax_error_message(message: &str, lang: Lang) -> String {
    match lang {
        Lang::Zh => return message.to_owned(),
        Lang::ZhHant => return to_zh_hant(message),
        Lang::En => {}
    }
    let fixed = match message {
        "注释未闭合" => Some("Unterminated comment"),
        "字符串字面量未闭合" => Some("Unterminated string literal"),
        "字符字面量未闭合" => Some("Unterminated character literal"),
        "文本块未闭合" => Some("Unterminated text block"),
        "文本块开头缺少换行" => {
            Some("illegal text block open delimiter sequence, missing line terminator")
        }
        "无法识别的字符" => Some("Unrecognized character"),
        _ => None,
    };
    if let Some(fixed) = fixed {
        return fixed.to_owned();
    }
    let Some(expected) = message.strip_prefix("此处应为") else {
        return message.to_owned();
    };
    let expected = expected.trim();
    let what = match expected {
        "标识符" => "identifier".to_owned(),
        "文件结尾" => "end of file".to_owned(),
        "声明" => "a declaration".to_owned(),
        "模块指令" => "a module directive".to_owned(),
        "名字" => "a name".to_owned(),
        "类型" => "a type".to_owned(),
        "类型名" => "a type name".to_owned(),
        "方法名" => "a method name".to_owned(),
        "实参列表" => "an argument list".to_owned(),
        "成员名" => "a member name".to_owned(),
        "表达式" => "an expression".to_owned(),
        "语句" => "a statement".to_owned(),
        "模式" => "a pattern".to_owned(),
        "绑定变量名" => "a binding variable name".to_owned(),
        "记录的组件列表" => "a record component list".to_owned(),
        "成员声明" => "a member declaration".to_owned(),
        "参数" => "a parameter".to_owned(),
        other => other
            .replace("标识符", "identifier")
            .replace("方法名", "a method name")
            .replace(" 或 ", " or ")
            .replace("或 ", " or "),
    };
    format!("Expected {what}")
}

#[cfg(test)]
mod tests {
    use super::{dir_is_within, file_dir};

    #[test]
    fn syntax_errors_follow_language() {
        use super::Lang::{En, Zh, ZhHant};
        let msg = super::syntax_error_message;
        assert_eq!(msg("此处应为成员名", En), "Expected a member name");
        assert_eq!(msg("此处应为 `;` 或 `}`", En), "Expected `;` or `}`");
        assert_eq!(msg("此处应为 标识符", En), "Expected identifier");
        assert_eq!(
            msg("此处应为标识符或 `*`", En),
            "Expected identifier or `*`"
        );
        assert_eq!(msg("此处应为表达式", En), "Expected an expression");
        assert_eq!(msg("文本块未闭合", En), "Unterminated text block");
        assert_eq!(msg("此处应为成员名", Zh), "此处应为成员名");
        assert_eq!(msg("此处应为 `;` 或 `}`", ZhHant), "此處應為 `;` 或 `}`");
        assert_eq!(msg("文本块未闭合", ZhHant), "文字區塊未閉合");
    }

    #[test]
    fn locale_selects_language() {
        use super::Lang::{En, Zh, ZhHant};
        for (locale, lang) in [
            ("zh-TW", ZhHant),
            ("zh-tw", ZhHant),
            ("zh-HK", ZhHant),
            ("zh-MO", ZhHant),
            ("zh-Hant", ZhHant),
            ("zh-Hant-TW", ZhHant),
            ("zh-Hant-CN", ZhHant),
            ("zh_TW.UTF-8", ZhHant),
            ("zh_HK.UTF-8", ZhHant),
            ("zh_TW@radical", ZhHant),
            ("zh-TW-x-hans", ZhHant),
            ("zh-CN-x-tw", Zh),
            ("zh-Hans-TW-x-hant", Zh),
            ("zh", Zh),
            ("zh-CN", Zh),
            ("zh-SG", Zh),
            ("zh-Hans", Zh),
            ("zh-Hans-TW", Zh),
            ("zh-Hans-HK", Zh),
            ("zh_CN.UTF-8", Zh),
            ("en", En),
            ("ja-JP", En),
            ("C", En),
            ("", En),
        ] {
            assert_eq!(super::lang_of_locale(Some(locale)), lang, "{locale}");
        }
        assert_eq!(super::lang_of_locale(None), En);
    }

    /// Only the template is converted: names, paths and the output of other tools keep their characters.
    #[test]
    fn traditional_chinese_keeps_what_is_filled_in() {
        let before = super::lang();
        super::set_lang(super::Lang::ZhHant);
        let name = "类型体";
        let path = "/项目/源码/数据.java";
        let output = "错误: 找不到符号";
        assert_eq!(
            crate::tr!("找不到类型 `{}`", "{}", name),
            "找不到型別 `类型体`"
        );
        assert_eq!(crate::tr!("找不到类型 `{name}`", ""), "找不到型別 `类型体`");
        assert_eq!(
            crate::tr!("{path} 编译失败：{output}", ""),
            "/项目/源码/数据.java 編譯失敗：错误: 找不到符号"
        );
        assert_eq!(
            crate::tr_both!("找不到类型 `{}`", "{}", name).localize(),
            "找不到型別 `类型体`"
        );
        assert_eq!(crate::trs!("找不到类型", ""), "找不到型別");
        super::set_lang(before);
    }

    /// Simplified Chinese and English are what `format!` writes, whatever the placeholder and whatever is filled in.
    #[test]
    fn messages_are_formatted_as_written() {
        /// Writes a message of its own while the message around it is being written.
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(&crate::tr!("类型 {}", "type {}", "类"))
            }
        }
        let before = super::lang();
        // Every kind of placeholder and escape, and filled-in text with invisible and private characters and braces.
        let odd = "\u{0}\u{2}类\u{200b}\u{e000}型\u{e001}{__filled}{}";
        let width = 4;
        let filled = |lang| {
            super::set_lang(lang);
            [
                crate::tr!("类型{}类型{{类型}}{:?}", "{}{:?}", odd, "类"),
                crate::tr!("{0}\u{7c7b}型{0:>1$}{odd}\"\n类型", "{0}{1}", "类", width),
                crate::tr!(r#"类型 "{odd}"{{{}}}"#, "{}", 1),
                crate::tr!("类型", ""),
                crate::tr!(
                    "类型 {:>5}|{:<5.1}|{:>5?} 类型",
                    "{:>5}|{:<5.1}|{:>5?}",
                    "类",
                    "类型",
                    "类"
                ),
                crate::tr!(
                    "类型 {} 和 {} 类型",
                    "{} {}",
                    "类",
                    crate::tr!("找不到类型 {}", "no {}", "类")
                ),
                crate::tr!("类型 {:>9} 类型 {} 类型", "{:>9} {}", Inner, "类"),
                crate::tr_both!("类型 {} 类型 {}", "{} {}", Inner, "类")
                    .localize()
                    .to_owned(),
            ]
        };
        assert_eq!(
            filled(super::Lang::En),
            [
                format!("{odd}\"类\""),
                "类4".to_owned(),
                "1".to_owned(),
                String::new(),
                "    类|类    |\"类\"".to_owned(),
                "类 no 类".to_owned(),
                "   type 类 类".to_owned(),
                "type 类 类".to_owned(),
            ]
        );
        assert_eq!(
            filled(super::Lang::Zh),
            [
                format!("类型{}类型{{类型}}{:?}", odd, "类"),
                format!("{0}\u{7c7b}型{0:>1$}{odd}\"\n类型", "类", width),
                format!(r#"类型 "{odd}"{{{}}}"#, 1),
                "类型".to_owned(),
                format!("类型 {:>5}|{:<5.1}|{:>5?} 类型", "类", "类型", "类"),
                "类型 类 和 找不到类型 类 类型".to_owned(),
                "类型      类型 类 类型 类 类型".to_owned(),
                "类型 类型 类 类型 类".to_owned(),
            ]
        );
        assert_eq!(
            filled(super::Lang::ZhHant),
            [
                format!("型別{odd}型別{{型別}}\"类\""),
                format!("类型別   类{odd}\"\n型別"),
                format!("型別 \"{odd}\"{{1}}"),
                "型別".to_owned(),
                format!("型別 {:>5}|{:<5.1}|{:>5?} 型別", "类", "类型", "类"),
                "型別 类 和 找不到型別 类 型別".to_owned(),
                "型別      型別 类 型別 类 型別".to_owned(),
                "型別 型別 类 型別 类".to_owned(),
            ]
        );
        super::set_lang(before);
    }

    #[test]
    fn directories_of_paths() {
        assert_eq!(file_dir("/a/b/Main.java"), "/a/b");
        assert_eq!(file_dir("/lombok.config"), "");
        assert_eq!(file_dir("C:\\x\\A.java"), "C:/x");
        assert_eq!(file_dir("Main.java"), "");
        assert!(dir_is_within("/a/b", "/a"));
        assert!(dir_is_within("/a/b", "/a/b"));
        assert!(dir_is_within("/a/b", ""));
        assert!(!dir_is_within("/a/bc", "/a/b"));
        assert!(!dir_is_within("/a", "/a/b"));
    }
}
