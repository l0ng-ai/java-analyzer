//! 容器索引的磁盘缓存。
//!
//! 缓存键 = 容器路径 + 文件的标记（[`FileStamp`]）+ 变体 + 格式版本。任何一项变化都会得到不同的
//! 缓存文件名，旧文件自然失效。读缓存失败（损坏、版本不符）时静默回退到重新索引。
//! 从校验过的归档直接构造摘要，避免反序列化成临时的 String 和 Vec。

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::Path,
    time::SystemTime,
};

use crate::{index_container, ClassContainer, ContainerIndex};
#[cfg(feature = "disk-cache")]
use {
    crate::ClassSummary,
    rkyv::{rancor, Archive, Deserialize, Serialize},
    smol_str::SmolStr,
    std::path::PathBuf,
};

#[cfg(feature = "disk-cache")]
const FORMAT_VERSION: u32 = 3;

#[cfg(feature = "disk-cache")]
#[derive(Archive, Serialize, Deserialize)]
struct CachedSummary {
    name: String,
    access: u16,
    super_name: Option<String>,
    interfaces: Vec<String>,
}

/// `CachedSummary::access` 里表示 `!at_own_path` 的位。class 文件只有模块描述符会用到它
/// （`ACC_MODULE`），描述符不进索引；单独存一个字段每个类要多占 4 字节。
#[cfg(feature = "disk-cache")]
const MISPLACED: u16 = 0x8000;

#[cfg(feature = "disk-cache")]
#[derive(Archive, Serialize, Deserialize)]
struct CachedIndex {
    version: u32,
    classes: Vec<CachedSummary>,
    versioned: Vec<String>,
}

/// 容器里的类，和容器的内容标记（见 [`content_key`]）。
///
/// 索引是这次刚建的时没有标记：解析 class 文件会让进程多占几十 MB，整份类路径换掉才还得回去。
/// 没有标记的在下次重新导入时会换成从磁盘缓存读出的一份。
pub(crate) fn load_or_index(container: &dyn ClassContainer) -> (Option<u64>, ContainerIndex) {
    // 标记在读内容之前取：之后文件再变，下次比较会不同
    let key = content_key(container);
    #[cfg(feature = "disk-cache")]
    let cache_path = cache_path(container);
    #[cfg(feature = "disk-cache")]
    if let Some(path) = &cache_path {
        if let Some(index) = read_cache(path) {
            return (key, index);
        }
    }
    let start = std::time::Instant::now();
    let index = index_container(container);
    tracing::info!(
        "已索引 {}：{} 个类，耗时 {:?}",
        container.display_name(),
        index.classes.len(),
        start.elapsed()
    );
    #[cfg(feature = "disk-cache")]
    if let Some(path) = &cache_path {
        if let Err(err) = write_cache(path, &index) {
            tracing::debug!("写索引缓存 {} 失败: {err}", path.display());
        }
    }
    #[cfg(feature = "disk-cache")]
    {
        (key.filter(|_| cache_path.is_none()), index)
    }
    #[cfg(not(feature = "disk-cache"))]
    {
        // There is no cached copy to replace a freshly indexed container.
        (key, index)
    }
}

/// 容器和它在磁盘上的文件的标记，见 [`file_key`]。
pub(crate) fn content_key(container: &dyn ClassContainer) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    match container.contents() {
        Some(contents) => (container.path(), contents).hash(&mut hasher),
        None => file_key(container.path())?.hash(&mut hasher),
    }
    container.variant().hash(&mut hasher);
    container.is_jdk().hash(&mut hasher);
    Some(hasher.finish())
}

/// 判断磁盘上的文件有没有被替换的依据。Unix 上看得出大小、修改时间都不变的替换。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    len: u64,
    modified: SystemTime,
    /// inode 和 ctime
    #[cfg(unix)]
    identity: (u64, i64, i64),
}

impl FileStamp {
    pub fn new(meta: &fs::Metadata) -> Option<FileStamp> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            len: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// 路径和它的文件的标记（见 [`FileStamp`]），相同就表示内容没有变。文件不存在也有标记；看不出内容
/// 有没有变时为 `None`。
pub fn file_key(path: &Path) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    match fs::metadata(path) {
        // 目录的 mtime 只在增删条目时变化，替换同名 class 文件不会
        Ok(meta) if meta.is_dir() => return None,
        Ok(meta) => FileStamp::new(&meta)?.hash(&mut hasher),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    Some(hasher.finish())
}

#[cfg(feature = "disk-cache")]
fn cache_path(container: &dyn ClassContainer) -> Option<PathBuf> {
    let path = container.path();
    // 目录的 mtime 只在增删条目时变化，替换同名 class 文件不会；目录索引又很便宜，不缓存
    if path.is_dir() {
        return None;
    }
    let stamp = FileStamp::new(&fs::metadata(path).ok()?)?;

    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    match container.contents() {
        Some(contents) => contents.hash(&mut hasher),
        None => stamp.hash(&mut hasher),
    }
    container.variant().hash(&mut hasher);
    FORMAT_VERSION.hash(&mut hasher);
    let key = hasher.finish();

    Some(cache_dir()?.join(format!("{key:016x}.idx")))
}

#[cfg(feature = "disk-cache")]
pub(crate) fn cache_dir() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("java-analyzer").join("index"))
}

#[cfg(feature = "disk-cache")]
pub(crate) fn read_aligned(path: &Path) -> Option<rkyv::util::AlignedVec<16>> {
    let bytes = fs::read(path).ok()?;
    // rkyv 要求缓冲区按 16 字节对齐，`Vec<u8>` 不保证
    let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
    aligned.extend_from_slice(&bytes);
    Some(aligned)
}

#[cfg(feature = "disk-cache")]
fn read_cache(path: &std::path::Path) -> Option<ContainerIndex> {
    let aligned = read_aligned(path)?;
    let index = rkyv::access::<ArchivedCachedIndex, rancor::Error>(&aligned).ok()?;
    if index.version.to_native() != FORMAT_VERSION {
        return None;
    }
    Some(ContainerIndex {
        classes: index
            .classes
            .iter()
            .map(|c| ClassSummary {
                name: SmolStr::new(c.name.as_str()),
                access: c.access.to_native() & !MISPLACED,
                super_name: c.super_name.as_ref().map(|s| SmolStr::new(s.as_str())),
                interfaces: c
                    .interfaces
                    .iter()
                    .map(|s| SmolStr::new(s.as_str()))
                    .collect(),
                at_own_path: c.access.to_native() & MISPLACED == 0,
            })
            .collect(),
        versioned: index
            .versioned
            .iter()
            .map(|name| SmolStr::new(name.as_str()))
            .collect(),
    })
}

#[cfg(feature = "disk-cache")]
fn write_cache(path: &std::path::Path, index: &ContainerIndex) -> std::io::Result<()> {
    let index = CachedIndex {
        version: FORMAT_VERSION,
        classes: index
            .classes
            .iter()
            .map(|s| CachedSummary {
                name: s.name.to_string(),
                access: match s.at_own_path {
                    true => s.access & !MISPLACED,
                    false => s.access | MISPLACED,
                },
                super_name: s.super_name.as_ref().map(|n| n.to_string()),
                interfaces: s.interfaces.iter().map(|n| n.to_string()).collect(),
            })
            .collect(),
        versioned: index.versioned.iter().map(|n| n.to_string()).collect(),
    };
    let bytes = rkyv::to_bytes::<rancor::Error>(&index)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    replace_file(path, &bytes)
}

#[cfg(feature = "disk-cache")]
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // 先写临时文件再改名，避免并发启动的两个进程读到写了一半的缓存
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(all(test, feature = "disk-cache"))]
mod tests {
    use super::*;

    #[derive(Archive, Serialize)]
    struct SummaryV2 {
        name: String,
        access: u16,
        super_name: Option<String>,
        interfaces: Vec<String>,
    }

    #[derive(Archive, Serialize)]
    struct IndexV2 {
        version: u32,
        classes: Vec<SummaryV2>,
    }

    #[test]
    fn index_written_by_the_previous_format_is_rebuilt() {
        let path = std::env::temp_dir().join(format!("ja-index-{}.idx", std::process::id()));
        let old = IndexV2 {
            version: 2,
            classes: vec![SummaryV2 {
                name: "a/C".into(),
                access: 1,
                super_name: Some("java/lang/Object".into()),
                interfaces: Vec::new(),
            }],
        };
        fs::write(&path, rkyv::to_bytes::<rancor::Error>(&old).unwrap()).unwrap();
        assert_eq!(read_cache(&path), None);

        let summaries =
            [("a/C", true), ("a/Boot", false)].map(|(name, at_own_path)| ClassSummary {
                name: name.into(),
                access: 1,
                super_name: None,
                interfaces: vec!["a/I".into()],
                at_own_path,
            });
        let index = ContainerIndex {
            classes: summaries.into(),
            versioned: vec!["a/C".into()],
        };
        write_cache(&path, &index).unwrap();
        assert_eq!(read_cache(&path), Some(index));
        fs::remove_file(path).unwrap();
    }
}
