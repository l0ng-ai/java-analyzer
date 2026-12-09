//! JSP 页面的合成单元缓存与位置换算。
//!
//! 一个 `.jsp` 打开/修改后，这里存着它合成出的 Java 单元；合成文件放在模块的
//! `target/java-analyzer/jsp/` 下，内容只存在于 VFS 里（`set_disk_contents`），所以分析器把它当成
//! 普通工作区源码：模块、类路径、库解析全部照旧。
//!
//! 请求进来时先看是不是打开的 JSP 页面：是就把位置换算到合成文件，查完再把结果里的位置换回页面。
//! 这条链路只搬运位置，不碰分析逻辑。
//!
//! ## 列的口径
//!
//! [`jsp::PageUnit`] 的映射按 **UTF-16 列**（LSP 的默认口径）。客户端的编码可能是 UTF-8，所以
//! 一律先换成字节偏移、用 `jsp::line_col` / `jsp::offset_of` 换算，再回到 `Doc`（它按协商好的
//! 编码处理 LSP 的 `Position`），不直接拿 `Position::character` 当列号。

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use ide::{FileId, FilePosition, NavFile, NavigationTarget};
use lsp_types as lsp;
use rustc_hash::FxHashMap;
use syntax::{TextRange, TextSize};

use crate::{
    global_state::Snapshot,
    proto::{self, Doc},
};

/// 页面是不是 JSP（`.jsp` / `.jspx` / `.jspf` / `.tag`）。
pub fn is_jsp_page(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("jsp" | "jspx" | "jspf" | "tag")
    )
}

/// 打开过的 JSP 页面 → 合成单元。页面关闭后条目删掉，合成文件也从 VFS 里撤掉。
#[derive(Default)]
pub struct JspUnits {
    pages: RwLock<FxHashMap<PathBuf, Arc<jsp::PageUnit>>>,
    /// 合成文件 → 页面：请求来自 Java 文件时（例如查找引用）要靠它把结果换回页面
    synthetic: RwLock<FxHashMap<PathBuf, PathBuf>>,
}

impl JspUnits {
    pub fn get(&self, page: &Path) -> Option<Arc<jsp::PageUnit>> {
        let pages = self.pages.read().unwrap_or_else(|e| e.into_inner());
        pages.get(page).cloned()
    }

    pub fn insert(&self, page: PathBuf, synthetic: PathBuf, unit: Arc<jsp::PageUnit>) {
        let mut synthetic_map = self.synthetic.write().unwrap_or_else(|e| e.into_inner());
        synthetic_map.insert(synthetic, page.clone());
        drop(synthetic_map);
        let mut pages = self.pages.write().unwrap_or_else(|e| e.into_inner());
        pages.insert(page, unit);
    }

    /// 合成文件对应的页面。
    pub fn page_of_synthetic(&self, synthetic: &Path) -> Option<PathBuf> {
        let map = self.synthetic.read().unwrap_or_else(|e| e.into_inner());
        map.get(synthetic).cloned()
    }

    pub fn remove(&self, page: &Path) {
        let mut map = self.synthetic.write().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, candidate| candidate != page);
        drop(map);
        let mut pages = self.pages.write().unwrap_or_else(|e| e.into_inner());
        pages.remove(page);
    }
}

/// 合成文件的路径：`<module>/target/java-analyzer/jsp/<name>.java`。
pub fn synthetic_path(module_root: &Path, page: &Path) -> PathBuf {
    project_model::jsp_source_root(module_root).join(jsp::synthetic_file_name(page))
}

/// 页面对应的模块根：模块根是页面路径的最长前缀。
pub fn module_root(snap: &Snapshot, page: &Path) -> Option<PathBuf> {
    snap.project
        .modules
        .iter()
        .filter(|module| page.starts_with(&module.root))
        .max_by_key(|module| module.root.components().count())
        .map(|module| module.root.clone())
}

/// 光标在 include 路径上时，目标文件的路径（文件存在才算）。
pub fn include_target_file(page: &Path, text: &str, offset: usize) -> Option<PathBuf> {
    let regions = jsp::scan(text);
    let target = jsp::include_target_at(text, &regions, offset)?;
    let value = text.get(target.value.clone())?;
    if value.trim().is_empty() {
        return None;
    }
    let path = jsp::resolve_include(page, value.trim());
    path.is_file().then_some(path)
}

/// 页面里的静态资源 URL（`src="/js/a.js?v=1"`、`${ctx}/x.css`）→ 存在的文件。
pub fn resource_links(page: &Path, text: &str, doc: &Doc) -> Vec<(lsp::Range, PathBuf)> {
    let regions = jsp::scan(text);
    jsp::url_literals(text, &regions)
        .into_iter()
        .filter_map(|literal| {
            let path = text.get(literal.path.clone())?;
            let target = jsp::resolve_include(page, path);
            if !target.is_file() {
                return None;
            }
            let range = syntax::TextRange::new(
                TextSize::from(literal.path.start as u32),
                TextSize::from(literal.path.end as u32),
            );
            Some((doc.range(range), target))
        })
        .collect()
}

/// 光标在静态资源 URL 上时，目标文件（存在才算）。
pub fn resource_target_file(page: &Path, text: &str, offset: usize) -> Option<PathBuf> {
    let regions = jsp::scan(text);
    let literal = jsp::url_literal_at(text, &regions, offset)?;
    let path = text.get(literal.path.clone())?;
    let target = jsp::resolve_include(page, path);
    target.is_file().then_some(target)
}

/// 页面里所有能找到目标的 include（`documentLink` 用）。
pub fn include_links(page: &Path, text: &str, doc: &Doc) -> Vec<(lsp::Range, PathBuf)> {
    let regions = jsp::scan(text);
    let mut out = Vec::new();
    for target in jsp::include_targets(text, &regions) {
        let Some(value) = text.get(target.value.clone()) else {
            continue;
        };
        let path = jsp::resolve_include(page, value.trim());
        if !path.is_file() {
            continue;
        }
        let range = syntax::TextRange::new(
            TextSize::from(target.value.start as u32),
            TextSize::from(target.value.end as u32),
        );
        out.push((doc.range(range), path));
    }
    out
}

/// 一次请求落在 JSP 页面上时需要的全部东西。
pub struct Mapped {
    pub page: PathBuf,
    pub unit: Arc<jsp::PageUnit>,
    /// 页面文档：结果里的 origin 范围和最终位置都用它换算（按客户端协商的编码）
    pub page_doc: Doc,
    pub page_file: FileId,
    /// 合成文件里的位置，交给分析器
    pub synthetic: FilePosition,
}

/// 请求指向一个打开着的 JSP 页面时，把位置换算到合成单元。
///
/// `None` 表示照常走 Java 的流程（不是 JSP、没开 JSP 支持、合成单元还没生成，
/// 或者位置落在模板文本上——那里没有对应的 Java 代码）。
pub fn mapped_position(
    snap: &Snapshot,
    params: &lsp::TextDocumentPositionParams,
) -> Option<Mapped> {
    let page = proto::url_to_path(&params.text_document.uri).ok()?;
    if !is_jsp_page(&page) {
        return None;
    }
    if !snap.config.user.jsp.enable {
        // 客户端把 .jsp 发过来了，但没开 jsp.enable：直接说清楚，免得以为功能坏了
        tracing::warn!("收到 JSP 请求但 jsp.enable 未开启（{}）", page.display());
        return None;
    }
    let unit = snap.jsp.get(&page)?;
    tracing::debug!("JSP 请求映射 {}:{:?}", page.display(), params.position);
    let (page_file, page_doc) = {
        let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
        let page_file = vfs.file_id(&page)?;
        drop(vfs);
        (page_file, snap.doc(page_file).ok()?)
    };
    // LSP 位置 → 页面字节偏移 → UTF-16 (行, 列)：不依赖客户端协商的编码
    let offset = usize::from(page_doc.offset(params.position));
    let (line, col) = jsp::line_col(&page_doc.text, offset);
    let Some((synth_line, synth_col)) = unit.to_synthetic(line, col) else {
        tracing::debug!("JSP 位置 {}:{} 不在 Java 区域里（模板文本/EL）", line, col);
        return None;
    };
    let synth_offset = jsp::offset_of(&unit.source, synth_line, synth_col)?;
    let module_root = module_root(snap, &page)?;
    let synthetic_path = synthetic_path(&module_root, &page);
    let synthetic_file = {
        let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
        vfs.file_id(&synthetic_path)?
    };
    Some(Mapped {
        page,
        unit,
        page_doc,
        page_file,
        synthetic: FilePosition {
            file_id: synthetic_file,
            offset: TextSize::from(synth_offset as u32),
        },
    })
}

/// 这个文件是某个页面合成出来的单元吗？
pub fn page_of_synthetic(snap: &Snapshot, file: FileId) -> Option<PathBuf> {
    let path = {
        let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
        vfs.file_path(file).to_path_buf()
    };
    snap.jsp.page_of_synthetic(&path)
}

/// 合成单元里的一个偏移 → 页面里的偏移；落在前导行上时为 `None`。
fn page_offset_of(
    unit: &jsp::PageUnit,
    page: &Path,
    page_doc: &Doc,
    offset: TextSize,
) -> Option<TextSize> {
    let (line, col) = jsp::line_col(&unit.source, usize::from(offset));
    let (_, file, orig_line, orig_col) = unit.to_original(line, col)?;
    if file != page {
        return None;
    }
    let offset = jsp::offset_of(&page_doc.text, orig_line, orig_col)?;
    Some(TextSize::from(offset as u32))
}

/// 一段合成单元里的范围 → 页面里的范围（换算不了的端点收敛到另一端 / 页面开头）。
fn page_range(unit: &jsp::PageUnit, page: &Path, page_doc: &Doc, range: TextRange) -> TextRange {
    let map = |offset: TextSize| page_offset_of(unit, page, page_doc, offset);
    let start = map(range.start()).unwrap_or_default();
    let end = map(range.end()).unwrap_or(start).max(start);
    TextRange::new(start, end)
}

/// 查找引用：结果里落在合成单元上的改写成页面位置（请求来自 Java 文件时也要换）。
pub fn remap_reference_items(
    snap: &Snapshot,
    items: Vec<ide::ReferenceItem>,
) -> Vec<ide::ReferenceItem> {
    items
        .into_iter()
        .map(|mut item| {
            let Some(page) = page_of_synthetic(snap, item.file_id) else {
                return item;
            };
            let Some(unit) = snap.jsp.get(&page) else {
                return item;
            };
            let page_file = {
                let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
                vfs.file_id(&page)
            };
            let Some(page_file) = page_file else {
                return item;
            };
            let Ok(doc) = snap.doc(page_file) else {
                return item;
            };
            item.file_id = page_file;
            item.range = page_range(&unit, &page, &doc, item.range);
            item
        })
        .collect()
}

impl Mapped {
    /// 合成单元里的范围 → 页面里的范围。
    ///
    /// 落在前导行（import / 隐式对象）上的位置收敛到页面开头。
    pub fn page_range(&self, range: TextRange) -> TextRange {
        page_range(&self.unit, &self.page, &self.page_doc, range)
    }

    /// 范围**整段**都能换算到页面时才算数。
    ///
    /// 合成单元的前导行（import、隐式对象、表达式外层的 `__out.print(`）在页面里没有对应
    /// 文本：自动 import 附带的附加编辑就落在那里，不能硬塞到页面上（会把 `import` 插到
    /// JSP 的模板行里）。
    pub fn try_page_range(&self, range: TextRange) -> Option<TextRange> {
        page_offset_of(&self.unit, &self.page, &self.page_doc, range.start())?;
        page_offset_of(&self.unit, &self.page, &self.page_doc, range.end())?;
        Some(self.page_range(range))
    }

    /// 引用结果里落在合成单元上的，改写成页面里的位置。
    pub fn remap_references(&self, refs: Vec<ide::ReferenceItem>) -> Vec<ide::ReferenceItem> {
        refs.into_iter()
            .map(|mut item| {
                if item.file_id == self.synthetic.file_id {
                    item.file_id = self.page_file;
                    item.range = self.page_range(item.range);
                }
                item
            })
            .collect()
    }

    /// 同一文件里的高亮：位置换回页面。
    pub fn remap_highlights(
        &self,
        highlights: Vec<ide::HighlightedRange>,
    ) -> Vec<ide::HighlightedRange> {
        highlights
            .into_iter()
            .map(|mut highlight| {
                highlight.range = self.page_range(highlight.range);
                highlight
            })
            .collect()
    }

    /// 结果里的跳转目标落在合成单元上的，改写成页面里的位置。
    pub fn remap_targets(&self, targets: Vec<NavigationTarget>) -> Vec<NavigationTarget> {
        targets
            .into_iter()
            .map(|mut target| {
                match target.file {
                    NavFile::Source(file) if file == self.synthetic.file_id => {}
                    _ => return target,
                }
                target.file = NavFile::Source(self.page_file);
                target.focus_range = self.page_range(target.focus_range);
                target.full_range = self.page_range(target.full_range);
                target
            })
            .collect()
    }
}
