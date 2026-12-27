//! 读取源码包（JDK 的 `src.zip`、依赖的 sources jar）里的单个源文件。
//!
//! 压缩包的目录只读一次，之后按需解压单个文件；源码包被替换后重新读目录（见 [`CachedZip`]）。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use crate::zip_file::{file_names, read_entry, CachedZip, Reopening};

/// 去掉第一段之后的路径 → 压缩包里的条目名：JDK 9+ 的 `src.zip` 多一层模块目录
/// （`java.base/java/util/List.java`）。
fn source_index(zip: &zip::ZipArchive<Reopening>) -> HashMap<String, String> {
    let mut index = HashMap::new();
    for name in file_names(zip) {
        if !name.ends_with(".java") {
            continue;
        }
        if let Some((_, rest)) = name.split_once('/') {
            index
                .entry(rest.to_owned())
                .or_insert_with(|| name.into_owned());
        }
    }
    index
}

struct Archive {
    zip: CachedZip,
    /// 有源文件不能按整条路径直接找到时才建
    index: Mutex<Option<HashMap<String, String>>>,
}

fn archive(path: &Path) -> Option<Arc<Archive>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Archive>>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().ok()?;
    Some(
        cache
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                Arc::new(Archive {
                    zip: CachedZip::new(path.to_path_buf()),
                    index: Mutex::default(),
                })
            })
            .clone(),
    )
}

/// 源码包 `archive_path` 里 `relative`（形如 `java/util/List.java`）的文本。
pub fn read_source(archive_path: &Path, relative: &str) -> Option<String> {
    let archive = archive(archive_path)?;
    let read = |zip: &mut zip::ZipArchive<Reopening>, fresh| {
        let mut index = archive.index.lock().unwrap_or_else(|e| e.into_inner());
        if fresh {
            *index = None;
        }
        // 不带模块目录的布局优先级更高：整条路径直接命中
        let bytes = read_entry(zip, relative).or_else(|| {
            let index = index.get_or_insert_with(|| source_index(zip));
            read_entry(zip, index.get(relative)?)
        })?;
        Some(
            String::from_utf8(bytes)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()),
        )
    };
    archive
        .zip
        .with_entry(relative, read)
        .or_else(|| archive.zip.with(read))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::read_source;
    use std::{fs, io::Write};

    #[test]
    fn source_text_preserves_unicode_and_lossy_invalid_utf8() {
        let dir = std::env::temp_dir().join(format!("ja-source-utf8-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sources.jar");
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in [
            (
                "p/Valid.java",
                "class Valid { String s = \"é😀\"; }".as_bytes(),
            ),
            ("p/Invalid.java", b"class Invalid { // \xff\xc3\n}" as &[u8]),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        assert_eq!(
            read_source(&path, "p/Valid.java").as_deref(),
            Some("class Valid { String s = \"é😀\"; }")
        );
        assert_eq!(
            read_source(&path, "p/Invalid.java").as_deref(),
            Some("class Invalid { // ��\n}")
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
