//! 把依赖库 / JDK 里的类"物化"成磁盘上可以打开的 `.java` 文件。
//!
//! 有源码包（sources jar、JDK 的 `src.zip`）时从里面解压对应的文件；
//! 没有时写一份按签名生成的桩代码。结果放在缓存目录下，按容器路径和修改时间分目录，
//! 因此 jar 更新后不会读到旧文件；桩代码还按生成器的版本分目录，生成规则变了之后会重新生成。
//! 每个目录里的 `.origin.json` 记着这些文件来自哪个 jar / 源码包（见 [`LibraryFiles::origin`]），
//! 编辑器重启后恢复的标签页也能查到来源。

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
};

use ide::Analysis;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// 缓存目录（`src/<hash>`、`stubs/<hash>`）里记来源的文件。
const ORIGIN_FILE: &str = ".origin.json";

/// 一个缓存目录里的文件的来源。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirOrigin {
    /// 类所在的 jar / JDK 镜像 / 类目录
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary: Option<PathBuf>,
    /// 源码包（sources jar、JDK 的 `src.zip`）；桩代码目录在源码包下载好、桩被换成源码后才有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<PathBuf>,
    /// 写下记录时 `binary` 的指纹（见 [`fingerprint`]）：jar 在原路径被换掉后对不上
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary_fingerprint: Option<String>,
}

impl DirOrigin {
    fn new(binary: Option<&Path>, sources: Option<PathBuf>) -> DirOrigin {
        DirOrigin {
            binary: binary.map(Path::to_path_buf),
            sources,
            binary_fingerprint: binary.map(fingerprint),
        }
    }
}

/// 物化出来的文件的来源：归档和其中的条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceOrigin {
    /// 文件内容所在的归档：源码包，没有源码时是类所在的 jar（或类目录）
    pub archive: PathBuf,
    /// 归档里的条目，例如 `java.base/java/util/ArrayList.java`、`org/demo/Bar.class`
    pub entry: String,
    /// `archive` 是源码包时，对应的二进制 jar
    pub binary_archive: Option<PathBuf>,
    /// 文件是生成的桩代码
    pub decompiled: bool,
}

#[derive(PartialEq, Eq, Hash)]
struct MaterializeKey {
    outermost: String,
    container: Option<PathBuf>,
    decompile: bool,
}

pub struct LibraryFiles {
    cache_dir: PathBuf,
    /// (最外层类的二进制名, 容器路径, 是否反编译方法体) → 物化后的路径（`None` 表示确认无法物化）
    materialized: Mutex<FxHashMap<MaterializeKey, Option<PathBuf>>>,
    /// 物化后的源文件路径 → 来源容器路径（jar），供 `file_kind` 在打开文件时关联回容器。
    /// 磁盘文件对应的来源 jar 不会因工程重新导入而改变，因此 `clear` 不清空它。
    path_containers: Mutex<FxHashMap<PathBuf, PathBuf>>,
    /// 等着下载源码包的 jar，以及请求过的全部 jar（每个 jar 只请求一次）
    wanted_sources: Mutex<(Vec<PathBuf>, rustc_hash::FxHashSet<PathBuf>)>,
    /// 磁盘上不在工程里、也不在类路径上的单个 class 文件：最外层类的二进制名 → 文件路径。
    /// `classFile` 请求用 `archive` 读到一个这样的文件后就记下来，
    /// 之后只给了 `binaryName` 的同一个类也能找到它（见 [`LibraryFiles::materialize_loose`]）。
    loose_classes: Mutex<FxHashMap<String, PathBuf>>,
}

/// 桩代码的格式版本：生成规则（`ide::class_stub`）有变化时加一，让旧的缓存文件失效。
const STUB_FORMAT: u32 = 4;

fn fingerprint(path: &Path) -> String {
    fingerprint_salted(path, "")
}

/// 桩代码的目录：除了容器本身，还取决于生成器的版本和是否反编译方法体。
fn stub_fingerprint(container: &Path, decompile: bool) -> String {
    let mode = if decompile {
        "decompiled"
    } else {
        "signatures"
    };
    fingerprint_salted(
        container,
        &format!("{}-{STUB_FORMAT}-{mode}", env!("CARGO_PKG_VERSION")),
    )
}

fn fingerprint_salted(path: &Path, salt: &str) -> String {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    salt.hash(&mut hasher);
    if let Ok(meta) = fs::metadata(path) {
        meta.len().hash(&mut hasher);
        if let Ok(modified) = meta.modified() {
            modified.hash(&mut hasher);
        }
    }
    format!("{:016x}", hasher.finish())
}

/// 源码包里 `entry`（例如 `java/util/List.java`）的条目名。
/// JDK 9+ 的 `src.zip` 多一层模块目录（`java.base/java/util/List.java`），按后缀匹配。
fn find_source_entry<R: Read + std::io::Seek>(
    archive: &zip::ZipArchive<R>,
    entry: &str,
) -> Option<String> {
    let suffix = format!("/{entry}");
    archive
        .file_names()
        .find(|name| *name == entry || name.ends_with(&suffix))
        .map(str::to_owned)
}

fn source_entry_name(archive_path: &Path, entry: &str) -> Option<String> {
    let archive = zip::ZipArchive::new(fs::File::open(archive_path).ok()?).ok()?;
    find_source_entry(&archive, entry)
}

/// 从源码包里读出 `entry`，条目名的匹配见 [`find_source_entry`]。
fn read_source_entry(archive_path: &Path, entry: &str) -> Option<String> {
    let file = fs::File::open(archive_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let name = find_source_entry(&archive, entry)?;
    let mut text = String::new();
    let mut zip_file = archive.by_name(&name).ok()?;
    let mut bytes = Vec::new();
    zip_file.read_to_end(&mut bytes).ok()?;
    text.push_str(&String::from_utf8_lossy(&bytes));
    Some(text)
}

impl LibraryFiles {
    pub fn new() -> LibraryFiles {
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("java-analyzer")
            .join("sources");
        LibraryFiles {
            cache_dir,
            materialized: Mutex::new(FxHashMap::default()),
            path_containers: Mutex::new(FxHashMap::default()),
            wanted_sources: Mutex::default(),
            loose_classes: Mutex::default(),
        }
    }

    /// 类所在的 jar 没有源码包时，记下来等后台下载。
    pub fn want_sources(
        &self,
        analysis: &Analysis,
        binary_name: &str,
        container: Option<u32>,
    ) -> anyhow::Result<()> {
        let Some(info) = analysis.library_class_info(binary_name, container)? else {
            return Ok(());
        };
        let Some(jar) = info
            .container
            .filter(|c| info.sources.is_none() && c.is_file())
        else {
            return Ok(());
        };
        let mut wanted = self
            .wanted_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if wanted.1.insert(jar.clone()) {
            wanted.0.push(jar);
        }
        Ok(())
    }

    /// 取出等着下载源码包的 jar。
    pub fn take_wanted_sources(&self) -> Vec<PathBuf> {
        std::mem::take(
            &mut self
                .wanted_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .0,
        )
    }

    /// 源码包下载好之后，把这个 jar 已经生成的桩文件就地换成真正的源码
    /// （编辑器里开着的桩文件会随之刷新）。返回改写了的文件。
    pub fn replace_stubs(&self, jar: &Path, sources: &Path) -> Vec<PathBuf> {
        let mut replaced = Vec::new();
        // 两种桩（反编译的、只有签名的）都可能被打开过
        for decompile in [true, false] {
            let dir = self
                .cache_dir
                .join("stubs")
                .join(stub_fingerprint(jar, decompile));
            let before = replaced.len();
            replace_stubs_in(&dir, sources, &mut replaced);
            if replaced.len() > before {
                write_origin(
                    &dir,
                    &DirOrigin::new(Some(jar), Some(sources.to_path_buf())),
                );
            }
        }
        replaced
    }

    /// 路径是否是物化出来的库源码文件。
    pub fn is_library_path(&self, path: &Path) -> bool {
        path.starts_with(&self.cache_dir)
    }

    /// 物化后的库源码文件对应的来源容器路径（jar）。
    pub fn container_of(&self, path: &Path) -> Option<PathBuf> {
        self.path_containers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
    }

    /// 物化出来的文件所在的缓存目录、种类（`src` / `stubs`）和目录里的条目名。
    fn cache_entry(&self, path: &Path) -> Option<(PathBuf, String, String)> {
        let relative = path.strip_prefix(&self.cache_dir).ok()?;
        let mut parts = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy());
        let kind = parts.next()?.into_owned();
        let hash = parts.next()?;
        let entry = parts.collect::<Vec<_>>().join("/");
        if !matches!(kind.as_str(), "src" | "stubs") || !entry.ends_with(".java") {
            return None;
        }
        Some((self.cache_dir.join(&kind).join(hash.as_ref()), kind, entry))
    }

    /// `.origin.json` 记下的类所在的 jar，以及文件对应的类（例如 `api/Same`）。
    /// 只读这个文件、不打开源码包，打开每个库文件时都可以调用。`sources_of` 给出工程现在给 jar 配的源码包。
    ///
    /// 只有目录正好是现在物化这个 jar 的类会用的那个、而且是为 jar 的当前版本写的，才返回记录：
    /// 否则里面是 jar 或源码包换掉之前的旧内容，或者是上次手动挂的另一个源码包。
    pub fn recorded_class(
        &self,
        path: &Path,
        sources_of: impl FnOnce(&Path) -> Option<PathBuf>,
    ) -> Option<(PathBuf, String)> {
        let (dir, kind, entry) = self.cache_entry(path)?;
        let origin = read_origin(&dir)?;
        let jar = origin.binary?;
        let hash = dir.file_name()?;
        let current = if kind == "stubs" {
            [true, false]
                .into_iter()
                .any(|decompile| hash == stub_fingerprint(&jar, decompile).as_str())
        } else {
            origin.binary_fingerprint.as_deref() == Some(fingerprint(&jar).as_str())
                && sources_of(&jar).is_some_and(|sources| hash == fingerprint(&sources).as_str())
        };
        if !current {
            return None;
        }
        Some((jar, entry.strip_suffix(".java")?.to_owned()))
    }

    /// 物化出来的文件来自哪个归档的哪个条目；不是物化出来的文件、或者查不到来源时为 `None`。
    pub fn origin(&self, path: &Path) -> Option<SourceOrigin> {
        let (dir, kind, entry) = self.cache_entry(path)?;
        let origin = read_origin(&dir).or_else(|| {
            // 这个版本之前生成、还没重新物化过的目录：只知道本次运行里记下的 jar
            Some(DirOrigin {
                binary: Some(self.container_of(path)?),
                ..DirOrigin::default()
            })
        })?;
        if let Some(sources) = &origin.sources {
            if let Some(name) = source_entry_name(sources, &entry) {
                return Some(SourceOrigin {
                    archive: sources.clone(),
                    entry: name,
                    binary_archive: origin.binary,
                    decompiled: false,
                });
            }
        }
        Some(SourceOrigin {
            archive: origin.binary?,
            entry: format!("{}.class", entry.strip_suffix(".java")?),
            binary_archive: None,
            decompiled: kind == "stubs",
        })
    }

    /// 之前从磁盘上读到过的单个 class 文件（不在工程里、也不在类路径上）：
    /// 最外层类的二进制名 → 文件路径；没读到过时为 `None`。
    pub fn loose_class_file(&self, binary_name: &str) -> Option<PathBuf> {
        let outermost = outermost_name(binary_name);
        self.loose_classes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(outermost)
            .cloned()
    }

    /// 把磁盘上的单个 class 文件（不在工程里、也不在类路径上，比如桌面上的）物化成可以打开的
    /// `.java` 文件：反编译（或 `decompile` 关掉时生成签名桩），和依赖里没有源码包的类一致。
    ///
    /// 顺带记下文件位置，之后只给 `binaryName` 的同一个类也能找到。
    pub fn materialize_loose(
        &self,
        class_file: &Path,
        decompile: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Ok(bytes) = fs::read(class_file) else {
            return Ok(None);
        };
        let Ok(header) = classfile::parse_header(&bytes) else {
            return Ok(None);
        };
        let outermost = outermost_name(&header.name).to_owned();
        self.loose_classes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(outermost.clone(), class_file.to_path_buf());

        let dir = self
            .cache_dir
            .join("stubs")
            .join(stub_fingerprint(class_file, decompile));
        let entry = format!("{outermost}.java");
        let mut target = dir.clone();
        for part in entry.split('/') {
            target.push(part);
        }
        if target.is_file() {
            return Ok(Some(target));
        }
        let env = LooseClassEnv {
            dir: class_file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            decompile,
        };
        let mut stats = decompiler::DecompileStats::default();
        let Ok(text) = decompiler::decompile_class_text(&bytes, &env, &mut stats) else {
            return Ok(None);
        };
        if !write_file(&target, &text) {
            return Ok(None);
        }
        write_origin(&dir, &DirOrigin::new(Some(class_file), None));
        Ok(Some(target))
    }

    /// 工程重新导入后类路径可能变了，之前的结论作废。
    pub fn clear(&self) {
        self.materialized
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 返回包含 `binary_name` 的源文件路径。没有源码时生成桩代码，`decompile` 决定方法体是否反编译。
    pub fn materialize(
        &self,
        analysis: &Analysis,
        binary_name: &str,
        container: Option<u32>,
        decompile: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(info) = analysis.library_class_info(binary_name, container)? else {
            return Ok(None);
        };
        let key = MaterializeKey {
            outermost: info.outermost.clone(),
            container: info.container.clone(),
            decompile,
        };
        if let Some(cached) = self
            .materialized
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(cached.clone());
        }

        let entry = format!("{}.java", info.outermost);
        let join_entry = |mut base: PathBuf| {
            for part in entry.split('/') {
                base.push(part);
            }
            base
        };
        let mut result = None;

        if let Some(sources) = &info.sources {
            let dir = self.cache_dir.join("src").join(fingerprint(sources));
            let target = join_entry(dir.clone());
            if target.is_file() {
                result = Some(target);
            } else if let Some(text) = read_source_entry(sources, &entry) {
                if write_file(&target, &text) {
                    result = Some(target);
                }
            }
            if result.is_some() {
                write_origin(
                    &dir,
                    &DirOrigin::new(info.container.as_deref(), Some(sources.clone())),
                );
            }
        }
        if result.is_none() {
            let jar = info.container.as_deref().unwrap_or(Path::new("unknown"));
            let dir = self
                .cache_dir
                .join("stubs")
                .join(stub_fingerprint(jar, decompile));
            let target = join_entry(dir.clone());
            if target.is_file() {
                result = Some(target);
            } else if let Some(text) = analysis.class_stub(binary_name, container, decompile)? {
                if write_file(&target, &text) {
                    result = Some(target);
                }
            }
            if result.is_some() && info.container.is_some() {
                // 桩被换成源码之后目录里记着源码包，不要覆盖掉
                let origin = read_origin(&dir).unwrap_or_default();
                write_origin(
                    &dir,
                    &DirOrigin::new(info.container.as_deref(), origin.sources),
                );
            }
        }

        if let (Some(path), Some(jar)) = (&result, &info.container) {
            self.path_containers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.clone(), jar.clone());
        }
        self.materialized
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        Ok(result)
    }
}

/// 把 `dir` 下的桩文件换成源码包里的同名文件。
fn replace_stubs_in(dir: &Path, sources: &Path, replaced: &mut Vec<PathBuf>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(relative) = path.strip_prefix(dir).ok().and_then(|r| r.to_str()) else {
                continue;
            };
            let entry_name = relative.replace(std::path::MAIN_SEPARATOR, "/");
            if let Some(text) = read_source_entry(sources, &entry_name) {
                if write_file(&path, &text) {
                    replaced.push(path);
                }
            }
        }
    }
}

fn read_origin(dir: &Path) -> Option<DirOrigin> {
    serde_json::from_str(&fs::read_to_string(dir.join(ORIGIN_FILE)).ok()?).ok()
}

/// 记下目录里的文件的来源；内容没变时不重写。
fn write_origin(dir: &Path, origin: &DirOrigin) {
    if read_origin(dir).as_ref() == Some(origin) {
        return;
    }
    if let Ok(text) = serde_json::to_string(origin) {
        write_file(&dir.join(ORIGIN_FILE), &text);
    }
}

fn write_file(path: &Path, text: &str) -> bool {
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    match fs::write(path, text) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("无法写入 {}: {err}", path.display());
            false
        }
    }
}

/// 最外层类的二进制名：`com/example/Tool$Helper` → `com/example/Tool`。
fn outermost_name(binary_name: &str) -> &str {
    let simple_start = binary_name.rfind('/').map_or(0, |i| i + 1);
    match binary_name[simple_start..].find('$') {
        Some(idx) => &binary_name[..simple_start + idx],
        None => binary_name,
    }
}

/// 单个 class 文件所在的目录当作类路径：嵌套类、匿名类从同目录的同名文件读，
/// 其他类型查不到（引用它们时按全限定名写出）。
struct LooseClassEnv {
    dir: PathBuf,
    decompile: bool,
}

impl LooseClassEnv {
    /// `com/example/Tool$Helper` → 目录下的 `com/example/Tool$Helper.class`。
    fn class_file(&self, binary_name: &str) -> Option<PathBuf> {
        let mut path = self.dir.clone();
        for part in binary_name.split('/') {
            path.push(part);
        }
        path.set_extension("class");
        path.is_file().then_some(path)
    }
}

impl decompiler::ClassEnv for LooseClassEnv {
    fn class_bytes(&self, binary_name: &str) -> Option<Vec<u8>> {
        fs::read(self.class_file(binary_name)?).ok()
    }

    fn class_exists(&self, binary_name: &str) -> bool {
        self.class_file(binary_name).is_some()
    }

    fn decompile_bodies(&self) -> bool {
        self.decompile
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_directory_depends_on_generator_version() {
        let jar = Path::new("/nonexistent/lib.jar");
        assert_ne!(fingerprint(jar), stub_fingerprint(jar, true));
        assert_eq!(stub_fingerprint(jar, true), stub_fingerprint(jar, true));
        assert_ne!(stub_fingerprint(jar, true), stub_fingerprint(jar, false));
    }
}
