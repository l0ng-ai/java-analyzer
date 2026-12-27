//! 依赖包（jar、sources jar）的只读访问：最近用过的目录缓存在内存里，文件句柄只在一次读取期间打开。
//!
//! Windows 上被打开着的文件不能被改名覆盖，而 Maven 更新 SNAPSHOT 正是把下载好的新包
//! 改名覆盖旧包；一直持有句柄会让构建失败。包被替换（见 [`FileStamp`]）后，下次
//! 访问重新读目录。

use std::{
    borrow::Cow,
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, LazyLock, Mutex,
    },
};

use rustc_hash::FxHasher;

use crate::FileStamp;

const UTF8_NAME_FLAG: u16 = 1 << 11;

pub(crate) fn valid_name(raw: &[u8], flags: u16) -> bool {
    flags & UTF8_NAME_FLAG == 0 || std::str::from_utf8(raw).is_ok()
}

/// ZIP 9 borrows valid UTF-8 names and owns names decoded using CP437.
/// An explicitly UTF-8 entry with invalid bytes must not be indexed under a fabricated name.
pub(crate) fn file_names<R: Read + Seek>(
    archive: &zip::ZipArchive<R>,
) -> impl Iterator<Item = Cow<'_, str>> {
    archive
        .file_names()
        .enumerate()
        .filter_map(move |(index, name)| {
            let name = name.ok()?;
            if matches!(name, Cow::Owned(_)) {
                let entry = archive.by_index_data(index).ok()?;
                if !valid_name(entry.name_raw(), entry.flags().as_u16()) {
                    return None;
                }
            }
            Some(name)
        })
}

/// 读的时候才打开文件的 reader；句柄放在共享的槽里，读完由 [`CachedZip::with`] 关掉。
pub(crate) struct Reopening {
    path: Arc<Path>,
    handle: Arc<Mutex<Option<File>>>,
    pos: u64,
    /// 从这个位置起读到的是这些字节，不是文件的内容（见 [`Positions::archive`]）
    tail: Option<(u64, Vec<u8>)>,
}

impl Reopening {
    fn file<T>(&self, f: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(File::open(&self.path)?);
        }
        f(slot.as_mut().expect("opened above"))
    }
}

impl Read for Reopening {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.pos;
        let mut limit = buf.len();
        if let Some((start, tail)) = &self.tail {
            if pos >= *start {
                let from = (pos - start).min(tail.len() as u64) as usize;
                let n = (&tail[from..]).read(buf)?;
                self.pos += n as u64;
                return Ok(n);
            }
            limit = limit.min((start - pos).try_into().unwrap_or(usize::MAX));
        }
        let n = self.file(|file| {
            file.seek(SeekFrom::Start(pos))?;
            file.read(&mut buf[..limit])
        })?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Reopening {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => match &self.tail {
                Some((start, tail)) => start + tail.len() as u64,
                None => self.file(|file| file.metadata())?.len(),
            }
            .checked_add_signed(d),
        };
        self.pos = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.pos)
    }
}

struct Loaded {
    stamp: FileStamp,
    zip: zip::ZipArchive<Reopening>,
}

// ZIP 目录的开销主要取决于条目数。按最近一次使用的顺序淘汰，避免一次
// 工作区扫描把所有依赖包的目录常驻内存。只计空闲的目录，读取期间不持有全局锁。
const MAX_ENTRIES: usize = 64 * 1024;
const MAX_ARCHIVES: usize = 128;

/// 目录记录的固定部分的长度，后面是名字、扩展字段和注释。
const HEADER: usize = 46;

/// 读一条目录记录的固定部分；返回名字的长度和它后面两个字段的总长度。不是目录记录时返回 `None`。
fn read_header(reader: &mut impl Read, header: &mut [u8; HEADER]) -> Option<(usize, usize)> {
    reader.read_exact(header).ok()?;
    let len = |at: usize| usize::from(u16::from_le_bytes([header[at], header[at + 1]]));
    header
        .starts_with(b"PK\x01\x02")
        .then(|| (len(28), len(30) + len(32)))
}

fn name_tag(name: &str) -> u16 {
    let mut hasher = FxHasher::default();
    name.hash(&mut hasher);
    hasher.finish() as u16
}

/// 条目数超过 [`MAX_ENTRIES`] 的包不保留目录（AWS SDK 的 `bundle` 有 40 万条，解析后约 240 MB），
/// 每条只留两个字节的名字哈希，每 [`GROUP`] 条留一个位置。读条目时按哈希找到候选，再从文件里取那条目录记录。
struct Positions {
    /// 目录在文件里的位置
    start: u64,
    /// 目录结尾记录里写的目录位置；包前面有多余的字节时比 `start` 小
    recorded_start: u32,
    /// 各条目录记录的名字哈希，按目录里的顺序
    tags: Vec<u16>,
    /// 每组第一条记录相对 `start` 的位置
    groups: Vec<u32>,
}

const GROUP: usize = 16;

impl Positions {
    /// `zip` 是刚解析出的完整目录。各条记录的原始名字和它的条目不是依次一一对应（有重名、名字要转码、
    /// 末尾有没计入总数的记录）时返回 `None`。
    fn new(zip: &zip::ZipArchive<Reopening>, reader: Reopening) -> Option<Positions> {
        let start = zip.central_directory_start();
        let recorded_start = u32::try_from(start - zip.offset()).ok()?;
        let mut reader = BufReader::new(reader);
        reader.seek(SeekFrom::Start(start)).ok()?;
        let mut tags = Vec::with_capacity(zip.len());
        let mut groups = Vec::with_capacity(zip.len().div_ceil(GROUP));
        let (mut header, mut name, mut at) = ([0; HEADER], Vec::new(), 0u32);
        for index in 0..zip.len() {
            let (name_len, rest) = read_header(&mut reader, &mut header)?;
            name.resize(name_len, 0);
            reader.read_exact(&mut name).ok()?;
            let name = std::str::from_utf8(&name).ok()?;
            if zip.index_for_name(name) != Some(index) {
                return None;
            }
            if index % GROUP == 0 {
                groups.push(at);
            }
            tags.push(name_tag(name));
            reader.seek_relative(rest as i64).ok()?;
            at = at.checked_add((HEADER + name_len + rest) as u32)?;
        }
        if read_header(&mut reader, &mut header).is_some() {
            return None;
        }
        Some(Positions {
            start,
            recorded_start,
            tags,
            groups,
        })
    }

    /// 第 `index` 条目录记录，名字不是 `name` 时返回 `None`。
    fn record(&self, index: usize, name: &str, reader: Reopening) -> Option<Vec<u8>> {
        let mut reader = BufReader::with_capacity(4096, reader);
        let at = self.start + u64::from(self.groups[index / GROUP]);
        reader.seek(SeekFrom::Start(at)).ok()?;
        let mut header = [0; HEADER];
        for _ in 0..index % GROUP {
            let (name_len, rest) = read_header(&mut reader, &mut header)?;
            reader.seek_relative((name_len + rest) as i64).ok()?;
        }
        let (name_len, rest) = read_header(&mut reader, &mut header)?;
        let mut record = header.to_vec();
        record.resize(HEADER + name_len + rest, 0);
        reader.read_exact(&mut record[HEADER..]).ok()?;
        (&record[HEADER..HEADER + name_len] == name.as_bytes()).then_some(record)
    }

    /// 只含 `name` 这一条的包：文件里目录之前的内容不变，目录换成这一条记录。
    /// `reader` 每次给出一个从头读这个文件的 reader。
    fn archive(
        &self,
        name: &str,
        reader: impl Fn() -> Reopening,
    ) -> Option<zip::ZipArchive<Reopening>> {
        let tag = name_tag(name);
        let mut tail = (0..self.tags.len())
            .filter(|&index| self.tags[index] == tag)
            .find_map(|index| self.record(index, name, reader()))?;
        let len = tail.len() as u32;
        // 目录结尾记录：磁盘号、条目数、目录的长度和位置，没有注释
        tail.extend(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        tail.extend(len.to_le_bytes());
        tail.extend(self.recorded_start.to_le_bytes());
        tail.extend([0, 0]);
        // 不让它自己找目录：包前面有多余的字节时，它会先找到最后一个条目里内嵌的包的目录
        let config = zip::read::Config {
            archive_offset: zip::read::ArchiveOffset::Known(
                self.start - u64::from(self.recorded_start),
            ),
        };
        let reader = Reopening {
            tail: Some((self.start, tail)),
            ..reader()
        };
        zip::ZipArchive::with_config(config, reader).ok()
    }
}

#[derive(Default)]
struct Directories {
    idle: hashlink::LinkedHashMap<usize, Loaded>,
    entries: usize,
}

impl Directories {
    fn take(&mut self, id: usize) -> Option<Loaded> {
        let loaded = self.idle.remove(&id)?;
        self.entries -= loaded.zip.len();
        Some(loaded)
    }

    fn put(&mut self, id: usize, loaded: Loaded) {
        let len = loaded.zip.len();
        while self.entries + len > MAX_ENTRIES || self.idle.len() >= MAX_ARCHIVES {
            let (_, old) = self.idle.pop_front().unwrap();
            self.entries -= old.zip.len();
        }
        self.entries += len;
        self.idle.insert(id, loaded);
    }
}

static DIRECTORIES: LazyLock<Mutex<Directories>> = LazyLock::new(Default::default);

/// Whether one of `names` may be in the archive, without parsing its directory. A name that is not in the raw
/// directory is not an entry. Whatever [`plain_directory`] does not understand counts as "may be".
pub(crate) fn may_contain(path: &Path, names: &[&str]) -> bool {
    // Other names may be stored as CP437
    if !names.iter().all(|name| name.is_ascii()) {
        return true;
    }
    plain_directory(path).is_none_or(|directory| {
        names
            .iter()
            .any(|name| memchr::memmem::find(&directory, name.as_bytes()).is_some())
    })
}

/// The bytes of the directory, if it is where the end record says, right before that record, and its
/// records fill it. `None` for everything else (ZIP64, bytes in front of the archive or after the comment, a
/// damaged file, a directory over the limit).
fn plain_directory(path: &Path) -> Option<Vec<u8>> {
    const END: usize = 22;
    /// Holds the end record and, for two out of three jars, the whole directory
    const TAIL: u64 = 16 * 1024;
    /// Far above real jars without ZIP64; bounds what is read into memory here
    const MAX_DIRECTORY: u64 = 16 * 1024 * 1024;

    let mut file = File::open(path).ok()?;
    let tail_start = file.metadata().ok()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail = Vec::with_capacity(TAIL as usize);
    (&mut file).take(TAIL).read_to_end(&mut tail).ok()?;

    let end = memchr::memmem::rfind(&tail, b"PK\x05\x06")?;
    let record = tail.get(end..end + END)?;
    let short = |at: usize| u16::from_le_bytes([record[at], record[at + 1]]);
    let long = |at: usize| u64::from(short(at)) | u64::from(short(at + 2)) << 16;
    let (entries, size, start) = (short(10), long(12), long(16));
    let comment = usize::from(short(20));
    // One disk, and none of the values that stand for a ZIP64 record
    let plain = short(4) == 0 && short(6) == 0 && short(8) == entries;
    if !plain
        || entries == u16::MAX
        || start == u64::from(u32::MAX)
        || end + END + comment != tail.len()
        || start + size != tail_start + end as u64
        || size > MAX_DIRECTORY
    {
        return None;
    }

    let directory = if start >= tail_start {
        tail[(start - tail_start) as usize..end].to_vec()
    } else {
        let mut directory = vec![0; size as usize];
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(&mut directory).ok()?;
        directory
    };
    let mut rest = &directory[..];
    let mut header = [0; HEADER];
    for _ in 0..entries {
        let (name, after_name) = read_header(&mut rest, &mut header)?;
        rest = rest.get(name + after_name..)?;
    }
    rest.is_empty().then_some(directory)
}

/// 条目 `name` 的内容；没有这个条目或读不出时返回 `None`。
pub(crate) fn read_entry(zip: &mut zip::ZipArchive<Reopening>, name: &str) -> Option<Vec<u8>> {
    let mut file = zip.by_name(name).ok()?;
    let mut bytes = Vec::with_capacity(file.size() as usize);
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

pub(crate) struct CachedZip {
    // 同一个路径可能有多个独立的源码索引，fresh 必须按实例判断。
    id: usize,
    path: Arc<Path>,
    /// 读取期间一直锁着；条目太多的包在这里留下条目的位置，得不出位置时留 `None`，不再重试
    access: Mutex<Option<(FileStamp, Option<Positions>)>>,
    handle: Arc<Mutex<Option<File>>>,
}

impl Drop for CachedZip {
    fn drop(&mut self) {
        DIRECTORIES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(self.id);
    }
}

impl CachedZip {
    pub(crate) fn new(path: PathBuf) -> CachedZip {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        CachedZip {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            path: path.into(),
            access: Mutex::default(),
            handle: Arc::default(),
        }
    }

    /// 对压缩包执行 `f`；`fresh` 表示目录是这次才读的（首次访问、淘汰或包被替换）。
    /// 返回前关掉文件句柄。包不存在或读不出目录时返回 `None`。
    pub(crate) fn with<T>(
        &self,
        f: impl FnOnce(&mut zip::ZipArchive<Reopening>, bool) -> T,
    ) -> Option<T> {
        self.open(None, f)
    }

    /// 同 [`Self::with`]，但 `f` 只读条目 `name`：条目太多的包只给出这一条，没有它时返回 `None`。
    pub(crate) fn with_entry<T>(
        &self,
        name: &str,
        f: impl FnOnce(&mut zip::ZipArchive<Reopening>, bool) -> T,
    ) -> Option<T> {
        self.open(Some(name), f)
    }

    fn reader(&self) -> Reopening {
        Reopening {
            path: self.path.clone(),
            handle: self.handle.clone(),
            pos: 0,
            tail: None,
        }
    }

    fn open<T>(
        &self,
        only: Option<&str>,
        f: impl FnOnce(&mut zip::ZipArchive<Reopening>, bool) -> T,
    ) -> Option<T> {
        let mut positions = self.access.lock().unwrap_or_else(|e| e.into_inner());
        let mut loaded = DIRECTORIES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(self.id);
        let result = (|| {
            let stamp = FileStamp::new(&fs::metadata(&self.path).ok()?)?;
            positions.take_if(|(s, _)| *s != stamp);
            if let (Some(name), Some((_, Some(positions)))) = (only, &*positions) {
                return Some(f(&mut positions.archive(name, || self.reader())?, false));
            }
            let fresh = loaded.as_ref().is_none_or(|l| l.stamp != stamp);
            if fresh {
                loaded = None;
                match zip::ZipArchive::new(self.reader()) {
                    Ok(zip) => loaded = Some(Loaded { stamp, zip }),
                    Err(err) => {
                        tracing::warn!("无法打开 {}: {err}", self.path.display());
                        return None;
                    }
                }
            }
            loaded.as_mut().map(|l| f(&mut l.zip, fresh))
        })();
        let oversized = loaded.take_if(|l| l.zip.len() > MAX_ENTRIES);
        if let (Some(l), Some(_), None) = (oversized, only, &*positions) {
            *positions = Some((l.stamp, Positions::new(&l.zip, self.reader())));
        }
        *self.handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(loaded) = loaded {
            DIRECTORIES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(self.id, loaded);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn write_jar(path: &Path, entries: &[(&str, &str)]) {
        write_zip(path, entries, zip::CompressionMethod::Deflated);
    }

    fn write_zip(path: &Path, entries: &[(&str, &str)], method: zip::CompressionMethod) {
        let options = zip::write::SimpleFileOptions::default().compression_method(method);
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, text) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        fs::write(path, zip.finish().unwrap().into_inner()).unwrap();
    }

    fn read(zip: &CachedZip, name: &str) -> Option<String> {
        let bytes = zip.with_entry(name, |archive, _| read_entry(archive, name));
        String::from_utf8(bytes.flatten()?).ok()
    }

    const WANTED: &str = "META-INF/wanted.json";

    fn plain_jar(entries: &[(&str, &str)], comment: &str) -> Vec<u8> {
        let options = zip::write::SimpleFileOptions::default();
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, text) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.set_comment(comment).unwrap();
        zip.finish().unwrap().into_inner()
    }

    /// Every jar is written with and without the wanted entry. "No" is only allowed without it, and is
    /// expected for the plain ones.
    #[test]
    fn a_name_is_ruled_out_only_in_a_directory_that_is_understood() {
        let dir = std::env::temp_dir().join(format!("ja-zip-may-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("a.jar");
        let many: Vec<_> = (0..400)
            .map(|i| format!("a/long/package/name/to/fill/the/directory/C{i}.class"))
            .collect();
        let long: Vec<_> = (0..260)
            .map(|i| format!("{i}{}", "x".repeat(65_000)))
            .collect();
        let few = vec!["META-INF/MANIFEST.MF", "p/A.class"];
        let large = many.iter().map(String::as_str).collect();
        let huge = long.iter().map(String::as_str).collect();
        // Only a part of the wanted name
        let similar = vec!["META-INF/wanted.jso", "META-INF/wanted", "wanted.json"];

        let prefixed = |jar: Vec<u8>| [b"#!/bin/sh\nexit\n".to_vec(), jar].concat();
        let truncated = |mut jar: Vec<u8>| {
            jar.truncate(jar.len() - 30);
            jar
        };
        // The end record is intact, the last record of the directory is not
        let damaged = |mut jar: Vec<u8>| {
            let last = memchr::memmem::rfind(&jar, b"PK\x01\x02").unwrap();
            jar[last] = 0;
            jar
        };
        // The end record claims a directory of almost 4 GB
        let oversized = |mut jar: Vec<u8>| {
            let end = memchr::memmem::rfind(&jar, b"PK\x05\x06").unwrap();
            jar[end + 12..end + 16].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
            jar
        };
        // The end record puts the directory behind itself
        let misplaced = |mut jar: Vec<u8>| {
            let end = memchr::memmem::rfind(&jar, b"PK\x05\x06").unwrap();
            jar[end + 16..end + 20].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
            jar
        };
        // The comment is an end record of its own, for another disk
        let second_end = |mut jar: Vec<u8>| {
            let at = jar.len();
            jar[at - 2..].copy_from_slice(&22u16.to_le_bytes());
            jar.extend(b"PK\x05\x06\x01\0");
            jar.resize(at + 16, 0);
            jar.extend((at as u32).to_le_bytes());
            jar.extend([0, 0]);
            jar
        };
        // What ZIP64 writers put between the directory and the end record
        let zip64 = |mut jar: Vec<u8>| {
            let end = memchr::memmem::rfind(&jar, b"PK\x05\x06").unwrap();
            let count = u64::from(u16::from_le_bytes([jar[end + 10], jar[end + 11]]));
            let long = |at: usize| u32::from_le_bytes(jar[at..at + 4].try_into().unwrap());
            let mut record = b"PK\x06\x06".to_vec();
            record.extend(44u64.to_le_bytes());
            record.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            for field in [count, count, long(end + 12).into(), long(end + 16).into()] {
                record.extend(field.to_le_bytes());
            }
            record.extend(b"PK\x06\x07\0\0\0\0");
            record.extend((end as u64).to_le_bytes());
            record.extend(1u32.to_le_bytes());
            jar[end + 8..end + 20].fill(0xff);
            jar.splice(end..end, record);
            jar
        };
        let same = |jar: Vec<u8>| jar;
        type Change<'a> = &'a dyn Fn(Vec<u8>) -> Vec<u8>;
        let cases: [(&str, &Vec<&str>, &str, Change, bool); 15] = [
            ("plain", &few, "", &same, true),
            ("large directory", &large, "", &same, true),
            ("similar names", &similar, "", &same, true),
            ("no entries", &vec![], "", &same, true),
            ("comment", &few, "built by hand", &same, true),
            (
                "signature in the comment",
                &few,
                "PK\x05\x06 is the end",
                &same,
                false,
            ),
            ("end record in the comment", &few, "", &second_end, false),
            ("over the size limit", &huge, "", &same, false),
            ("prefix", &few, "", &prefixed, false),
            ("zip64", &few, "", &zip64, false),
            ("truncated", &few, "", &truncated, false),
            (
                "truncated comment",
                &few,
                "longer than the thirty bytes cut off",
                &truncated,
                false,
            ),
            ("misplaced", &few, "", &misplaced, false),
            ("damaged", &few, "", &damaged, false),
            ("oversized", &few, "", &oversized, false),
        ];
        for (case, names, comment, change, understood) in cases {
            let mut entries: Vec<_> = names.iter().map(|name| (*name, "text")).collect();
            fs::write(&jar, change(plain_jar(&entries, comment))).unwrap();
            assert_eq!(!may_contain(&jar, &[WANTED]), understood, "{case}");
            assert_eq!(read(&CachedZip::new(jar.clone()), WANTED), None, "{case}");
            for at in [0, entries.len()] {
                entries.insert(at, (WANTED, "wanted"));
                fs::write(&jar, change(plain_jar(&entries, comment))).unwrap();
                assert!(may_contain(&jar, &["missing", WANTED]), "{case} at {at}");
                entries.remove(at);
            }
        }

        for bytes in [&b""[..], b"not a jar"] {
            fs::write(&jar, bytes).unwrap();
            assert!(may_contain(&jar, &[WANTED]));
        }
        assert!(may_contain(&dir.join("missing.jar"), &[WANTED]));
        fs::write(&jar, plain_jar(&[("p/A.class", "")], "")).unwrap();
        assert!(may_contain(&jar, &["p/caf\u{e9}"]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 换上大小和修改时间都相同的包（例如还原时间戳的复制工具）也要重新读目录。
    #[cfg(unix)]
    #[test]
    fn a_replacement_with_the_same_size_and_time_is_reopened() {
        let dir = std::env::temp_dir().join(format!("ja-zip-replaced-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (jar, new) = (dir.join("a.jar"), dir.join("new.jar"));
        write_jar(&jar, &[("p/A.java", "first text")]);
        write_jar(&new, &[("p/B.java", "later text")]);
        let zip = CachedZip::new(jar.clone());
        assert_eq!(read(&zip, "p/A.java").as_deref(), Some("first text"));
        let old = fs::metadata(&jar).unwrap();
        let file = File::options().write(true).open(&new).unwrap();
        file.set_modified(old.modified().unwrap()).unwrap();
        fs::rename(&new, &jar).unwrap();
        assert_eq!(fs::metadata(&jar).unwrap().len(), old.len());
        assert_eq!(read(&zip, "p/B.java").as_deref(), Some("later text"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_jar_with_too_many_entries_keeps_positions_instead_of_its_directory() {
        let dir = std::env::temp_dir().join(format!("ja-zip-large-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("bundle.jar");
        let names: Vec<_> = (0..=MAX_ENTRIES).map(|i| format!("p/C{i}.class")).collect();
        let mut entries: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
        entries[7].1 = "old";
        entries.push(("名字.class", "utf-8"));
        entries.push(("m/q/Q.java", "source"));
        // 包前面有多余的字节（可执行 jar 的启动脚本），最后一个条目是未压缩的内嵌包
        entries.push(("lib/inner.jar", "PK\u{1}\u{2}"));
        write_zip(&jar, &entries, zip::CompressionMethod::Stored);
        let mut bytes = b"#!/bin/sh\nexec java -jar \"$0\"\n".to_vec();
        bytes.extend(fs::read(&jar).unwrap());
        fs::write(&jar, &bytes).unwrap();

        let zip = CachedZip::new(jar.clone());
        let fresh = |name| zip.with_entry(name, |_, fresh| fresh);
        assert_eq!(fresh("p/C7.class"), Some(true));
        assert_eq!(fresh("p/C7.class"), Some(false));
        assert!(!DIRECTORIES.lock().unwrap().idle.contains_key(&zip.id));
        assert_eq!(read(&zip, "p/C7.class").as_deref(), Some("old"));
        assert_eq!(read(&zip, "p/C65536.class").as_deref(), Some(""));
        assert_eq!(read(&zip, "名字.class").as_deref(), Some("utf-8"));
        assert_eq!(read(&zip, "p/Missing.class"), None);
        assert_eq!(zip.with(|archive, _| archive.len()), Some(MAX_ENTRIES + 4));
        assert_eq!(fresh("p/C7.class"), Some(false));
        assert!(zip.handle.lock().unwrap().is_none());
        let source = |name| crate::read_source(&jar, name);
        assert_eq!(source("m/q/Q.java").as_deref(), Some("source"));
        assert_eq!(source("q/Q.java").as_deref(), Some("source"));

        let download = dir.join("bundle.jar.tmp");
        write_jar(&download, &[("p/C7.class", "small")]);
        fs::rename(&download, &jar).unwrap();
        assert_eq!(read(&zip, "p/C7.class").as_deref(), Some("small"));
        assert_eq!(read(&zip, "p/C8.class"), None);
        assert!(zip.access.lock().unwrap().is_none());
        assert_eq!(source("q/Q.java"), None);

        fs::write(&jar, &bytes).unwrap();
        assert_eq!(read(&zip, "p/C8.class").as_deref(), Some(""));
        assert_eq!(fresh("p/C7.class"), Some(false));

        fs::remove_file(&jar).unwrap();
        assert_eq!(read(&zip, "p/C7.class"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_utf8_entry_name_does_not_hide_valid_jar_classes() {
        use crate::{ClassContainer, JarContainer};

        let dir = std::env::temp_dir().join(format!("ja-zip-bad-name-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("lib.jar");
        write_jar(
            &jar,
            &[
                ("p/Good.class", "good"),
                ("p/é.class", "bad"),
                ("p/合法.class", "unicode"),
            ],
        );
        let mut bytes = fs::read(&jar).unwrap();
        // Preserve both header lengths, but invalidate the explicitly UTF-8
        // filename in the local header and central directory.
        let malformed = "p/é.class".as_bytes();
        let mut replaced = 0;
        for at in 0..=bytes.len() - malformed.len() {
            if &bytes[at..at + malformed.len()] == malformed {
                bytes[at + 2..at + 4].copy_from_slice(&[0xff, 0xff]);
                replaced += 1;
            }
        }
        assert_eq!(replaced, 2);
        fs::write(&jar, bytes).unwrap();
        let container = JarContainer::new(jar);
        let mut names = container.class_names();
        names.sort();
        assert_eq!(names, ["p/Good", "p/合法"]);
        assert_eq!(
            container.read_class("p/Good").as_deref(),
            Some(b"good".as_slice())
        );
        assert_eq!(
            container.read_class("p/合法").as_deref(),
            Some(b"unicode".as_slice())
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn idle_directories_are_evicted_and_reopened() {
        let dir = std::env::temp_dir().join(format!("ja-zip-lru-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.jar");
        write_jar(&path, &[("A.class", "data")]);
        let archives: Vec<_> = (0..=MAX_ARCHIVES)
            .map(|_| CachedZip::new(path.clone()))
            .collect();
        for zip in &archives {
            assert_eq!(read(zip, "A.class").as_deref(), Some("data"));
        }
        assert_eq!(archives[0].with(|_, fresh| fresh), Some(true));
        assert_eq!(read(&archives[0], "A.class").as_deref(), Some("data"));
        fs::remove_dir_all(dir).unwrap();
    }

    /// 目录里每个名字经 [`Positions`] 和经完整目录读到的一样；不能用 [`Positions`] 时返回 `false`。
    fn same_through_positions(jar: &Path) -> bool {
        let cached = CachedZip::new(jar.to_owned());
        let mut zip = zip::ZipArchive::new(cached.reader()).unwrap();
        let Some(positions) = Positions::new(&zip, cached.reader()) else {
            return false;
        };
        let names: Vec<_> = zip
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        for name in &names {
            let mut one = positions.archive(name, || cached.reader()).unwrap();
            assert_eq!(
                read_entry(&mut one, name),
                read_entry(&mut zip, name),
                "{name}"
            );
        }
        true
    }

    #[test]
    fn positions_are_used_only_when_they_read_the_same_entries() {
        let dir = std::env::temp_dir().join(format!("ja-zip-positions-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("lib.jar");
        let names: Vec<_> = (0..2 * GROUP).map(|i| format!("a/A{i:02}.class")).collect();
        let entries: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), &name[3..]))
            .collect();
        write_jar(&jar, &entries);
        assert!(same_through_positions(&jar));

        let bytes = fs::read(&jar).unwrap();
        // 最后一条和第一条重名：ZipArchive 取最后一条
        let rename = |bytes: &[u8], from: &[u8], to: &[u8]| {
            let mut bytes = bytes.to_vec();
            for at in 0..bytes.len() - from.len() {
                if bytes[at..].starts_with(from) {
                    bytes[at..at + to.len()].copy_from_slice(to);
                }
            }
            bytes
        };
        fs::write(&jar, rename(&bytes, b"a/A31.class", b"a/A00.class")).unwrap();
        assert!(!same_through_positions(&jar));
        // ZIP 9 prefers valid UTF-8 even when the flag is unset.
        fs::write(
            &jar,
            rename(&bytes, b"a/A31.class", "a/é1.class".as_bytes()),
        )
        .unwrap();
        assert!(same_through_positions(&jar));
        // Actual legacy CP437 still needs the full archive fallback.
        fs::write(&jar, rename(&bytes, b"a/A31.class", b"a/\x82B1.class")).unwrap();
        assert!(!same_through_positions(&jar));
        // 比目录结尾记录里的条目数多一条
        let end = bytes.len() - 22;
        let mut short = bytes.clone();
        for at in [end + 8, end + 10] {
            short[at] -= 1;
        }
        fs::write(&jar, short).unwrap();
        assert!(!same_through_positions(&jar));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_source_is_found_with_and_without_a_module_directory() {
        let dir = std::env::temp_dir().join(format!("ja-zip-sources-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("lib-sources.jar");
        let source = |name| crate::read_source(&jar, name);
        write_jar(
            &jar,
            &[
                ("a/A.java", "direct"),
                ("m/a/A.java", "module"),
                ("m/b/B.java", "b"),
            ],
        );
        assert_eq!(source("a/A.java").as_deref(), Some("direct"));
        assert_eq!(source("b/B.java").as_deref(), Some("b"));
        assert_eq!(source("c/C.java"), None);

        write_jar(&jar, &[("a/A.java", "direct 2"), ("n/b/B.java", "moved")]);
        assert_eq!(source("a/A.java").as_deref(), Some("direct 2"));
        assert_eq!(source("b/B.java").as_deref(), Some("moved"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_jar_is_closed_between_reads_and_reloaded_after_it_is_replaced() {
        let dir = std::env::temp_dir().join(format!("ja-zip-reload-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("lib-1.0-SNAPSHOT.jar");
        write_jar(&jar, &[("a/A.class", "old")]);
        let zip = CachedZip::new(jar.clone());
        assert_eq!(read(&zip, "a/A.class").as_deref(), Some("old"));
        assert!(
            zip.handle.lock().unwrap().is_none(),
            "no handle is kept after a read"
        );

        // What Maven does with a newer snapshot: download next to it, then rename over it.
        let download = dir.join("lib-1.0-SNAPSHOT.jar.tmp");
        write_jar(&download, &[("a/A.class", "newer"), ("a/B.class", "added")]);
        fs::rename(&download, &jar).unwrap();
        assert_eq!(read(&zip, "a/A.class").as_deref(), Some("newer"));
        assert_eq!(read(&zip, "a/B.class").as_deref(), Some("added"));
        assert_eq!(zip.with(|_, fresh| fresh), Some(false));

        fs::remove_file(&jar).unwrap();
        assert_eq!(read(&zip, "a/A.class"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_jar_on_the_class_path_can_be_replaced_while_it_is_indexed() {
        use crate::{ClassContainer, JarContainer};
        let dir = std::env::temp_dir().join(format!("ja-jar-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("fms-0.0.1-SNAPSHOT.jar");
        write_jar(&jar, &[("a/A.class", "old")]);
        let container = JarContainer::new(jar.clone());
        assert_eq!(container.class_names(), vec!["a/A".to_owned()]);
        assert_eq!(container.read_class("a/A").as_deref(), Some(&b"old"[..]));

        // Windows refuses to rename over a file that is still open.
        let download = dir.join("fms-0.0.1-SNAPSHOT.jar.1234.tmp");
        write_jar(&download, &[("a/A.class", "newer")]);
        fs::rename(&download, &jar).unwrap();
        assert_eq!(container.read_class("a/A").as_deref(), Some(&b"newer"[..]));
        let _ = fs::remove_dir_all(&dir);
    }
}
