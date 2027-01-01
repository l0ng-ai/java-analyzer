//! 二进制类（jar / JDK）的读取与索引。
//!
//! - [`parse_class`]：把单个 `.class` 解析成签名级的 [`ClassFile`]。
//! - [`ClassContainer`]：类的来源（jar、`ct.sym`、jimage）。
//! - [`ClassPath`]：把若干容器合并成一个按二进制名查找的索引。每个容器的"类头摘要"
//!   首次解析后写入磁盘缓存，之后启动直接读取，不再解压任何 class 文件；
//!   完整的 [`ClassFile`] 则在真正用到某个类时才按需读取。

mod bundled;
mod cache;
pub mod code;
mod container;
mod jimage;
mod reader;
pub mod signature;
mod sources;
mod zip_file;

use std::{
    collections::hash_map::Entry,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;

pub use crate::sources::read_source;
pub use crate::{
    bundled::{bundled, Bundled, PackagedJar},
    cache::{file_key, FileStamp},
    container::{
        compiled_from, manifest_class_path, unlisted_classes, ClassContainer, CompiledFrom,
        CtSymContainer, DirContainer, JImageContainer, JarContainer,
    },
    reader::{
        access, parse_class, parse_header, parse_module_info, AnnotationArgs, ClassFile,
        ClassFileError, ClassHeader, ConstValue, FieldInfo, InnerClassInfo, MethodInfo,
        ModuleDescriptor, RecordComponentInfo,
    },
};

/// 类头摘要：足以回答"有哪些类""谁继承了谁"，不需要读完整的 class 文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassSummary {
    pub name: SmolStr,
    pub access: u16,
    pub super_name: Option<SmolStr>,
    pub interfaces: Vec<SmolStr>,
    /// class 文件就放在类名对应的路径上。可执行 jar 的 `BOOT-INF/classes/` 下的不是：
    /// 编译器和 [`ClassPath::load`] 按类名都找不到它
    pub at_own_path: bool,
}

impl ClassSummary {
    /// 匿名类、局部类和编译器合成类：名字里某一段以数字开头（`Outer$1`、`Outer$1Local`）。
    pub fn is_anonymous_or_local(&self) -> bool {
        self.name
            .split('$')
            .skip(1)
            .any(|segment| segment.chars().next().is_some_and(|c| c.is_ascii_digit()))
    }

    pub fn is_public(&self) -> bool {
        self.access & access::PUBLIC != 0
    }

    /// 简单名（最后一个 `/` 或 `$` 之后的部分）。
    pub fn simple_name(&self) -> &str {
        simple_name(&self.name)
    }
}

/// 二进制名的简单名部分。
pub fn simple_name(binary_name: &str) -> &str {
    let start = binary_name.rfind(['/', '$']).map_or(0, |i| i + 1);
    &binary_name[start..]
}

/// 二进制名的包部分（斜杠形式），默认包为空串。
pub fn package_of(binary_name: &str) -> &str {
    binary_name.rfind('/').map_or("", |i| &binary_name[..i])
}

/// 去掉路径里的 `.` 和 `..`（只按字面，不访问文件系统）。
pub fn lexically_normal(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // 根目录的 `..` 还是根目录；相对路径开头的 `..` 保留。用 has_root 而不是
                // is_absolute：Windows 上 `/x` 有根但没有盘符前缀，`..` 同样不能越过根
                if !out.pop() && !path.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[derive(Clone, Copy)]
struct ClassEntry {
    container: u32,
    summary: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ShadowedCopy {
    container: u32,
    public: bool,
    at_own_path: bool,
}

/// 合并后的类路径索引。靠前的容器优先（同名类取第一个）。
#[derive(Default, Clone)]
pub struct ClassPath {
    containers: Vec<Arc<dyn ClassContainer>>,
    classes: FxHashMap<SmolStr, ClassEntry>,
    summaries: Vec<ClassSummary>,
    /// 每个容器的类在 `summaries` 里的起点（容器下标在后）：一个容器的类是连续的一段，
    /// 放错路径的另成一段
    summary_starts: Vec<(u32, u32)>,
    /// 包（斜杠形式）→ 该包下的顶层类简单名
    package_classes: FxHashMap<SmolStr, Vec<SmolStr>>,
    /// 包 → 直接子包的最后一段名字
    subpackages: FxHashMap<SmolStr, Vec<SmolStr>>,
    packages: FxHashSet<SmolStr>,
    /// 父类型二进制名 → 直接子类型在 `summaries` 里的下标
    subtypes: FxHashMap<SmolStr, Vec<u32>>,
    /// 各容器里的模块声明，第一次用到这个容器时才读
    modules: Vec<OnceLock<Vec<ModuleDescriptor>>>,
    /// 规整过的容器路径 → 下标（几个容器路径相同时取靠前的），第一次用到时才建
    paths: OnceLock<FxHashMap<std::path::PathBuf, u32>>,
    /// 出现在多个容器里的类：除了生效的那个之外还在哪些容器里（按容器顺序，放错路径的在最后）
    shadowed: FxHashMap<SmolStr, Vec<ShadowedCopy>>,
    /// Classes below `META-INF/versions/N/` → the containers that have them
    versioned: FxHashMap<SmolStr, Vec<u32>>,
    /// JDK 的类所在的包
    jdk_packages: FxHashSet<SmolStr>,
    /// 各个容器建索引之前的内容标记（见 [`cache::load_or_index`]）
    content_keys: Vec<Option<u64>>,
}

/// 对每个容器（或者它的下标）求 `f`（按原来的顺序），给在查询里调用的方法用。
///
/// 当前线程是 rayon 线程时按顺序读：它等待并行任务时会去偷别的任务，偷到用另一个数据库
/// 句柄的查询时 salsa 报 `Cannot change database mid-query`。
fn map_containers<C: Sync, T: Send>(containers: &[C], f: impl Fn(&C) -> T + Sync + Send) -> Vec<T> {
    if rayon::current_thread_index().is_some() {
        return containers.iter().map(f).collect();
    }
    containers.par_iter().map(f).collect()
}

impl std::fmt::Debug for ClassPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassPath")
            .field("containers", &self.containers.len())
            .field("classes", &self.classes.len())
            .finish()
    }
}

impl ClassPath {
    /// 并行索引所有容器（启用默认 `disk-cache` feature 时命中磁盘缓存的直接读取），然后合并。同名的类 JDK 的那一份生效，
    /// 不管容器的先后（javac 先查启动类路径）；其余按容器顺序，靠前的生效。放错路径的类编译器读不到，
    /// 别处都没有时才生效。
    ///
    /// Disable the default `disk-cache` feature to index without reading or
    /// writing the on-disk cache. In-memory file stamps still track changes.
    /// The `base-db` and `hir` libraries forward this feature; consumers using
    /// them together should disable their default features too, since Cargo
    /// combines enabled features from every dependency path.
    pub fn build(containers: Vec<Arc<dyn ClassContainer>>) -> ClassPath {
        let (content_keys, indexed): (Vec<_>, Vec<_>) = containers
            .par_iter()
            .map(|c| cache::load_or_index(c.as_ref()))
            .unzip();

        let mut res = ClassPath {
            modules: containers.iter().map(|_| OnceLock::new()).collect(),
            containers,
            content_keys,
            ..ClassPath::default()
        };
        // 逐个追加时容量按倍数增长，十几万个类能空出几 MB；先按上限预留，被遮蔽的类不进
        // `summaries`，最后再收回多出的部分
        let total: usize = indexed.iter().map(|index| index.classes.len()).sum();
        res.summaries.reserve_exact(total);
        let (jdk, rest): (Vec<_>, Vec<_>) = indexed
            .into_iter()
            .enumerate()
            .partition(|(idx, _)| res.containers[*idx].is_jdk());
        let mut misplaced = Vec::new();
        for (container_idx, index) in jdk.into_iter().chain(rest) {
            let (placed, elsewhere): (Vec<_>, Vec<_>) = index
                .classes
                .into_iter()
                .partition(|summary| summary.at_own_path);
            if !elsewhere.is_empty() {
                misplaced.push((container_idx, elsewhere));
            }
            res.add_index(
                container_idx as u32,
                ContainerIndex {
                    classes: placed,
                    versioned: index.versioned,
                },
            );
        }
        for (container_idx, summaries) in misplaced {
            res.add_summaries(container_idx as u32, summaries);
        }
        res.summaries.shrink_to_fit();
        res.sort_names();
        res
    }

    /// 复制一份类路径，在所有容器之后加上 `container`：它里面的类不遮蔽已有的同名类。
    pub fn with_container(&self, container: Arc<dyn ClassContainer>) -> ClassPath {
        let index = index_container(container.as_ref());
        let mut res = self.clone();
        res.content_keys.push(None);
        res.containers.push(container);
        res.modules.push(OnceLock::new());
        res.paths = OnceLock::new();
        res.add_index(res.containers.len() as u32 - 1, index);
        res.sort_names();
        res
    }

    /// 容器一样，磁盘上的文件也都没有变过。有 class 文件目录时总是 `false`：看不出里面的文件有没有变；
    /// 有索引是刚建的时也是（见 [`cache::load_or_index`]）。
    pub fn same_files(&self, other: &ClassPath) -> bool {
        self.content_keys == other.content_keys && self.content_keys.iter().all(Option::is_some)
    }

    /// Whether this class path was built from the same containers and their files have not changed since.
    /// Compares the stamps that [`same_files`](ClassPath::same_files) compares, before anything is built.
    pub fn is_built_from(&self, containers: &[Arc<dyn ClassContainer>]) -> bool {
        let same = |(key, container): (&Option<u64>, &Arc<dyn ClassContainer>)| {
            key.is_some() && *key == cache::content_key(container.as_ref())
        };
        self.content_keys.len() == containers.len()
            && self.content_keys.iter().zip(containers).all(same)
    }

    fn add_index(&mut self, container_idx: u32, index: ContainerIndex) {
        self.add_summaries(container_idx, index.classes);
        for name in index.versioned {
            self.versioned.entry(name).or_default().push(container_idx);
        }
    }

    // 同一个父类型名、同一个被遮蔽的类名在各个容器里各读出一份字符串；改用表里已有的键
    // （`SmolStr` 克隆只增加引用计数），重复的那份随即释放。查表本来就要做，不多查一次。
    fn add_summaries(&mut self, container_idx: u32, summaries: Vec<ClassSummary>) {
        let is_jdk = self.is_jdk_container(container_idx);
        self.summary_starts
            .push((self.summaries.len() as u32, container_idx));
        for mut summary in summaries {
            if is_jdk && !self.jdk_packages.contains(package_of(&summary.name)) {
                self.jdk_packages
                    .insert(SmolStr::new(package_of(&summary.name)));
            }
            if let Some((name, _)) = self.classes.get_key_value(&summary.name) {
                self.shadowed
                    .entry(name.clone())
                    .or_default()
                    .push(ShadowedCopy {
                        container: container_idx,
                        public: summary.is_public(),
                        at_own_path: summary.at_own_path,
                    });
                continue;
            }
            let summary_idx = self.summaries.len() as u32;
            self.classes.insert(
                summary.name.clone(),
                ClassEntry {
                    container: container_idx,
                    summary: summary_idx,
                },
            );
            self.register_package(&summary.name);
            if !summary.is_anonymous_or_local() {
                for parent in summary
                    .super_name
                    .iter_mut()
                    .chain(summary.interfaces.iter_mut())
                {
                    match self.subtypes.entry(parent.clone()) {
                        Entry::Occupied(mut entry) => {
                            *parent = entry.key().clone();
                            entry.get_mut().push(summary_idx);
                        }
                        Entry::Vacant(entry) => {
                            entry.insert(vec![summary_idx]);
                        }
                    }
                }
            }
            self.summaries.push(summary);
        }
    }

    fn sort_names(&mut self) {
        for names in self.package_classes.values_mut() {
            names.sort_unstable();
        }
        for names in self.subpackages.values_mut() {
            names.sort_unstable();
            names.dedup();
        }
    }

    fn register_package(&mut self, binary_name: &str) {
        let package = package_of(binary_name);
        let simple = &binary_name[if package.is_empty() {
            0
        } else {
            package.len() + 1
        }..];
        if !simple.contains('$') {
            self.package_classes
                .entry(SmolStr::new(package))
                .or_default()
                .push(SmolStr::new(simple));
        }
        // 登记包及其所有祖先包
        let mut current = package;
        while !current.is_empty() && self.packages.insert(SmolStr::new(current)) {
            let (parent, last) = match current.rfind('/') {
                Some(i) => (&current[..i], &current[i + 1..]),
                None => ("", current),
            };
            self.subpackages
                .entry(SmolStr::new(parent))
                .or_default()
                .push(SmolStr::new(last));
            current = parent;
        }
    }

    pub fn len(&self) -> usize {
        self.summaries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.summaries.is_empty()
    }

    pub fn contains(&self, binary_name: &str) -> bool {
        self.classes.contains_key(binary_name)
    }

    pub fn summary(&self, binary_name: &str) -> Option<&ClassSummary> {
        self.classes
            .get(binary_name)
            .map(|e| &self.summaries[e.summary as usize])
    }

    pub fn summaries(&self) -> &[ClassSummary] {
        &self.summaries
    }

    /// `summaries()[summary]` 所在的容器。
    pub fn container_of_summary(&self, summary: u32) -> u32 {
        let starts = &self.summary_starts;
        starts[starts.partition_point(|(start, _)| *start <= summary) - 1].1
    }

    /// 只统计 `containers` 里的类的指纹（二进制名、容器和摘要）：路径没变但目录里的
    /// class 文件重新编译过时，用它判断重建后的类路径是否真的不同。同名类被更靠前的
    /// 容器遮蔽时摘要不可见，只记名字、容器和能不能导入。
    pub fn fingerprint_of(&self, containers: &[u32]) -> u64 {
        use std::hash::{Hash, Hasher};
        let wanted: FxHashSet<u32> = containers.iter().copied().collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut entries: Vec<_> = self
            .classes
            .iter()
            .filter(|(_, entry)| wanted.contains(&entry.container))
            .collect();
        entries.sort_unstable_by_key(|(name, _)| *name);
        for (name, entry) in entries {
            name.hash(&mut hasher);
            entry.container.hash(&mut hasher);
            let summary = &self.summaries[entry.summary as usize];
            summary.name.hash(&mut hasher);
            summary.access.hash(&mut hasher);
            summary.super_name.hash(&mut hasher);
            summary.interfaces.hash(&mut hasher);
            summary.at_own_path.hash(&mut hasher);
        }
        let mut shadowed: Vec<_> = self
            .shadowed
            .iter()
            .filter(|(_, copies)| copies.iter().any(|copy| wanted.contains(&copy.container)))
            .collect();
        shadowed.sort_unstable_by_key(|(name, _)| *name);
        for (name, copies) in shadowed {
            name.hash(&mut hasher);
            for copy in copies
                .iter()
                .filter(|copy| wanted.contains(&copy.container))
            {
                copy.hash(&mut hasher);
            }
        }
        let mut versioned: Vec<_> = self
            .versioned
            .iter()
            .filter(|(_, containers)| containers.iter().any(|c| wanted.contains(c)))
            .collect();
        versioned.sort_unstable_by_key(|(name, _)| *name);
        for (name, containers) in versioned {
            name.hash(&mut hasher);
            for container in containers.iter().filter(|c| wanted.contains(c)) {
                container.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// 读取并解析完整的 class 文件。
    pub fn load(&self, binary_name: &str) -> Option<ClassFile> {
        let entry = self.classes.get(binary_name)?;
        let bytes = self.containers[entry.container as usize].read_class(binary_name)?;
        match parse_class(&bytes) {
            Ok(class) => Some(class),
            Err(err) => {
                tracing::warn!("解析 {binary_name} 失败: {err}");
                None
            }
        }
    }

    /// 从指定的容器读取并解析 class 文件（同名的类在多个容器里时取其中某一份）。
    pub fn load_from(&self, container: u32, binary_name: &str) -> Option<ClassFile> {
        let bytes = self
            .containers
            .get(container as usize)?
            .read_class(binary_name)?;
        match parse_class(&bytes) {
            Ok(class) => Some(class),
            Err(err) => {
                tracing::warn!("解析 {binary_name} 失败: {err}");
                None
            }
        }
    }

    /// 这个类是否出现在不止一个容器里。
    pub fn is_shadowed(&self, binary_name: &str) -> bool {
        self.shadowed.contains_key(binary_name)
    }

    /// 类文件的原始字节（反编译要读方法体，[`ClassPath::load`] 不保留这些）。
    pub fn read_class_bytes(&self, binary_name: &str) -> Option<Vec<u8>> {
        let entry = self.classes.get(binary_name)?;
        self.containers[entry.container as usize].read_class(binary_name)
    }

    /// 从第 `container` 个容器读取类文件的原始字节。
    pub fn read_class_bytes_from(&self, container: u32, binary_name: &str) -> Option<Vec<u8>> {
        self.containers
            .get(container as usize)?
            .read_class(binary_name)
    }

    /// 每个容器里名为 `entry` 的资源（按容器顺序），附带容器的磁盘路径。
    pub fn read_resources(&self, entry: &str) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let found = self.read_resources_many(&[entry]).into_iter();
        found
            .map(|(idx, bytes)| (self.containers[idx as usize].path().to_path_buf(), bytes))
            .collect()
    }

    /// 同一个 jar 只扫一轮，避免按资源名反复遍历类路径时挤掉刚读过的 ZIP 目录。
    /// 结果顺序和按名字依次调用 `read_resources` 一致（同名时按类路径顺序）。
    /// 每一份带着容器的下标。
    pub fn read_resources_many(&self, entries: &[&str]) -> Vec<(u32, Vec<u8>)> {
        let mut groups = vec![Vec::new(); entries.len()];
        for (container, hits) in map_containers(&self.containers, |c| {
            if !c.may_have_resource(entries) {
                return Vec::new();
            }
            entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| c.read_resource(entry).map(|bytes| (i, bytes)))
                .collect::<Vec<_>>()
        })
        .into_iter()
        .enumerate()
        {
            for (i, bytes) in hits {
                groups[i].push((container as u32, bytes));
            }
        }
        groups.into_iter().flatten().collect()
    }

    /// Whether some container has the class below `META-INF/versions/N/`.
    pub fn has_versioned_class(&self, binary_name: &str) -> bool {
        self.versioned.contains_key(binary_name)
    }

    /// 类所在容器对应的磁盘路径（jar 文件等）。
    pub fn container_path(&self, binary_name: &str) -> Option<&std::path::Path> {
        let entry = self.classes.get(binary_name)?;
        Some(self.containers[entry.container as usize].path())
    }

    /// 容器的个数。容器下标就是 [`ClassPath::build`] 时传入的顺序。
    pub fn container_count(&self) -> usize {
        self.containers.len()
    }

    /// 第 `idx` 个容器对应的磁盘路径。
    pub fn container_path_at(&self, idx: usize) -> Option<&std::path::Path> {
        self.containers.get(idx).map(|c| c.path())
    }

    /// 磁盘路径为 `path` 的容器下标。路径按字面规整（去掉 `.` / `..`）后比较：
    /// `java-analyzer.toml` 里的 `../lib/x.jar` 和客户端拿到的绝对路径指的是同一个 jar。
    pub fn container_index(&self, path: &std::path::Path) -> Option<u32> {
        let paths = self.paths.get_or_init(|| {
            let mut paths = FxHashMap::default();
            for (i, container) in self.containers.iter().enumerate() {
                paths
                    .entry(lexically_normal(container.path()))
                    .or_insert(i as u32);
            }
            paths
        });
        paths.get(&lexically_normal(path)).copied()
    }

    /// 第 `idx` 个容器是不是 JDK 自带的类。
    pub fn is_jdk_container(&self, idx: u32) -> bool {
        self.containers
            .get(idx as usize)
            .is_some_and(|c| c.is_jdk())
    }

    /// The class is only in [repackaged jars](JarContainer::repackaged) and
    /// [class directories](DirContainer::other_languages). The first container
    /// tells: the JDK goes first in the index, and libraries have smaller numbers
    pub fn is_only_repackaged(&self, binary_name: &str) -> bool {
        self.classes
            .get(binary_name)
            .is_some_and(|entry| self.is_repackaged_container(entry.container))
    }

    /// See [`ClassContainer::watched_files`].
    pub fn watched_files(
        &self,
    ) -> impl Iterator<Item = (&std::path::Path, std::path::PathBuf, FileStamp)> {
        self.containers.iter().flat_map(|c| {
            let files = c.watched_files().into_iter();
            files.map(|(file, stamp)| (c.path(), file, stamp))
        })
    }

    pub fn is_repackaged_container(&self, idx: u32) -> bool {
        self.containers
            .get(idx as usize)
            .is_some_and(|c| c.is_repackaged())
    }

    /// See [`ClassContainer::bundled_libraries`].
    pub fn bundled_libraries(&self, idx: u32) -> &[PathBuf] {
        let container = self.containers.get(idx as usize);
        container.map_or(&[], |c| c.bundled_libraries())
    }

    /// 包含这个类的所有容器的下标：生效的那个在前，其余被它遮住的按顺序在后，放错路径的在最后。
    pub fn containers_of(&self, binary_name: &str) -> impl Iterator<Item = u32> + '_ {
        self.classes
            .get(binary_name)
            .map(|e| e.container)
            .into_iter()
            .chain(
                self.shadowed
                    .get(binary_name)
                    .into_iter()
                    .flatten()
                    .map(|copy| copy.container),
            )
    }

    /// 包里有没有 JDK 的类。JDK 9 起别处的同名包读不到，JDK 自己的包又不一定导出。
    pub fn is_jdk_package(&self, package: &str) -> bool {
        self.jdk_packages.contains(package)
    }

    /// 第 `container` 个容器里的顶层类 `binary_name` 是不是公开的，而且编译器按类名读得到。
    pub fn is_importable(&self, container: u32, binary_name: &str) -> bool {
        self.has_copy(container, binary_name, |public, at_own_path| {
            public && at_own_path
        })
    }

    /// 第 `container` 个容器里的类 `binary_name` 的路径和类名一致，编译器读得到。
    pub fn is_at_own_path(&self, container: u32, binary_name: &str) -> bool {
        self.has_copy(container, binary_name, |_, at_own_path| at_own_path)
    }

    /// 第 `container` 个容器里有 `accept(公开, 路径和类名一致)` 的 `binary_name`。
    fn has_copy(
        &self,
        container: u32,
        binary_name: &str,
        accept: impl Fn(bool, bool) -> bool,
    ) -> bool {
        let primary = self.classes.get(binary_name).is_some_and(|entry| {
            let summary = &self.summaries[entry.summary as usize];
            entry.container == container && accept(summary.is_public(), summary.at_own_path)
        });
        primary
            || self.shadowed.get(binary_name).is_some_and(|copies| {
                let mut copies = copies.iter().filter(|copy| copy.container == container);
                copies.any(|copy| accept(copy.public, copy.at_own_path))
            })
    }

    pub fn has_package(&self, package: &str) -> bool {
        self.packages.contains(package)
    }

    /// 包下的顶层类简单名（已排序）。
    pub fn package_classes(&self, package: &str) -> &[SmolStr] {
        self.package_classes.get(package).map_or(&[], Vec::as_slice)
    }

    /// 直接子包的最后一段名字（已排序）；`""` 表示根。
    pub fn subpackages(&self, package: &str) -> &[SmolStr] {
        self.subpackages.get(package).map_or(&[], Vec::as_slice)
    }

    /// 类路径上的模块：JDK 的各个模块、模块化 jar、普通 jar 对应的自动模块，和声明它的容器的下标。
    /// 几个容器声明了同名的模块时都在，按类路径的顺序。只有 `wanted` 的容器，别的也不读：要打开每个
    /// jar，几个窗口的加起来要好几秒。
    pub fn modules(
        &self,
        wanted: impl Fn(u32) -> bool,
    ) -> impl Iterator<Item = (&ModuleDescriptor, u32)> {
        let containers = 0..self.containers.len() as u32;
        let wanted: Vec<u32> = containers.filter(|idx| wanted(*idx)).collect();
        let found = map_containers(&wanted, |idx| {
            let idx = *idx as usize;
            self.modules[idx].get_or_init(|| self.containers[idx].modules())
        });
        let found = found.into_iter().zip(wanted);
        found.flat_map(|(modules, idx)| modules.iter().map(move |module| (module, idx)))
    }

    /// 直接继承 / 实现了给定类型的类。
    pub fn direct_subtypes(&self, binary_name: &str) -> impl Iterator<Item = &ClassSummary> {
        self.subtypes
            .get(binary_name)
            .into_iter()
            .flatten()
            .map(|idx| &self.summaries[*idx as usize])
    }
}

fn summarize_class(name: &str, bytes: &[u8]) -> Option<ClassSummary> {
    match parse_header(bytes) {
        Ok(header) => Some(ClassSummary {
            at_own_path: header.name == name,
            name: SmolStr::new(&header.name),
            access: header.access,
            super_name: header.super_name.as_deref().map(SmolStr::new),
            interfaces: header.interfaces.iter().map(SmolStr::new).collect(),
        }),
        Err(err) => {
            tracing::debug!("跳过 {name}: {err}");
            None
        }
    }
}

/// What [`ClassPath`] keeps of one container.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ContainerIndex {
    pub(crate) classes: Vec<ClassSummary>,
    /// See [`ClassContainer::versioned_classes`]
    pub(crate) versioned: Vec<SmolStr>,
}

/// 不经过缓存，直接读容器里每个类的类头。
pub(crate) fn index_container(container: &dyn ClassContainer) -> ContainerIndex {
    ContainerIndex {
        classes: container.class_summaries(),
        versioned: container
            .versioned_classes()
            .into_iter()
            .map(SmolStr::from)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有类名、父类是 `Object` 的最小 class 文件。
    pub(crate) fn simple_class_bytes(name: &str) -> Vec<u8> {
        fn utf8(bytes: &mut Vec<u8>, text: &str) {
            bytes.push(1);
            bytes.extend((text.len() as u16).to_be_bytes());
            bytes.extend(text.as_bytes());
        }
        let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        bytes.extend(5u16.to_be_bytes());
        utf8(&mut bytes, name);
        bytes.push(7);
        bytes.extend(1u16.to_be_bytes());
        utf8(&mut bytes, "java/lang/Object");
        bytes.push(7);
        bytes.extend(3u16.to_be_bytes());
        bytes.extend(0x0021u16.to_be_bytes());
        bytes.extend(2u16.to_be_bytes());
        bytes.extend(4u16.to_be_bytes());
        bytes.extend([0; 8]);
        bytes
    }

    #[test]
    fn dir_container_indexes_nested_classes_and_resources() {
        let dir = std::env::temp_dir().join(format!("ja-dir-container-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/C.class"), simple_class_bytes("a/b/C")).unwrap();
        std::fs::write(
            dir.join("a/b/C$Inner.class"),
            simple_class_bytes("a/b/C$Inner"),
        )
        .unwrap();
        std::fs::write(dir.join("a/b/notes.txt"), b"text").unwrap();
        std::fs::create_dir_all(dir.join("META-INF")).unwrap();
        std::fs::write(dir.join("META-INF/x.json"), b"{}").unwrap();

        let container = DirContainer::new(dir.clone());
        assert_eq!(
            container.class_names(),
            vec!["a/b/C".to_owned(), "a/b/C$Inner".to_owned()]
        );
        let header = parse_header(&container.read_class("a/b/C").unwrap()).unwrap();
        assert_eq!(header.name, "a/b/C");
        assert_eq!(
            container.read_resource("META-INF/x.json").as_deref(),
            Some(&b"{}"[..])
        );
        assert!(container.read_resource("../etc/passwd").is_none());
        assert!(container.read_class("../C").is_none());

        let missing = DirContainer::new(dir.join("missing"));
        assert!(missing.class_names().is_empty());
        assert!(missing.read_class("a/b/C").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without class files that are gone or that a source of the module has, and without resources.
    #[test]
    fn dir_container_with_classes_of_other_languages() {
        let dir = std::env::temp_dir().join(format!("ja-other-languages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let class = |name: &str, source: &str| {
            let mut bytes = simple_class_bytes(&format!("a/{name}"));
            // The entries 5 and 6 of the constant pool, which ends 14 bytes before the end
            let mut entries = Vec::new();
            for text in ["SourceFile", source] {
                entries.extend([1, 0, text.len() as u8]);
                entries.extend(text.as_bytes());
            }
            let pool_end = bytes.len() - 14;
            bytes.splice(pool_end..pool_end, entries);
            bytes[9] = 7;
            bytes.truncate(bytes.len() - 2);
            bytes.extend([0, 1, 0, 5, 0, 0, 0, 2, 0, 6]);
            bytes
        };
        let write = |file: &str, bytes: &[u8]| std::fs::write(dir.join(file), bytes).unwrap();
        write("a/Kt.class", &class("Kt", "Kt.kt"));
        write("a/Kt$In.class", &class("Kt$In", "Kt.kt"));
        write("a/Old.class", &class("Old", "Old.scala"));
        write("a/Java.class", &class("Java", "Java.java"));
        write("a/None.class", &simple_class_bytes("a/None"));
        // Not where javac looks for it
        write("a/Moved.class", &class("b/Moved", "Moved.kt"));
        write("x.json", b"{}");
        let read =
            || DirContainer::other_languages(&dir, |name| name == "a/Own", |name| name == "a/Old");
        let container = read().unwrap();
        assert_eq!(container.class_names(), ["a/Kt", "a/Kt$In"]);
        assert!(container.is_repackaged());
        assert!(container.read_class("a/Kt").is_some());
        assert!(container.read_class("a/Java").is_none());
        assert!(container.read_resource("x.json").is_none());
        assert_eq!(container.watched_files().len(), 2);

        let build = || ClassPath::build(vec![Arc::new(read().unwrap()) as Arc<dyn ClassContainer>]);
        let built = build();
        assert!(built.same_files(&build()));
        write("a/Kt.class", &class("Kt", "Kt2.kt"));
        assert!(!built.same_files(&build()));

        // A file that is not complete yet is no class, but has to be read again
        std::fs::remove_file(dir.join("a/Kt$In.class")).unwrap();
        let complete = class("Kt", "Kt.kt");
        for length in [20, complete.len() - 1] {
            write("a/Kt.class", &complete[..length]);
            assert_eq!(read().unwrap().watched_files().len(), 1);
            assert!(!build().contains("a/Kt"));
        }
        // Nor is one that cannot be read now. Root can read every file
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write("a/Kt.class", &complete);
            let file = dir.join("a/Kt.class");
            let set_mode = |mode| {
                let permissions = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&file, permissions).unwrap();
            };
            set_mode(0o000);
            if std::fs::read(&file).is_err() {
                assert_eq!(read().unwrap().watched_files().len(), 1);
                assert!(!build().contains("a/Kt"));
            }
            set_mode(0o644);
            assert!(build().contains("a/Kt"));
        }
        std::fs::remove_file(dir.join("a/Kt.class")).unwrap();
        assert!(read().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batched_resources_keep_name_then_classpath_order() {
        let dir = std::env::temp_dir().join(format!("ja-resources-{}", std::process::id()));
        let mut containers: Vec<Arc<dyn ClassContainer>> = Vec::new();
        for name in ["one", "two"] {
            let root = dir.join(name);
            std::fs::create_dir_all(&root).unwrap();
            for file in ["a", "b"] {
                std::fs::write(root.join(file), format!("{name}-{file}")).unwrap();
            }
            containers.push(Arc::new(DirContainer::new(root)));
        }
        let path = ClassPath::build(containers);
        let entries = path.read_resources_many(&["b", "missing", "a"]);
        let contents: Vec<_> = entries
            .iter()
            .map(|(_, bytes)| std::str::from_utf8(bytes).unwrap())
            .collect();
        assert_eq!(contents, ["one-b", "two-b", "one-a", "two-a"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn batched_resources_of_jars_follow_a_replaced_jar() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ja-jar-resources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |jar: &str, entry: &str, text: &str| {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            zip.start_file(entry, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
            let new = dir.join("new");
            std::fs::write(&new, zip.finish().unwrap().into_inner()).unwrap();
            std::fs::rename(new, dir.join(jar)).unwrap();
        };
        write("one.jar", "META-INF/a.json", "one");
        write("two.jar", "META-INF/b.json", "two");
        let mut path = ClassPath::default();
        for jar in ["one.jar", "two.jar"] {
            path = path.with_container(Arc::new(JarContainer::new(dir.join(jar))));
        }
        let read = || -> Vec<String> {
            path.read_resources_many(&["META-INF/a.json"])
                .into_iter()
                .map(|(_, bytes)| String::from_utf8(bytes).unwrap())
                .collect()
        };
        assert_eq!(read(), ["one"]);
        write("two.jar", "META-INF/a.json", "new two");
        assert_eq!(read(), ["one", "new two"]);
        write("one.jar", "META-INF/b.json", "new one");
        assert_eq!(read(), ["new two"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn class_path_fingerprint_tracks_container_contents() {
        let dir = std::env::temp_dir().join(format!("ja-fingerprint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/C.class"), simple_class_bytes("a/C")).unwrap();

        let build = || {
            ClassPath::build(vec![
                Arc::new(DirContainer::new(dir.clone())) as Arc<dyn ClassContainer>
            ])
        };
        let first = build();
        assert_eq!(first.fingerprint_of(&[0]), build().fingerprint_of(&[0]));
        // 不统计的容器不影响指纹
        assert_eq!(
            first.fingerprint_of(&[]),
            ClassPath::default().fingerprint_of(&[])
        );
        // 同名 class 文件内容变了：目录 mtime 不变，但重新索引后指纹必须变化
        std::fs::write(dir.join("a/C.class"), simple_class_bytes("a/D")).unwrap();
        assert_ne!(first.fingerprint_of(&[0]), build().fingerprint_of(&[0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disk_cache_feature_controls_filesystem_io() {
        use std::{io::Write, process::Command};
        const CHILD: &str = "JA_DISK_CACHE_FEATURE_TEST_ROOT";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = std::path::PathBuf::from(root);
            let jar = root.join("classes.jar");
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
            zip.start_file("p/C.class", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(&simple_class_bytes("p/C")).unwrap();
            zip.finish().unwrap();

            let build = || ClassPath::build(vec![Arc::new(JarContainer::new(jar.clone()))]);
            let first = build();
            assert_eq!(first.summaries().len(), 1);
            assert!(first.load("p/C").is_some());
            let second = build();
            assert_eq!(first.summaries(), second.summaries());
            let index = root.join("cache/java-analyzer/index");
            if cfg!(feature = "disk-cache") {
                assert!(!first.same_files(&second));
                assert!(second.same_files(&build()));
                assert_eq!(
                    std::fs::read_dir(index)
                        .unwrap()
                        .filter_map(Result::ok)
                        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "idx"))
                        .count(),
                    1
                );
            } else {
                assert!(first.same_files(&second));
                assert!(!root.join("cache").exists());
            }
            return;
        }
        let root =
            std::env::temp_dir().join(format!("ja-disk-cache-feature-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::disk_cache_feature_controls_filesystem_io",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn same_files_follows_the_disk() {
        let dir = std::env::temp_dir().join(format!("ja-same-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("a.jar");
        let build = |container: Arc<dyn ClassContainer>| ClassPath::build(vec![container]);
        let build_jar = || build(Arc::new(JarContainer::new(jar.clone())));
        // 还没下载的 jar 也算没变，出现之后就变了
        let missing = build_jar();
        assert!(missing.same_files(&build_jar()));
        std::fs::write(&jar, "one").unwrap();
        // 索引刚建好的那一份下次总是换掉
        let indexed = build_jar();
        assert_eq!(
            indexed.same_files(&build_jar()),
            !cfg!(feature = "disk-cache")
        );
        let first = build_jar();
        assert!(!missing.same_files(&first));
        assert!(first.same_files(&build_jar()));
        let packaged = |contents| {
            let container = JarContainer::repackaged(jar.clone(), Default::default());
            build(Arc::new(container.with_bundled(Vec::new(), contents)))
        };
        packaged(1);
        let bundled = packaged(1);
        std::fs::write(&jar, "other").unwrap();
        assert!(!first.same_files(&build_jar()));
        // The jar of a module, written again with the same classes
        assert!(bundled.same_files(&packaged(1)));
        packaged(2);
        assert!(!bundled.same_files(&packaged(2)));
        // 大小、修改时间都不变的替换
        #[cfg(unix)]
        {
            build_jar();
            let second = build_jar();
            let modified = std::fs::metadata(&jar).unwrap().modified().unwrap();
            let replacement = dir.join("b.jar");
            std::fs::write(&replacement, "again").unwrap();
            let file = std::fs::File::options().write(true).open(&replacement);
            file.unwrap().set_modified(modified).unwrap();
            std::fs::rename(&replacement, &jar).unwrap();
            assert!(!second.same_files(&build_jar()));
        }
        // 同一个 jar 改由 JDK 提供
        let as_jdk = build(Arc::new(JarContainer::jdk(jar.clone())));
        assert!(!as_jdk.same_files(&build_jar()));
        assert!(!first.same_files(&ClassPath::default()));
        // 目录里的 class 文件重新编译过也看不出来
        let build_dir = || build(Arc::new(DirContainer::new(dir.clone())));
        assert!(!build_dir().same_files(&build_dir()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 每一份副本各算各的：非公开的、放错路径的（可执行 jar 的 `BOOT-INF/classes/`）不能导入。
    #[test]
    fn importable_is_decided_per_copy() {
        struct Classes(bool, Vec<(&'static str, &'static str, bool)>);
        impl ClassContainer for Classes {
            fn display_name(&self) -> String {
                "classes".into()
            }
            fn path(&self) -> &std::path::Path {
                std::path::Path::new("/nonexistent/classes.jar")
            }
            fn class_names(&self) -> Vec<String> {
                Vec::new()
            }
            fn read_class(&self, _: &str) -> Option<Vec<u8>> {
                None
            }
            fn for_each_class(&self, f: &mut dyn FnMut(&str, &[u8])) {
                for (entry, name, public) in &self.1 {
                    let mut bytes = simple_class_bytes(name);
                    // 访问标志在末尾的 类、父类、4 个计数 之前
                    let access = bytes.len() - 13;
                    assert_eq!(bytes[access], 0x21);
                    bytes[access] = 0x20 | u8::from(*public);
                    f(entry, &bytes);
                }
            }
            fn is_jdk(&self) -> bool {
                self.0
            }
        }
        let build = |third_public| {
            ClassPath::build(vec![
                Arc::new(Classes(
                    false,
                    vec![
                        ("a/C", "a/C", true),
                        ("BOOT-INF/classes/a/Boot", "a/Boot", true),
                        ("BOOT-INF/classes/a/Both", "a/Both", true),
                        ("a/Both", "a/Both", true),
                    ],
                )) as Arc<dyn ClassContainer>,
                Arc::new(Classes(
                    false,
                    vec![("a/C", "a/C", false), ("a/Boot", "a/Boot", true)],
                )),
                Arc::new(Classes(false, vec![("a/C", "a/C", third_public)])),
                Arc::new(Classes(true, vec![("j/Jdk", "j/Jdk", true)])),
            ])
        };
        let path = build(true);
        let importable = |name: &str| -> Vec<u32> {
            path.containers_of(name)
                .filter(|&c| path.is_importable(c, name))
                .collect()
        };
        assert_eq!(importable("a/C"), [0, 2]);
        assert_eq!(importable("a/Boot"), [1]);
        // 编译器读不到放错路径的那一份，它排在前面也不遮蔽别处的
        assert_eq!(path.containers_of("a/Boot").collect::<Vec<_>>(), [1, 0]);
        assert!(path.summary("a/Boot").unwrap().at_own_path);
        assert!(path.is_importable(0, "a/Both"));
        assert!(!path.is_importable(1, "a/Both"));
        assert!(path.is_jdk_package("j") && !path.is_jdk_package("a"));
        for (idx, summary) in path.summaries().iter().enumerate() {
            let first = path.containers_of(&summary.name).next();
            assert_eq!(Some(path.container_of_summary(idx as u32)), first);
        }

        // 被遮蔽的那一份改成非公开：指纹要变，不然查到的还是旧结果
        assert_eq!(path.fingerprint_of(&[2]), build(true).fingerprint_of(&[2]));
        assert_ne!(path.fingerprint_of(&[2]), build(false).fingerprint_of(&[2]));
    }

    #[test]
    fn name_helpers() {
        assert_eq!(simple_name("java/util/Map$Entry"), "Entry");
        assert_eq!(simple_name("Foo"), "Foo");
        assert_eq!(package_of("java/util/Map$Entry"), "java/util");
        assert_eq!(package_of("Foo"), "");
    }

    #[test]
    fn lexical_path_normalization() {
        use std::path::Path;
        assert_eq!(
            lexically_normal(Path::new("/a/b/../c/./d.jar")),
            Path::new("/a/c/d.jar")
        );
        assert_eq!(
            lexically_normal(Path::new("../lib/x.jar")),
            Path::new("../lib/x.jar")
        );
        // 根目录的 `..` 还是根目录
        assert_eq!(lexically_normal(Path::new("/../x")), Path::new("/x"));
        assert_eq!(lexically_normal(Path::new("a/../../b")), Path::new("../b"));
    }

    /// 只导出一个包的 `module-info.class`。
    fn module_info_bytes(module: &str, package: &str) -> Vec<u8> {
        let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 53];
        let utf8 = |bytes: &mut Vec<u8>, text: &str| {
            bytes.push(1);
            bytes.extend((text.len() as u16).to_be_bytes());
            bytes.extend(text.as_bytes());
        };
        bytes.extend(8u16.to_be_bytes());
        utf8(&mut bytes, "module-info"); // 1
        bytes.push(7); // 2: Class
        bytes.extend(1u16.to_be_bytes());
        utf8(&mut bytes, "Module"); // 3
        utf8(&mut bytes, module); // 4
        bytes.push(19); // 5: Module
        bytes.extend(4u16.to_be_bytes());
        utf8(&mut bytes, package); // 6
        bytes.push(20); // 7: Package
        bytes.extend(6u16.to_be_bytes());
        bytes.extend(0x8000u16.to_be_bytes()); // ACC_MODULE
        bytes.extend(2u16.to_be_bytes());
        bytes.extend([0; 8]); // 父类、接口、字段、方法
        bytes.extend(1u16.to_be_bytes());
        bytes.extend(3u16.to_be_bytes());
        bytes.extend(22u32.to_be_bytes());
        for value in [5u16, 0, 0, 0, 1, 7, 0, 0, 0, 0, 0] {
            bytes.extend(value.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn versioned_classes_are_known_per_class_path() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ja-versioned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_jar = |name: &str, entries: &[&str]| {
            let path = dir.join(name);
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            for entry in entries {
                zip.start_file(*entry, zip::write::SimpleFileOptions::default())
                    .unwrap();
                let name = entry.rsplit('/').next().unwrap();
                let name = format!("a/{}", name.trim_end_matches(".class"));
                zip.write_all(&simple_class_bytes(&name)).unwrap();
            }
            zip.finish().unwrap();
            path
        };
        let multi_release = write_jar(
            "multi.jar",
            &[
                "a/C.class",
                "META-INF/versions/11/a/C.class",
                "META-INF/versions/17/a/C.class",
                "META-INF/versions/17/a/Only.class",
                "META-INF/versions/8/a/TooOld.class",
                "META-INF/versions/x/a/NoRelease.class",
                "META-INF/versions/9/module-info.class",
                "META-INF/versions/9/a/readme.txt",
            ],
        );
        let plain = write_jar("plain.jar", &["a/Plain.class", "a/Only.class"]);
        let versions = dir.join("classes/META-INF/versions/21/b");
        std::fs::create_dir_all(&versions).unwrap();
        std::fs::write(versions.join("D.class"), simple_class_bytes("b/D")).unwrap();

        assert_eq!(
            JarContainer::new(multi_release.clone()).versioned_classes(),
            ["a/C", "a/Only"]
        );
        let visible = FxHashSet::from_iter(["a/C".to_owned()]);
        assert!(JarContainer::repackaged(multi_release.clone(), visible)
            .versioned_classes()
            .is_empty());

        let build = || {
            ClassPath::build(vec![
                Arc::new(JarContainer::new(plain.clone())) as Arc<dyn ClassContainer>,
                Arc::new(JarContainer::new(multi_release.clone())),
                Arc::new(DirContainer::new(dir.join("classes"))),
            ])
        };
        let versioned = |path: &ClassPath| {
            ["a/C", "a/Only", "a/Plain", "a/TooOld", "b/D"]
                .into_iter()
                .filter(|name| path.has_versioned_class(name))
                .collect::<Vec<_>>()
        };
        let first = build();
        assert_eq!(versioned(&first), ["a/C", "a/Only"]);
        // Again, normally from the index cache
        assert_eq!(versioned(&build()), ["a/C", "a/Only"]);

        // A replaced jar
        std::fs::remove_file(&multi_release).unwrap();
        write_jar(
            "multi.jar",
            &["a/C.class", "META-INF/versions/9/a/Plain.class"],
        );
        let replaced = build();
        assert_eq!(versioned(&replaced), ["a/Plain"]);
        assert_ne!(first.fingerprint_of(&[1]), replaced.fingerprint_of(&[1]));
        assert_eq!(first.fingerprint_of(&[0]), replaced.fingerprint_of(&[0]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unlisted_classes_follow_the_manifest_and_versions() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ja-unlisted-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("classes")).unwrap();
        let write_jar = |name: &str, manifest: &str, class: &str| {
            let mut jar = zip::ZipWriter::new(std::fs::File::create(dir.join(name)).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            jar.start_file("meta-inf/Manifest.mf", options).unwrap();
            jar.write_all(manifest.as_bytes()).unwrap();
            jar.start_file(class, options).unwrap();
            jar.finish().unwrap();
        };
        write_jar(
            "a.jar",
            "Class-Path: classes/ missing.jar b.\r\n jar\r\n",
            "demo/A.class",
        );
        write_jar(
            "b.jar",
            "A: b\rClass-Path: classes/../b.jar FILE:c%20d.jar\r",
            "demo/B.class",
        );
        write_jar("c d.jar", "", "META-INF/versions/9/demo/C.class");

        let (classes, dirs) = unlisted_classes(&dir.join("a.jar"));
        let mut classes: Vec<_> = classes.into_iter().collect();
        classes.sort();
        assert_eq!(classes, ["demo/B", "demo/C"]);
        assert_eq!(dirs, [dir.join("classes")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drive_paths_of_file_urls() {
        use crate::container::without_slash_before_drive;
        for (path, expected) in [
            ("/C:/lib/a.jar", "C:/lib/a.jar"),
            ("///d:/lib/a.jar", "d:/lib/a.jar"),
            ("C:/lib/a.jar", "C:/lib/a.jar"),
            ("//server/share/a.jar", "//server/share/a.jar"),
            ("/home/me/a.jar", "/home/me/a.jar"),
            ("lib/a.jar", "lib/a.jar"),
        ] {
            assert_eq!(without_slash_before_drive(path), expected);
        }
    }

    #[test]
    fn module_declaration_in_multi_release_jar() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ja-mr-jar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_jar = |name: &str, manifest: &str| {
            let path = dir.join(name);
            let mut jar = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            let entries = [
                ("META-INF/MANIFEST.MF", manifest.as_bytes().to_vec()),
                (
                    "META-INF/versions/9/module-info.class",
                    module_info_bytes("demo.old", "demo/api"),
                ),
                (
                    "META-INF/versions/11/module-info.class",
                    module_info_bytes("demo.lib", "demo/api"),
                ),
            ];
            for (entry, bytes) in entries {
                jar.start_file(entry, options).unwrap();
                jar.write_all(&bytes).unwrap();
            }
            jar.finish().unwrap();
            JarContainer::new(path)
        };

        // 多版本 jar：取版本号最高的模块声明
        let jar = write_jar(
            "demo-1.0.jar",
            "Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
        );
        let modules = jar.modules();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].name, "demo.lib");
        assert!(!modules[0].automatic);
        assert_eq!(modules[0].exports[0].0, "demo/api");

        // 不是多版本 jar 时 `META-INF/versions/` 不生效：按文件名当自动模块
        let plain = write_jar("other-1.0.jar", "Manifest-Version: 1.0\r\n");
        let modules = plain.modules();
        assert_eq!(modules[0].name, "other");
        assert!(modules[0].automatic);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有这些模块的容器，数一数它们被读了几次。
    struct Modules(&'static [&'static str], std::sync::atomic::AtomicUsize);

    impl ClassContainer for Modules {
        fn display_name(&self) -> String {
            String::new()
        }
        fn path(&self) -> &std::path::Path {
            "".as_ref()
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
        fn modules(&self) -> Vec<ModuleDescriptor> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let module = |name: &&str| ModuleDescriptor {
                name: (*name).to_owned(),
                ..Default::default()
            };
            self.0.iter().map(module).collect()
        }
    }

    #[test]
    fn modules_are_read_once_from_the_wanted_containers() {
        let new = |names| Arc::new(Modules(names, Default::default()));
        let containers = [
            new(&["java.sql", "java.base"]),
            new(&["shared"]),
            new(&[]),
            new(&["shared", "other"]),
            new(&["far"]),
        ];
        let reads = || {
            let reads = containers.iter();
            reads
                .map(|c| c.1.load(std::sync::atomic::Ordering::Relaxed))
                .collect::<Vec<_>>()
        };
        let as_containers = containers.iter().cloned();
        let class_path = ClassPath::build(as_containers.map(|c| c as _).collect());
        let modules = |class_path: &ClassPath, wanted: &[u32]| {
            let modules = class_path.modules(|idx| wanted.contains(&idx));
            modules
                .map(|(module, idx)| (module.name.clone(), idx))
                .collect::<Vec<_>>()
        };
        let named = |all: &[(&str, u32)]| {
            let all = all.iter().map(|(name, idx)| (name.to_string(), *idx));
            all.collect::<Vec<_>>()
        };
        let near = [
            ("java.sql", 0),
            ("java.base", 0),
            ("shared", 1),
            ("shared", 3),
            ("other", 3),
        ];
        assert_eq!(reads(), [0, 0, 0, 0, 0]);
        for _ in 0..2 {
            assert_eq!(modules(&class_path, &[3, 0, 1, 2]), named(&near));
            assert_eq!(reads(), [1, 1, 1, 1, 0]);
        }
        assert_eq!(modules(&class_path, &[3]), named(&near[3..]));
        assert_eq!(modules(&class_path, &[]), []);
        let mut all = near.to_vec();
        all.push(("far", 4));
        assert_eq!(modules(&class_path, &[0, 1, 2, 3, 4]), named(&all));
        assert_eq!(reads(), [1, 1, 1, 1, 1]);

        let more = class_path.with_container(new(&["last"]));
        all.push(("last", 5));
        assert_eq!(modules(&more, &[0, 1, 2, 3, 4, 5]), named(&all));
        assert_eq!(reads(), [1, 1, 1, 1, 1]);
    }

    #[test]
    fn automatic_module_names() {
        use crate::container::automatic_module_name;
        assert_eq!(
            automatic_module_name("commons-lang3-3.12.0.jar", None).as_deref(),
            Some("commons.lang3")
        );
        assert_eq!(
            automatic_module_name("guava-33.0-jre.jar", None).as_deref(),
            Some("guava")
        );
        assert_eq!(
            automatic_module_name(
                "x.jar",
                Some("Manifest-Version: 1.0\r\nAutomatic-Module-Name: org.example.x\r\n")
            )
            .as_deref(),
            Some("org.example.x")
        );
    }

    #[test]
    fn anonymous_detection() {
        let mk = |name: &str| ClassSummary {
            name: SmolStr::new(name),
            access: 0,
            super_name: None,
            interfaces: vec![],
            at_own_path: true,
        };
        assert!(mk("a/B$1").is_anonymous_or_local());
        assert!(mk("a/B$1Local").is_anonymous_or_local());
        assert!(!mk("a/B$Inner").is_anonymous_or_local());
        assert!(!mk("a/B").is_anonymous_or_local());
    }

    /// 数一数 `path()` 被读了几次的空容器。
    struct PathContainer(std::path::PathBuf, std::sync::atomic::AtomicUsize);

    impl ClassContainer for PathContainer {
        fn display_name(&self) -> String {
            String::new()
        }
        fn path(&self) -> &std::path::Path {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            &self.0
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
    }

    fn path_container(path: &str) -> Arc<PathContainer> {
        Arc::new(PathContainer(path.into(), Default::default()))
    }

    /// 不经过 [`ClassPath::build`]：它会按路径写磁盘上的索引缓存。
    fn path_class_path(containers: Vec<Arc<dyn ClassContainer>>) -> ClassPath {
        ClassPath {
            containers,
            ..ClassPath::default()
        }
    }

    #[test]
    fn container_index_normalizes_paths_and_prefers_the_first() {
        use std::path::Path;
        let class_path = path_class_path(vec![
            path_container("/w/lib/a.jar"),
            path_container("/w/app/../lib/./b.jar"),
            path_container("/w/lib/b.jar"),
            // 多个平台时没用到的库占位，路径是空的
            path_container(""),
            path_container(""),
        ]);
        let index = |path: &str| class_path.container_index(Path::new(path));
        assert_eq!(index("/w/lib/a.jar"), Some(0));
        assert_eq!(index("/w/x/.././lib/a.jar"), Some(0));
        assert_eq!(index("/w/lib/b.jar"), Some(1));
        assert_eq!(index("/w/app/../lib/./b.jar"), Some(1));
        assert_eq!(index("/w/lib/c.jar"), None);
        assert_eq!(index(""), Some(3));

        // 查过之后再加的容器也要找得到，原来那份不受影响
        let extended = class_path
            .with_container(path_container("/w/lib/a.jar"))
            .with_container(path_container("/w/lib/c.jar"));
        assert_eq!(extended.container_index(Path::new("/w/lib/a.jar")), Some(0));
        assert_eq!(extended.container_index(Path::new("/w/lib/c.jar")), Some(6));
        assert_eq!(index("/w/lib/c.jar"), None);
    }

    /// 切换分支时每个变动的文件都要查一次，不能每次都把所有容器比一遍。
    #[test]
    fn container_index_does_not_scan_the_containers_every_time() {
        let container = path_container("/w/lib/a.jar");
        let class_path = path_class_path(vec![container.clone()]);
        let reads = || container.1.load(std::sync::atomic::Ordering::Relaxed);
        class_path.container_index("/w/src/A.java".as_ref());
        let after_first = reads();
        for _ in 0..10 {
            class_path.container_index("/w/src/B.java".as_ref());
        }
        assert_eq!(reads(), after_first);
    }
}
