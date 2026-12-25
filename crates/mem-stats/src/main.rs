//! `ja-mem-stats <工程目录>...`：在独立进程里统计一次完整分析各阶段的内存分配与释放。
//!
//! 工具用自定义 [`GlobalAlloc`] 包住 `std::alloc::System`，按 `Relaxed` 原子计数记录累计分配
//! 字节 / 次数、累计释放字节 / 次数、当前存活字节和峰值；每个阶段结束后打印本阶段增量。
//! 建议以 release 模式单独运行每个工程（进程隔离，避免上一次的缓存与分配器状态干扰）：
//!
//! ```text
//! cargo run --release -p mem-stats -- <工程目录>
//! cargo run --release -p mem-stats -- --offline <工程目录>
//! cargo run --release -p mem-stats -- --json --offline <工程目录>
//! ```
//!
//! 选项：`--offline` 禁止 Maven / Gradle 外部命令（只做静态导入）；`--json` 输出机器可读结果；
//! `--help` 查看用法。

use std::{
    alloc::{GlobalAlloc, Layout, System},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use base_db::SourceRootKind;
use ide::{AnalysisHost, Change, DiagnosticsConfig, FileChange, FileKind};
use rayon::prelude::*;
use serde_json::json;
use vfs::Vfs;

/// 全局分配计数。只在分配器里用原子操作更新，不分配内存、不拿锁。
struct Counters {
    live_bytes: AtomicU64,
    peak_bytes: AtomicU64,
    alloc_bytes: AtomicU64,
    freed_bytes: AtomicU64,
    alloc_count: AtomicU64,
    dealloc_count: AtomicU64,
    realloc_count: AtomicU64,
}

static COUNTERS: Counters = Counters {
    live_bytes: AtomicU64::new(0),
    peak_bytes: AtomicU64::new(0),
    alloc_bytes: AtomicU64::new(0),
    freed_bytes: AtomicU64::new(0),
    alloc_count: AtomicU64::new(0),
    dealloc_count: AtomicU64::new(0),
    realloc_count: AtomicU64::new(0),
};

#[inline]
fn on_alloc(size: usize) {
    let size = size as u64;
    COUNTERS.alloc_bytes.fetch_add(size, Ordering::Relaxed);
    COUNTERS.alloc_count.fetch_add(1, Ordering::Relaxed);
    let live = COUNTERS.live_bytes.fetch_add(size, Ordering::Relaxed) + size;
    COUNTERS.peak_bytes.fetch_max(live, Ordering::Relaxed);
}

#[inline]
fn on_dealloc(size: usize) {
    let size = size as u64;
    COUNTERS.freed_bytes.fetch_add(size, Ordering::Relaxed);
    COUNTERS.dealloc_count.fetch_add(1, Ordering::Relaxed);
    COUNTERS.live_bytes.fetch_sub(size, Ordering::Relaxed);
}

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            on_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            on_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        on_dealloc(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            // 旧块按释放计、新块按分配计，alloc_bytes - freed_bytes 始终等于 live_bytes
            let old = layout.size() as u64;
            let new = new_size as u64;
            COUNTERS.realloc_count.fetch_add(1, Ordering::Relaxed);
            COUNTERS.alloc_bytes.fetch_add(new, Ordering::Relaxed);
            COUNTERS.freed_bytes.fetch_add(old, Ordering::Relaxed);
            let live = if new >= old {
                COUNTERS.live_bytes.fetch_add(new - old, Ordering::Relaxed) + (new - old)
            } else {
                COUNTERS.live_bytes.fetch_sub(old - new, Ordering::Relaxed) - (old - new)
            };
            COUNTERS.peak_bytes.fetch_max(live, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[derive(Clone, Copy, Debug)]
struct MemSnapshot {
    live: u64,
    peak: u64,
    alloc_bytes: u64,
    freed_bytes: u64,
    alloc_count: u64,
    dealloc_count: u64,
    realloc_count: u64,
}

fn snapshot() -> MemSnapshot {
    MemSnapshot {
        live: COUNTERS.live_bytes.load(Ordering::Relaxed),
        peak: COUNTERS.peak_bytes.load(Ordering::Relaxed),
        alloc_bytes: COUNTERS.alloc_bytes.load(Ordering::Relaxed),
        freed_bytes: COUNTERS.freed_bytes.load(Ordering::Relaxed),
        alloc_count: COUNTERS.alloc_count.load(Ordering::Relaxed),
        dealloc_count: COUNTERS.dealloc_count.load(Ordering::Relaxed),
        realloc_count: COUNTERS.realloc_count.load(Ordering::Relaxed),
    }
}

struct StageRow {
    name: &'static str,
    elapsed: Duration,
    before: MemSnapshot,
    after: MemSnapshot,
}

fn delta_u64(after: u64, before: u64) -> String {
    let diff = after as i128 - before as i128;
    if diff >= 0 {
        format!("+{diff}")
    } else {
        format!("{diff}")
    }
}

fn print_header() {
    println!(
        "{:<22} {:>10} {:>14} {:>14} {:>14} {:>14} {:>14} {:>12} {:>12} {:>10}",
        "stage",
        "time",
        "delta_live",
        "live",
        "peak",
        "alloc_bytes",
        "free_bytes",
        "allocs",
        "frees",
        "reallocs"
    );
}

fn report_stage(row: &StageRow) {
    println!(
        "{:<22} {:>10} {:>14} {:>14} {:>14} {:>14} {:>14} {:>12} {:>12} {:>10}",
        row.name,
        format!("{:.2?}", row.elapsed),
        delta_u64(row.after.live, row.before.live),
        row.after.live,
        row.after.peak,
        delta_u64(row.after.alloc_bytes, row.before.alloc_bytes),
        delta_u64(row.after.freed_bytes, row.before.freed_bytes),
        delta_u64(row.after.alloc_count, row.before.alloc_count),
        delta_u64(row.after.dealloc_count, row.before.dealloc_count),
        delta_u64(row.after.realloc_count, row.before.realloc_count),
    );
}

fn record_stage(
    stages: &mut Vec<StageRow>,
    json_mode: bool,
    name: &'static str,
    start: Instant,
    before: MemSnapshot,
    after: MemSnapshot,
) {
    let row = StageRow {
        name,
        elapsed: start.elapsed(),
        before,
        after,
    };
    if !json_mode {
        report_stage(&row);
    }
    stages.push(row);
}

fn note(notes: &mut Vec<String>, json_mode: bool, text: String) {
    if !json_mode {
        println!("{text}");
    }
    notes.push(text);
}

/// 进程常驻内存（`VmRSS`）与峰值（`VmHWM`），仅 Linux 可用。
fn proc_memory_kb() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| -> Option<u64> {
        status
            .lines()
            .find(|line| line.starts_with(name))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    Some((field("VmRSS:")?, field("VmHWM:")?))
}

struct Options {
    roots: Vec<PathBuf>,
    offline: bool,
    json: bool,
}

fn parse_args() -> anyhow::Result<Options> {
    let mut roots = Vec::new();
    let mut offline = false;
    let mut json = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--offline" => offline = true,
            "--json" => json = true,
            "--help" | "-h" => {
                println!(
                    "用法: ja-mem-stats [--offline] [--json] <工程目录>...\n\n\
                     --offline  禁止调用 mvn / gradle 外部命令，只做静态导入（便于复现测量）\n\
                     --json     以 JSON 输出各阶段与合计，便于自动化对比"
                );
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                anyhow::bail!("不认识的参数 `{other}`（--help 查看用法）");
            }
            other => roots.push(PathBuf::from(other)),
        }
    }
    anyhow::ensure!(!roots.is_empty(), "至少需要一个工程目录（--help 查看用法）");
    Ok(Options {
        roots,
        offline,
        json,
    })
}

fn main() -> anyhow::Result<()> {
    // 大工程的深层递归推断需要较大的线程栈（与 `analysis-stats` 一致）。
    let pool = rayon::ThreadPoolBuilder::new()
        .stack_size(64 * 1024 * 1024)
        .build()
        .map_err(|err| anyhow::anyhow!("failed to build the analysis thread pool: {err}"))?;
    pool.install(run)
}

fn run() -> anyhow::Result<()> {
    let options = parse_args()?;
    let json_mode = options.json;
    let roots = options
        .roots
        .iter()
        .map(|root| project_model::canonicalize(root))
        .collect::<Result<Vec<_>, _>>()?;

    let initial = snapshot();
    let mut last = initial;
    let mut stages: Vec<StageRow> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    if !json_mode {
        print_header();
        println!(
            "{:<22} {:>10} {:>14} {:>14} {:>14} {:>14} {:>14} {:>12} {:>12} {:>10}",
            "baseline", "-", "-", initial.live, initial.peak, "-", "-", "-", "-", "-"
        );
    }

    let start = Instant::now();
    let load_options = project_model::LoadOptions {
        jdk_home: None,
        maven_use_cli: !options.offline,
        maven_in_background: false,
        gradle_allow_run: !options.offline,
        excluded_folders: Vec::new(),
    };
    let project = project_model::load_projects(&roots, &load_options);
    let after = snapshot();
    record_stage(&mut stages, json_mode, "load_projects", start, last, after);
    last = after;
    let platforms = project.platforms;
    let graph = Arc::new(project.graph);
    note(
        &mut notes,
        json_mode,
        format!(
            "  工程: {:?}, {} 个模块, {} 个依赖, JDK: {}, {} 条提示",
            project.kind,
            graph.modules.len(),
            graph.libraries.len(),
            graph
                .jdk
                .as_ref()
                .map_or_else(|| "未找到".to_owned(), |jdk| format!("{}", jdk.version)),
            project.messages.len(),
        ),
    );

    let start = Instant::now();
    let class_path = project_model::build_class_paths(&graph, &platforms);
    let class_count = class_path.class_count();
    let after = snapshot();
    record_stage(
        &mut stages,
        json_mode,
        "build_class_paths",
        start,
        last,
        after,
    );
    last = after;
    note(
        &mut notes,
        json_mode,
        format!("  类路径: {class_count} 个类"),
    );

    let start = Instant::now();
    let encodings = vfs::SourceEncodings::new(graph.source_root_encodings());
    let files = vfs::load_java_files(&graph.all_source_roots(), &encodings);
    let lines: usize = files.iter().map(|f| f.text.lines().count()).sum();
    let mut vfs = Vfs::default();
    let module_roots: Vec<PathBuf> = graph.modules.iter().map(|m| m.root.clone()).collect();
    let resources: Vec<base_db::ResourceFile> = vfs::load_spring_configs(&module_roots)
        .into_iter()
        .chain(vfs::load_dir_configs(
            &module_roots,
            &graph.all_source_roots(),
        ))
        .map(|file| {
            let module = graph
                .modules
                .iter()
                .enumerate()
                .filter(|(_, m)| file.path.starts_with(&m.root))
                .max_by_key(|(_, m)| m.root.components().count())
                .map(|(i, _)| base_db::ModuleId(i as u32));
            base_db::ResourceFile {
                file_id: vfs.set_disk_contents(&file.path, Some(file.text.clone())),
                name: file
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into())
                    .unwrap_or_default(),
                dir: base_db::file_dir(&file.path.to_string_lossy()),
                module,
                text: Arc::from(file.text),
            }
        })
        .collect();
    let mut change = Change {
        project: Some(graph.clone()),
        class_paths: Some(Arc::new(class_path)),
        resources: Some(Arc::new(resources)),
        ..Change::default()
    };
    let mut file_ids = Vec::with_capacity(files.len());
    for file in &files {
        let kind = match graph.source_root_of(&file.path) {
            Some((module, source_root)) => FileKind::Workspace {
                module: Some(module),
                root: source_root.kind,
            },
            None => FileKind::Workspace {
                module: None,
                root: SourceRootKind::Main,
            },
        };
        let file_id = vfs.set_disk_contents(&file.path, Some(file.text.clone()));
        change.files.push((
            file_id,
            Some(FileChange::at_path(
                &file.path.to_string_lossy(),
                Arc::from(file.text.as_str()),
                kind,
            )),
        ));
        file_ids.push(file_id);
    }
    let file_count = files.len();
    let after = snapshot();
    record_stage(&mut stages, json_mode, "load_sources", start, last, after);
    last = after;
    note(
        &mut notes,
        json_mode,
        format!("  源码: {file_count} 个文件, {lines} 行"),
    );

    let start = Instant::now();
    let mut host = AnalysisHost::new();
    host.apply_change(change);
    let after = snapshot();
    record_stage(&mut stages, json_mode, "apply_change", start, last, after);
    last = after;

    let start = Instant::now();
    let analysis = host.analysis(ide::WindowScope::All);
    let symbols = analysis.prime_caches()?.1;
    let after = snapshot();
    record_stage(&mut stages, json_mode, "prime_caches", start, last, after);
    last = after;
    note(&mut notes, json_mode, format!("  索引: {symbols} 个符号"));

    let start = Instant::now();
    let config = DiagnosticsConfig::default();
    let diagnostic_count: usize = file_ids
        .par_iter()
        .map_with(analysis.clone(), |analysis, file_id| {
            analysis
                .diagnostics(*file_id, &config)
                .map(|diagnostics| diagnostics.len())
                .unwrap_or(0)
        })
        .sum();
    let after = snapshot();
    record_stage(&mut stages, json_mode, "diagnostics", start, last, after);
    last = after;
    note(
        &mut notes,
        json_mode,
        format!("  诊断: {diagnostic_count} 条"),
    );

    // LRU 淘汰需要独占数据库：先放掉快照。
    drop(analysis);
    #[cfg(feature = "lru-gc")]
    {
        let start = Instant::now();
        let evicted = host.trigger_lru_eviction();
        let after = snapshot();
        record_stage(&mut stages, json_mode, "lru_eviction", start, last, after);
        last = after;
        note(
            &mut notes,
            json_mode,
            format!(
                "  LRU 淘汰: {}",
                if evicted {
                    "已执行"
                } else {
                    "有活跃快照，跳过"
                }
            ),
        );
    }

    let start = Instant::now();
    drop(host);
    drop(vfs);
    drop(files);
    drop(graph);
    drop(project.messages);
    let after = snapshot();
    record_stage(&mut stages, json_mode, "release_all", start, last, after);
    last = after;

    let unaccounted = last.alloc_bytes.saturating_sub(last.freed_bytes);
    let rss = proc_memory_kb();
    if json_mode {
        let stages_json: Vec<_> = stages
            .iter()
            .map(|row| {
                json!({
                    "name": row.name,
                    "elapsed_ms": row.elapsed.as_secs_f64() * 1000.0,
                    "delta_live": row.after.live as i128 - row.before.live as i128,
                    "live": row.after.live,
                    "peak": row.after.peak,
                    "alloc_bytes": row.after.alloc_bytes - row.before.alloc_bytes,
                    "free_bytes": row.after.freed_bytes - row.before.freed_bytes,
                    "allocs": row.after.alloc_count - row.before.alloc_count,
                    "frees": row.after.dealloc_count - row.before.dealloc_count,
                    "reallocs": row.after.realloc_count - row.before.realloc_count,
                })
            })
            .collect();
        let report = json!({
            "baseline": {
                "live": initial.live,
                "peak": initial.peak,
                "alloc_bytes": initial.alloc_bytes,
                "freed_bytes": initial.freed_bytes,
            },
            "notes": notes,
            "stages": stages_json,
            "totals": {
                "live": last.live,
                "peak": last.peak,
                "alloc_bytes": last.alloc_bytes,
                "freed_bytes": last.freed_bytes,
                "alloc_count": last.alloc_count,
                "dealloc_count": last.dealloc_count,
                "realloc_count": last.realloc_count,
                "alloc_minus_free": unaccounted,
            },
            "rss_kb": rss.map(|(rss, _)| rss),
            "hwm_kb": rss.map(|(_, hwm)| hwm),
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!();
        println!(
            "合计: live={} B  peak={} B  alloc={} B / {} 次  free={} B / {} 次  realloc={} 次",
            last.live,
            last.peak,
            last.alloc_bytes,
            last.alloc_count,
            last.freed_bytes,
            last.dealloc_count,
            last.realloc_count,
        );
        println!(
            "校验: alloc - free = {} B（与 live={} B 相差 {} B）",
            unaccounted,
            last.live,
            unaccounted.abs_diff(last.live)
        );
        match rss {
            Some((rss, hwm)) => println!("进程内存: VmRSS={rss} KB  VmHWM={hwm} KB"),
            None => println!("进程内存: 此平台上无法读取 /proc/self/status"),
        }
    }
    Ok(())
}
