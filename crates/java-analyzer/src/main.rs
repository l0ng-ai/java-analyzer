//! `java-analyzer`：Java 语言服务器。
//!
//! 不带参数（或 `lsp`）时在标准输入输出上说 LSP；`dap` 在标准输入输出上运行调试适配器；
//! 另有两个诊断用的子命令：
//! - `java-analyzer parse <路径>`：解析文件或目录，报告语法错误数和耗时；
//! - `java-analyzer analysis-stats <工程路径>`：导入工程并做全量分析，输出各阶段耗时和类型已知率；
//! - `java-analyzer decompile <jar> [类名]`：反编译 jar（或 JDK 的 `lib/modules`）里的类。

mod cli;
mod config;
mod global_state;
mod handlers;
mod library_files;
mod library_snapshot;
mod library_usages;
mod lsp_ext;
mod project_classpath;
mod proto;
mod task_pool;
#[cfg(test)]
mod tests;
mod transport;

#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::Duration;

use lsp_server::Connection;
use lsp_types as lsp;

use crate::{
    config::{Config, PositionEncoding},
    global_state::GlobalState,
};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE_ZH: &str = "\
java-analyzer - Java 语言服务器

用法:
  java-analyzer [lsp]                 在标准输入输出上运行语言服务器
  java-analyzer --shared              多窗口共享模式：各窗口把标准输入输出转发给同一个独立后台
                                      分析进程（首个窗口按需启动，daemon 脱离窗口进程组）
  java-analyzer dap                   在标准输入输出上运行调试适配器（Debug Adapter Protocol）
  java-analyzer parse <路径>          解析文件或目录，报告语法错误
  java-analyzer analysis-stats <路径>... 导入并分析整个工程（多个路径按多根工作区合并），输出统计
  java-analyzer classpath <路径> [模块]
                                      导入工程，按类路径顺序列出每个模块（或名字、目录包含 [模块] 的模块）
                                      的源码根和依赖；同名类按这个顺序取第一个
  java-analyzer decompile <jar> [类名或包前缀]
                                      反编译 jar（或 JDK 的 lib/modules）：给完整类名时输出源码，
                                      否则统计（前缀下）全部类的反编译成功率
  java-analyzer --version
  java-analyzer --help

环境变量:
  JA_LOG   日志过滤（tracing 语法，例如 `info` 或 `java_analyzer=debug`），日志写到标准错误
  LANG     命令行输出的语言：以 `zh` 开头时输出中文，否则输出英文（也看 LC_ALL / LC_MESSAGES）
  JAVA_ANALYZER_SOCKET            共享 daemon 的 Unix socket 路径（默认在用户私有目录：
                                  `$XDG_RUNTIME_DIR/java-analyzer/daemon.sock`，否则用户缓存
                                  目录下的 `java-analyzer/daemon.sock`；目录必须为本人 0700）
  JAVA_ANALYZER_IDLE_TIMEOUT_MS   共享 daemon 在最后一个窗口断开后保留工程的毫秒数（默认 30000）
";

const USAGE_EN: &str = "\
java-analyzer - a Java language server

Usage:
  java-analyzer [lsp]                 run the language server over stdio
  java-analyzer --shared              share one analysis daemon between windows: each window
                                      forwards stdin/stdout to it (started detached on demand)
  java-analyzer dap                   run the debug adapter (Debug Adapter Protocol) over stdio
  java-analyzer parse <path>          parse a file or directory and report syntax errors
  java-analyzer analysis-stats <path>... import and analyze a whole project (several paths form a multi-root workspace), print statistics
  java-analyzer classpath <path> [module]
                                      import a project and list the source roots and dependencies of each
                                      module (or of those whose name or directory contains [module]) in class
                                      path order; of several classes with one name, the first one is used
  java-analyzer decompile <jar> [class or package prefix]
                                      decompile a jar (or the JDK's lib/modules): print the source of one
                                      class, or report the success rate over all classes (under the prefix)
  java-analyzer --version
  java-analyzer --help

Environment:
  JA_LOG   log filter (tracing syntax, e.g. `info` or `java_analyzer=debug`); logs go to stderr
  LANG     language of command-line output: Chinese when it starts with `zh`, English otherwise
           (LC_ALL / LC_MESSAGES are honored too)
  JAVA_ANALYZER_SOCKET            Unix socket path of the shared daemon (default under the
                                  user's private directory: `$XDG_RUNTIME_DIR/java-analyzer/daemon.sock`
                                  or the user cache directory; the directory must be owned by the
                                  current user with mode 0700)
  JAVA_ANALYZER_IDLE_TIMEOUT_MS   how long the shared daemon keeps a project after the last window
                                  disconnects, in milliseconds (default 30000)
";

fn usage() -> &'static str {
    match base_db::lang() {
        base_db::Lang::Zh => USAGE_ZH,
        base_db::Lang::En => USAGE_EN,
    }
}

/// 命令行输出的语言，按 POSIX 的优先级取 `LC_ALL`、`LC_MESSAGES`、`LANG` 里第一个非空的；
/// 都没有设置时用 `fallback`。语言服务器和调试适配器在 `initialize` 时还会按客户端的 `locale`
/// 再定一次。
fn lang_from_env(fallback: base_db::Lang) -> base_db::Lang {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty());
    match locale {
        Some(value) if value.starts_with("zh") => base_db::Lang::Zh,
        Some(_) => base_db::Lang::En,
        None => fallback,
    }
}

/// 放宽文件描述符上限。
///
/// 语言服务器会长期持有 Maven 依赖里的 jar 句柄；图形界面启动的进程在 macOS 上
/// 软上限默认只有 256 个，用满后连读取依赖源码都会失败（`Too many open files`）。
/// 这里把软上限提到硬上限（通常为 unlimited），避免大工程下库类跳转/反编译失败。
#[cfg(unix)]
fn raise_open_file_limit() {
    // SAFETY: `getrlimit`/`setrlimit` 只读写本进程自己的 rlimit 结构体。
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 || limit.rlim_cur >= limit.rlim_max
        {
            return;
        }
        // macOS 不接受把软上限设成 unlimited（硬上限常常就是它）：那时退到 `OPEN_MAX`（10240）
        let fallback = limit.rlim_max.min(10240);
        for cur in [limit.rlim_max, fallback] {
            if cur <= limit.rlim_cur {
                return;
            }
            let wanted = libc::rlimit {
                rlim_cur: cur,
                rlim_max: limit.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) == 0 {
                return;
            }
        }
        tracing::warn!(
            "提高文件描述符上限失败：{}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(unix))]
fn raise_open_file_limit() {}

/// 按需提交 mimalloc 的 arena，不在保留时整块提交。Linux 上默认整块提交，常驻内存因此多出
/// 几十到上百 MB；按需提交对速度没有可见的影响（其它平台默认就是按需）。
///
/// 默认值已经由 `.cargo/config.toml` 编进 mimalloc；这里给自带 `CFLAGS` 的构建环境兜底。
/// 运行到这里时 mimalloc 已经初始化，只对之后新建的 arena 生效。
fn tune_allocator() {
    extern "C" {
        fn mi_option_set(option: std::ffi::c_int, value: std::ffi::c_long);
    }
    // `mi_option_arena_eager_commit`
    const ARENA_EAGER_COMMIT: std::ffi::c_int = 4;
    unsafe { mi_option_set(ARENA_EAGER_COMMIT, 0) };
}

fn main() {
    tune_allocator();
    // 日志只能写到 stderr：stdout 是 LSP / DAP 的传输通道
    let filter = std::env::var("JA_LOG").unwrap_or_else(|_| "warn".to_owned());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    raise_open_file_limit();

    let args: Vec<String> = std::env::args().skip(1).collect();
    // 调试适配器多半由图形界面的编辑器启动，拿不到 locale 环境变量：这时在 `initialize` 之前用英文
    let fallback = match args.first().map(String::as_str) {
        Some("dap") => base_db::Lang::En,
        _ => base_db::Lang::Zh,
    };
    base_db::set_lang(lang_from_env(fallback));
    let result = match args.first().map(String::as_str) {
        None | Some("lsp") => run_server(),
        Some("--shared") => run_shared(),
        // 内部参数：由 --shared 的第一个进程以 setsid 拉起，不直接面向用户
        Some("--daemon") => run_daemon_process(),
        Some("dap") => dap::run_stdio(),
        Some("--version") | Some("-V") => {
            println!("java-analyzer {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help") | Some("-h") => {
            print!("{}", usage());
            Ok(())
        }
        Some("parse") => match args.get(1) {
            Some(path) => cli::parse(&PathBuf::from(path)),
            None => Err(anyhow::anyhow!(base_db::trs!(
                "parse 需要一个路径参数",
                "parse needs a path argument"
            ))),
        },
        Some("analysis-stats") => match &args[1..] {
            [] => Err(anyhow::anyhow!(base_db::trs!(
                "analysis-stats 需要一个路径参数",
                "analysis-stats needs a path argument"
            ))),
            paths => cli::analysis_stats(&paths.iter().map(PathBuf::from).collect::<Vec<_>>()),
        },
        Some("classpath") => match args.get(1) {
            Some(path) => cli::classpath(&PathBuf::from(path), args.get(2).map(String::as_str)),
            None => Err(anyhow::anyhow!(base_db::trs!(
                "classpath 需要一个路径参数",
                "classpath needs a path argument"
            ))),
        },
        Some("decompile") => match args.get(1) {
            Some(path) => cli::decompile(&PathBuf::from(path), args.get(2).map(String::as_str)),
            None => Err(anyhow::anyhow!(base_db::trs!(
                "decompile 需要一个 jar 路径参数",
                "decompile needs a jar path argument"
            ))),
        },
        Some(other) => Err(anyhow::anyhow!(base_db::tr!(
            "未知的子命令 `{other}`\n\n{}",
            "Unknown subcommand `{other}`\n\n{}",
            usage()
        ))),
    };
    if let Err(err) = result {
        eprintln!("{}{err:#}", base_db::trs!("错误: ", "error: "));
        std::process::exit(1);
    }
}

/// 工作区的根目录。多根工作区的每个文件夹各自作为一个根导入。
#[allow(deprecated)] // `root_uri` 已被 `workspace_folders` 取代，但旧客户端只发前者
pub(crate) fn workspace_roots(params: &lsp::InitializeParams) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = params
        .workspace_folders
        .iter()
        .flatten()
        .filter_map(|folder| folder.uri.to_file_path().ok())
        .collect();
    if roots.is_empty() {
        roots.extend(
            params
                .root_uri
                .as_ref()
                .and_then(|uri| uri.to_file_path().ok()),
        );
    }
    if roots.is_empty() {
        roots.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    }
    roots.dedup();
    roots
}

pub(crate) fn server_capabilities(config: &Config) -> anyhow::Result<serde_json::Value> {
    let legend = lsp::SemanticTokensLegend {
        token_types: proto::TOKEN_TYPES
            .iter()
            .map(|name| lsp::SemanticTokenType::new(name))
            .collect(),
        token_modifiers: proto::TOKEN_MODIFIERS
            .iter()
            .map(|name| lsp::SemanticTokenModifier::new(name))
            .collect(),
    };
    let capabilities = lsp::ServerCapabilities {
        position_encoding: Some(match config.encoding {
            PositionEncoding::Utf8 => lsp::PositionEncodingKind::UTF8,
            PositionEncoding::Utf16 => lsp::PositionEncodingKind::UTF16,
        }),
        text_document_sync: Some(lsp::TextDocumentSyncCapability::Options(
            lsp::TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(lsp::TextDocumentSyncKind::INCREMENTAL),
                will_save: None,
                will_save_wait_until: None,
                save: Some(lsp::TextDocumentSyncSaveOptions::Supported(true)),
            },
        )),
        completion_provider: Some(lsp::CompletionOptions {
            resolve_provider: Some(true),
            trigger_characters: Some(vec![
                ".".to_owned(),
                "@".to_owned(),
                ":".to_owned(),
                // 文档注释里的 `{@link Foo#`
                "#".to_owned(),
            ]),
            ..Default::default()
        }),
        signature_help_provider: Some(lsp::SignatureHelpOptions {
            trigger_characters: Some(vec!["(".to_owned(), ",".to_owned()]),
            retrigger_characters: None,
            work_done_progress_options: Default::default(),
        }),
        hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
        definition_provider: Some(lsp::OneOf::Left(true)),
        declaration_provider: Some(lsp::DeclarationCapability::Simple(true)),
        type_definition_provider: Some(lsp::TypeDefinitionProviderCapability::Simple(true)),
        implementation_provider: Some(lsp::ImplementationProviderCapability::Simple(true)),
        references_provider: Some(lsp::OneOf::Left(true)),
        document_highlight_provider: Some(lsp::OneOf::Left(true)),
        document_symbol_provider: Some(lsp::OneOf::Left(true)),
        workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
        workspace: Some(lsp::WorkspaceServerCapabilities {
            workspace_folders: Some(lsp::WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(lsp::OneOf::Left(true)),
            }),
            // 移动 / 重命名 `.java` 文件或目录时同步 package、import 和类名
            file_operations: Some(lsp::WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(lsp::FileOperationRegistrationOptions {
                    filters: vec![
                        lsp::FileOperationFilter {
                            scheme: Some("file".to_owned()),
                            pattern: lsp::FileOperationPattern {
                                glob: "**/*.java".to_owned(),
                                matches: Some(lsp::FileOperationPatternKind::File),
                                options: None,
                            },
                        },
                        // 目录（包）：其下的源文件一起换包
                        lsp::FileOperationFilter {
                            scheme: Some("file".to_owned()),
                            pattern: lsp::FileOperationPattern {
                                glob: "**/*".to_owned(),
                                matches: Some(lsp::FileOperationPatternKind::Folder),
                                options: None,
                            },
                        },
                    ],
                }),
                ..Default::default()
            }),
        }),
        folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
        selection_range_provider: Some(lsp::SelectionRangeProviderCapability::Simple(true)),
        document_link_provider: Some(lsp::DocumentLinkOptions {
            resolve_provider: Some(false),
            work_done_progress_options: Default::default(),
        }),
        call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
        rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
            lsp::CodeActionOptions {
                code_action_kinds: Some(vec![
                    lsp::CodeActionKind::QUICKFIX,
                    lsp::CodeActionKind::REFACTOR,
                    lsp::CodeActionKind::REFACTOR_EXTRACT,
                    lsp::CodeActionKind::REFACTOR_REWRITE,
                    lsp::CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                    lsp::CodeActionKind::SOURCE_FIX_ALL,
                    lsp::CodeActionKind::new("source.generate"),
                ]),
                resolve_provider: Some(true),
                work_done_progress_options: Default::default(),
            },
        )),
        execute_command_provider: Some(lsp::ExecuteCommandOptions {
            commands: vec![handlers::ACCEPT_SIGNATURE_COMMAND.to_owned()],
            work_done_progress_options: Default::default(),
        }),
        document_formatting_provider: Some(lsp::OneOf::Left(true)),
        document_range_formatting_provider: Some(lsp::OneOf::Left(true)),
        document_on_type_formatting_provider: Some(lsp::DocumentOnTypeFormattingOptions {
            first_trigger_character: "}".to_owned(),
            more_trigger_character: Some(vec![";".to_owned(), "\n".to_owned()]),
        }),
        inlay_hint_provider: Some(lsp::OneOf::Left(true)),
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: Some(true),
        }),
        semantic_tokens_provider: Some(
            lsp::SemanticTokensServerCapabilities::SemanticTokensOptions(
                lsp::SemanticTokensOptions {
                    legend,
                    full: Some(lsp::SemanticTokensFullOptions::Delta { delta: Some(true) }),
                    range: Some(true),
                    work_done_progress_options: Default::default(),
                },
            ),
        ),
        // 推送模式下不声明，免得客户端既拉取又收到推送，同一处诊断显示两遍
        diagnostic_provider: config.pull_diagnostics.then(|| {
            lsp::DiagnosticServerCapabilities::Options(lsp::DiagnosticOptions {
                identifier: Some("java-analyzer".to_owned()),
                inter_file_dependencies: true,
                workspace_diagnostics: true,
                work_done_progress_options: Default::default(),
            })
        }),
        // 扩展请求：客户端据此探测服务器支持哪些（见 docs/editors.md）
        experimental: Some(serde_json::Value::Object(
            [
                <lsp_ext::ClassFile as lsp::request::Request>::METHOD,
                <lsp_ext::SpringBeanMarkers as lsp::request::Request>::METHOD,
                <lsp_ext::SpringAopMarkers as lsp::request::Request>::METHOD,
                <lsp_ext::SpringAopAdvised as lsp::request::Request>::METHOD,
                <lsp_ext::SpringEventMarkers as lsp::request::Request>::METHOD,
                <lsp_ext::SpringConfigAssociations as lsp::request::Request>::METHOD,
                <lsp_ext::SourceOrigin as lsp::request::Request>::METHOD,
                <lsp_ext::AttachSources as lsp::request::Request>::METHOD,
                <lsp_ext::ReplaceLibraries as lsp::request::Request>::METHOD,
                <lsp_ext::ExtractInterfaceInfo as lsp::request::Request>::METHOD,
                <lsp_ext::ExtractInterface as lsp::request::Request>::METHOD,
                <lsp_ext::ChangeSignatureInfo as lsp::request::Request>::METHOD,
                <lsp_ext::ChangeSignature as lsp::request::Request>::METHOD,
                <lsp_ext::InvertBooleanInfo as lsp::request::Request>::METHOD,
                <lsp_ext::InvertBoolean as lsp::request::Request>::METHOD,
                <lsp_ext::IntroduceParameterObjectInfo as lsp::request::Request>::METHOD,
                <lsp_ext::IntroduceParameterObject as lsp::request::Request>::METHOD,
                <lsp_ext::ExtractSuperclassInfo as lsp::request::Request>::METHOD,
                <lsp_ext::ExtractSuperclass as lsp::request::Request>::METHOD,
                <lsp_ext::PullUpInfo as lsp::request::Request>::METHOD,
                <lsp_ext::PullUp as lsp::request::Request>::METHOD,
                <lsp_ext::PushDownInfo as lsp::request::Request>::METHOD,
                <lsp_ext::PushDown as lsp::request::Request>::METHOD,
                <lsp_ext::MoveInfo as lsp::request::Request>::METHOD,
                <lsp_ext::Move as lsp::request::Request>::METHOD,
                <lsp_ext::FindUsages as lsp::request::Request>::METHOD,
                // `findUsages` 的 `scope: "all"` 搜索全部依赖库，不只是打开的库源码
                lsp_ext::FIND_USAGES_IN_LIBRARIES,
                project_classpath::METHOD,
            ]
            .into_iter()
            .map(|method| (method.to_owned(), serde_json::Value::Bool(true)))
            .collect(),
        )),
        ..Default::default()
    };
    let mut value = serde_json::to_value(capabilities)?;
    // `ServerCapabilities` 结构体里不一定有这个字段，直接写进 JSON
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "typeHierarchyProvider".to_owned(),
            serde_json::Value::Bool(true),
        );
    }
    Ok(value)
}

/// 让 rayon 的每个工作线程整理一次自己的 mimalloc 堆，尽量把空闲页还给系统。
///
/// 导入时类路径和源码由 rayon 线程并行读取，之后这些线程可能长时间闲着。它们堆里的空闲页和
/// 别的线程释放回来的块，有一部分要等线程自己再分配时才会回收，在那之前一直算在常驻内存里，
/// 重新导入之后还会更多。异步执行，不等各线程做完。
pub(crate) fn release_idle_worker_memory() {
    extern "C" {
        fn mi_collect(force: bool);
    }
    rayon::spawn_broadcast(|_| unsafe { mi_collect(true) });
}

fn run_server() -> anyhow::Result<()> {
    // 索引后工作线程可能直接空闲，等不到下一次分配触发延迟回收。
    // 缩短 mimalloc 的回收延迟，保留 MIMALLOC_PURGE_DELAY 的显式设置。
    extern "C" {
        fn mi_option_set_default(option: std::ffi::c_int, value: std::ffi::c_long);
    }
    const PURGE_DELAY: std::ffi::c_int = 15; // mi_option_purge_delay，单位毫秒
    unsafe { mi_option_set_default(PURGE_DELAY, 1) };

    let (connection, io_threads) = Connection::stdio();
    serve(connection)?;
    io_threads.join()?;
    Ok(())
}

/// 独立 daemon 在所有窗口断开后保留工程的默认时间。
const DEFAULT_DAEMON_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

fn daemon_idle_timeout() -> Duration {
    std::env::var("JAVA_ANALYZER_IDLE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_DAEMON_IDLE_TIMEOUT)
}

#[cfg(unix)]
/// `--shared`：多个窗口共用一个独立 daemon。
///
/// 每个窗口的 `--shared` 进程都只做 proxy：连上已有 daemon 就把 stdin/stdout 原样转发。
/// 还没有 daemon 时，先以 `setsid` 拉起脱离本进程组/会话的 `--daemon`，再把本进程变成
/// proxy，这样窗口关闭（编辑器会向进程组发信号）不会影响 daemon 和其他窗口。
fn run_shared() -> anyhow::Result<()> {
    let path = transport::socket_path()?;
    // 先立即探一次：没有 daemon 时不要先等重试，直接拉起独立 daemon。
    if let Ok(stream) = transport::connect_once(&path) {
        return transport::run_proxy(stream);
    }
    transport::spawn_detached_daemon()?;
    // daemon 绑定 socket 需要一点时间（进程启动 + 导入基础状态）
    let stream = transport::connect_retry(&path)?;
    transport::run_proxy(stream)
}

/// 非 Unix 平台没有 Unix socket/会话脱离能力：`--shared` 退回普通 stdio 模式。
#[cfg(not(unix))]
fn run_shared() -> anyhow::Result<()> {
    tracing::warn!("--shared 目前只支持 Unix 平台，退回普通 stdio 模式");
    run_server()
}

/// 非 Unix 平台上的 `--daemon`（正常不会由 `--shared` 拉起）：退回普通 stdio。
#[cfg(not(unix))]
fn run_daemon_process() -> anyhow::Result<()> {
    tracing::warn!("--daemon 只支持 Unix 平台，退回普通 stdio 模式");
    run_server()
}

/// `--daemon` 入口：取得 daemon 监听 socket 后运行，直到空闲超时；已有 daemon 时直接退出。
#[cfg(unix)]
fn run_daemon_process() -> anyhow::Result<()> {
    // 再 fork 一次让 daemon 被 init/launchd 收养：关窗口的编辑器可能按父子进程树杀进程，
    // 只 setsid 保证不了不随父进程一起被杀。父进程立即退出，由第一个窗口的 spawn 线程回收。
    #[cfg(unix)]
    unsafe {
        // 直接运行 `--daemon` 时也自己建会话；由 proxy 拉起时 pre_exec 已经 setsid。
        if libc::getsid(0) != libc::getpid() && libc::setsid() == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        match libc::fork() {
            -1 => return Err(std::io::Error::last_os_error().into()),
            0 => {}
            _ => libc::_exit(0),
        }
    }
    let path = transport::socket_path()?;
    let Some((listener, lock)) = transport::bind_daemon(&path)? else {
        tracing::info!("已有 java-analyzer daemon 在运行，本次 daemon 启动退出");
        return Ok(());
    };
    // 退出时先删 socket 再释放实例锁（声明顺序决定逆序析构）：反过来会在锁释放后
    // 才删路径，可能误删刚抢到锁的新 daemon 绑定的 socket。
    let _lock = lock;
    let _guard = transport::SocketGuard(path);
    run_daemon(listener)
}

/// 独立 daemon：不占用任何窗口的 stdio，所有窗口都通过 socket 接入。
#[cfg(unix)]
fn run_daemon(listener: UnixListener) -> anyhow::Result<()> {
    let (inbound_tx, inbound_rx) = crossbeam_channel::unbounded();
    let clients: transport::ClientMap = Default::default();
    transport::spawn_accept(listener, inbound_tx, clients.clone());
    let config = Config::new(
        &lsp::ClientCapabilities::default(),
        &serde_json::Value::Null,
        None,
    );
    let state = GlobalState::new_daemon(config, clients, daemon_idle_timeout());
    state.run(None, Some(inbound_rx))
}

/// 在 stdio 主连接上完成握手并运行主循环，直到客户端发来 `exit`。
fn serve(connection: Connection) -> anyhow::Result<()> {
    serve_with(connection, None, Default::default())
}

/// 按给定主连接与共享客户端运行握手和主循环（共享 daemon 下主连接为 `None`）。
fn serve_with(
    connection: Connection,
    inbound_rx: Option<crossbeam_channel::Receiver<transport::Inbound>>,
    clients: transport::ClientMap,
) -> anyhow::Result<()> {
    let (id, params) = connection.initialize_start()?;
    let raw_caps = params
        .get("capabilities")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let params: lsp::InitializeParams = serde_json::from_value(params)?;
    let mut config = Config::new(
        &params.capabilities,
        &raw_caps,
        params.initialization_options.clone(),
    );
    config.client_name = params.client_info.as_ref().map(|info| info.name.clone());
    // 界面文案的语言跟随客户端
    base_db::set_lang(base_db::lang_of_locale(params.locale.as_deref()));
    let roots = workspace_roots(&params);
    tracing::info!("工作区根目录: {roots:?}");

    let result = serde_json::json!({
        "capabilities": server_capabilities(&config)?,
        "serverInfo": { "name": "java-analyzer", "version": env!("CARGO_PKG_VERSION") },
    });
    connection.initialize_finish(id, result)?;

    let state = GlobalState::new(connection.sender.clone(), config, roots, clients);
    state.run(Some(connection), inbound_rx)
}
