//! `jsp-probe`：在真实 JSP 上跑区域切分、include 解析和模板 URL 解析。
//!
//! ```sh
//! cargo run -p jsp --bin jsp-probe -- path/to/page.jsp     # 一个页面的明细
//! cargo run -p jsp --bin jsp-probe -- --dir src/main/webapp # 整个 webapp 的统计
//! cargo run -p jsp --bin jsp-probe -- --urls src/main/webapp
//! ```
//!
//! 目录模式是回归门禁：跑完所有页面，静态 include 指不到文件就以非 0 退出。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::ExitCode,
};

use jsp::{include_targets, resolve_include, runtime_includes, scan, url_literals, RegionKind};

fn main() -> ExitCode {
    let mut dir_mode = false;
    let mut urls_mode = false;
    let mut misses = false;
    let mut target: Option<PathBuf> = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--dir" => dir_mode = true,
            "--urls" => urls_mode = true,
            "--misses" => misses = true,
            other => target = Some(PathBuf::from(other)),
        }
    }
    let Some(target) = target else {
        eprintln!("用法: jsp-probe [--dir] [--urls] <jsp 文件或目录>");
        return ExitCode::from(2);
    };
    let result = if urls_mode {
        count_urls(&target, misses).map(|_| ExitCode::SUCCESS)
    } else if dir_mode || target.is_dir() {
        probe_dir(&target)
    } else {
        probe_file(&target).map(|_| ExitCode::SUCCESS)
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Counts {
    files: usize,
    scriptlets: usize,
    declarations: usize,
    expressions: usize,
    directives: usize,
    els: usize,
    static_includes: usize,
    runtime_includes: usize,
    urls: usize,
    unresolved_includes: Vec<String>,
    unresolved_urls: BTreeMap<&'static str, usize>,
}

/// 一个页面：区域统计 + include 解析 + URL 解析。
fn scan_page(path: &Path, counts: &mut Counts) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let regions = scan(&text);
    counts.files += 1;
    for region in &regions {
        match region.kind {
            RegionKind::Scriptlet => counts.scriptlets += 1,
            RegionKind::Declaration => counts.declarations += 1,
            RegionKind::Expression => counts.expressions += 1,
            RegionKind::Directive => counts.directives += 1,
            RegionKind::El => counts.els += 1,
            RegionKind::Comment => {}
        }
    }

    counts.static_includes += include_targets(&text, &regions).len();
    for target in include_targets(&text, &regions) {
        let Some(value) = text.get(target.value.clone()) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if !resolve_include(path, value).is_file() {
            counts
                .unresolved_includes
                .push(format!("{}: {value}", path.display()));
        }
    }
    counts.runtime_includes += runtime_includes(&text, &regions).len();

    for literal in url_literals(&text, &regions) {
        let Some(value) = text.get(literal.path.clone()) else {
            continue;
        };
        counts.urls += 1;
        if resolve_include(path, value).is_file() {
            continue;
        }
        let kind = match value
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
        {
            Some(ext)
                if matches!(
                    ext.as_str(),
                    "js" | "css"
                        | "png"
                        | "jpg"
                        | "jpeg"
                        | "gif"
                        | "ico"
                        | "svg"
                        | "woff"
                        | "woff2"
                        | "ttf"
                        | "eot"
                        | "map"
                ) =>
            {
                "静态文件（确实不存在）"
            }
            Some(ext) if matches!(ext.as_str(), "jsp" | "jspx" | "jspf" | "tag") => {
                "JSP 页面（不存在，多半是 controller 映射）"
            }
            Some(ext) if matches!(ext.as_str(), "html" | "htm" | "do" | "action") => "后端端点",
            Some(_) => "其他扩展名",
            None => "后端端点",
        };
        *counts.unresolved_urls.entry(kind).or_default() += 1;
    }
    Ok(())
}

fn probe_file(path: &Path) -> anyhow::Result<()> {
    let mut counts = Counts::default();
    scan_page(path, &mut counts)?;
    println!("文件: {}", path.display());
    println!(
        "区域: scriptlet {} · 声明 {} · 表达式 {} · 指令 {} · EL {}",
        counts.scriptlets, counts.declarations, counts.expressions, counts.directives, counts.els
    );
    println!(
        "include: 静态 {} 处 · 运行时 <jsp:include> {} 处 · 指不到的 {} 处",
        counts.static_includes,
        counts.runtime_includes,
        counts.unresolved_includes.len()
    );
    println!(
        "模板 URL: {} 处 · 指不到文件 {}",
        counts.urls,
        missing_urls(&counts)
    );
    for entry in &counts.unresolved_includes {
        println!("  指不到 {entry}");
    }
    Ok(())
}

fn missing_urls(counts: &Counts) -> usize {
    counts.unresolved_urls.values().sum()
}

fn probe_dir(root: &Path) -> anyhow::Result<ExitCode> {
    let mut files = Vec::new();
    collect(root, &mut files);
    files.sort();
    let mut counts = Counts::default();
    for file in &files {
        scan_page(file, &mut counts)?;
    }
    println!(
        "JSP {} 个 · scriptlet {} · 声明 {} · 表达式 {} · 指令 {} · EL {}",
        counts.files,
        counts.scriptlets,
        counts.declarations,
        counts.expressions,
        counts.directives,
        counts.els
    );
    println!(
        "include: 静态 {} 处（指不到 {}）· 运行时 <jsp:include> {} 处",
        counts.static_includes,
        counts.unresolved_includes.len(),
        counts.runtime_includes
    );
    println!(
        "模板 URL: {} 处 · 指不到文件 {}（见 --urls）",
        counts.urls,
        missing_urls(&counts)
    );
    for entry in counts.unresolved_includes.iter().take(20) {
        println!("  指不到 {entry}");
    }
    Ok(if counts.unresolved_includes.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn count_urls(root: &Path, misses: bool) -> anyhow::Result<()> {
    let mut files = Vec::new();
    collect(root, &mut files);
    files.sort();
    let mut counts = Counts::default();
    for file in &files {
        scan_page(file, &mut counts)?;
    }
    let missing = missing_urls(&counts);
    println!(
        "JSP {} 个 · URL 字面量 {} 处 · 能找到文件 {} 处 · 缺失 {missing}",
        counts.files,
        counts.urls,
        counts.urls - missing
    );
    for (kind, count) in &counts.unresolved_urls {
        println!("  {count:>4} 处 {kind}");
    }
    if misses {
        for file in &files {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let regions = scan(&text);
            for literal in url_literals(&text, &regions) {
                let Some(value) = text.get(literal.path.clone()) else {
                    continue;
                };
                if resolve_include(file, value).is_file() {
                    continue;
                }
                // 往回取 90 个字节，落到字符边界上（否则中文会被切开）
                let mut start = literal.value.start.saturating_sub(90);
                while start > 0 && !text.is_char_boundary(start) {
                    start -= 1;
                }
                let context = text[start..literal.value.start]
                    .replace(['\n', '\r', '\t'], " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                println!(
                    "MISS\t{value}\t{}:{}\t{context}",
                    file.display(),
                    literal.path.start
                );
            }
        }
    }
    Ok(())
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("jsp" | "jspx" | "jspf" | "tag")
        ) {
            out.push(path);
        }
    }
}
