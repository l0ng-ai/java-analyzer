//! 防止新写的查询忘了窗口的范围（[`base_db::WindowScope`]）：看得到所有窗口内容的调用、每一种请求
//! 都要写在下面的清单里。新加的要先按窗口筛。

use std::{collections::BTreeSet, fs, path::Path};

/// 跑查询的代码。`base-db` 定义这些列举，`java-analyzer` 的主循环持有工程模型本身，都不查。
const QUERY_SOURCES: &[&str] = &[
    "hir-def/src",
    "hir-ty/src",
    "hir/src",
    "ide-db/src",
    "ide-completion/src",
    "ide-diagnostics/src",
    "ide/src",
    "java-analyzer/src/handlers.rs",
];

/// 列举所有窗口的文件、模块、资源，或者取整个进程一份的汇总。
const ENUMERATIONS: &[&str] = &[
    ".workspace_files()",
    ".files(db).iter()",
    ".files(ctx.db).iter()",
    " files.iter()",
    "(files.iter()",
    ".modules.iter()",
    ".modules.len()",
    "in &project.modules",
    ".resources(db)",
    ".resources(ctx.db)",
    "workspace_item_trees(",
    "by_chunk(",
    "workspace_class_names(",
    "source_direct_subtypes(",
    "source_symbol_index(",
    "source_type_index(",
    "binary_class_index(",
    "static_member_chunk",
    "module_graph(",
    "workspace_endpoints(",
];

/// （允许的理由，调用所在的 `文件::函数`）
const ALLOWED: &[(&str, &[&str])] = &[
    (
        "按窗口的范围筛",
        &[
            "ide-completion/completions.rs::types_in_scope",
            "ide-completion/completions.rs::unimported_qualifier_members",
            "ide-db/search.rs::search_scope",
            "ide-db/symbol_index.rs::library_enums",
            "ide-db/symbol_index.rs::search_static_members",
            "ide-db/symbol_index.rs::search_symbols",
            "ide-db/symbol_index.rs::source_enums_with_constant",
            "ide-db/symbol_index.rs::static_member_owners",
            "hir-def/index.rs::source_subclasses",
            "ide/assists.rs::add_import",
            "ide/change_signature.rs::search_files",
            "ide/endpoints.rs::combine_endpoints",
            "ide/endpoints.rs::endpoints_in",
            "ide/hierarchy.rs::subtypes",
            "ide/lib.rs::workspace_files",
            "ide/move_class.rs::check_package_access",
            "ide/navigation.rs::all_subclasses",
            "java-analyzer/handlers.rs::workspace_diagnostic",
        ],
    ),
    (
        "整个进程一份的汇总和预热：读的地方再筛",
        &[
            "hir-def/index.rs::sorted_workspace_files",
            "hir-def/index.rs::source_class_index_tracked",
            "hir-def/library_decls.rs::library_source_index_tracked",
            "ide-db/diamond.rs::files_with_diamond_bodies",
            "ide-db/search.rs::files_naming",
            "ide-db/symbol_index.rs::binary_class_index",
            "ide-db/symbol_index.rs::workspace_source_files",
            "ide/beans.rs::uses_spring",
            "ide/endpoints.rs::has_inheritable_route",
            "ide/endpoints.rs::module_web_configs",
            "ide/endpoints.rs::related_to_routes",
            "ide/endpoints.rs::service_modules",
            "ide/lib.rs::apply_change",
            "ide/lib.rs::prime_caches",
            "ide/usage_cache.rs::references_with_docs",
        ],
    ),
    (
        "只取一个目录、一个文件或一个模块能看到的那部分",
        &[
            "hir-def/index.rs::lombok_config_files",
            "hir-def/visibility.rs::modules_using_tracked",
            "hir-def/visibility.rs::named_modules",
            "hir-def/visibility.rs::visibility_index",
            "ide-db/editorconfig.rs::editorconfig_files",
            "ide-db/editorconfig.rs::java_editorconfig_tracked",
            "ide/assists/package_mismatch.rs::move_file_to_package",
            "ide/assists/package_mismatch.rs::preserves_module_packages",
            "ide/beans.rs::module_visibility",
            // Only descriptors in the file's own module, or on its ancestor
            // path when ownership is unknown. Other windows' loose files
            // cannot hide otherwise valid wildcard qualifier markers.
            "ide/beans.rs::qualifier_wildcard_needs_module_visibility",
            // Only checks alternative source roots that contain the injection file.
            "ide/beans/profiles.rs::application_profiles",
            "ide/extract_superclass.rs::destination_exists",
            "ide/lib.rs::class_stub_outside_class_path",
            "ide/library.rs::source_class_file",
        ],
    ),
    (
        "按文件或配置文件所在的窗口组筛（`base_db::WindowGroup`）",
        &[
            "hir-def/modules.rs::has_module_info_file",
            "hir-def/modules.rs::module_graph_tracked",
            "hir-def/modules.rs::module_import_candidates",
            "hir-def/modules.rs::source_modules",
            "hir-def/platform.rs::loose_platform",
            "ide-completion/completions.rs::complete_module_name",
            "ide-completion/item.rs::jdk_internal",
            "ide-db/spring.rs::config_resources",
            "ide-db/spring_metadata.rs::resource_metadata",
            "ide-db/spring_metadata.rs::source_metadata",
            "ide-diagnostics/lib.rs::import_diagnostics",
            "ide-diagnostics/lib.rs::module_type_visibility_diagnostics",
            "ide-diagnostics/lib.rs::type_names_checkable",
            "ide-diagnostics/module_access.rs::in_unnamed_module",
            "ide-diagnostics/module_access.rs::module_access",
            "ide-diagnostics/module_info.rs::declared_package_diagnostics",
            "ide-diagnostics/module_info.rs::module_info_diagnostics",
            "ide-diagnostics/nullness.rs::scope_files",
            "ide/aop_markers.rs::workspace_advices",
            "ide/aop_markers.rs::workspace_join_points",
            "ide/aop_markers.rs::workspace_pointcuts",
            "ide/beans.rs::composed_annotations",
            "ide/beans.rs::workspace_beans",
            "ide/beans.rs::workspace_injection_points",
            "ide/event_markers.rs::workspace_events",
            "ide/module_names.rs::goto_definition",
            "ide/module_names.rs::hover",
            "ide/spring_config.rs::workspace_property_uses",
        ],
    ),
    (
        "只决定哪些文件要重查：查的时候仍按窗口筛",
        &["ide/usage_cache.rs::outdated"],
    ),
    (
        "只决定要不要做：都没有时不必按窗口再看",
        &[
            "ide-db/spring.rs::workspace_has_spring_config",
            "ide-diagnostics/spring.rs::unresolved_properties",
        ],
    ),
];

/// 一行里声明的函数名。
fn declared_fn(line: &str) -> Option<&str> {
    let (before, after) = line.split_once("fn ")?;
    let modifier = |word: &str| matches!(word, "const" | "unsafe") || word.starts_with("pub");
    if !before.split_whitespace().all(modifier) {
        return None;
    }
    after
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
}

/// `text`（不含测试）里的列举调用，写成 `文件::函数`。
fn enumeration_sites(file: &str, text: &str) -> BTreeSet<String> {
    // 换行接着写的方法链拼回一行
    let mut lines: Vec<String> = Vec::new();
    for line in text
        .lines()
        .take_while(|line| !line.starts_with("mod tests {"))
    {
        let line = line.trim();
        match lines.last_mut() {
            _ if line.starts_with("//") => {}
            Some(last) if line.starts_with('.') => last.push_str(line),
            _ => lines.push(format!(" {line}")),
        }
    }
    let mut sites = BTreeSet::new();
    let mut function = "";
    for line in &lines {
        if let Some(name) = declared_fn(line) {
            function = name;
        }
        let declared = format!("fn {function}(");
        let line = line.replace(&declared, "");
        if ENUMERATIONS.iter().any(|call| line.contains(call)) {
            sites.insert(format!("{file}::{function}"));
        }
    }
    sites
}

fn scan(path: &Path, crates: &Path, sites: &mut BTreeSet<String>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            scan(&entry.unwrap().path(), crates, sites);
        }
        return;
    }
    let file = path.strip_prefix(crates).unwrap().to_string_lossy();
    let file = file.replace('\\', "/").replacen("/src/", "/", 1);
    if file.ends_with(".rs") && !file.contains("tests") {
        sites.extend(enumeration_sites(&file, &fs::read_to_string(path).unwrap()));
    }
}

#[test]
fn enumerations_of_all_windows_are_listed() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut sites = BTreeSet::new();
    for source in QUERY_SOURCES {
        scan(&crates.join(source), crates, &mut sites);
    }
    let listed = ALLOWED.iter().flat_map(|(_, sites)| *sites);
    let listed: BTreeSet<String> = listed.map(|site| site.to_string()).collect();
    let new: Vec<_> = sites.difference(&listed).collect();
    assert!(
        new.is_empty(),
        "这些地方看得到所有窗口的内容。daemon 里的结果要在截断之前按 WindowScope 筛，\
         筛了或者不用筛再把它写进 ALLOWED：{new:#?}"
    );
    let gone: Vec<_> = listed.difference(&sites).collect();
    assert!(
        gone.is_empty(),
        "已经不列举了，从 ALLOWED 里删掉：{gone:#?}"
    );
}

#[test]
fn enumeration_scan_finds_new_sites() {
    let text = "pub(crate) fn all(db: &dyn Db) {\n    workspace(db)\n        .files(db)\n        .iter()\n}\n\
                // fn no() { x.workspace_files() }\nmod tests {\n    fn t() { x.workspace_files() }\n}\n";
    let sites = enumeration_sites("a.rs", text);
    assert_eq!(sites.into_iter().collect::<Vec<_>>(), ["a.rs::all"]);
}

/// 按窗口的范围筛的请求，包括只按文件所在的窗口组筛的（诊断、Spring 的标记）。
const WINDOW: &[&str] = &[
    "lsp_ext::ChangeSignature",
    "lsp_ext::ExtractSuperclass",
    "lsp_ext::FindUsages",
    "lsp_ext::IntroduceParameterObject",
    "lsp_ext::IntroduceParameterObjectInfo",
    "lsp_ext::InvertBoolean",
    "lsp_ext::InvertBooleanInfo",
    "lsp_ext::Move",
    "lsp_ext::PullUp",
    "lsp_ext::PullUpInfo",
    "lsp_ext::PushDown",
    "lsp_ext::PushDownInfo",
    "lsp_ext::SpringAopAdvised",
    "lsp_ext::SpringAopMarkers",
    "lsp_ext::SpringBeanMarkers",
    "lsp_ext::SpringConfigAssociations",
    "lsp_ext::SpringEventMarkers",
    "req::CallHierarchyIncomingCalls",
    "req::CodeActionRequest",
    "req::CodeActionResolveRequest",
    "req::CodeLensRequest",
    "req::CodeLensResolve",
    "req::Completion",
    "req::DocumentDiagnosticRequest",
    "req::GotoDefinition",
    "req::GotoImplementation",
    "req::HoverRequest",
    "req::References",
    "req::Rename",
    "req::TypeHierarchySubtypes",
    "req::WillRenameFiles",
    "req::WorkspaceDiagnosticRequest",
    "req::WorkspaceSymbolRequest",
];

/// （和窗口无关的理由，请求）
const NOT_WINDOW: &[(&str, &[&str])] = &[
    (
        "只看一个文件，名字按这个文件自己的依赖解析",
        &[
            "lsp_ext::ChangeSignatureInfo",
            "lsp_ext::ExtractInterface",
            "lsp_ext::ExtractInterfaceInfo",
            "lsp_ext::ExtractSuperclassInfo",
            "lsp_ext::MoveInfo",
            "req::CallHierarchyOutgoingCalls",
            "req::CallHierarchyPrepare",
            "req::DocumentHighlightRequest",
            "req::DocumentLinkRequest",
            "req::DocumentSymbolRequest",
            "req::FoldingRangeRequest",
            "req::Formatting",
            "req::GotoDeclaration",
            "req::GotoTypeDefinition",
            "req::InlayHintRequest",
            "req::OnTypeFormatting",
            "req::PrepareRenameRequest",
            "req::RangeFormatting",
            "req::SelectionRangeRequest",
            "req::SemanticTokensFullDeltaRequest",
            "req::SemanticTokensFullRequest",
            "req::SemanticTokensRangeRequest",
            "req::SignatureHelpRequest",
            "req::TypeHierarchyPrepare",
            "req::TypeHierarchySupertypes",
        ],
    ),
    (
        "请求里已经指明了是哪个类、哪个工程或者哪一项",
        &[
            "lsp_ext::AttachSources",
            "lsp_ext::ClassFile",
            "lsp_ext::GradleReload",
            "lsp_ext::ReplaceLibraries",
            "lsp_ext::SourceOrigin",
            "project_classpath",
            "req::ResolveCompletionItem",
        ],
    ),
];

/// `dispatch_now` 里登记的请求。
fn dispatched_requests(source: &str) -> BTreeSet<&str> {
    // 按行找函数结尾：签出的换行可能是 CRLF
    let body = source
        .lines()
        .skip_while(|line| !line.contains("fn dispatch_now("));
    body.take_while(|line| *line != "    }")
        .filter_map(|line| {
            let line = line.trim();
            let typed = line.strip_prefix(".on::<").and_then(|l| l.split_once('>'));
            let named = || {
                line.split_once("request.method == ")?
                    .1
                    .split_once("::METHOD")
            };
            typed.or_else(named).map(|(request, _)| request)
        })
        .collect()
}

#[test]
fn scans_accept_crlf() {
    let source = include_str!("../global_state.rs").replace("\r\n", "\n");
    let crlf = source.replace('\n', "\r\n");
    assert_eq!(dispatched_requests(&crlf), dispatched_requests(&source));
    let handlers = include_str!("../handlers.rs").replace("\r\n", "\n");
    let sites = enumeration_sites("handlers.rs", &handlers);
    assert!(!sites.is_empty());
    let crlf = handlers.replace('\n', "\r\n");
    assert_eq!(enumeration_sites("handlers.rs", &crlf), sites);
}

#[test]
fn every_request_says_whether_it_depends_on_the_window() {
    let dispatched = dispatched_requests(include_str!("../global_state.rs"));
    let classified: Vec<&str> = WINDOW
        .iter()
        .chain(NOT_WINDOW.iter().flat_map(|(_, requests)| *requests))
        .copied()
        .collect();
    let unique: BTreeSet<&str> = classified.iter().copied().collect();
    assert_eq!(unique.len(), classified.len(), "同一个请求写了两次");
    assert_eq!(
        dispatched, unique,
        "左边是登记的请求，右边是分好类的：新请求要写明结果是否依窗口而变"
    );
}
