//! 从磁盘批量加载源码文件。

use std::cmp::Reverse;
use std::collections::{hash_map::Entry, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use encoding_rs::Encoding;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

pub struct LoadedFile {
    pub path: PathBuf,
    pub text: String,
}

/// 选中文件所在的源码根：内部根优先，然后取最深的根，同级时保留输入顺序。
/// 每个候选给出根目录、它是否位于声明模块内，以及调用方需要取回的数据。
pub fn select_source_root<'a, T>(
    path: &Path,
    roots: impl Iterator<Item = (&'a Path, bool, T)>,
) -> Option<T> {
    roots
        .filter(|(root, _, _)| path.starts_with(root))
        .min_by_key(|(root, internal, _)| Reverse((*internal, root.components().count())))
        .map(|(_, _, value)| value)
}

/// 按目录索引的源码根：给很多文件找源码根时，每个文件只查它的各级上级目录，不用和全部根比较。
/// 选出来的和 [`select_source_root`] 一样，只有空路径的根不匹配绝对路径。
#[derive(Debug, Default, Clone)]
pub struct SourceRootIndex<T> {
    roots: FxHashMap<PathBuf, (bool, T)>,
}

impl<T> SourceRootIndex<T> {
    /// 候选同 [`select_source_root`]。
    pub fn new(roots: impl IntoIterator<Item = (PathBuf, bool, T)>) -> Self {
        let mut index = FxHashMap::default();
        for (root, internal, value) in roots {
            match index.entry(root) {
                Entry::Vacant(entry) => {
                    entry.insert((internal, value));
                }
                Entry::Occupied(mut entry) if internal && !entry.get().0 => {
                    entry.insert((internal, value));
                }
                Entry::Occupied(_) => {}
            }
        }
        SourceRootIndex { roots: index }
    }

    pub fn get(&self, path: &Path) -> Option<&T> {
        self.find(path).map(|(_, value)| value)
    }

    /// 选中的源码根和它的数据。根取自 `path` 的前几段。
    pub fn find<'p>(&self, path: &'p Path) -> Option<(&'p Path, &T)> {
        let mut external = None;
        for dir in path.ancestors() {
            match self.roots.get(dir) {
                Some((true, value)) => return Some((dir, value)),
                Some((false, value)) => external = external.or(Some((dir, value))),
                None => {}
            }
        }
        external
    }
}

/// 各源码根的源文件编码（来自构建文件里的 `project.build.sourceEncoding` 等）。
/// 编码取自文件的主源码根；没有声明编码的根按 UTF-8 读，
/// 除非调用方给了 `fallback`：那时没有声明的根按 fallback 读（已声明的仍优先）。
#[derive(Debug, Default, Clone)]
pub struct SourceEncodings {
    roots: SourceRootIndex<Option<&'static Encoding>>,
    fallback: Option<&'static Encoding>,
}

impl SourceEncodings {
    /// `roots`：源码根、它是否位于声明模块内、模块声明的编码名（没有声明时为 `None`）。
    /// 认不出的编码名当作没有声明。
    pub fn new<'a>(roots: impl IntoIterator<Item = (PathBuf, bool, Option<&'a str>)>) -> Self {
        let roots = roots.into_iter().map(|(root, internal, label)| {
            let encoding = label.and_then(|label| {
                let encoding = encoding_for_label(label);
                if encoding.is_none() {
                    tracing::warn!(
                        "不认识的源文件编码 {label}，{} 下按 UTF-8 读",
                        root.display()
                    );
                }
                encoding
            });
            (root, internal, encoding)
        });
        SourceEncodings {
            roots: SourceRootIndex::new(roots),
            fallback: None,
        }
    }

    /// 没有声明编码的源码根按这个编码读；已声明的仍优先。
    /// 比如用户在 `initializationOptions.encoding` 里传了工程编码（IntelliJ 的
    /// project encoding），构建文件没有声明的模块就按它读。
    pub fn with_fallback(mut self, fallback: Option<&'static Encoding>) -> Self {
        self.fallback = fallback;
        self
    }

    /// 路径所在源码根声明的编码；没有声明时按 fallback（没有 fallback 时为 `None`，
    /// 调用方按 UTF-8 读）。不在任何源码根下时也为 `None`。
    pub fn for_path(&self, path: &Path) -> Option<&'static Encoding> {
        self.roots.get(path)?.or(self.fallback)
    }
}

/// 构建文件里写的编码名对应的编码。除了 WHATWG 的名字（`GBK`、`UTF-8`、`ISO-8859-1` …），
/// 也认 Java 自己的别名（`Cp1252`、`MS936` …）。
pub fn encoding_for_label(label: &str) -> Option<&'static Encoding> {
    let label = label.trim();
    // Java's UTF-16 charset defaults to big endian in the absence of a BOM;
    // encoding_rs follows WHATWG, where the "utf-16" label means UTF-16LE.
    match label.to_ascii_lowercase().as_str() {
        "utf-16" | "utf16" | "utf_16" | "unicode" | "unicodebig" => {
            return Some(encoding_rs::UTF_16BE);
        }
        "utf_16le" | "unicodelittleunmarked" => return Some(encoding_rs::UTF_16LE),
        "utf_16be" | "unicodebigunmarked" => return Some(encoding_rs::UTF_16BE),
        _ => {}
    }
    if let Some(encoding) = Encoding::for_label(label.as_bytes()) {
        return Some(encoding);
    }
    let alias = match label.to_ascii_lowercase().as_str() {
        "utf8" => "utf-8".to_owned(),
        "ms936" | "cp936" => "gbk".to_owned(),
        "ms932" | "cp932" | "windows-31j" => "shift_jis".to_owned(),
        "ms949" | "cp949" => "euc-kr".to_owned(),
        "ms950" | "cp950" => "big5".to_owned(),
        other => match other.strip_prefix("cp") {
            Some(page) if page.len() == 4 && page.starts_with("125") => format!("windows-{page}"),
            _ => return None,
        },
    };
    Encoding::for_label(alias.as_bytes())
}

/// 把文件内容解码成文本。显式 UTF-16 按指定的编码读：ASCII 的 UTF-16 字节也可能是
/// 合法 UTF-8（含 NUL），不能按 UTF-8 解码。其它编码仍优先合法 UTF-8：不少工程声明了
/// GBK，文件却只有 ASCII 或者其实按 UTF-8 存的。非法字节换成 U+FFFD。
pub fn decode(bytes: Vec<u8>, encoding: Option<&'static Encoding>) -> String {
    if let Some(encoding) = encoding
        .filter(|encoding| *encoding == encoding_rs::UTF_16LE || *encoding == encoding_rs::UTF_16BE)
    {
        return encoding.decode(&bytes).0.into_owned();
    }
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => match encoding {
            Some(encoding) if encoding != encoding_rs::UTF_8 => {
                encoding.decode(err.as_bytes()).0.into_owned()
            }
            _ => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        },
    }
}

/// 读文件；非法 UTF-8 用替换字符兜底。不在源码根下的文件（配置文件等）用这个。
pub fn read_file_lossy(path: &Path) -> Option<String> {
    read_file(path, None)
}

/// 磁盘上的文件是不是以 UTF-8 的 BOM 开头。
pub fn starts_with_utf8_bom(path: &Path) -> bool {
    let mut head = [0; 3];
    std::fs::File::open(path).is_ok_and(|mut file| file.read_exact(&mut head).is_ok())
        && head == *b"\xef\xbb\xbf"
}

/// 读文件并按 [`decode`] 的规则解码。
pub fn read_file(path: &Path, encoding: Option<&'static Encoding>) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(decode(bytes, encoding))
}

/// 递归收集目录下所有 `.java` 文件并并行读入，按各自源码根声明的编码解码。
/// 跳过隐藏目录；跟随指向源码根以外目录的符号链接（指向文件的链接不算），按规范路径
/// 登记进去过的目录，同一个目录经多个链接到达也只走第一次。
pub fn load_java_files(roots: &[PathBuf], encodings: &SourceEncodings) -> Vec<LoadedFile> {
    load_sources(roots, encodings).0
}

/// 同 [`load_java_files`]，另外给出经链接到达的目录是按哪个路径加载的。
pub fn load_sources(
    roots: &[PathBuf],
    encodings: &SourceEncodings,
) -> (Vec<LoadedFile>, LinkedDirs) {
    let mut walk = walk(roots);
    let mut paths = std::mem::take(&mut walk.files);
    let linked = LinkedDirs::new(walk);
    paths.sort();
    paths.dedup();
    let files = paths
        .into_par_iter()
        .filter_map(|path| {
            let text = read_file(&path, encodings.for_path(&path))?;
            Some(LoadedFile { path, text })
        })
        .collect();
    (files, linked)
}

/// 经链接到达的一个目录。里面的文件只按 `loaded` 下的路径加载一份。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LinkedDir {
    real: PathBuf,
    loaded: PathBuf,
    /// 源码根里同样指向它、但没有走进去的路径
    aliases: Vec<PathBuf>,
}

impl LinkedDir {
    /// 源码根里到达它的所有路径，加载时用的那个在最前。
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(&self.loaded)
            .chain(&self.aliases)
            .map(PathBuf::as_path)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LinkedDirs(Vec<Arc<LinkedDir>>);

impl LinkedDirs {
    fn new(mut walk: Walk) -> LinkedDirs {
        walk.links.sort();
        walk.links.dedup();
        let mut dirs: HashMap<PathBuf, LinkedDir> = HashMap::new();
        for path in walk.links {
            let Ok(real) = std::fs::canonicalize(&path) else {
                continue;
            };
            // 指向文件的链接、隐藏目录里的目标不在 `seen` 里
            let Some(loaded) = walk.seen.get(&real) else {
                continue;
            };
            let loaded = loaded.as_ref().unwrap_or(&real);
            let dir = dirs.entry(real.clone()).or_insert_with(|| LinkedDir {
                loaded: loaded.clone(),
                aliases: Vec::new(),
                real: real.clone(),
            });
            if path != dir.loaded {
                dir.aliases.push(path);
            }
        }
        let mut dirs: Vec<Arc<LinkedDir>> = dirs.into_values().map(Arc::new).collect();
        dirs.sort_by(|a, b| a.loaded.cmp(&b.loaded));
        LinkedDirs(dirs)
    }

    /// 能从不止一个路径到达的目录。
    pub fn shared(&self) -> impl Iterator<Item = &Arc<LinkedDir>> {
        self.0.iter().filter(|dir| !dir.aliases.is_empty())
    }

    /// 磁盘上和 `path` 是同一个文件的路径，以及加载时用的是不是它：源码根里的，最后是规范路径。
    /// `path` 不在经链接到达的目录里时为空。文件可以已经删除。
    pub fn spellings(&self, path: &Path) -> Vec<(PathBuf, bool)> {
        if self.0.is_empty() {
            return Vec::new();
        }
        let real = path.ancestors().skip(1).find_map(|dir| {
            let rest = path.strip_prefix(dir).ok()?;
            Some(std::fs::canonicalize(dir).ok()?.join(rest))
        });
        let Some(real) = real else {
            return Vec::new();
        };
        let within = || self.0.iter().filter(|dir| real.starts_with(&dir.real));
        // 文件按最里层的目录加载时的路径加载
        let Some(innermost) = within().max_by_key(|dir| dir.real.as_os_str().len()) else {
            return Vec::new();
        };
        let mut paths: Vec<(PathBuf, bool)> = Vec::new();
        for dir in within() {
            let rest = real.strip_prefix(&dir.real).unwrap_or(&real);
            let loaded = |path: &Path| Arc::ptr_eq(dir, innermost) && path == dir.loaded;
            paths.extend(dir.paths().map(|path| (path.join(rest), loaded(path))));
        }
        if paths.iter().all(|(path, _)| *path != real) {
            paths.push((real, false));
        }
        paths
    }

    /// `path` 是加载时到达某个目录的路径。
    pub fn contains(&self, path: &Path) -> bool {
        self.0.iter().any(|dir| dir.paths().any(|p| p == path))
    }

    /// 有链接在加载之后被移除，或者改成指向别处。
    pub fn is_stale(&self) -> bool {
        self.0.iter().any(|dir| {
            dir.paths()
                .any(|link| !std::fs::canonicalize(link).is_ok_and(|real| real == dir.real))
        })
    }
}

/// 源码根的规范路径，见 [`walk_into`]。
fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect()
}

/// 目录项是不是要走进去的目录。指向目录的链接也跟，但目标在某个源码根里面时不跟：
/// 那些文件由所在的源码根按自己的路径加载，不能借链接算到别的模块名下（也就没有环）。
fn walk_into(path: &Path, file_type: std::fs::FileType, owned: &[PathBuf]) -> bool {
    if !file_type.is_symlink() {
        return file_type.is_dir();
    }
    std::fs::canonicalize(path)
        .is_ok_and(|target| target.is_dir() && !owned.iter().any(|root| target.starts_with(root)))
}

#[derive(Default)]
struct Walk {
    /// 走进去的目录：规范路径 → 走的路径，和规范路径相同时为 `None`
    seen: HashMap<PathBuf, Option<PathBuf>>,
    /// 遇到的链接，和换了一个路径又遇到的目录
    links: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

fn walk(roots: &[PathBuf]) -> Walk {
    let mut walk = Walk::default();
    let owned = canonical_roots(roots);
    for root in roots {
        collect(root, &owned, &mut walk);
    }
    walk
}

/// 加载 `roots` 时走进去的目录（规范路径），包括经链接到达的。
pub fn source_dirs(roots: &[PathBuf]) -> HashSet<PathBuf> {
    walk(roots).seen.into_keys().collect()
}

fn collect(dir: &Path, owned: &[PathBuf], walk: &mut Walk) {
    // 登记走进去的目录的规范路径：环一定经过链接，链接目标登记后不会二次进入
    if let Ok(target) = std::fs::canonicalize(dir) {
        if let Some(loaded) = walk.seen.get(&target) {
            if loaded.as_ref().unwrap_or(&target) != dir {
                walk.links.push(dir.to_path_buf());
            }
            return;
        }
        let loaded = (target != dir).then(|| dir.to_path_buf());
        walk.seen.insert(target, loaded);
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::debug!("无法读取目录 {}: {err}", dir.display());
            return;
        }
    };
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_symlink() && !name.starts_with('.') {
            walk.links.push(path.clone());
        }
        if walk_into(&path, file_type, owned) {
            if name.starts_with('.') {
                continue;
            }
            collect(&path, owned, walk);
        } else if file_type.is_file() && name.ends_with(".java") {
            walk.files.push(path);
        }
    }
}

/// Spring Boot 的配置文件：`application*.properties` / `.yml` / `.yaml`（`bootstrap*` 同理）。
pub fn is_spring_config(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    (name.starts_with("application") || name.starts_with("bootstrap"))
        && [".properties", ".yml", ".yaml"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Spring Boot 的配置元数据：`META-INF/spring-configuration-metadata.json`
/// （构建时由注解处理器生成）和手写的 `META-INF/additional-spring-configuration-metadata.json`。
pub fn is_spring_metadata(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "spring-configuration-metadata.json" | "additional-spring-configuration-metadata.json"
    ) && path
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|dir| dir == "META-INF")
}

/// 作为资源文件交给分析器的文件：Spring 配置文件和配置元数据。
pub fn is_spring_resource(path: &Path) -> bool {
    is_spring_config(path) || is_spring_metadata(path)
}

/// 构建输出里放配置元数据的目录（Maven、Gradle）。
const METADATA_OUTPUT_DIRS: &[&str] = &[
    "target/classes/META-INF",
    "build/classes/java/main/META-INF",
    "build/resources/main/META-INF",
    "build/tmp/kapt3/classes/main/META-INF",
];

/// 读入各模块资源目录（`src/main/resources`、`src/test/resources`，以及模块根下的 `config/`）
/// 里的 Spring 配置文件和配置元数据，以及构建输出里生成的配置元数据。
pub fn load_spring_configs(module_roots: &[PathBuf]) -> Vec<LoadedFile> {
    let mut paths = Vec::new();
    for root in module_roots {
        for dir in ["src/main/resources", "src/test/resources", "config"] {
            collect_configs(&root.join(dir), 0, &mut paths);
        }
        // 构建输出里只取元数据：复制过去的配置文件和源码里的是同一份
        for dir in METADATA_OUTPUT_DIRS {
            for name in [
                "spring-configuration-metadata.json",
                "additional-spring-configuration-metadata.json",
            ] {
                let path = root.join(dir).join(name);
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|path| {
            let text = read_file_lossy(&path)?;
            Some(LoadedFile { path, text })
        })
        .collect()
}

fn collect_configs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    // 只看资源目录本身和 `config/` 这类浅层子目录
    if depth > 2 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                collect_configs(&path, depth + 1, out);
            }
        } else if file_type.is_file() && is_spring_resource(&path) {
            out.push(path);
        }
    }
}

/// `lombok.config`。
pub fn is_lombok_config(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "lombok.config")
}

/// `.editorconfig`（代码风格，例如 import 的分组顺序）。
pub fn is_editorconfig(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == ".editorconfig")
}

/// 作为资源文件交给分析器的非 Java 文件：Spring 配置、配置元数据、`lombok.config`
/// 和 `.editorconfig`。
pub fn is_resource_file(path: &Path) -> bool {
    is_spring_resource(path) || is_lombok_config(path) || is_editorconfig(path)
}

/// 目录 `dir`（用 `/` 分隔）里的 Lombok 配置文件开头的 `import`，按书写顺序：指向的文件的路径，用 `/`
/// 分隔。在 zip、jar 里的，用了 `~` 或环境变量的，`.properties` 和 YAML 文件，以及 Lombok 也不认的
/// 是 `None`。
/// 第一个配置项之后的 `import` Lombok 不读，这里也不算。
pub fn lombok_config_imports(dir: &str, text: &str) -> Vec<Option<String>> {
    let mut imports = Vec::new();
    for line in text.split(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']) {
        let line = line.trim_matches([' ', '\t']);
        if line.starts_with('#') {
            continue;
        }
        let keyword = |word| {
            line.strip_prefix(word)
                .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace()))
        };
        if let Some(target) = keyword("import") {
            imports.push(resolve_lombok_import(dir, target.trim_start()));
            continue;
        }
        // 不成形的行 Lombok 只给一个警告，后面的 `import` 仍然有效
        let is_entry = match line.split_once('=') {
            Some((key, _)) => !key
                .strip_suffix(['+', '-'])
                .unwrap_or(key)
                .trim_end()
                .contains(char::is_whitespace),
            None => keyword("clear").is_some(),
        };
        if is_entry {
            break;
        }
    }
    imports
}

/// Lombok 把相对路径当作 URI 解析：空格、`%`、`#` 之类的字符不能直接写。绝对路径没有这个限制。
fn resolve_lombok_import(dir: &str, target: &str) -> Option<String> {
    let is_drive = |path: &str| {
        let bytes = path.as_bytes();
        bytes.len() > 1 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    };
    let is_absolute = target.starts_with('/') || is_drive(target);
    let path = target.get(2..).filter(|_| is_drive(target));
    if path.unwrap_or(target).contains([':', '!', '<'])
        || target.starts_with('~')
        // 源文件另有来路；后三种会被当作 Spring 的配置文件
        || [".zip", ".jar", ".java", ".properties", ".yml", ".yaml"].iter().any(|ext| target.ends_with(ext))
        || !is_absolute
            && target.contains(|c: char| {
                c.is_whitespace() || c.is_control() || "%?#[]\"\\>^`{|}".contains(c)
            })
    {
        return None;
    }
    let target = target.replace('\\', "/");
    let mut parts: Vec<&str> = if is_absolute {
        Vec::new()
    } else {
        dir.split('/').collect()
    };
    for (idx, part) in target.split('/').enumerate() {
        match part {
            // 绝对路径的第一段是根（空的或盘符），`..` 不能越过它
            _ if is_absolute && idx == 0 => parts.push(part),
            "" | "." => {}
            ".." if parts.len() > 1 => {
                parts.pop();
            }
            ".." => return None,
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// 配置文件 `path` 导入的文件的路径（见 [`lombok_config_imports`]），认不出来的不算。
pub fn lombok_import_paths(path: &Path, text: &str) -> Vec<PathBuf> {
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let dir = dir.to_string_lossy().replace('\\', "/");
    lombok_config_imports(dir.trim_end_matches('/'), text)
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .collect()
}

/// 按目录生效的配置文件：`lombok.config`（Lombok 从源文件所在目录逐级往上找）和
/// `.editorconfig`（代码风格）。读入各模块根以及它们往上的目录里的（遇到 `.git` 所在的目录
/// 为止），以及源码根下各级目录里的。不在任何模块根下的源码根（`../shared/src`）从它自己往上找。
/// 按路径排序，外层目录的在前。最后是 `lombok.config` 直接或间接导入的其他文件，名字不限。
pub fn load_dir_configs(module_roots: &[PathBuf], source_roots: &[PathBuf]) -> Vec<LoadedFile> {
    const NAMES: [&str; 2] = ["lombok.config", ".editorconfig"];
    // 写了 `..` 的模块根不用：配置按目录的文本对上源文件，源码根的路径里没有 `..`
    let is_plain = |dir: &&PathBuf| !dir.components().any(|part| part == Component::ParentDir);
    let modules = || module_roots.iter().filter(is_plain).map(PathBuf::as_path);
    let known: HashSet<&Path> = modules().collect();
    let sources = source_roots.iter().map(PathBuf::as_path);
    let outside = sources.filter(|dir| !dir.ancestors().any(|dir| known.contains(dir)));
    let starts: Vec<&Path> = modules().chain(outside).collect();
    let mut paths: Vec<PathBuf> = NAMES
        .iter()
        .flat_map(|name| upward_paths(&starts, name))
        .collect();
    let mut seen = HashSet::new();
    let owned = canonical_roots(source_roots);
    for root in source_roots {
        collect_named(root, &NAMES, &owned, &mut seen, &mut paths);
    }
    paths.sort();
    paths.dedup();
    let mut seen: HashSet<PathBuf> = paths.iter().cloned().collect();
    let mut files: Vec<LoadedFile> = Vec::new();
    let mut queue = VecDeque::from(paths);
    while let Some(path) = queue.pop_front() {
        let Some(text) = read_file_lossy(&path) else {
            continue;
        };
        if !is_editorconfig(&path) {
            let imports = lombok_import_paths(&path, &text);
            let imports = imports.into_iter().filter(|path| path.is_file());
            queue.extend(imports.filter(|path| seen.insert(path.clone())));
        }
        files.push(LoadedFile { path, text });
    }
    files
}

/// Lombok 编译 `source_roots` 里的文件时可能读到的所有 `lombok.config` 的文本。比 [`load_dir_configs`]
/// 找得全：一直找到文件系统的根，也认符号链接；路径里有链接时，写出来的和实际的上级目录都算。
/// 目录和文件都按规范路径只读一次。读不了的记成一行认不出来的内容。
/// `loaded` 是已经作为资源文件读入的，不再读：它们改了会更新，这里的不会。
pub fn load_lombok_configs(source_roots: &[PathBuf], loaded: &[PathBuf]) -> Vec<String> {
    /// 登记 `dir` 和它的各级上级目录；登记过的目录，上级也都登记过。
    fn add(dir: &Path, dirs: &mut HashSet<PathBuf>) {
        for dir in dir.ancestors() {
            if !dirs.insert(dir.to_owned()) {
                break;
            }
        }
    }
    fn visit(
        dir: &Path,
        owned: &[PathBuf],
        visited: &mut HashSet<PathBuf>,
        dirs: &mut HashSet<PathBuf>,
    ) {
        let Ok(real) = std::fs::canonicalize(dir) else {
            return;
        };
        add(&real, dirs);
        if !visited.insert(real) {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if entry.file_name().to_string_lossy().starts_with('.')
                || !walk_into(&path, file_type, owned)
            {
                continue;
            }
            visit(&path, owned, visited, dirs);
        }
    }
    let owned = canonical_roots(source_roots);
    let (mut visited, mut dirs) = (HashSet::new(), HashSet::new());
    for root in source_roots {
        visit(root, &owned, &mut visited, &mut dirs);
        for dir in root.ancestors() {
            if let Ok(real) = std::fs::canonicalize(dir) {
                add(&real, &mut dirs);
            }
        }
    }
    let mut paths: Vec<PathBuf> = dirs
        .into_iter()
        .map(|dir| dir.join("lombok.config"))
        .filter(|path| path.is_file())
        .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
        .collect();
    let loaded = canonical_roots(loaded);
    paths.retain(|path| !loaded.contains(path));
    paths.sort();
    paths.dedup();
    paths
        .iter()
        .map(|path| read_file_lossy(path).unwrap_or_else(|| "?".to_owned()))
        .collect()
}

/// 目录下（递归，跳过隐藏目录）所有叫 `name` 的文件。跟 [`collect`] 一样跟随目录
/// 符号链接，按规范路径避免环和重复；链接本身就是文件的（符号链接的 `lombok.config`）不跟。
fn collect_named(
    dir: &Path,
    names: &[&str],
    owned: &[PathBuf],
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if let Ok(target) = std::fs::canonicalize(dir) {
        if !seen.insert(target) {
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let file_name = entry.file_name();
        if walk_into(&entry.path(), file_type, owned) {
            if !file_name.to_string_lossy().starts_with('.') {
                collect_named(&entry.path(), names, owned, seen, out);
            }
        } else if file_type.is_file() && names.iter().any(|name| file_name == *name) {
            out.push(entry.path());
        }
    }
}

fn upward_paths(starts: &[&Path], name: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for root in starts {
        for dir in root.ancestors().take(8) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                paths.push(candidate);
            }
            if dir.join(".git").exists() {
                break;
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_root_index_selects_like_the_scan() {
        let roots = [
            ("/w/a/src", false),
            ("/w/a", true),
            ("/w/a/src/gen", false),
            ("/w/a/src/gen", true),
            ("/w/a/src/gen", true),
            ("/w/b/src", false),
            ("/w/b/src", false),
            ("/w/b/src/deep/", false),
            ("/", false),
        ];
        let candidates = || {
            let numbered = roots.iter().enumerate();
            numbered.map(|(i, (root, internal))| (Path::new(root), *internal, i))
        };
        let index =
            SourceRootIndex::new(candidates().map(|(root, inner, i)| (root.into(), inner, i)));
        for path in [
            "/w/a/src/A.java",
            "/w/a/src/gen/p/A.java",
            "/w/a/src/generated/A.java",
            "/w/b/src/deep/A.java",
            "/w/b/src/./deep/A.java",
            "/w/b/src",
            "/other/A.java",
            "relative/A.java",
        ] {
            let path = Path::new(path);
            let expected = select_source_root(path, candidates());
            assert_eq!(index.get(path).copied(), expected, "{path:?}");
            let root = expected.map(|i| Path::new(roots[i].0));
            assert_eq!(index.find(path).map(|(root, _)| root), root, "{path:?}");
        }
    }

    #[test]
    fn lombok_imports_resolve_like_uris() {
        for (target, expected) in [
            ("other.config", Some("/w/app/other.config")),
            ("./a/../b", Some("/w/app/b")),
            ("../../top.config  ", Some("/top.config")),
            ("../../../above", None),
            ("/abs/with space.config", Some("/abs/with space.config")),
            ("with space.config", None),
            ("with%20space.config", None),
            ("shared.config # note", None),
            ("..\\shared.config", None),
            ("C:\\x\\shared.config", Some("C:/x/shared.config")),
            ("~/shared.config", None),
            ("<HOME>/shared.config", None),
            ("rules.jar", None),
            ("rules.zip!base.config", None),
            ("Main.java", None),
            ("lombok.properties", None),
        ] {
            assert_eq!(
                lombok_config_imports("/w/app", &format!("import {target}\n")),
                [expected.map(str::to_owned)],
                "{target}"
            );
        }
        assert_eq!(
            lombok_config_imports("C:/w", "import ../x\rimport ../../x"),
            [Some("C:/x".to_owned()), None]
        );
        assert_eq!(
            lombok_config_imports("", "import x.config"),
            [Some("/x.config".to_owned())]
        );
        // 第一个配置项之后的不算；注释和不成形的行不是配置项
        for (text, count) in [
            ("# note\n\n\timport a\r\nnot an entry\nimport\tb", 2),
            ("importa\nimport\u{a0}a\nimport a", 1),
            ("unknown.key = x\nimport a", 0),
            ("lombok.accessors.prefix += m\nimport a", 0),
            ("clear lombok.accessors.chain\nimport a", 0),
        ] {
            assert_eq!(lombok_config_imports("/w", text).len(), count, "{text}");
        }
    }

    #[test]
    fn imported_lombok_configs_are_loaded_once() {
        let dir = TempDir::new("lombok-imports");
        let module = dir.0.join("app");
        std::fs::create_dir_all(&module).unwrap();
        for (path, text) in [
            (
                "app/lombok.config",
                "import ../shared.settings\nimport missing.config\n",
            ),
            ("app/.editorconfig", "import ../unrelated\n"),
            (
                "shared.settings",
                "import nested\nimport app/lombok.config\n",
            ),
            ("nested", "import shared.settings\n"),
            ("unrelated", ""),
        ] {
            std::fs::write(dir.0.join(path), text).unwrap();
        }
        std::fs::create_dir(module.join(".git")).unwrap();
        let names: Vec<_> = load_dir_configs(&[module], &[])
            .iter()
            .map(|file| {
                file.path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            [
                ".editorconfig",
                "lombok.config",
                "shared.settings",
                "nested"
            ]
        );
    }

    #[test]
    fn lombok_configs_are_found_where_lombok_looks() {
        let dir = TempDir::new("lombok-configs");
        let module = dir.0.join("repo/a/b/c/d/e/f/g/h/i");
        let source = module.join("src/main/java");
        std::fs::create_dir_all(source.join("p")).unwrap();
        std::fs::create_dir_all(dir.0.join("repo/.git")).unwrap();
        std::fs::write(dir.0.join("lombok.config"), "far").unwrap();
        std::fs::write(module.join("src/main/lombok.config"), "between").unwrap();
        let (modules, sources) = (std::slice::from_ref(&module), std::slice::from_ref(&source));
        let load = |loaded: &[PathBuf]| -> Vec<String> {
            load_lombok_configs(sources, loaded)
                .into_iter()
                .filter(|text| ["far", "between", "linked", "beside"].contains(&text.as_str()))
                .collect()
        };
        assert_eq!(load(&[]), ["far", "between"]);
        // 作为资源文件读入的不重复读：它改了以后这里的文本就过时了
        std::fs::write(source.join("p/lombok.config"), "beside").unwrap();
        let loaded: Vec<PathBuf> = load_dir_configs(modules, sources)
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(load(&loaded), ["far", "between"]);
        std::fs::remove_file(source.join("p/lombok.config")).unwrap();
        // 作为资源文件读入的不变：它们会影响 getter 等成员
        assert!(load_dir_configs(modules, sources)
            .iter()
            .all(|file| !file.path.starts_with(&dir.0)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::write(dir.0.join("shared"), "linked").unwrap();
            symlink(dir.0.join("shared"), source.join("p/lombok.config")).unwrap();
            std::fs::create_dir_all(dir.0.join("other/q")).unwrap();
            std::fs::write(dir.0.join("other/lombok.config"), "beside").unwrap();
            symlink(dir.0.join("other/q"), source.join("q")).unwrap();
            // 环
            symlink(&module, source.join("loop")).unwrap();
            // 指向同一棵树的不同层：每个文件只读一次
            symlink(dir.0.join("other"), source.join("r")).unwrap();
            symlink(dir.0.join("shared"), dir.0.join("other/q/lombok.config")).unwrap();
            let mut found = load(&[]);
            found.sort();
            assert_eq!(found, ["beside", "between", "far", "linked"]);
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("ja-vfs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SOURCE: &str = "// 中文注释\nclass A { String s = \"你好\"; }\n";

    #[test]
    fn files_are_decoded_with_the_encoding_of_their_source_root() {
        let dir = TempDir::new("encoding");
        let gbk_root = dir.0.join("gbk/src/main/java");
        let plain_root = dir.0.join("plain/src/main/java");
        std::fs::create_dir_all(&gbk_root).unwrap();
        std::fs::create_dir_all(&plain_root).unwrap();
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(SOURCE);
        assert!(std::str::from_utf8(&gbk_bytes).is_err());
        std::fs::write(gbk_root.join("A.java"), &gbk_bytes).unwrap();
        // 声明了 GBK 的模块里按 UTF-8 存的文件
        std::fs::write(gbk_root.join("B.java"), SOURCE).unwrap();
        // 没有声明编码的模块里的 GBK 文件：按 UTF-8 读，非法字节变成替换字符
        std::fs::write(plain_root.join("C.java"), &gbk_bytes).unwrap();

        let encodings = SourceEncodings::new([
            (gbk_root.clone(), true, Some("GBK")),
            (plain_root.clone(), true, None),
        ]);
        let files = load_java_files(&[gbk_root, plain_root], &encodings);
        let text = |name: &str| {
            files
                .iter()
                .find(|f| f.path.file_name().is_some_and(|n| n == name))
                .map(|f| f.text.as_str())
                .unwrap()
        };
        assert_eq!(text("A.java"), SOURCE);
        assert_eq!(text("B.java"), SOURCE);
        assert!(text("C.java").contains('\u{FFFD}'));
    }

    #[test]
    fn utf16_ascii_source_is_not_mistaken_for_utf8() {
        let ascii = "package app;\npublic class Entity {}\n";
        for (encoding, little_endian) in [
            (encoding_rs::UTF_16LE, true),
            (encoding_rs::UTF_16BE, false),
        ] {
            let bytes: Vec<u8> = ascii
                .encode_utf16()
                .flat_map(|unit| {
                    if little_endian {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    }
                })
                .collect();
            // NUL bytes are legal UTF-8, despite the data being UTF-16.
            assert!(std::str::from_utf8(&bytes).is_ok());
            assert_eq!(decode(bytes.clone(), Some(encoding)), ascii);
            let mut bom = if little_endian {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            bom.extend(bytes);
            assert_eq!(decode(bom, Some(encoding)), ascii);
        }
    }

    #[test]
    fn java_utf16_defaults_to_big_endian_and_honors_bom() {
        let encoding = encoding_for_label("UTF-16").unwrap();
        assert_eq!(encoding, encoding_rs::UTF_16BE);
        assert_eq!(decode(vec![0, b'A', 0, b'B'], Some(encoding)), "AB");
        assert_eq!(
            decode(vec![0xff, 0xfe, b'A', 0, b'B', 0], Some(encoding)),
            "AB"
        );
    }

    /// 建一个指向 `target` 的目录符号链接。Windows 上先试真符号链接（要开发者模式或
    /// 管理员权限），不行就用不需要特权的目录联接；`cmd` 的 mklink 不认带正斜杠的
    /// 混合分隔符路径，统一换成反斜杠。建不出来时返回 `false`。
    #[allow(clippy::needless_return)]
    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            let native = |path: &Path| PathBuf::from(path.to_string_lossy().replace('/', "\\"));
            let target = native(target);
            let link = native(link);
            if std::os::windows::fs::symlink_dir(&target, &link).is_ok() {
                return true;
            }
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    /// 源码根里经过符号链接目录能到达的 `.java` 文件也要加载。
    /// 链接建不出来时直接返回，别的平台照常跑。
    #[test]
    fn java_files_under_symlinked_directories_are_loaded() {
        let dir = TempDir::new("symlink");
        let root = dir.0.join("app/src/main/java");
        let shared = dir.0.join("shared/b");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(root.join("a/A.java"), SOURCE).unwrap();
        std::fs::write(shared.join("B.java"), SOURCE).unwrap();
        let link = root.join("b");
        if !link_dir(&shared, &link) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[root], &SourceEncodings::default());
        let mut names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        names.sort();
        assert_eq!(names, ["A.java", "B.java"]);
    }

    /// 几个源码根各有一个指向同一目录的链接：文件只加载一份，其余的路径记下来。
    #[test]
    fn a_directory_linked_from_several_roots_is_loaded_once() {
        let dir = TempDir::new("symlink-shared");
        let shared = dir.0.join("shared");
        std::fs::create_dir_all(shared.join("util")).unwrap();
        std::fs::write(shared.join("util/B.java"), SOURCE).unwrap();
        // a 只链接里层目录；共享目录里还有一个指回自己的链接
        let roots = ["a", "b", "c"].map(|module| dir.0.join(module).join("src"));
        let targets = [shared.join("util"), shared.clone(), shared.clone()];
        let mut linked = link_dir(&shared, &shared.join("self"));
        for (root, target) in roots.iter().zip(&targets) {
            std::fs::create_dir_all(root).unwrap();
            linked &= link_dir(target, &root.join("s"));
        }
        if !linked {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let (files, linked) = load_sources(&roots, &SourceEncodings::default());
        let paths: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
        let loaded = roots[0].join("s/B.java");
        assert_eq!(paths, [loaded.as_path()]);
        let spellings = [
            loaded,
            roots[1].join("s/util/B.java"),
            roots[2].join("s/util/B.java"),
            shared.canonicalize().unwrap().join("util/B.java"),
        ];
        for path in &spellings {
            let found = linked.spellings(path);
            let expected = spellings.iter().zip([true, false, false, false]);
            assert!(
                expected
                    .clone()
                    .all(|(p, l)| found.contains(&(p.clone(), l))),
                "{found:?}"
            );
        }
        // 已删除的文件也认得出来
        let gone = linked.spellings(&roots[2].join("s/util/gone/Gone.java"));
        assert!(gone.contains(&(roots[0].join("s/gone/Gone.java"), true)));
        assert!(linked.spellings(&roots[1].join("Own.java")).is_empty());

        assert!(!linked.is_stale());
        std::fs::rename(roots[1].join("s"), roots[1].join("t")).unwrap();
        assert!(linked.is_stale());
    }

    /// 链接指回源码根自己（环）时不能死循环，根下的文件照常加载。
    #[test]
    fn a_symlink_back_to_the_source_root_terminates() {
        let dir = TempDir::new("symlink-cycle");
        let root = dir.0.join("app/src/main/java");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("A.java"), SOURCE).unwrap();
        let link = root.join("self");
        if !link_dir(&root, &link) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[root], &SourceEncodings::default());
        let names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, ["A.java"]);
    }

    /// 同一个目录经两个链接都能到达时只加载一份。
    #[test]
    fn a_directory_reached_through_two_links_is_loaded_once() {
        let dir = TempDir::new("symlink-alias");
        let root = dir.0.join("app/src/main/java");
        let shared = dir.0.join("shared/b");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(root.join("A.java"), SOURCE).unwrap();
        std::fs::write(shared.join("B.java"), SOURCE).unwrap();
        if !link_dir(&shared, &root.join("b1")) || !link_dir(&shared, &root.join("b2")) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[root], &SourceEncodings::default());
        let mut names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        names.sort();
        assert_eq!(names, ["A.java", "B.java"]);
    }

    /// 链接指向另一个源码根里面时不跟：文件按那个源码根自己的路径加载，和遍历顺序无关。
    #[test]
    fn a_symlink_into_another_source_root_is_not_followed() {
        let dir = TempDir::new("symlink-other-root");
        let first = dir.0.join("a/src/main/java");
        let second = dir.0.join("b/src/main/java");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(second.join("b")).unwrap();
        std::fs::write(second.join("b/B.java"), SOURCE).unwrap();
        if !link_dir(&second.join("b"), &first.join("b")) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[first, second.clone()], &SourceEncodings::default());
        let paths: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [second.join("b/B.java").as_path()]);
    }

    /// 链接进去的目录里的 `lombok.config` 也要收集到。
    #[test]
    fn dir_configs_inside_symlinked_directories_are_collected() {
        let dir = TempDir::new("symlink-config");
        let root = dir.0.join("app/src/main/java");
        let shared = dir.0.join("shared/pkg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            shared.join("lombok.config"),
            "lombok.accessors.chain = true\n",
        )
        .unwrap();
        if !link_dir(&shared, &root.join("linked")) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let configs = load_dir_configs(&[], &[root]);
        let names: Vec<&str> = configs
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, ["lombok.config"]);
    }

    #[test]
    fn deepest_source_root_decides_the_encoding() {
        let encodings = SourceEncodings::new([
            (PathBuf::from("/p/src"), true, Some("GBK")),
            (PathBuf::from("/p/src/generated"), true, None),
            (PathBuf::from("/q/src"), true, Some("not-an-encoding")),
        ]);
        let gbk = Some(encoding_rs::GBK);
        assert_eq!(encodings.for_path(Path::new("/p/src/A.java")), gbk);
        assert_eq!(
            encodings.for_path(Path::new("/p/src/generated/A.java")),
            None
        );
        assert_eq!(encodings.for_path(Path::new("/q/src/A.java")), None);
        assert_eq!(encodings.for_path(Path::new("/r/A.java")), None);
    }

    #[test]
    fn fallback_encoding_applies_only_where_nothing_is_declared() {
        let encodings = SourceEncodings::new([
            (PathBuf::from("/p/src"), true, Some("GBK")),
            (PathBuf::from("/p/src/generated"), true, None),
            (PathBuf::from("/q/src"), true, Some("not-an-encoding")),
        ])
        .with_fallback(Some(encoding_rs::SHIFT_JIS));
        let gbk = Some(encoding_rs::GBK);
        let shift_jis = Some(encoding_rs::SHIFT_JIS);
        // 已声明的仍优先
        assert_eq!(encodings.for_path(Path::new("/p/src/A.java")), gbk);
        // 没声明的根按 fallback 读
        assert_eq!(
            encodings.for_path(Path::new("/p/src/generated/A.java")),
            shift_jis
        );
        // 认不出的编码名当作没声明，也走 fallback
        assert_eq!(encodings.for_path(Path::new("/q/src/A.java")), shift_jis);
        // 不在任何源码根下时仍为 None，不走 fallback
        assert_eq!(encodings.for_path(Path::new("/r/A.java")), None);
    }

    #[test]
    fn java_encoding_names_are_recognized() {
        assert_eq!(encoding_for_label("UTF-8"), Some(encoding_rs::UTF_8));
        assert_eq!(encoding_for_label("utf8"), Some(encoding_rs::UTF_8));
        assert_eq!(encoding_for_label("gb2312"), Some(encoding_rs::GBK));
        assert_eq!(encoding_for_label("MS936"), Some(encoding_rs::GBK));
        assert_eq!(encoding_for_label("GB18030"), Some(encoding_rs::GB18030));
        assert_eq!(
            encoding_for_label("Cp1252"),
            Some(encoding_rs::WINDOWS_1252)
        );
        assert_eq!(
            encoding_for_label("ISO-8859-1"),
            Some(encoding_rs::WINDOWS_1252)
        );
        assert_eq!(encoding_for_label("nonsense"), None);
    }
}
