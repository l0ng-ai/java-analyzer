//! 端到端测试：在进程内启动服务器，经内存通道走完整的
//! initialize → didOpen → 各请求 → shutdown → exit 流程。
//!
//! 这些测试不依赖 JDK：只用到工作区自己的类型。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::{notification::Notification as _, request::Request as _, Url};
use serde_json::{json, Value};

pub(crate) mod other_languages;
mod scope_guard;
mod source_sets;
mod usages_by_module;
mod window_scope;

const TIMEOUT: Duration = Duration::from_secs(60);

/// 轮询异步导入的结果最多等这么久：CI 上并行的测试同时加载 JDK 时，导入会慢得多。
const IMPORT_TIMEOUT: Duration = Duration::from_secs(180);

/// 轮询到 [`IMPORT_TIMEOUT`] 为止，每轮由调用方自己休眠。
fn polling() -> impl Iterator<Item = ()> {
    let deadline = Instant::now() + IMPORT_TIMEOUT;
    std::iter::from_fn(move || (Instant::now() < deadline).then_some(()))
}

/// 每个测试一个独立的临时工程目录，结束时删除。
pub(crate) struct TempProject {
    root: PathBuf,
}

impl TempProject {
    pub(crate) fn new(files: &[(&str, &str)]) -> TempProject {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "java-analyzer-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        // 临时目录可能是符号链接（macOS 的 /var → /private/var）：统一成规范路径（Windows 上不带 `\\?\` 前缀）
        TempProject {
            root: project_model::canonicalize(&root).unwrap(),
        }
    }

    /// `relative` 用 `/` 分隔；拼出来的路径用平台的分隔符，和服务器给出的路径逐字一致
    pub(crate) fn path(&self, relative: &str) -> PathBuf {
        relative
            .split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    fn url(&self, relative: &str) -> Url {
        Url::from_file_path(self.path(relative)).unwrap()
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Client {
    connection: Connection,
    server: Option<JoinHandle<anyhow::Result<()>>>,
    next_id: i32,
    /// 等待响应期间收到的通知
    notifications: Vec<Notification>,
}

impl Client {
    fn start(root: &Path, capabilities: Value) -> Client {
        Client::start_with_options(root, capabilities, Value::Null)
    }

    fn start_with_options(root: &Path, capabilities: Value, options: Value) -> Client {
        Client::start_with_locale(root, capabilities, options, None)
    }

    /// `locale`：`initialize` 里客户端声明的界面语言。
    fn start_with_locale(
        root: &Path,
        capabilities: Value,
        options: Value,
        locale: Option<&str>,
    ) -> Client {
        let (server_side, client_side) = Connection::memory();
        let server = std::thread::spawn(move || crate::serve(server_side));
        let mut client = Client {
            connection: client_side,
            server: Some(server),
            next_id: 0,
            notifications: Vec::new(),
        };
        client.handshake(root, capabilities, options, locale);
        client
    }

    /// 走 `initialize` 握手并发送 `initialized`。
    fn handshake(
        &mut self,
        root: &Path,
        capabilities: Value,
        options: Value,
        locale: Option<&str>,
    ) {
        let result = self.request_raw(
            "initialize",
            json!({
                "processId": null,
                "rootUri": Url::from_file_path(root).unwrap(),
                "capabilities": capabilities,
                "initializationOptions": options,
                "locale": locale,
            }),
        );
        assert_eq!(result["serverInfo"]["name"], "java-analyzer");
        assert!(result["capabilities"]["completionProvider"].is_object());
        assert_eq!(result["capabilities"]["typeHierarchyProvider"], true);
        for method in [
            "java-analyzer/classFile",
            "java-analyzer/projectClasspath",
            "java-analyzer/springBeanMarkers",
            "java-analyzer/springAopMarkers",
            "java-analyzer/springAopAdvised",
            "java-analyzer/springEventMarkers",
            "java-analyzer/springConfigAssociations",
            "java-analyzer/sourceOrigin",
            "java-analyzer/attachSources",
            "java-analyzer/replaceLibraries",
            "java-analyzer/extractInterfaceInfo",
            "java-analyzer/extractInterface",
            "java-analyzer/introduceParameterObjectInfo",
            "java-analyzer/introduceParameterObject",
            "java-analyzer/extractSuperclassInfo",
            "java-analyzer/extractSuperclass",
            "java-analyzer/findUsages",
            "java-analyzer/findUsagesInLibraries",
        ] {
            assert_eq!(result["capabilities"]["experimental"][method], true);
        }
        self.notify_raw("initialized", json!({}));
    }

    fn notify_raw(&self, method: &str, params: Value) {
        self.connection
            .sender
            .send(Message::Notification(Notification {
                method: method.to_owned(),
                params,
            }))
            .unwrap();
    }

    fn send_request(&mut self, method: &str, params: Value) -> RequestId {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        self.connection
            .sender
            .send(Message::Request(Request {
                id: id.clone(),
                method: method.to_owned(),
                params,
            }))
            .unwrap();
        id
    }

    /// 等到指定请求的响应。期间服务器发来的请求一律回复成功，通知先存起来。
    fn wait_response(&mut self, id: &RequestId) -> Response {
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .expect("等待服务器响应超时");
            match message {
                Message::Response(response) if response.id == *id => return response,
                Message::Response(_) => {}
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(request.id, Value::Null)))
                        .unwrap();
                }
                Message::Notification(notification) => self.notifications.push(notification),
            }
        }
    }

    /// 发请求并取结果。服务器因并发的编辑回复 `ContentModified` 时按协议重发。
    fn request_raw(&mut self, method: &str, params: Value) -> Value {
        for _ in 0..20 {
            let id = self.send_request(method, params.clone());
            let response = self.wait_response(&id);
            match response.error {
                None => return response.result.unwrap_or(Value::Null),
                Some(err) if err.code == lsp_server::ErrorCode::ContentModified as i32 => continue,
                Some(err) => panic!("{method} 失败: {err:?}"),
            }
        }
        panic!("{method} 反复被取消");
    }

    fn open(&self, url: &Url, text: &str) {
        self.notify_raw(
            lsp_types::notification::DidOpenTextDocument::METHOD,
            json!({ "textDocument": { "uri": url, "languageId": "java", "version": 1, "text": text } }),
        );
    }

    /// 等到一条满足条件的通知（先看已经存下来的）。
    fn wait_notification(&mut self, method: &str, accept: impl Fn(&Value) -> bool) -> Value {
        if let Some(idx) = self
            .notifications
            .iter()
            .position(|n| n.method == method && accept(&n.params))
        {
            return self.notifications.remove(idx).params;
        }
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("等待通知 {method} 超时"));
            match message {
                Message::Notification(n) if n.method == method && accept(&n.params) => {
                    return n.params;
                }
                Message::Notification(n) => self.notifications.push(n),
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(request.id, Value::Null)))
                        .unwrap();
                }
                Message::Response(_) => {}
            }
        }
    }

    /// 等到服务器发来指定方法的请求（回复成功），返回它的参数。
    fn wait_server_request(&mut self, method: &str) -> Value {
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("等待服务器请求 {method} 超时"));
            match message {
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(
                            request.id,
                            json!({ "applied": true }),
                        )))
                        .unwrap();
                    if request.method == method {
                        return request.params;
                    }
                }
                Message::Notification(n) => self.notifications.push(n),
                Message::Response(_) => {}
            }
        }
    }

    /// 发 `shutdown` + `exit`。只有单客户端模式下才由自己 join 服务器线程。
    fn shutdown(mut self) {
        let result = self.request_raw(lsp_types::request::Shutdown::METHOD, Value::Null);
        assert!(result.is_null());
        self.notify_raw(lsp_types::notification::Exit::METHOD, Value::Null);
        if let Some(server) = self.server.take() {
            server
                .join()
                .expect("服务器线程 panic")
                .expect("服务器以错误退出");
        }
    }
}

/// 共享多窗口模式的测试环境：一个内存 daemon，可接入多个“窗口”。
struct SharedDaemon {
    clients: crate::transport::ClientMap,
    inbound: crossbeam_channel::Sender<crate::transport::Inbound>,
    server: Option<JoinHandle<anyhow::Result<()>>>,
    next_client: std::cell::Cell<u64>,
}

impl SharedDaemon {
    /// 启动 daemon 并接入主窗口（0 号客户端，对应 stdio 连接）。
    fn start(root: &Path) -> (Client, SharedDaemon) {
        Self::start_with_options(root, Value::Null)
    }

    /// 以指定的主窗口 initializationOptions 启动 stdio+shared daemon。
    fn start_with_options(root: &Path, options: Value) -> (Client, SharedDaemon) {
        let (server_side, client_side) = Connection::memory();
        let (inbound_tx, inbound_rx) = crossbeam_channel::unbounded();
        let clients: crate::transport::ClientMap = Default::default();
        let server_clients = clients.clone();
        let server = std::thread::spawn(move || {
            crate::serve_with(server_side, Some(inbound_rx), server_clients)
        });
        let mut primary = Client {
            connection: client_side,
            server: None,
            next_id: 0,
            notifications: Vec::new(),
        };
        primary.handshake(root, json!({}), options, None);
        (
            primary,
            SharedDaemon {
                clients,
                inbound: inbound_tx,
                server: Some(server),
                next_client: std::cell::Cell::new(1),
            },
        )
    }

    /// 启动独立 daemon（没有 stdio 主客户端，所有窗口都由 `connect` 接入）。
    fn start_detached(idle_timeout: Duration) -> SharedDaemon {
        let (inbound_tx, inbound_rx) = crossbeam_channel::unbounded();
        let clients: crate::transport::ClientMap = Default::default();
        let server_clients = clients.clone();
        let server = std::thread::spawn(move || {
            let config = crate::config::Config::new(&Default::default(), &Value::Null, None);
            crate::global_state::GlobalState::new_daemon(config, server_clients, idle_timeout)
                .run(None, Some(inbound_rx))
        });
        SharedDaemon {
            clients,
            inbound: inbound_tx,
            server: Some(server),
            next_client: std::cell::Cell::new(1),
        }
    }

    /// 连接一个新的共享窗口（等价于 daemon socket 上多一条连接）。
    fn connect(&self, root: &Path) -> Client {
        self.connect_with(root, json!({}), Value::Null, None)
    }

    /// 接入一条底层连接但不发送 initialize：模拟已连上 socket、还没完成握手的窗口。
    fn attach_uninitialized(&self) -> Connection {
        let id = crate::transport::ClientId(self.next_client.get());
        self.next_client.set(self.next_client.get() + 1);
        let (server_side, client_side) = Connection::memory();
        let Connection { sender, receiver } = server_side;
        self.clients.lock().unwrap().insert(id, sender);
        let inbound = self.inbound.clone();
        let clients = self.clients.clone();
        std::thread::spawn(move || {
            while let Ok(message) = receiver.recv() {
                if inbound
                    .send(crate::transport::Inbound::Message(id, message))
                    .is_err()
                {
                    break;
                }
            }
            let _ = inbound.send(crate::transport::Inbound::Closed(id));
            clients.lock().unwrap().remove(&id);
        });
        client_side
    }

    /// 连接一个带自己 capabilities / initializationOptions / locale 的窗口。
    fn connect_with(
        &self,
        root: &Path,
        capabilities: Value,
        options: Value,
        locale: Option<&str>,
    ) -> Client {
        let client_side = self.attach_uninitialized();
        let mut client = Client {
            connection: client_side,
            server: None,
            next_id: 0,
            notifications: Vec::new(),
        };
        client.handshake(root, capabilities, options, locale);
        client
    }

    fn join(mut self) {
        self.server
            .take()
            .unwrap()
            .join()
            .expect("服务器线程 panic")
            .expect("服务器以错误退出");
    }
}

/// `text` 里 `needle` 第 `nth` 次出现处的 LSP 位置（再向右偏移 `delta` 列）。
fn position_of(text: &str, needle: &str, nth: usize, delta: u32) -> Value {
    let (offset, _) = text.match_indices(needle).nth(nth).expect("找不到标记");
    let line = text[..offset].matches('\n').count();
    let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let character = text[line_start..offset].encode_utf16().count() as u32 + delta;
    json!({ "line": line, "character": character })
}

const MANUAL_CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";

const GREETER: &str = "package app;\n\npublic class Greeter {\n    private final String name;\n\n    public Greeter(String name) {\n        this.name = name;\n    }\n\n    /** Says hello. */\n    public String greet() {\n        return name;\n    }\n}\n";

const MAIN: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.greet();\n    }\n}\n";

fn manual_project() -> TempProject {
    TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
    ])
}

/// 工程导入是异步的：反复请求直到另一个文件里的类能被找到。
fn wait_until_loaded(client: &mut Client, project: &TempProject) {
    let params = json!({
        "textDocument": { "uri": project.url("src/app/Main.java") },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    for () in polling() {
        let result = client.request_raw("textDocument/definition", params.clone());
        if result
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("工程迟迟没有导入完成");
}

#[test]
fn hover_javadoc_generic_signatures_link_exact_overloads() {
    let source = r#"
class Box<A,B> {}
class S {}
class N {}
public class Example {
    public void take(Box<S,N> m, N n) {}
    public void take(Box<S,N> m) {}
    /**
     * See {@link #take(Box<S,N>) map link}.
     * {@link #take(Box, N) two link}.
     * {@link #take(Box<S,Missing>) unresolved}.
     */
    public void sample() {}
}
"#;
    let project = TempProject::new(&[("Example.java", source)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("Example.java");
    client.open(&url, source);
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": url},
            "position": position_of(source, "void sample", 0, 5),
        }),
    );
    let markdown = hover["contents"]["value"].as_str().unwrap().to_owned();
    client.shutdown();
    let target = |needle| {
        let p = position_of(source, needle, 0, 5);
        let mut uri = url.clone();
        uri.set_fragment(Some(&format!(
            "L{},{}",
            p["line"].as_u64().unwrap() + 1,
            p["character"].as_u64().unwrap() + 1
        )));
        uri
    };
    assert!(
        markdown.contains(&format!(
            "[`map link`](<{}>)",
            target("void take(Box<S,N> m)")
        )),
        "{markdown}"
    );
    assert!(
        markdown.contains(&format!(
            "[`two link`](<{}>)",
            target("void take(Box<S,N> m, N n)")
        )),
        "{markdown}"
    );
    assert!(
        markdown.contains("`unresolved`") && !markdown.contains("[`unresolved`]"),
        "{markdown}"
    );
}

#[test]
fn hover_preserves_resolved_workspace_javadoc_symbol_targets() {
    let source = r#"
/**
 * {@code Widget} and {@link Widget}.
 * See {@link #refresh() reload}, {@linkplain #refresh(int) with count}
 * and {@link #refresh(String) wrong overload}.
 * {@link #refresh ambiguous}.
 * {@link #missing() missing}.
 * {@link #Parent(int) inherited ctor} and {@link #Demo(int) fake ctor}.
 * {@link #Demo() own ctor}.
 * <pre>{@link Widget inside code}</pre>
 * !{@link Widget not image}
 */
public class Demo extends Parent {
    public Demo() { super(0); }
    public void refresh() {}
    public void refresh(int count) {}
}
/* 😀 */ class Widget {}
class Parent { Parent(int n) {} public void Demo(int n) {} }
"#;
    let project = TempProject::new(&[("src space/Demo.java", source)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src space/Demo.java");
    client.open(&url, source);
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(source, "class Demo", 0, 6)
        }),
    );
    assert_eq!(hover["contents"]["kind"], "markdown");
    let markdown = hover["contents"]["value"].as_str().unwrap().to_owned();
    client.shutdown();
    let target = |needle, delta| {
        let p = position_of(source, needle, 0, delta);
        let mut uri = url.clone();
        uri.set_fragment(Some(&format!(
            "L{},{}",
            p["line"].as_u64().unwrap() + 1,
            p["character"].as_u64().unwrap() + 1
        )));
        uri
    };
    let widget = format!("[`Widget`](<{}>)", target("class Widget", 6));
    assert!(
        markdown.contains(&format!("`Widget` and {widget}.")),
        "{markdown}"
    );
    assert_eq!(markdown.matches(&widget).count(), 1, "{markdown}");
    assert!(
        markdown.contains(&format!("[`reload`](<{}>)", target("void refresh()", 5))),
        "{markdown}"
    );
    assert!(
        markdown.contains(&format!(
            "[`with count`](<{}>)",
            target("void refresh(int", 5)
        )),
        "{markdown}"
    );
    assert!(
        markdown.contains(&format!("[`own ctor`](<{}>)", target("Demo() {", 0))),
        "{markdown}"
    );
    for label in [
        "wrong overload",
        "ambiguous",
        "missing",
        "inside code",
        "not image",
        "inherited ctor",
        "fake ctor",
    ] {
        assert!(!markdown.contains(&format!("[`{label}`](")), "{markdown}");
    }
}

#[test]
fn full_session_with_manual_project() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    // 跳转到另一个文件里的方法
    let result = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
        }),
    );
    let location = &result.as_array().unwrap()[0];
    assert_eq!(location["uri"], json!(project.url("src/app/Greeter.java")));
    assert_eq!(
        location["range"]["start"],
        position_of(GREETER, "greet()", 0, 0)
    );

    // 悬停：签名 + 文档
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
        }),
    );
    let markdown = hover["contents"]["value"].as_str().unwrap();
    assert!(markdown.contains("greet()"), "{markdown}");
    assert!(markdown.contains("Says hello."), "{markdown}");

    // 成员补全
    let completion = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greeter.greet", 0, 8),
        }),
    );
    let labels: Vec<&str> = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"greet"), "{labels:?}");
    assert!(
        !labels.contains(&"name"),
        "私有字段在别的类里不可见: {labels:?}"
    );

    // 查找引用（含声明）跨文件
    let references = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "context": { "includeDeclaration": true },
        }),
    );
    assert_eq!(references.as_array().unwrap().len(), 2);

    // 文档符号（客户端未声明层级支持时是扁平列表）
    let symbols = client.request_raw(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": main_url } }),
    );
    let names: Vec<&str> = symbols
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["Main", "run"]);

    // 工作区符号
    let symbols = client.request_raw("workspace/symbol", json!({ "query": "Greet" }));
    assert!(symbols
        .as_array()
        .unwrap()
        .iter()
        .any(|symbol| symbol["name"] == "Greeter"));

    // 重命名方法：声明和另一个文件里的调用一起改
    let edit = client.request_raw(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "newName": "hello",
        }),
    );
    let changes = edit["changes"].as_object().expect("应当返回 changes");
    assert_eq!(changes.len(), 2, "{edit}");
    assert!(changes.values().all(|edits| edits[0]["newText"] == "hello"));

    // 名字不合法时以错误回复，消息给用户看
    let id = client.send_request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "newName": "class",
        }),
    );
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );

    // 格式化：已经规整的文件没有改动
    let edits = client.request_raw(
        "textDocument/formatting",
        json!({
            "textDocument": { "uri": main_url },
            "options": { "tabSize": 4, "insertSpaces": true },
        }),
    );
    assert!(edits.as_array().unwrap().is_empty(), "{edits}");

    // 代码操作：在类体里至少能生成 toString()
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": main_url },
            "range": { "start": position_of(MAIN, "void run", 0, 0), "end": position_of(MAIN, "void run", 0, 0) },
            "context": { "diagnostics": [] },
        }),
    );
    let titles: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(titles.contains(&"Generate toString()"), "{titles:?}");

    // 不支持的请求得到 MethodNotFound，而不是没有回应
    let id = client.send_request("textDocument/moniker", json!({}));
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::MethodNotFound as i32)
    );

    client.shutdown();
}

#[test]
fn will_rename_files_edits_even_with_fully_qualified_references() {
    const FQN: &str = "package app;\n\nclass Fqn {\n    app.Greeter greeter;\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Fqn.java", FQN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let old_url = project.url("src/app/Greeter.java");
    let new_url = project.url("src/app/util/Greeter.java");
    let edit = client.request_raw(
        "workspace/willRenameFiles",
        json!({ "files": [{ "oldUri": old_url, "newUri": new_url }] }),
    );
    let changes = edit["changes"].as_object().expect("应当返回 changes");
    let main_edits = changes
        .get(main_url.as_str())
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("Main.java 应当被改写: {edit}"));
    assert!(
        main_edits.iter().any(|edit| edit["newText"]
            .as_str()
            .is_some_and(|text| text.contains("import app.util.Greeter;"))),
        "{edit}"
    );
    client.shutdown();
}

#[test]
fn escaped_pair_definition_uses_raw_source_range() {
    let text = r"class Main { int \uD801\uDC00x; int get() { return 𐐀x; } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Main.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Main.java");
    client.open(&url, text);
    let result = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument":{"uri":url}, "position":position_of(text, "𐐀x", 0, 0)
        }),
    );
    assert_eq!(
        result,
        json!([{"uri":url,"range":{
            "start":position_of(text, r"\uD801", 0, 0),
            "end":position_of(text, "x;", 0, 1)
        }}])
    );
    client.shutdown();
}

#[test]
fn positions_in_closed_files_do_not_count_the_byte_order_mark() {
    const LIB: &str = "package app; public class Lib { public void hi() {} }\n";
    const USE: &str = "package app; import java.util.List; class Use { void m(Lib l) { l.hi(); } }\r\nclass Second { Lib lib; }\r\n";
    const CALLER: &str =
        "package app;\n\nclass Caller {\n    void run(Lib lib) {\n        lib.hi();\n    }\n}\n";
    let lib_on_disk = format!("\u{feff}{LIB}");
    let use_on_disk = format!("\u{feff}{USE}");
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Lib.java", &lib_on_disk),
        ("src/app/Use.java", &use_on_disk),
        ("src/app/Caller.java", CALLER),
    ]);
    let lib_url = project.url("src/app/Lib.java");
    let use_url = project.url("src/app/Use.java");
    let caller_url = project.url("src/app/Caller.java");
    let at = |url: &Url, text: &str, needle: &str| json!({ "textDocument": { "uri": url }, "position": position_of(text, needle, 0, 0) });
    let range = |text: &str, needle: &str| json!({ "start": position_of(text, needle, 0, 0), "end": position_of(text, needle, 0, needle.len() as u32) });

    for encoding in ["utf-8", "utf-16"] {
        let mut client = Client::start(
            &project.root,
            json!({ "general": { "positionEncodings": [encoding] } }),
        );
        client.open(&project.url("src/app/Main.java"), MAIN);
        client.open(&caller_url, CALLER);
        wait_until_loaded(&mut client, &project);

        // 客户端读文件时去掉 BOM，第一行的列从 BOM 之后算起；其余行不受影响
        let mut rename = at(&caller_url, CALLER, "hi()");
        rename["newName"] = json!("hello");
        let edit = client.request_raw("textDocument/rename", rename.clone());
        assert_eq!(
            edit["changes"][lib_url.as_str()][0]["range"],
            range(LIB, "hi"),
            "{encoding}: {edit}"
        );
        assert_eq!(
            edit["changes"][use_url.as_str()][0]["range"],
            range(USE, "hi"),
            "{encoding}: {edit}"
        );
        let edit = client.request_raw(
            "workspace/willRenameFiles",
            json!({ "files": [{ "oldUri": lib_url, "newUri": project.url("src/app/util/Lib.java") }] }),
        );
        assert_eq!(
            edit["changes"][lib_url.as_str()][0]["range"],
            range(LIB, "app"),
            "{encoding}: {edit}"
        );
        // 请求里的位置按同样的规则换算
        let definition = client.request_raw("textDocument/definition", at(&use_url, USE, "Lib l"));
        assert_eq!(definition[0]["range"], range(LIB, "Lib"), "{encoding}");
        let definition =
            client.request_raw("textDocument/definition", at(&use_url, USE, "Lib lib"));
        assert_eq!(definition[0]["range"], range(LIB, "Lib"), "{encoding}");

        // 打开的文件以客户端发来的文本为准：它带着 BOM 时，BOM 占一个字符
        client.open(&lib_url, &lib_on_disk);
        let edit = client.request_raw("textDocument/rename", rename.clone());
        assert_eq!(
            edit["changes"][lib_url.as_str()][0]["range"]["start"]["character"],
            position_of(LIB, "hi", 0, if encoding == "utf-8" { 3 } else { 1 })["character"],
            "{encoding}: {edit}"
        );
        client.notify_raw(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": lib_url } }),
        );
        client.open(&lib_url, LIB);
        let edit = client.request_raw("textDocument/rename", rename);
        assert_eq!(
            edit["changes"][lib_url.as_str()][0]["range"],
            range(LIB, "hi"),
            "{encoding}: {edit}"
        );
        client.shutdown();
    }
}

/// javac 拒绝以 UTF-8 BOM 开头的文件，不管声明的是哪种编码。
#[test]
fn a_byte_order_mark_in_a_closed_file_is_an_error() {
    const LIB: &str = "package app; public class Lib {}\n";
    let on_disk = format!("\u{feff}{LIB}");
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Lib.java", &on_disk),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": {
                "diagnostic": { "refreshSupport": true },
                "didChangeWatchedFiles": { "dynamicRegistration": true },
            },
        }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    // 导入完成时的那次刷新
    client.wait_server_request("workspace/diagnostic/refresh");
    let lib_url = project.url("src/app/Lib.java");
    // 单个文件和整个工程的诊断要一致
    let errors = |client: &mut Client| {
        let document = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": lib_url } }),
        )["items"]
            .clone();
        let report = client.request_raw("workspace/diagnostic", json!({ "previousResultIds": [] }));
        let workspace = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["uri"] == lib_url.as_str())
            .map_or(json!([]), |file| file["items"].clone());
        assert_eq!(document, workspace);
        document.as_array().unwrap().clone()
    };
    let assert_reported = |errors: Vec<Value>| {
        let [error] = &errors[..] else {
            panic!("应当只有一条: {errors:?}");
        };
        let start = json!({ "line": 0, "character": 0 });
        assert_eq!(error["range"], json!({ "start": start, "end": start }));
        assert_eq!(error["code"], "syntax-error");
        assert_eq!(error["severity"], 1);
    };

    assert_reported(errors(&mut client));
    // 编辑器读文件时去掉了 BOM：以它的文本为准
    client.open(&lib_url, LIB);
    assert_eq!(errors(&mut client), Vec::<Value>::new());
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": lib_url } }),
    );
    client.wait_server_request("workspace/diagnostic/refresh");
    assert_reported(errors(&mut client));

    // 只去掉 BOM 也要请客户端重新拉取
    std::fs::write(project.path("src/app/Lib.java"), LIB).unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": lib_url, "type": 2 }] }),
    );
    client.wait_server_request("workspace/diagnostic/refresh");
    assert_eq!(errors(&mut client), Vec::<Value>::new());
    client.shutdown();
}

#[test]
fn java_identifier_definition_preserves_ignored_characters_in_range() {
    let text = r"class Main { int €caf\u200cé; int get() { return €café; } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Main.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Main.java");
    client.open(&url, text);
    let result = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument":{"uri":url}, "position":position_of(text, "€café", 0, 1)
        }),
    );
    assert_eq!(
        result,
        json!([{"uri":url,"range":{
            "start":position_of(text, "€caf", 0, 0),
            "end":position_of(text, ";", 0, 0)
        }}])
    );
    client.shutdown();
}

#[test]
fn positions_in_a_library_source_do_not_count_the_byte_order_mark() {
    const WIDGET: &str = "package demo; public class Widget {}\n";
    const USE: &str = "package app;\n\nclass Use {\n    demo.Widget widget;\n}\n";
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/demo.jar\"]\n",
        ),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Use.java", USE),
    ]);
    write_jar(
        &project.path("lib/demo.jar"),
        &[("demo/Widget.class", class_bytes("demo/Widget"))],
    );
    write_jar(
        &project.path("lib/demo-sources.jar"),
        &[("demo/Widget.java", format!("\u{feff}{WIDGET}").into_bytes())],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let use_url = project.url("src/app/Use.java");
    let definition = client.request_raw(
        "textDocument/definition",
        json!({ "textDocument": { "uri": use_url }, "position": position_of(USE, "Widget", 0, 0) }),
    );
    assert_eq!(
        definition[0]["range"]["start"],
        position_of(WIDGET, "Widget", 0, 0),
        "{definition}"
    );
    // 打开之后以客户端的文本为准：它开头有 BOM 时占一列
    let widget_url: Url = definition[0]["uri"].as_str().unwrap().parse().unwrap();
    client.open(&widget_url, &format!("\u{feff}{WIDGET}"));
    let definition = client.request_raw(
        "textDocument/definition",
        json!({ "textDocument": { "uri": use_url }, "position": position_of(USE, "Widget", 0, 0) }),
    );
    assert_eq!(
        definition[0]["range"]["start"],
        position_of(WIDGET, "Widget", 0, 1),
        "{definition}"
    );
    client.shutdown();
}

#[test]
fn record_reserved_rename_is_rejected() {
    let text = "record Point(int x) {}";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Point.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Point.java");
    client.open(&url, text);
    let id = client.send_request("textDocument/rename", json!({
        "textDocument":{"uri":url}, "position":position_of(text, "int x", 0, 4), "newName":"hashCode"
    }));
    let response = client.wait_response(&id);
    assert!(response.result.is_none());
    let error = response.error.unwrap();
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(error.message.contains("hashCode"), "{error:?}");
    client.shutdown();
}

#[test]
fn incremental_edits_and_pushed_diagnostics() {
    let project = manual_project();
    // 没有声明 pull 诊断能力：服务器应当主动推送
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);

    let clean = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url)
    });
    let syntax_errors = |params: &Value| {
        params["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "syntax-error")
            .count()
    };
    assert_eq!(syntax_errors(&clean), 0);

    // 增量编辑：删掉 `greeter.greet();` 末尾的分号
    let semicolon = position_of(MAIN, "greet();", 0, 7);
    let after = json!({ "line": semicolon["line"], "character": semicolon["character"].as_u64().unwrap() + 1 });
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 2 },
            "contentChanges": [{ "range": { "start": semicolon, "end": after }, "text": "" }],
        }),
    );
    let broken = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 2
    });
    assert!(syntax_errors(&broken) > 0, "{broken}");

    // 再补回去：错误消失
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 3 },
            "contentChanges": [{ "range": { "start": semicolon, "end": semicolon }, "text": ";" }],
        }),
    );
    let fixed = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 3
    });
    assert_eq!(syntax_errors(&fixed), 0, "{fixed}");

    // 关闭文件时清空它的诊断
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": url } }),
    );
    let cleared = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"].is_null()
    });
    assert!(cleared["diagnostics"].as_array().unwrap().is_empty());

    client.shutdown();
}

#[test]
fn semantic_delta_reconstructs_edited_document() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);
    let params = json!({"textDocument":{"uri":url}});
    let old = client.request_raw("textDocument/semanticTokens/full", params.clone());
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument":{"uri":url, "version":2},
            "contentChanges":[{"text": MAIN.replace("void run", "int count; void run")}]
        }),
    );
    let delta = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({"textDocument":{"uri":url}, "previousResultId":old["resultId"]}),
    );
    let mut data = old["data"].as_array().unwrap().clone();
    let edits = delta["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 1);
    let edit = &edits[0];
    let start = edit["start"].as_u64().unwrap() as usize;
    let end = start + edit["deleteCount"].as_u64().unwrap() as usize;
    data.splice(start..end, edit["data"].as_array().unwrap().iter().cloned());
    let full = client.request_raw("textDocument/semanticTokens/full", params);
    assert_eq!(full["data"], json!(data));
    client.shutdown();
}

#[test]
fn pull_diagnostics_and_semantic_token_delta() {
    let project = manual_project();
    let capabilities = json!({
        "general": { "positionEncodings": ["utf-8", "utf-16"] },
        "textDocument": { "diagnostic": {} },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);

    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    assert_eq!(report["kind"], "full");
    assert!(report["items"].is_array());

    let full = client.request_raw(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": url } }),
    );
    let result_id = full["resultId"].as_str().unwrap().to_owned();
    assert!(!full["data"].as_array().unwrap().is_empty());

    // 文本没变：增量为空
    let delta = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({ "textDocument": { "uri": url }, "previousResultId": result_id }),
    );
    assert!(delta["edits"].as_array().unwrap().is_empty(), "{delta}");

    // 过期的 result id：退回全量
    let stale = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({ "textDocument": { "uri": url }, "previousResultId": "no-such-id" }),
    );
    assert!(stale["data"].is_array(), "{stale}");

    client.shutdown();
}

/// 规范里的键是 `workspace.diagnostics`（复数）：导入完成后请客户端重新拉取诊断。
#[test]
fn import_asks_client_to_pull_diagnostics_again() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "diagnostics": { "refreshSupport": true } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_until_loaded(&mut client, &project);
    client.shutdown();
}

#[test]
fn char_width_diagnostic_covers_the_whole_literal() {
    let text = r"package app; class Main { char a = 'ab'; char b = '\377'; }";
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({"textDocument":{"diagnostic":{}}}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument":{"uri":url,"version":2}, "contentChanges":[{"text":text}]
        }),
    );
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({"textDocument":{"uri":url}}),
    );
    let errors: Vec<_> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "illegal-literal")
        .collect();
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(errors[0]["severity"], 1);
    assert_eq!(
        errors[0]["range"],
        json!({
            "start":position_of(text, "'ab'", 0, 0), "end":position_of(text, "'ab'", 0, 4)
        })
    );
    client.shutdown();
}

#[test]
fn workspace_diagnostics_cover_closed_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        (
            "src/app/Broken.java",
            "package app;\n\nclass Broken {\n    int x = \"s\";\n}\n",
        ),
    ]);
    let capabilities = json!({
        "general": { "positionEncodings": ["utf-8", "utf-16"] },
        "textDocument": { "diagnostic": {} },
        "workspace": { "diagnostic": { "refreshSupport": false } },
    });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let broken = project.url("src/app/Broken.java");

    let report = client.request_raw("workspace/diagnostic", json!({ "previousResultIds": [] }));
    let items = report["items"].as_array().unwrap();
    let entry = items
        .iter()
        .find(|i| i["uri"] == broken.as_str())
        .unwrap_or_else(|| panic!("没有打开的文件也要有诊断: {report}"));
    assert_eq!(entry["kind"], "full");
    assert!(!entry["items"].as_array().unwrap().is_empty(), "{entry}");
    // 没有问题的文件不出现
    assert!(
        !items
            .iter()
            .any(|i| i["uri"] == project.url("src/app/Main.java").as_str()),
        "{report}"
    );

    // 带上次的 result id 再问：没有变化
    let result_id = entry["resultId"].clone();
    let again = client.request_raw(
        "workspace/diagnostic",
        json!({ "previousResultIds": [{ "uri": broken, "value": result_id }] }),
    );
    let entry = again["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["uri"] == broken.as_str())
        .unwrap();
    assert_eq!(entry["kind"], "unchanged", "{again}");

    client.shutdown();
}

#[test]
fn maven_project_layout_is_recognized() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n</project>\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", GREETER),
        ("src/main/java/app/Main.java", MAIN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, MAIN);

    // 另一个文件没有被打开过：能跳过去说明源码根是从 POM 的约定里识别出来的
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("src/main/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

/// #736: a full reactor must link dependencies using the evaluated Maven
/// coordinates, including a BOM and a sibling module with property expressions.
#[test]
fn large_maven_reactor_resolves_interpolated_sibling_imports() {
    let group = "ja.reactor.coordinates";
    let mut modules = String::from("<module>bom</module><module>api</module>");
    let mut files = Vec::<(String, String)>::new();
    let api = "package api; public class Token { public static int value() { return 42; } }";
    let main =
        "package app; import api.Token; class Main { int value() { return Token.value(); } }";
    for i in 0..444 {
        let module = format!("app-{i:03}");
        modules.push_str(&format!("<module>{module}</module>"));
        files.push((format!("{module}/pom.xml"), format!(
            "<project><groupId>{group}</groupId><artifactId>{module}</artifactId><version>1</version>
             <dependencyManagement><dependencies><dependency><groupId>{group}</groupId>
             <artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope>
             </dependency></dependencies></dependencyManagement><dependencies><dependency>
             <groupId>{group}</groupId><artifactId>api</artifactId></dependency></dependencies></project>"
        )));
        if i == 0 || i == 443 {
            files.push((format!("{module}/src/main/java/app/Main.java"), main.into()));
        }
    }
    files.extend([
        ("pom.xml".into(), format!(
            "<project><groupId>{group}</groupId><artifactId>root</artifactId><version>1</version>
             <packaging>pom</packaging><modules>{modules}</modules></project>")),
        ("bom/pom.xml".into(), format!(
            "<project><groupId>${{module.group}}</groupId><artifactId>bom</artifactId><version>1</version>
             <packaging>pom</packaging><properties><module.group>{group}</module.group></properties>
             <dependencyManagement><dependencies><dependency><groupId>{group}</groupId>
             <artifactId>api</artifactId><version>1</version></dependency></dependencies>
             </dependencyManagement></project>")),
        ("api/pom.xml".into(), format!(
            "<project><groupId>${{module.group}}</groupId><artifactId>${{module.artifact}}</artifactId>
             <version>1</version><properties><module.group>{group}</module.group>
             <module.artifact>api</module.artifact></properties></project>")),
        ("api/src/main/java/api/Token.java".into(), api.into()),
    ]);
    let files: Vec<_> = files
        .iter()
        .map(|(p, text)| (p.as_str(), text.as_str()))
        .collect();
    let project = TempProject::new(&files);
    let mut client = Client::start_with_options(
        &project.root,
        json!({ "textDocument": { "diagnostic": {} } }),
        json!({ "maven": { "useCli": false } }),
    );
    let expected = project.url("api/src/main/java/api/Token.java");
    for relative in [
        "app-000/src/main/java/app/Main.java",
        "app-443/src/main/java/app/Main.java",
    ] {
        let uri = project.url(relative);
        client.open(&uri, main);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": position_of(main, "Token.value", 0, 1),
        });
        let mut definition = Value::Null;
        for () in polling() {
            definition = client.request_raw("textDocument/definition", params.clone());
            if definition[0]["uri"] == json!(expected) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(definition[0]["uri"], json!(expected), "{definition}");
        assert_eq!(
            definition[0]["range"]["start"],
            position_of(api, "Token", 0, 0),
            "{definition}"
        );
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
        );
        let diagnostics = report["items"].as_array().unwrap();
        assert!(!diagnostics.iter().any(|d| d["severity"] == 1), "{report}");
    }
    client.shutdown();
}

/// 工作区根目录的 POM 只聚合了一部分子目录：旁边没列进 reactor 的独立 Maven 工程也要导入，
/// 否则那个工程里的类跳不过去（根 POM 旁边摆着几个独立工程的历史仓库里很常见）。
#[test]
fn maven_subproject_beside_the_reactor_root_is_imported() {
    let aggregator = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>root</artifactId>\n  <version>1</version>\n  <packaging>pom</packaging>\n  <modules>\n    <module>lib</module>\n  </modules>\n</project>\n";
    let subproject = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>other</groupId>\n  <artifactId>extra</artifactId>\n  <version>1</version>\n</project>\n";
    let project = TempProject::new(&[
        ("pom.xml", aggregator),
        ("lib/pom.xml", subproject),
        ("extra/pom.xml", subproject),
        ("extra/src/main/java/app/Greeter.java", GREETER),
        ("extra/src/main/java/app/Main.java", MAIN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("extra/src/main/java/app/Main.java");
    client.open(&url, MAIN);

    // 目标文件从没打开过：能跳过去说明 `extra` 作为工程导入了，它的源码根落到了模块上
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("extra/src/main/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

/// 排除的目录里的副本不导入。它和工程的内容可以不同，打开它的文件时只报语法错误；改设置后不用
/// 重启就导入。
#[test]
fn files_of_excluded_folders_are_isolated() {
    let pom =
        "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>";
    let user = "package app;\n\nclass User {\n    Added added = new Api().fresh();\n}\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        (
            "src/main/java/app/Api.java",
            "package app;\n\nclass Api {}\n",
        ),
        ("copies/one/pom.xml", pom),
        (
            "copies/one/src/main/java/app/Api.java",
            "package app;\n\nclass Api {\n    Added fresh() {\n        return null;\n    }\n}\n",
        ),
        (
            "copies/one/src/main/java/app/Added.java",
            "package app;\n\nclass Added {}\n",
        ),
        ("copies/one/src/main/java/app/User.java", user),
        (
            "copies/one/.editorconfig",
            "root = true\n[*]\nindent_size = 2\n",
        ),
    ]);
    let options =
        |excluded: &[&str]| json!({ "maven": { "useCli": false }, "excludedFolders": excluded });
    let capabilities = json!({ "textDocument": { "diagnostic": {} } });
    let mut client = Client::start_with_options(&project.root, capabilities, options(&["copies"]));
    let api = project.url("src/main/java/app/Api.java");
    client.open(&api, "package app;\n\nclass Api {\n    Missing m;\n}\n");
    let url = project.url("copies/one/src/main/java/app/User.java");
    client.open(&url, user);
    let errors = |client: &mut Client, url: &Url| {
        let params = json!({ "textDocument": { "uri": url } });
        client.request_raw("textDocument/diagnostic", params)["items"].clone()
    };
    // 工程自己的文件报出语义错误：已经导入完
    for () in polling() {
        if errors(&mut client, &api) != json!([]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(errors(&mut client, &api)[0]["code"], "unresolved-type");
    assert_eq!(errors(&mut client, &url), json!([]));
    let params =
        json!({ "textDocument": { "uri": url }, "position": position_of(user, "Added", 0, 1) });
    let found = client.request_raw("textDocument/definition", params.clone());
    assert!(!found.to_string().contains("Added.java"), "{found}");

    // 两份 `Api` 同名：从副本不跳到工程里的那份，工程里改名也不动副本
    let copied_api =
        json!({ "textDocument": { "uri": url }, "position": position_of(user, "Api", 0, 1) });
    let found = client.request_raw("textDocument/definition", copied_api);
    assert_eq!(found, Value::Null);
    let own =
        json!({ "textDocument": { "uri": url }, "position": position_of(user, "added", 0, 1) });
    let found = client.request_raw("textDocument/definition", own.clone());
    assert_eq!(found[0]["uri"], json!(url));
    let highlights = client.request_raw("textDocument/documentHighlight", own.clone());
    assert_eq!(highlights.as_array().unwrap().len(), 1);
    // 打开着的副本也不出现在工程的搜索结果里
    let symbols = client.request_raw("workspace/symbol", json!({ "query": "User" }));
    assert!(!symbols.to_string().contains("copies/one"), "{symbols}");
    // 副本里别的文件没有加载，不能只改这一个文件
    let mut rename = own;
    rename["newName"] = json!("renamed");
    let id = client.send_request("textDocument/rename", rename);
    assert!(client.wait_response(&id).error.is_some());
    // 改文件名时只改它自己
    let moved = project.url("copies/one/src/main/java/app/Renamed.java");
    let files = json!({ "files": [{ "oldUri": url, "newUri": moved }] });
    let edit = client.request_raw("workspace/willRenameFiles", files)["changes"].clone();
    assert_eq!(edit.as_object().unwrap().len(), 1, "{edit}");
    assert_eq!(edit[url.as_str()][0]["newText"], "Renamed");
    // 副本自己的代码风格
    let style = json!({ "tabSize": 4, "insertSpaces": true });
    let format = json!({ "textDocument": { "uri": url }, "options": style });
    let edits = client.request_raw("textDocument/formatting", format);
    assert_eq!(edits[0]["newText"], "  ", "{edits}");
    // 编号不是这个进程给的补全项
    let stale = json!({ "label": "x", "data": { "k": "c", "c": "app/User", "f": 987654321 } });
    let id = client.send_request("completionItem/resolve", stale);
    client.wait_response(&id);
    let change = |client: &Client, version: i32, text: &str| {
        client.notify_raw(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": url, "version": version }, "contentChanges": [{ "text": text }] }),
        );
    };
    change(
        &client,
        2,
        "package app;\n\nclass User {\n    Added added = ;\n}\n",
    );
    assert_eq!(errors(&mut client, &url).as_array().unwrap().len(), 1);
    change(&client, 3, user);

    client.notify_raw(
        "workspace/didChangeConfiguration",
        json!({ "settings": options(&[]) }),
    );
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found[0]["uri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with("Added.java"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("copies/one/src/main/java/app/Added.java")),
        "{found}"
    );
    assert_eq!(errors(&mut client, &url), json!([]));

    // 重新排除：换了分析库，打开着的文件照旧
    client.notify_raw(
        "workspace/didChangeConfiguration",
        json!({ "settings": options(&["copies"]) }),
    );
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found.is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(found, Value::Null);
    assert_eq!(errors(&mut client, &url), json!([]));
    assert_eq!(errors(&mut client, &api)[0]["code"], "unresolved-type");

    // 单独打开那个副本：设置没有变，打开着的文件也要进库
    let folder =
        json!({ "uri": Url::from_file_path(project.path("copies/one")).unwrap(), "name": "one" });
    client.notify_raw(
        "workspace/didChangeWorkspaceFolders",
        json!({ "event": { "added": [folder], "removed": [] } }),
    );
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if !found.is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("copies/one/src/main/java/app/Added.java")),
        "{found}"
    );
    client.shutdown();
}

/// 没有构建文件的工作区整个目录都是源码根，排除的目录不算在里面。
#[test]
fn excluded_folders_of_a_workspace_without_a_build_are_not_sources() {
    let app = "package app;\n\nclass App {\n    Copied copied;\n}\n";
    let project = TempProject::new(&[
        ("app/App.java", app),
        ("copies/app/App.java", app),
        (
            "copies/app/Copied.java",
            "package app;\n\nclass Copied {}\n",
        ),
    ]);
    let options = json!({ "excludedFolders": ["copies"] });
    let capabilities = json!({ "textDocument": { "diagnostic": {} } });
    let mut client = Client::start_with_options(&project.root, capabilities, options);
    let url = project.url("app/App.java");
    client.open(&url, app);
    let params = json!({ "textDocument": { "uri": url } });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/diagnostic", params.clone())["items"].clone();
        if found != json!([]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // 副本加载进来时是 duplicate-class
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found[0]["code"], "unresolved-type");
    client.shutdown();
}

/// 声明了 GBK 编码的模块：没打开的 GBK 源文件按 GBK 解码，按 UTF-8 存的文件照样按 UTF-8 读，
/// 位置和编辑器里看到的一致。
#[test]
fn closed_files_are_decoded_with_the_module_encoding() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n  <properties>\n    <project.build.sourceEncoding>GBK</project.build.sourceEncoding>\n  </properties>\n</project>\n";
    let gbk_text = "package app;\n\npublic class Greeter {\n    /* 问候一下 */ public String greet() {\n        return \"你好\";\n    }\n}\n";
    let utf8_text =
        "package app;\n\npublic class Helper {\n    /* 帮忙 */ public void help() {}\n}\n";
    let main = "package app;\n\npublic class Main {\n    void run() {\n        new Greeter().greet();\n        new Helper().help();\n    }\n}\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", ""),
        ("src/main/java/app/Helper.java", utf8_text),
        ("src/main/java/app/Main.java", main),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(gbk_text);
    std::fs::write(project.path("src/main/java/app/Greeter.java"), &gbk_bytes).unwrap();

    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, main);
    let definition = |client: &mut Client, needle: &str| {
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(main, needle, 0, 1),
        });
        for () in polling() {
            let found = client.request_raw("textDocument/definition", params.clone());
            if found.as_array().is_some_and(|l| !l.is_empty()) {
                return found[0].clone();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("找不到 {needle} 的定义");
    };

    let location = definition(&mut client, "greet()");
    assert_eq!(
        location["uri"],
        json!(project.url("src/main/java/app/Greeter.java"))
    );
    assert_eq!(
        location["range"]["start"],
        position_of(gbk_text, "greet()", 0, 0)
    );
    let location = definition(&mut client, "help()");
    assert_eq!(
        location["range"]["start"],
        position_of(utf8_text, "help()", 0, 0)
    );
    client.shutdown();
}

/// 只有 UTF-8 的 BOM 不占列：GB18030 自己的 BOM 照旧占一列；GBK 的「锘」字开头的字节和
/// UTF-8 的 BOM 相同，不是 BOM。
#[test]
fn byte_order_marks_in_other_encodings() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n  <properties>\n    <maven.compiler.release>25</maven.compiler.release>\n    <project.build.sourceEncoding>GB18030</project.build.sourceEncoding>\n  </properties>\n</project>\n";
    let greeter = "\u{feff}package app; public class Greeter { public void greet() {} } // 问候\n";
    let main = "package app;\n\npublic class Main {\n    void run() {\n        new Greeter().greet();\n    }\n}\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", ""),
        ("src/main/java/app/Main.java", main),
        ("src/main/java/Demo.java", ""),
        (
            "src/main/java/Types.java",
            "class A {} class \\u9518\\u7dfc {}\n",
        ),
    ]);
    let encoding = vfs::encoding_for_label("GB18030").unwrap();
    for (path, text) in [
        ("src/main/java/app/Greeter.java", greeter),
        (
            "src/main/java/Demo.java",
            "锘緼 x; // 中文\nvoid main() {}\n",
        ),
    ] {
        std::fs::write(project.path(path), encoding.encode(text).0).unwrap();
    }
    let demo = std::fs::read(project.path("src/main/java/Demo.java")).unwrap();
    assert!(demo.starts_with(b"\xef\xbb\xbfA"));

    let mut client = Client::start(
        &project.root,
        json!({ "textDocument": { "diagnostic": {} } }),
    );
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, main);
    let location = request_until_found(
        &mut client,
        "textDocument/definition",
        &json!({ "textDocument": { "uri": url }, "position": position_of(main, "greet()", 0, 1) }),
    );
    assert_eq!(
        location[0]["range"]["start"],
        position_of(greeter, "greet()", 0, 0)
    );
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": project.url("src/main/java/Demo.java") } }),
    );
    assert_eq!(report["items"], json!([]));
    client.shutdown();
}

/// Lombok 和 Spring 不去掉配置文件的 BOM：第一行的键不是看上去的那个。
#[test]
fn a_byte_order_mark_stays_in_config_files() {
    const VALUE: &str = "package org.springframework.beans.factory.annotation;\n\npublic @interface Value {\n    String value();\n}\n";
    const USE: &str = "package app;\n\nimport org.springframework.beans.factory.annotation.Value;\n\nclass Use {\n    @Value(\"${app.timeout}\") int timeout;\n\n    int read(Model model) {\n        return model.getSize();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/lombok/Data.java",
            "package lombok;\n\npublic @interface Data {}\n",
        ),
        (
            "src/app/lombok.config",
            "\u{feff}lombok.accessors.fluent = true\n",
        ),
        (
            "src/app/Model.java",
            "package app;\n\n@lombok.Data\nclass Model {\n    private int size;\n}\n",
        ),
        (
            "src/org/springframework/beans/factory/annotation/Value.java",
            VALUE,
        ),
        (
            "src/main/resources/application.properties",
            "\u{feff}  app.timeout=60\napp.enabled=true\n",
        ),
        ("src/app/Use.java", USE),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({ "textDocument": { "diagnostic": {} } }),
    );
    let url = project.url("src/app/Use.java");
    client.open(&url, USE);
    request_until_found(
        &mut client,
        "textDocument/definition",
        &json!({ "textDocument": { "uri": url }, "position": position_of(USE, "getSize", 0, 1) }),
    );
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    let codes: Vec<&Value> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["code"])
        .collect();
    assert_eq!(codes, ["unresolved-config-property"], "{report}");
    client.shutdown();
}

/// 经目录链接加载的 `lombok.config` 导入的文件：变更按实际路径报告时也要更新。
#[cfg(unix)]
#[test]
fn lombok_configs_imported_through_a_link_follow_the_disk() {
    const USE: &str = "package app;\n\nclass Use {\n    void run(Model model) {\n        model.getSize();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/lombok/Data.java",
            "package lombok;\n\npublic @interface Data {}\n",
        ),
        ("real/team.config", "lombok.accessors.fluent = true\n"),
        ("real/lombok.config", "import team.config\n"),
        (
            "real/Model.java",
            "package app;\n\n@lombok.Data\nclass Model {\n    private int size;\n}\n",
        ),
        ("real/Use.java", USE),
    ]);
    std::os::unix::fs::symlink(project.path("real"), project.path("src/app")).unwrap();
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Use.java");
    client.open(&url, USE);
    let params =
        |name| json!({ "textDocument": { "uri": url }, "position": position_of(USE, name, 0, 1) });
    request_until_found(&mut client, "textDocument/definition", &params("Model"));
    let getter = client.request_raw("textDocument/definition", params("getSize"));
    assert!(
        getter.as_array().is_none_or(|found| found.is_empty()),
        "{getter}"
    );
    std::fs::write(project.path("real/team.config"), "").unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("real/team.config"), "type": 2 }] }),
    );
    request_until_found(&mut client, "textDocument/definition", &params("getSize"));
    client.shutdown();
}

/// `lombok.config` 导入的文件不叫这个名字也跟踪：改了、换了、后来才有，生成的成员都跟着变。
#[test]
fn imported_lombok_configs_follow_the_disk() {
    const USE: &str = "package app;\n\nclass Use {\n    void run(Model model) {\n        model.getSize();\n        model.size();\n    }\n}\n";
    const FLUENT: &str = "lombok.accessors.fluent = true\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/lombok/Data.java",
            "package lombok;\n\npublic @interface Data {}\n",
        ),
        ("config/team.config", FLUENT),
        ("src/app/lombok.config", "import ../../config/team.config\n"),
        (
            "src/app/Model.java",
            "package app;\n\n@lombok.Data\nclass Model {\n    private int size;\n}\n",
        ),
        ("src/app/Use.java", USE),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Use.java");
    client.open(&url, USE);
    let expect = |client: &mut Client, found: &str, missing: &str| {
        let params = |name| json!({ "textDocument": { "uri": url }, "position": position_of(USE, name, 0, 1) });
        request_until_found(client, "textDocument/definition", &params(found));
        let other = client.request_raw("textDocument/definition", params(missing));
        assert!(
            other.as_array().is_none_or(|found| found.is_empty()),
            "{missing}: {other}"
        );
    };
    let write = |client: &mut Client, path: &str, text: &str| {
        let kind = if project.path(path).exists() { 2 } else { 1 };
        std::fs::write(project.path(path), text).unwrap();
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": project.url(path), "type": kind }] }),
        );
    };
    expect(&mut client, "size()", "getSize");
    write(&mut client, "config/team.config", "");
    expect(&mut client, "getSize", "size()");
    write(&mut client, "config/team.config", "import later.config\n");
    // The server reads the `import` before the file exists
    client.request_raw(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": url } }),
    );
    write(&mut client, "config/later.config", FLUENT);
    expect(&mut client, "size()", "getSize");
    write(&mut client, "src/app/lombok.config", "");
    expect(&mut client, "getSize", "size()");
    write(
        &mut client,
        "src/app/lombok.config",
        "import ../../config/later.config\n",
    );
    expect(&mut client, "size()", "getSize");
    client.shutdown();
}

/// Build files can write directories with `.`. The `import` of a `lombok.config` and file events name
/// the same files without it.
#[test]
fn lombok_imports_are_found_in_directories_written_with_a_dot() {
    const USE: &str = "package app;\n\nclass Use {\n    int run(Model model) {\n        return model.getSize() + model.size();\n    }\n}\n";
    const MODEL: &str = "package app;\n\n@lombok.Data\nclass Model {\n    private int size;\n}\n";
    let pom = |more: &str| {
        format!("<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>a</artifactId><version>1</version>{more}</project>")
    };
    let module = "<packaging>pom</packaging><modules><module>./lib</module></modules>";
    let sources = "<build><sourceDirectory>./src</sourceDirectory></build>";
    let entry = "<classpath><classpathentry kind=\"src\" path=\"./src\"/></classpath>";
    let cases = [
        ("lib/src/main/java", pom(module), ""),
        ("src", pom(sources), ""),
        ("src", pom("<packaging>eclipse-plugin</packaging>"), entry),
    ];
    for (dir, root, classpath) in &cases {
        let name = |path: &str| format!("{dir}/{path}");
        let lib = pom("").replace("<artifactId>a<", "<artifactId>lib<");
        let project = TempProject::new(&[
            ("pom.xml", root),
            ("lib/pom.xml", &lib),
            (".classpath", classpath),
            (
                &name("lombok/Data.java"),
                "package lombok;\n\npublic @interface Data {}\n",
            ),
            (&name("app/lombok.config"), "import team.config\n"),
            (&name("app/Model.java"), MODEL),
            (&name("app/Use.java"), USE),
        ]);
        let mut client = Client::start(&project.root, json!({}));
        let url = project.url(&name("app/Use.java"));
        client.open(&url, USE);
        let wait_for = |client: &mut Client, target: &str| {
            let position = position_of(USE, target, 0, 1);
            let params = json!({ "textDocument": { "uri": url }, "position": position });
            request_until_found(client, "textDocument/definition", &params);
        };
        // The server reads the `import` before the file exists
        wait_for(&mut client, "getSize");
        std::fs::write(
            project.path(&name("app/team.config")),
            "lombok.accessors.fluent = true\n",
        )
        .unwrap();
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": project.url(&name("app/team.config")), "type": 1 }] }),
        );
        wait_for(&mut client, "size()");
        client.shutdown();
    }
}

/// 源码目录在打开的目录外面：编辑器用没有 `..` 的路径打开里面的文件，改了以后工程看得到，类也只有一份。
#[test]
fn edits_in_source_directories_outside_the_project_are_seen() {
    const USE: &str = "package app;\n\nclass Use {\n    void run() {\n        shared.Common.first();\n        shared.Common.second();\n    }\n}\n";
    const COMMON: &str =
        "package shared;\n\npublic class Common {\n    public static void first() {}\n}\n";
    let pom = |artifact: &str, body: &str| {
        format!("<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>")
    };
    let parent = pom(
        "parent",
        "<packaging>pom</packaging><modules><module>../app</module><module>../lib</module></modules>",
    );
    let app = pom(
        "app",
        "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version></dependency></dependencies>",
    );
    let borrowed = pom(
        "borrowed",
        "<build><sourceDirectory>../code</sourceDirectory></build>",
    );
    let project = TempProject::new(&[
        (
            "manual/one/java-analyzer.toml",
            "[[module]]\nname = \"app\"\nsources = [\"src\", \"../lib/src\"]\n",
        ),
        ("manual/one/src/app/Use.java", USE),
        ("manual/lib/src/shared/Common.java", COMMON),
        ("maven/parent/pom.xml", &parent),
        ("maven/app/pom.xml", &app),
        ("maven/lib/pom.xml", &pom("lib", "")),
        ("maven/app/src/main/java/app/Use.java", USE),
        ("maven/lib/src/main/java/shared/Common.java", COMMON),
        ("borrowed/one/pom.xml", &borrowed),
        ("borrowed/code/app/Use.java", USE),
        ("borrowed/code/shared/Common.java", COMMON),
        ("linked/one/pom.xml", &borrowed),
        ("linked/real/app/Use.java", USE),
        ("linked/real/shared/Common.java", COMMON),
    ]);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut cases = vec![
        ("manual/one", "manual/one/src", "manual/lib/src"),
        (
            "maven/parent",
            "maven/app/src/main/java",
            "maven/lib/src/main/java",
        ),
        ("borrowed/one", "borrowed/code", "borrowed/code"),
    ];
    // 经链接打开的工程，编辑器报告的路径也经过那个链接
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(project.path("borrowed"), project.path("link")).unwrap();
        cases.push(("link/one", "link/code", "link/code"));
        // `../code` 自己是链接：里面的文件按目标的路径打开
        std::os::unix::fs::symlink(project.path("linked/real"), project.path("linked/code"))
            .unwrap();
        cases.push(("linked/one", "linked/real", "linked/real"));
    }
    for (root, uses, common) in cases {
        let options = json!({ "maven": { "useCli": false } });
        let mut client = Client::start_with_options(&project.path(root), json!({}), options);
        let url = project.url(&format!("{uses}/app/Use.java"));
        client.open(&url, USE);
        let params = |name| json!({ "textDocument": { "uri": url }, "position": position_of(USE, name, 0, 1) });
        let common = format!("{common}/shared/Common.java");
        let (file, common) = (project.path(&common), project.url(&common));
        let found = request_until_found(&mut client, "textDocument/definition", &params("first"));
        assert_eq!(found[0]["uri"], common.as_str(), "{root}");

        client.open(&common, COMMON);
        let edited = COMMON.replace("first", "second");
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": common, "version": 2 },
                "contentChanges": [{ "text": edited }],
            }),
        );
        let found = client.request_raw("textDocument/definition", params("second"));
        assert_eq!(found[0]["uri"], common.as_str(), "{root}: {found}");
        let symbols = client.request_raw("workspace/symbol", json!({ "query": "Common" }));
        let symbols = symbols.as_array().unwrap().iter();
        let classes = symbols.filter(|symbol| symbol["containerName"] == "shared");
        assert_eq!(classes.count(), 1, "{root}");

        // 别的程序改了磁盘上的文件：客户端不监听时由自带的监听器发现
        client.notify_raw(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": common } }),
        );
        let found = client.request_raw("textDocument/definition", params("second"));
        assert!(
            found.as_array().is_none_or(Vec::is_empty),
            "{root}: {found}"
        );
        // macOS 按真实路径报告链接里的文件
        if !root.starts_with("link/") {
            std::fs::write(&file, &edited).unwrap();
            request_until_found(&mut client, "textDocument/definition", &params("second"));
            std::fs::write(&file, COMMON).unwrap();
        }
        client.shutdown();
    }
}

/// 源码目录在打开的目录外面：它上面各级目录里的 `lombok.config` 照样管辖里面的文件，改了也看得到。
#[test]
fn lombok_configs_above_source_directories_outside_the_project_apply() {
    const USE: &str = "package app;\n\nclass Use {\n    void run(Model model) {\n        model.getSize();\n        model.size();\n    }\n}\n";
    const FLUENT: &str = "lombok.accessors.fluent = true\n";
    let pom = |artifact: &str, body: &str| {
        format!("<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>")
    };
    let modules = "<packaging>pom</packaging><modules><module>../lib</module></modules>";
    let cases = [
        (
            "java-analyzer.toml",
            "[[module]]\nroot = \"../lib\"\nsources = [\"src/main/java\"]\n".to_owned(),
        ),
        (
            "java-analyzer.toml",
            "[[module]]\nsources = [\"../lib/src/main/java\"]\n".to_owned(),
        ),
        ("pom.xml", pom("parent", modules)),
    ];
    for (name, text) in &cases {
        let project = TempProject::new(&[
            (&format!("one/{name}"), text),
            ("lib/pom.xml", &pom("lib", "")),
            ("lib/lombok.config", FLUENT),
            (
                "lib/src/main/java/lombok/Data.java",
                "package lombok;\n\npublic @interface Data {}\n",
            ),
            (
                "lib/src/main/java/app/Model.java",
                "package app;\n\n@lombok.Data\nclass Model {\n    private int size;\n}\n",
            ),
            ("lib/src/main/java/app/Use.java", USE),
        ]);
        let options = json!({ "maven": { "useCli": false } });
        let mut client = Client::start_with_options(&project.path("one"), json!({}), options);
        let url = project.url("lib/src/main/java/app/Use.java");
        client.open(&url, USE);
        let params = |name| json!({ "textDocument": { "uri": url }, "position": position_of(USE, name, 0, 1) });
        request_until_found(&mut client, "textDocument/definition", &params("size()"));
        std::fs::write(project.path("lib/lombok.config"), "").unwrap();
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": project.url("lib/lombok.config"), "type": 2 }] }),
        );
        request_until_found(&mut client, "textDocument/definition", &params("getSize"));
        client.shutdown();
    }
}

/// A decoded editor overlay must resolve closed files from the same Maven
/// source root, even when their UTF-16 bytes happen to be valid UTF-8.
#[test]
fn closed_utf16_maven_entity_resolves_in_mapper() {
    let mapper = "package app.mapper;\nimport app.entity.RequestLog;\npublic interface LogMapper extends java.util.List<RequestLog> {}\n";
    let entity = "package app.entity;\npublic class RequestLog { private int id; }\n";
    let entity_path = "src/main/java/app/entity/RequestLog.java";
    let mapper_path = "src/main/java/app/mapper/LogMapper.java";
    for (encoding, little_endian) in [("UTF-16LE", true), ("UTF-16BE", false), ("UTF-16", false)] {
        let pom = format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
             <artifactId>a</artifactId><version>1</version><properties>\
             <maven.compiler.source>1.8</maven.compiler.source>\
             <project.build.sourceEncoding>{encoding}</project.build.sourceEncoding>\
             </properties></project>"
        );
        let project = TempProject::new(&[("pom.xml", &pom), (entity_path, ""), (mapper_path, "")]);
        let encode = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .flat_map(|unit| {
                    if little_endian {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    }
                })
                .collect()
        };
        std::fs::write(project.path(entity_path), encode(entity)).unwrap();
        std::fs::write(project.path(mapper_path), encode(mapper)).unwrap();
        let mut client = Client::start(
            &project.root,
            json!({"window": {"workDoneProgress": true}, "textDocument": {"diagnostic": {}}}),
        );
        let url = project.url(mapper_path);
        client.open(&url, mapper);
        // Wait for project load and index rather than treating a transient
        // unresolved result during import as the regression.
        client.wait_notification("$/progress", |p| {
            p["token"] == "java-analyzer/index" && p["value"]["kind"] == "end"
        });
        for occurrence in 0..2 {
            let result = client.request_raw(
                "textDocument/definition",
                json!({"textDocument": {"uri": url}, "position": position_of(mapper, "RequestLog", occurrence, 1)}),
            );
            assert_eq!(
                result[0]["uri"],
                json!(project.url(entity_path)),
                "{encoding}: {result}"
            );
            assert_eq!(
                result[0]["range"]["start"],
                position_of(entity, "RequestLog", 0, 0),
                "{encoding}: {result}"
            );
        }
        let diagnostics = client.request_raw(
            "textDocument/diagnostic",
            json!({"textDocument": {"uri": url}}),
        );
        assert!(
            diagnostics["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["code"] != "unresolved-import"),
            "{encoding}: {diagnostics}"
        );
        client.shutdown();
    }
}

/// `app` 的测试代码用 build-helper-maven-plugin 编译 `old` 的一个测试目录。
#[test]
fn classes_borrowed_by_a_maven_module_are_not_reported_missing() {
    check_borrowed_maven_test_sources(false);
}

#[test]
fn classes_borrowed_by_a_maven_module_respect_default_test_execution_filters() {
    check_borrowed_maven_test_sources(true);
}

fn check_borrowed_maven_test_sources(execution_filter: bool) {
    let pom = |artifact: &str, body: &str| {
        format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
             <artifactId>{artifact}</artifactId><version>1</version>{body}</project>"
        )
    };
    let root = pom(
        "root",
        "<packaging>pom</packaging><modules><module>old</module><module>tools/app</module></modules>",
    );
    let app = pom(
        "app",
        "<build><plugins><plugin><groupId>org.codehaus.mojo</groupId>\
         <artifactId>build-helper-maven-plugin</artifactId><executions><execution>\
         <goals><goal>add-test-source</goal></goals><configuration><sources>\
         <source>${project.basedir}/../../old/src/test/java/demo/shared</source>\
         </sources></configuration></execution></executions></plugin>\
         <plugin><artifactId>maven-compiler-plugin</artifactId><configuration><testExcludes>\
         <testExclude>skip/**</testExclude></testExcludes></configuration></plugin></plugins></build>",
    );
    let app = if execution_filter {
        app.replace(
            "<configuration><testExcludes>",
            "<executions><execution><id>default-testCompile</id><configuration><testExcludes>",
        )
        .replace(
            "</testExcludes></configuration>",
            "</testExcludes></configuration></execution></executions>",
        )
    } else {
        app
    };
    let use_path = "tools/app/src/test/java/demo/app/UseShared.java";
    let use_shared = "package demo.app;\nimport demo.shared.Shared;\nimport demo.shared.Gone;\n\
        import demo.shared.skip.Skipped;\nimport demo.other.Other;\n\
        class UseShared { Object made = Shared.make(); }\n";
    let main_path = "tools/app/src/main/java/demo/app/InMain.java";
    let in_main = "package demo.app;\nimport demo.shared.Shared;\nclass InMain {}\n";
    let project = TempProject::new(&[
        ("pom.xml", &root),
        ("old/pom.xml", &pom("old", "")),
        ("tools/app/pom.xml", &app),
        (
            "old/src/test/java/demo/shared/Shared.java",
            "package demo.shared;\npublic class Shared { public static Object make() { return null; } }\n",
        ),
        (
            "old/src/test/java/demo/shared/skip/Skipped.java",
            "package demo.shared.skip;\npublic class Skipped {}\n",
        ),
        (
            "old/src/test/java/demo/other/Other.java",
            "package demo.other;\npublic class Other {}\n",
        ),
        (use_path, use_shared),
        (main_path, in_main),
        ("jdk/release", "JAVA_VERSION=\"1.8.0_402\"\n"),
    ]);
    // 语义诊断需要标准库；夹具不依赖机器上安装的 JDK。
    let mut object = class_bytes("java/lang/Object");
    let superclass = object.len() - 10;
    object[superclass..superclass + 2].fill(0);
    write_jar(
        &project.path("jdk/jre/lib/rt.jar"),
        &[("java/lang/Object.class", object)],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "window": { "workDoneProgress": true },
            "textDocument": { "diagnostic": {} },
        }),
        json!({ "jdkHome": project.path("jdk"), "maven": { "useCli": false } }),
    );
    client.wait_notification("$/progress", |p| {
        p["token"] == "java-analyzer/load" && p["value"]["kind"] == "end"
    });
    for (path, text, missing) in [
        (use_path, use_shared, &[2, 3, 4][..]),
        (main_path, in_main, &[1][..]),
    ] {
        let uri = project.url(path);
        client.open(&uri, text);
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
        );
        let unresolved: Vec<_> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"].as_str().unwrap().starts_with("unresolved-"))
            .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
            .collect();
        assert_eq!(unresolved, missing, "{path}: {report}");
    }
    client.shutdown();
}

/// `a`、`b`、`c` 的源码目录里各有一个指向同一目录的链接：文件只加载一份，归 `a`。
#[cfg(unix)]
#[test]
fn sources_linked_into_several_modules_are_loaded_once() {
    let pom = |artifact: &str, body: &str| {
        format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
             <artifactId>{artifact}</artifactId><version>1</version>{body}</project>"
        )
    };
    let root = pom(
        "root",
        "<packaging>pom</packaging><modules><module>a</module><module>b</module>\
         <module>c</module></modules>",
    );
    let main = "package demo;\nimport demo.shared.util.Greeter;\nimport demo.shared.util.Late;\n\
        import demo.shared.util.Gone;\nclass Main { Object made = Greeter.make(); }\n";
    let greeter = "package demo.shared.util;\npublic class Greeter {\n    \
        public static Object make() { return null; }\n}\n";
    let main_path = |module: &str| format!("{module}/src/main/java/demo/Main.java");
    let shared_path =
        |module: &str, file: &str| format!("{module}/src/main/java/demo/shared/util/{file}.java");
    let project = TempProject::new(&[
        ("pom.xml", &root),
        ("a/pom.xml", &pom("a", "")),
        ("b/pom.xml", &pom("b", "")),
        ("c/pom.xml", &pom("c", "")),
        (&main_path("a"), main),
        (&main_path("b"), main),
        (&main_path("c"), main),
        ("shared/util/Greeter.java", greeter),
        ("jdk/release", "JAVA_VERSION=\"1.8.0_402\"\n"),
    ]);
    for module in ["a", "b", "c"] {
        std::os::unix::fs::symlink(
            "../../../../../shared",
            project.path(&format!("{module}/src/main/java/demo/shared")),
        )
        .unwrap();
    }
    let mut object = class_bytes("java/lang/Object");
    let superclass = object.len() - 10;
    object[superclass..superclass + 2].fill(0);
    write_jar(
        &project.path("jdk/jre/lib/rt.jar"),
        &[("java/lang/Object.class", object)],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "window": { "workDoneProgress": true },
            "textDocument": { "diagnostic": {} },
            "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": true } },
        }),
        json!({ "jdkHome": project.path("jdk"), "maven": { "useCli": false } }),
    );
    client.wait_notification("$/progress", |p| {
        p["token"] == "java-analyzer/load" && p["value"]["kind"] == "end"
    });
    for module in ["a", "b", "c"] {
        client.open(&project.url(&main_path(module)), main);
    }
    let check = |client: &mut Client, missing: &[u64]| {
        for module in ["a", "b", "c"] {
            let report = client.request_raw(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": project.url(&main_path(module)) } }),
            );
            let unresolved: Vec<_> = report["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["code"].as_str().unwrap().starts_with("unresolved-"))
                .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
                .collect();
            assert_eq!(unresolved, missing, "{module}: {report}");
        }
    };
    let symbols = |client: &mut Client, name: &str| -> Vec<String> {
        let found = client.request_raw("workspace/symbol", json!({ "query": name }));
        let found = found.as_array().unwrap().iter();
        found
            .filter(|symbol| symbol["name"] == name)
            .map(|symbol| symbol["location"]["uri"].as_str().unwrap().to_owned())
            .collect()
    };
    let changed = |client: &mut Client, path: &str, kind: u32| {
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": project.url(path), "type": kind }] }),
        );
    };
    check(&mut client, &[2, 3]);

    // 新文件按别的模块的路径、按真实路径报告，三个模块都认得
    let late = "package demo.shared.util;\npublic class Late {}\n";
    for path in [shared_path("c", "Late"), "shared/util/Late.java".to_owned()] {
        std::fs::write(project.path("shared/util/Late.java"), late).unwrap();
        changed(&mut client, &path, 1);
        check(&mut client, &[3]);
        assert_eq!(symbols(&mut client, "Late").len(), 1, "{path}");
        std::fs::remove_file(project.path("shared/util/Late.java")).unwrap();
        changed(&mut client, &path, 3);
        check(&mut client, &[2, 3]);
    }
    // 已经加载的文件按别的路径报告：每一份都更新，不留旧内容
    let more = format!("{greeter}class More {{}}\n");
    for (path, text, loaded, more) in [
        (shared_path("a", "Greeter"), more.as_str(), 1, 1),
        (shared_path("c", "Greeter"), more.as_str(), 2, 2),
        ("shared/util/Greeter.java".to_owned(), greeter, 3, 0),
    ] {
        std::fs::write(project.path("shared/util/Greeter.java"), text).unwrap();
        changed(&mut client, &path, 2);
        assert_eq!(symbols(&mut client, "More").len(), more, "{path}");
        assert_eq!(symbols(&mut client, "Greeter").len(), loaded, "{path}");
        check(&mut client, &[2, 3]);
    }

    // 删除之后又建，只按 b 的路径报告：a 那一份也恢复
    for (text, count) in [(None, 0), (Some(greeter), 2)] {
        let path = project.path("shared/util/Greeter.java");
        match text {
            Some(text) => std::fs::write(path, text).unwrap(),
            None => std::fs::remove_file(path).unwrap(),
        }
        changed(&mut client, &shared_path("b", "Greeter"), 2);
        assert_eq!(symbols(&mut client, "Greeter").len(), count);
    }

    // 在 b 里改名并保存：a 那一份跟着更新
    let opened = project.url(&shared_path("b", "Greeter"));
    client.open(&opened, greeter);
    let renamed = greeter.replace("Greeter", "Renamed");
    std::fs::write(project.path("shared/util/Greeter.java"), &renamed).unwrap();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": opened, "version": 2 },
            "contentChanges": [{ "text": renamed }],
        }),
    );
    client.notify_raw(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": opened } }),
    );
    assert_eq!(symbols(&mut client, "Greeter"), Vec::<String>::new());
    check(&mut client, &[1, 2, 3, 4]);

    // 链接移除之后不再当作 b 的源码；变更按 a 的路径报告也要发现
    std::fs::write(project.path("shared/util/Greeter.java"), greeter).unwrap();
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": opened } }),
    );
    std::fs::remove_file(project.path("b/src/main/java/demo/shared")).unwrap();
    changed(&mut client, &shared_path("a", "Greeter"), 2);
    client.wait_notification("$/progress", |p| {
        p["token"] == "java-analyzer/load" && p["value"]["kind"] == "end"
    });
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": project.url(&main_path("b")) } }),
    );
    assert_eq!(report["items"][0]["range"]["start"]["line"], 1, "{report}");
    client.shutdown();
}

#[test]
fn maven_runner_alias_does_not_hide_same_package_type() {
    let parent = "<project><modelVersion>4.0.0</modelVersion><groupId>example</groupId>\
        <artifactId>workspace</artifactId><version>1</version><packaging>pom</packaging>\
        <modules><module>app</module></modules></project>";
    let app = "<project><modelVersion>4.0.0</modelVersion><groupId>example</groupId>\
        <artifactId>app</artifactId><version>1</version></project>";
    let runner = "<project><modelVersion>4.0.0</modelVersion><groupId>example</groupId>\
        <artifactId>runner</artifactId><version>1</version><build>\
        <sourceDirectory>${project.basedir}/../../app/src/main/java/example/client</sourceDirectory>\
        </build></project>";
    let caller = "package example.client;\nclass Client { Item item; }\n";
    let item = "package example.client;\npublic class Item {}\n";
    let caller_path = "app/src/main/java/example/client/Client.java";
    let item_path = "app/src/main/java/example/client/Item.java";
    for tools in ["a-tools", "z-tools"] {
        let project = TempProject::new(&[
            ("pom.xml", parent),
            ("app/pom.xml", app),
            (&format!("{tools}/runner/pom.xml"), runner),
            (caller_path, caller),
            (item_path, item),
            ("jdk/release", "JAVA_VERSION=\"1.8.0_402\"\n"),
        ]);
        // 语义诊断需要标准库；夹具不依赖机器上安装的 JDK。
        let mut object = class_bytes("java/lang/Object");
        let superclass = object.len() - 10;
        object[superclass..superclass + 2].fill(0);
        write_jar(
            &project.path("jdk/jre/lib/rt.jar"),
            &[("java/lang/Object.class", object)],
        );
        let mut client = Client::start_with_options(
            &project.root,
            json!({
                "window": { "workDoneProgress": true },
                "textDocument": { "diagnostic": {} },
                "workspace": {
                    "diagnostics": { "refreshSupport": true },
                    "didChangeWatchedFiles": { "dynamicRegistration": true },
                },
            }),
            json!({ "jdkHome": project.path("jdk"), "maven": { "useCli": false } }),
        );
        let wait_for_import = |client: &mut Client| {
            client.wait_notification("$/progress", |p| {
                p["token"] == "java-analyzer/load" && p["value"]["kind"] == "end"
            });
        };
        wait_for_import(&mut client);
        let caller_url = project.url(caller_path);
        let item_url = project.url(item_path);
        client.open(&caller_url, caller);
        let definition = |client: &mut Client| {
            client.request_raw(
                "textDocument/definition",
                json!({ "textDocument": { "uri": caller_url },
                        "position": position_of(caller, "Item", 0, 1) }),
            )
        };
        let diagnostics = |client: &mut Client, uri: &Url| {
            client.request_raw(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": uri } }),
            )
        };
        let assert_resolved = |client: &mut Client, stage: &str| {
            let expected = json!([{
                "uri": item_url,
                "range": { "start": position_of(item, "Item", 0, 0),
                           "end": position_of(item, "Item", 0, 4) },
            }]);
            assert_eq!(definition(client), expected, "{tools}: {stage}");
            for uri in [&caller_url, &item_url] {
                let report = diagnostics(client, uri);
                assert!(
                    report["items"].as_array().unwrap().iter().all(|d| {
                        d["code"] != "unresolved-type" && d["code"] != "package-mismatch"
                    }),
                    "{tools}: {stage}: {uri}: {report}"
                );
            }
            let symbols = client.request_raw("workspace/symbol", json!({ "query": "Item" }));
            let uris: Vec<_> = symbols
                .as_array()
                .unwrap()
                .iter()
                .filter(|symbol| symbol["name"] == "Item")
                .map(|symbol| &symbol["location"]["uri"])
                .collect();
            assert_eq!(uris, [&json!(item_url)], "{tools}: {stage}");
        };
        assert_resolved(&mut client, "unopened");
        client.open(&item_url, item);
        assert_resolved(&mut client, "didOpen");

        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": item_url, "version": 2 },
                "contentChanges": [{ "text": item.replace("Item", "Renamed") }],
            }),
        );
        assert!(definition(&mut client).is_null(), "{tools}: unsaved rename");
        let report = diagnostics(&mut client, &caller_url);
        assert!(
            report["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "unresolved-type"),
            "{tools}: unsaved rename: {report}"
        );

        client.notify_raw(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": item_url } }),
        );
        assert_resolved(&mut client, "didClose");
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({
                "changes": [{ "uri": project.url("pom.xml"), "type": 2 }],
            }),
        );
        wait_for_import(&mut client);
        assert_resolved(&mut client, "reimport");
        client.shutdown();
    }
}

/// `java-analyzer/projectClasspath`：Maven 多模块工程的运行 / 测试类路径，和调试器算的一致。
/// 请求在导入完成前就发出：服务器等导入完再回复，不返回空结果。
#[test]
fn project_classpath_of_maven_modules() {
    let root_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>parent</artifactId><version>1</version><packaging>pom</packaging>\
        <modules><module>core</module><module>app</module></modules></project>";
    let core_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>core</artifactId><version>1</version></project>";
    let app_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>app</artifactId><version>1</version>\
        <properties><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>\
        <dependencies>\
        <dependency><groupId>g</groupId><artifactId>core</artifactId><version>1</version></dependency>\
        <dependency><groupId>g</groupId><artifactId>core</artifactId><version>1</version>\
        <type>test-jar</type><scope>test</scope></dependency>\
        </dependencies></project>";
    let main =
        "package demo;\n\npublic class Main {\n    public static void main(String[] args) {}\n}\n";
    let main_test = "package demo;\n\nclass MainTest {}\n";
    let project = TempProject::new(&[
        ("pom.xml", root_pom),
        ("core/pom.xml", core_pom),
        ("app/pom.xml", app_pom),
        ("app/src/main/java/demo/Main.java", main),
        ("app/src/test/java/demo/MainTest.java", main_test),
        ("app/target/classes/demo/Main.class", ""),
        ("app/target/test-classes/demo/MainTest.class", ""),
        ("core/target/classes/.keep", ""),
        ("core/target/test-classes/.keep", ""),
    ]);
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "maven": { "useCli": false } }),
    );
    let strings = |paths: &[&str]| -> Value {
        json!(paths
            .iter()
            .map(|p| project.path(p).to_string_lossy().into_owned())
            .collect::<Vec<_>>())
    };

    let runtime = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app/src/main/java/demo/Main.java") }),
    );
    assert_eq!(runtime["scope"], "runtime", "{runtime}");
    assert_eq!(runtime["module"], "app");
    assert_eq!(
        runtime["projectRoot"],
        project.path("app").to_string_lossy().as_ref()
    );
    assert_eq!(
        runtime["classPaths"],
        strings(&["app/target/classes", "core/target/classes"])
    );
    assert_eq!(runtime["outputDirs"], strings(&["app/target/classes"]));
    assert_eq!(runtime["modulePaths"], json!([]));
    assert_eq!(runtime["encoding"], "UTF-8");

    // 测试源码里的文件默认按 test 算：测试输出目录在前，带上 test scope 的 test-jar 依赖
    let test = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app/src/test/java/demo/MainTest.java") }),
    );
    let expected_test = strings(&[
        "app/target/test-classes",
        "app/target/classes",
        "core/target/classes",
        "core/target/test-classes",
    ]);
    assert_eq!(test["scope"], "test");
    assert_eq!(test["classPaths"], expected_test);
    // 模块目录加显式 scope 也行
    let by_dir = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app"), "scope": "test" }),
    );
    assert_eq!(by_dir["classPaths"], expected_test);

    // 和调试器 launch 不给 classPaths 时用的一样
    let graph = dap::load_project(&project.root, false, &dap::ProjectSettings::default()).graph;
    for (class, result) in [("demo.Main", &runtime), ("demo.MainTest", &test)] {
        let debugger: Vec<String> = dap::runtime_class_path(&graph, class)
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(result["classPaths"], json!(debugger), "{class}");
    }

    // 不属于任何模块的路径
    let id = client.send_request(
        "java-analyzer/projectClasspath",
        json!({ "uri": Url::from_file_path(std::env::temp_dir().join("ja-nowhere")).unwrap() }),
    );
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );
    client.shutdown();
}

/// Gradle 工程：不运行 Gradle，而是预先写好它会导出的模型（放进导入缓存），
/// 再验证服务器按模型里的源码目录加载——目录名故意不符合约定，约定兜底找不到它。
#[test]
fn gradle_project_is_imported_from_exported_model() {
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", "plugins { id 'java' }\n"),
        ("code/java/app/Greeter.java", GREETER),
        ("code/java/app/Main.java", MAIN),
    ]);
    let model = json!([{
        "name": "demo",
        "dir": project.root,
        "buildDir": project.path("build"),
        "languageLevel": "17",
        "sourceSets": [{
            "name": "main",
            "srcDirs": [project.path("code/java")],
            "classpath": [],
            "outputDirs": [project.path("build/classes/java/main")],
        }],
    }]);
    let cache_file = project_model::gradle_cache_file(&project.root).expect("没有可用的缓存目录");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();

    // 关掉 Gradle：只能用缓存里的模型
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "gradle": { "enabled": false } }),
    );
    let url = project.url("code/java/app/Main.java");
    client.open(&url, MAIN);
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(&cache_file);
    assert_eq!(
        found[0]["uri"],
        json!(project.url("code/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 协议层的行为：补全项怎么插入、界面文案、code lens 的开关
// ---------------------------------------------------------------------------

/// `greeter.` 后面什么都没有：成员补全的现场。
const MAIN_MEMBER_ACCESS: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.;\n    }\n}\n";

/// 有一处确定的错误（调用了不存在的方法）。
const MAIN_WITH_ERROR: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.missing();\n    }\n}\n";

fn member_completion_items(client: &mut Client, project: &TempProject) -> Vec<Value> {
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN_MEMBER_ACCESS);
    wait_until_loaded(client, project);
    let completion = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(MAIN_MEMBER_ACCESS, "greeter.;", 0, 8),
        }),
    );
    completion["items"].as_array().cloned().unwrap_or_default()
}

fn item<'a>(items: &'a [Value], label: &str) -> &'a Value {
    items
        .iter()
        .find(|item| item["label"] == label)
        .unwrap_or_else(|| panic!("候选里没有 {label}"))
}

#[test]
fn method_completion_inserts_call_with_snippet_support() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let items = member_completion_items(&mut client, &project);

    // 没有形参：直接补上一对括号
    let greet = item(&items, "greet");
    assert_eq!(greet["textEdit"]["newText"], "greet()", "{greet}");
    // 有形参：片段，光标停在括号里
    let equals = item(&items, "equals");
    assert_eq!(equals["textEdit"]["newText"], "equals($0)", "{equals}");
    assert_eq!(equals["insertTextFormat"], 2, "{equals}");
    // 有重载的方法也一样带括号
    let wait = item(&items, "wait");
    let text = wait["textEdit"]["newText"].as_str().unwrap();
    assert!(text.starts_with("wait("), "{wait}");

    // 排序：接收者自己的成员在 Object 的成员前面
    let rank = |label: &str| item(&items, label)["sortText"].as_str().unwrap().to_owned();
    assert!(rank("greet") < rank("hashCode"), "{items:?}");
    assert!(rank("greet") < rank("wait"), "{items:?}");
    client.shutdown();
}

#[test]
fn method_completion_without_snippet_support_is_plain_text() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let items = member_completion_items(&mut client, &project);
    for label in ["greet", "equals", "wait"] {
        let item = item(&items, label);
        let text = item["textEdit"]["newText"].as_str().unwrap();
        assert!(text.ends_with("()"), "{item}");
        assert!(!text.contains('$'), "{item}");
        assert_eq!(item["insertTextFormat"], 1, "{item}");
    }
    client.shutdown();
}

fn is_ascii_text(value: &Value) -> bool {
    value.as_str().is_some_and(str::is_ascii)
}

#[test]
fn messages_follow_client_locale() {
    let project = manual_project();
    let capabilities = json!({ "textDocument": { "diagnostic": {} } });
    let mut client =
        Client::start_with_locale(&project.root, capabilities, Value::Null, Some("en"));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN_WITH_ERROR);
    wait_until_loaded(&mut client, &project);

    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": main_url } }),
    );
    let diagnostics = report["items"].as_array().unwrap();
    assert!(!diagnostics.is_empty(), "{report}");
    for diagnostic in diagnostics {
        assert!(is_ascii_text(&diagnostic["message"]), "{diagnostic}");
    }

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    let lenses = lenses.as_array().unwrap();
    assert!(!lenses.is_empty());
    for lens in lenses {
        let resolved = client.request_raw("codeLens/resolve", lens.clone());
        assert!(is_ascii_text(&resolved["command"]["title"]), "{resolved}");
    }
    client.shutdown();
}

#[test]
fn record_collision_rename_is_rejected() {
    let text = "record Point(int x) { public int y() { return 99; } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Point.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Point.java");
    client.open(&url, text);
    let id = client.send_request(
        "textDocument/rename",
        json!({
            "textDocument":{"uri":url}, "position":position_of(text, "int x", 0, 4), "newName":"y"
        }),
    );
    let response = client.wait_response(&id);
    assert!(response.result.is_none());
    let error = response.error.unwrap();
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(error.message.contains("y"), "{error:?}");
    client.shutdown();
}

#[test]
fn code_lens_carries_the_configured_command() {
    let project = manual_project();
    let options = json!({ "codeLens": { "command": "test.showLocations" } });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    // `greet()` 在 Main 里被调用了一次
    let resolved: Vec<Value> = lenses
        .as_array()
        .unwrap()
        .iter()
        .map(|lens| client.request_raw("codeLens/resolve", lens.clone()))
        .collect();
    let with_refs = resolved
        .iter()
        .find(|lens| lens["command"]["command"] == "test.showLocations")
        .unwrap_or_else(|| panic!("{resolved:?}"));
    let locations = with_refs["command"]["arguments"][2].as_array().unwrap();
    assert!(!locations.is_empty(), "{with_refs}");
    assert!(
        locations.iter().any(|l| l["uri"] == main_url.as_str()),
        "{with_refs}"
    );
    client.shutdown();
}

#[test]
fn clickable_code_lens_counts_the_same_locations_it_returns() {
    const CONTRACT: &str = "package app;\ninterface Task {\n    void run();\n}\n";
    const WORKER: &str =
        "package app;\nclass Worker implements Task {\n    public void run() {}\n}\n";
    const CALLER: &str =
        "package app;\nclass Caller {\n    void call(Task task) { task.run(); }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Task.java", CONTRACT),
        ("src/app/Worker.java", WORKER),
        ("src/app/Caller.java", CALLER),
    ]);
    let options = json!({ "codeLens": { "command": "test.showLocations" } });
    let mut client = Client::start_with_locale(&project.root, json!({}), options, Some("en"));
    let task_url = project.url("src/app/Task.java");
    client.open(&task_url, CONTRACT);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": task_url } }),
    );
    let method_lenses: Vec<_> = lenses
        .as_array()
        .unwrap()
        .iter()
        .filter(|lens| lens["range"]["start"]["line"] == 2)
        .collect();
    assert_eq!(method_lenses.len(), 2, "{lenses}");
    for lens in method_lenses {
        let is_implementation = lens["data"]["implementations"].as_bool().unwrap();
        let resolved = client.request_raw("codeLens/resolve", lens.clone());
        let command = &resolved["command"];
        let locations = command["arguments"][2].as_array().unwrap();
        assert_eq!(command["command"], "test.showLocations", "{resolved}");
        let (title, path) = if is_implementation {
            ("1 implementation(s)", "src/app/Worker.java")
        } else {
            ("1 reference(s)", "src/app/Caller.java")
        };
        assert_eq!(command["title"], title, "{resolved}");
        assert_eq!(locations.len(), 1, "{resolved}");
        assert_eq!(
            locations[0]["uri"],
            project.url(path).as_str(),
            "{resolved}"
        );
    }
    client.shutdown();
}

/// 把 LSP 的文本编辑应用到（只含 ASCII 的）文本上。
fn apply_lsp_edits(text: &str, edits: &Value) -> String {
    let offset = |pos: &Value| -> usize {
        let line = pos["line"].as_u64().unwrap() as usize;
        let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
        start + pos["character"].as_u64().unwrap() as usize
    };
    let mut edits: Vec<(usize, usize, &str)> = edits
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let range = &e["range"];
            (
                offset(&range["start"]),
                offset(&range["end"]),
                e["newText"].as_str().unwrap(),
            )
        })
        .collect();
    edits.sort_by_key(|&(start, _, _)| std::cmp::Reverse(start));
    let mut text = text.to_owned();
    for (start, end, new_text) in edits {
        text.replace_range(start..end, new_text);
    }
    text
}

#[test]
fn formatting_uses_the_configured_code_style() {
    const STYLED: &str =
        "package app;\n\nclass Styled {\n    void f() {\n        int x = 1;\n    }\n}";
    const OWN: &str = "package app.own;\n\nclass Own {\n  void f() {\n    int x = 1;\n  }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Styled.java", STYLED),
        ("src/app/own/Own.java", OWN),
        ("src/app/own/.editorconfig", "[*.java]\nindent_size = 4\n"),
    ]);
    let options = json!({
        "format": {
            "indent_size": 2,
            "ij_java_class_brace_style": "next_line",
            "insert_final_newline": true,
            "ij_java_imports_layout": ["ignored"],
        }
    });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let format = |client: &mut Client, path: &str, text: &str| {
        let url = project.url(path);
        client.open(&url, text);
        let edits = client.request_raw(
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": url },
                "options": { "tabSize": 4, "insertSpaces": true },
            }),
        );
        apply_lsp_edits(text, &edits)
    };
    // 配置里的风格覆盖编辑器传来的 tabSize
    assert_eq!(
        format(&mut client, "src/app/Styled.java", STYLED),
        "package app;\n\nclass Styled\n{\n  void f() {\n    int x = 1;\n  }\n}\n"
    );
    // 工程里的 `.editorconfig` 又覆盖配置
    assert_eq!(
        format(&mut client, "src/app/own/Own.java", OWN),
        "package app.own;\n\nclass Own\n{\n    void f() {\n        int x = 1;\n    }\n}\n"
    );
    client.shutdown();
}

/// `java-analyzer format` 写出的内容和经 LSP 用同样的选项格式化同一个文件的结果相同。
#[test]
fn format_command_matches_lsp_formatting() {
    const BODY: &str = "import java.util.*;\n\n\n\n\nclass Demo<T>{\n  // 中文注释 𝄞\n      @Override public String toString(){return \"甲\"+call(1,2,3);}\n  int call(int first,int second,int third){\n if(first>0){ return first; }\n    else {\n switch(second){\n case 1: return 2;\n default:\n }\n }\n   /* 块\n   注释 */\n    return first+second*third+call(first+second,second+third,third+first)+call(third,second,first);   \n  }\n}";
    let crlf = BODY.replace('\n', "\r\n");
    let project = TempProject::new(&[
        // 不受临时目录上级的 `.editorconfig` 影响
        (".git/HEAD", ""),
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/plain/Demo.java", BODY),
        ("src/plain/Crlf.java", &crlf),
        (
            "src/styled/.editorconfig",
            "[*.java]\nindent_size = 2\nmax_line_length = 60\ninsert_final_newline = true\nij_java_brace_style = next_line\n",
        ),
        ("src/styled/Demo.java", BODY),
        ("src/styled/Crlf.java", &crlf),
        ("src/styled/tabs/.editorconfig", "[*]\nindent_style = tab\n"),
        ("src/styled/tabs/Demo.java", BODY),
        ("src/styled/own/.editorconfig", "root = true\n[*]\nindent_size = 3\n"),
        ("src/styled/own/Demo.java", BODY),
    ]);
    // 测试按字节套用修改
    let mut client = Client::start(
        &project.root,
        json!({ "general": { "positionEncodings": ["utf-8"] } }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let files = [
        "src/plain/Demo.java",
        "src/plain/Crlf.java",
        "src/styled/Demo.java",
        "src/styled/Crlf.java",
        "src/styled/tabs/Demo.java",
        "src/styled/own/Demo.java",
    ];
    let expected: Vec<String> = files
        .iter()
        .map(|file| {
            let text = std::fs::read_to_string(project.path(file)).unwrap();
            let url = project.url(file);
            client.open(&url, &text);
            let edits = client.request_raw(
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": url },
                    "options": { "tabSize": 4, "insertSpaces": true },
                }),
            );
            let formatted = apply_lsp_edits(&text, &edits);
            assert_ne!(formatted, text, "{file}");
            formatted
        })
        .collect();
    client.shutdown();
    // 每份 `.editorconfig` 都起了作用
    for (i, indent) in [
        (0, "\n    int"),
        (2, "\n  int"),
        (4, "\n\tint"),
        (5, "\n   int"),
    ] {
        assert!(expected[i].contains(indent), "{}", expected[i]);
    }

    let args: Vec<std::ffi::OsString> =
        files.iter().map(|file| project.path(file).into()).collect();
    assert_eq!(crate::cli::format(&args), 0);
    for (file, expected) in files.iter().zip(expected) {
        let written = std::fs::read_to_string(project.path(file)).unwrap();
        assert_eq!(written, expected, "{file}");
    }
}

/// `textDocument/codeAction` 在 `needle` 处返回的操作。
fn code_actions_at(client: &mut Client, url: &Url, text: &str, needle: &str) -> Vec<Value> {
    let position = position_of(text, needle, 0, 1);
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": url },
            "range": { "start": position, "end": position },
            "context": { "diagnostics": [] },
        }),
    );
    actions.as_array().cloned().unwrap_or_default()
}

/// 等到 `needle` 处出现标题包含 `title` 的代码操作（工程导入是异步的）。
fn wait_for_code_action(
    client: &mut Client,
    url: &Url,
    text: &str,
    needle: &str,
    title: &str,
) -> Vec<Value> {
    for () in polling() {
        let actions = code_actions_at(client, url, text, needle);
        if actions
            .iter()
            .any(|action| action["title"].as_str().is_some_and(|t| t.contains(title)))
        {
            return actions;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("代码操作 `{title}` 一直没有出现");
}

/// 8 个以后接着列的导入只关联没解析的那个名字的诊断；没有这种诊断时不关联。
#[test]
fn extra_import_actions_carry_only_the_unresolved_name() {
    let text = "package app;\r\n\r\nclass Main {\r\n    /* 测𝄞 */ Thing thing;\r\n}\r\n";
    let packages: Vec<(String, String)> = (1..=9)
        .map(|i| {
            let class = format!("package p{i};\n\npublic class Thing {{}}\n");
            (format!("src/p{i}/Thing.java"), class)
        })
        .collect();
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Main.java", text),
    ];
    files.extend(
        packages
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str())),
    );
    for (encoding, column) in [("utf-8", 18), ("utf-16", 14)] {
        let project = TempProject::new(&files);
        let capabilities = json!({
            "general": { "positionEncodings": [encoding] },
            "textDocument": { "diagnostic": {} },
        });
        let mut client = Client::start(&project.root, capabilities);
        let main = project.url("src/app/Main.java");
        client.open(&main, text);
        let range = |from: u32, to: u32| {
            json!({
                "start": { "line": 3, "character": column + from },
                "end": { "line": 3, "character": column + to },
            })
        };
        let mut imports = |cursor: u32, diagnostics: &[Value]| {
            let actions = client.request_raw(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": main },
                    "range": range(cursor, cursor),
                    "context": { "diagnostics": diagnostics },
                }),
            );
            let actions = actions.as_array().cloned().unwrap_or_default();
            let carried = |title: &str| {
                let titled = |a: &&Value| a["title"].as_str().is_some_and(|t| t.contains(title));
                actions
                    .iter()
                    .find(titled)
                    .map(|a| a["diagnostics"].clone())
            };
            carried("p8.Thing").zip(carried("p9.Thing"))
        };
        assert!(polling().any(|()| {
            std::thread::sleep(Duration::from_millis(50));
            imports(1, &[]).is_some()
        }));
        assert_eq!(imports(1, &[]), Some((Value::Null, Value::Null)));

        let diagnostic =
            |range: Value, code: &str| json!({ "range": range, "message": code, "code": code });
        let mut other_tool = diagnostic(range(0, 5), "unresolved-type");
        other_tool["source"] = json!("other");
        let mut without_code = diagnostic(range(0, 5), "");
        without_code.as_object_mut().unwrap().remove("code");
        let unrelated = vec![
            // 名字还没打完时的诊断
            diagnostic(range(0, 3), "unresolved-type"),
            diagnostic(range(1, 1), "unresolved-type"),
            // 整个字段
            diagnostic(range(0, 11), "unresolved-type"),
            diagnostic(range(0, 5), "unhandled-exception"),
            other_tool,
            without_code,
        ];
        let sent = json!(unrelated);
        assert_eq!(imports(1, &unrelated), Some((sent, Value::Null)));
        for code in ["unresolved-type", "unresolved-name"] {
            let own = diagnostic(range(0, 5), code);
            let mut all = unrelated.clone();
            all.push(own.clone());
            for cursor in [0, 1, 5] {
                let expected = Some((json!(all), json!([own])));
                assert_eq!(imports(cursor, &all), expected, "{encoding} {cursor}");
            }
        }

        // 服务器自己发的诊断
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": main } }),
        );
        let own = report["items"].as_array().unwrap().iter();
        let own: Vec<&Value> = own.filter(|d| d["code"] == "unresolved-type").collect();
        assert_eq!(own.len(), 1, "{report}");
        assert_eq!(own[0]["range"], range(0, 5));
        assert_eq!(own[0]["source"], "java-analyzer");
        client.shutdown();
    }
}

const PACKAGE_MISMATCH_CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";
const PACKAGE_MISMATCH: &str = "package a.b;\n\nclass Wrong {}\n";

#[test]
fn package_mismatch_code_actions() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", PACKAGE_MISMATCH_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/x/y/Wrong.java", PACKAGE_MISMATCH),
    ]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["rename"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let url = project.url("src/x/y/Wrong.java");
    client.open(&url, PACKAGE_MISMATCH);

    // 改包声明：目录是 x/y
    let actions = wait_for_code_action(
        &mut client,
        &url,
        PACKAGE_MISMATCH,
        "package",
        "Change package",
    );
    let change = actions
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Change package"))
        })
        .unwrap_or_else(|| panic!("{actions:?}"));
    let edits = change["edit"]["changes"][url.as_str()].as_array().unwrap();
    assert_eq!(edits[0]["newText"], "x.y", "{change}");

    // 移动文件：包 a.b 对应 src/a/b
    let actions = wait_for_code_action(&mut client, &url, PACKAGE_MISMATCH, "package", "Move file");
    let action = actions
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Move file"))
        })
        .unwrap_or_else(|| panic!("{actions:?}"));
    let changes = action["edit"]["documentChanges"].as_array().unwrap();
    let rename = changes
        .iter()
        .find(|change| change["kind"] == "rename")
        .unwrap_or_else(|| panic!("{action}"));
    assert_eq!(rename["oldUri"], json!(url));
    assert_eq!(rename["newUri"], json!(project.url("src/a/b/Wrong.java")));
    client.shutdown();

    // 客户端声明了资源操作但不支持 documentChanges 时也不提供移动文件，改包声明仍然可用
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "workspaceEdit": { "resourceOperations": ["rename"] } } }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    client.open(&url, PACKAGE_MISMATCH);
    let actions = wait_for_code_action(
        &mut client,
        &url,
        PACKAGE_MISMATCH,
        "package",
        "Change package",
    );
    assert!(
        !actions.iter().any(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Move file"))
        }),
        "{actions:?}"
    );
    client.shutdown();
}

#[test]
fn code_action_edits_are_resolved_lazily() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "codeAction": { "resolveSupport": { "properties": ["edit"] } } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);

    let actions = code_actions_at(&mut client, &url, MAIN, "void run");
    let action = actions
        .iter()
        .find(|a| a["title"] == "Generate toString()")
        .unwrap_or_else(|| panic!("{actions:?}"))
        .clone();
    assert!(action.get("edit").is_none_or(Value::is_null), "{action}");
    assert!(action["data"].is_object(), "{action}");

    let resolved = client.request_raw("codeAction/resolve", action);
    let changes = resolved["edit"].to_string();
    assert!(changes.contains("toString()"), "{resolved}");

    // 列表里的项和文件内容对不上时报错，而不是给出错误的修改
    let mut stale = actions
        .iter()
        .find(|a| a["title"] == "Generate toString()")
        .unwrap()
        .clone();
    stale["data"]["label"] = json!("No such action");
    let id = client.send_request("codeAction/resolve", stale);
    assert!(client.wait_response(&id).error.is_some());

    client.shutdown();
}

#[test]
fn documents_links_in_comments() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);
    let links_url = project.url("src/app/Links.java");
    let text = "package app;\n\n/** See https://openjdk.org/jeps/1. */\npublic class Links {\n}\n";
    client.open(&links_url, text);
    let links = client.request_raw(
        "textDocument/documentLink",
        json!({ "textDocument": { "uri": links_url } }),
    );
    assert_eq!(links[0]["target"], "https://openjdk.org/jeps/1", "{links}");
    assert_eq!(
        links[0]["range"]["start"],
        json!({ "line": 2, "character": 8 })
    );
    client.shutdown();
}

#[test]
fn erased_overloads_resolve_to_the_child_declarations() {
    let text = "class Box<T> {} class Parent { void accept(Box<Box<?>> b) {} }
class Main extends Parent {
    void accept(Box b) {}
    void accept(int n) {}
    void run(Box<Box<?>> b) { accept(b); accept(1); }
}";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Main.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Main.java");
    client.open(&url, text);
    for (call, decl) in [(3, 1), (4, 2)] {
        let result = client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument":{"uri":url}, "position":position_of(text, "accept", call, 1)
            }),
        );
        assert_eq!(
            result,
            json!([{"uri":url,"range":{
                "start":position_of(text, "accept", decl, 0),
                "end":position_of(text, "accept", decl, 6)
            }}])
        );
    }
    client.shutdown();
}

#[test]
fn batched_changes_shift_definition_across_utf16_and_crlf() {
    let text = "class Main {\r\n    int field;\r\n    int get() { return field; }\r\n}";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Main.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Main.java");
    client.open(&url, text);
    client.notify_raw("textDocument/didChange", json!({
        "textDocument":{"uri":url,"version":2},
        "contentChanges":[
            {"range":{"start":{"line":1,"character":0},"end":{"line":1,"character":0}},"text":"\r\n/*😀*/"},
            {"range":{"start":{"line":2,"character":14},"end":{"line":2,"character":19}},"text":"renamed"},
            {"range":{"start":{"line":3,"character":23},"end":{"line":3,"character":28}},"text":"renamed"}
        ]
    }));
    let result = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument":{"uri":url},"position":{"line":3,"character":24}
        }),
    );
    assert_eq!(
        result,
        json!([{"uri":url, "range":{
            "start":{"line":2,"character":14}, "end":{"line":2,"character":21}
        }}])
    );
    client.shutdown();
}

#[test]
fn edited_signature_offers_to_update_usages() {
    const UPDATE: &str = "Update usages to the new signature";
    let project = manual_project();
    let capabilities = json!({ "textDocument": { "codeAction": { "disabledSupport": true } } });
    let mut client = Client::start(&project.root, capabilities);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);
    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);

    // 没改过签名时不提供
    let titles = |actions: &[Value]| -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| a["title"].as_str().map(str::to_owned))
            .collect()
    };
    let actions = code_actions_at(&mut client, &greeter_url, GREETER, "greet()");
    assert!(!titles(&actions).iter().any(|t| t == UPDATE), "{actions:?}");

    // 在编辑器里给 `greet()` 加一个形参
    let inside = position_of(GREETER, "greet()", 0, 6);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": greeter_url, "version": 2 },
            "contentChanges": [{ "range": { "start": inside, "end": inside }, "text": "String prefix" }],
        }),
    );
    let edited = GREETER.replace("greet()", "greet(String prefix)");
    let actions = code_actions_at(&mut client, &greeter_url, &edited, "greet(");
    let action = actions
        .iter()
        .find(|a| a["title"] == UPDATE)
        .unwrap_or_else(|| panic!("{actions:?}"))
        .clone();
    assert!(action["disabled"].is_null(), "{action}");
    let edit = action["edit"].to_string();
    assert!(edit.contains("null"), "{edit}");
    assert!(edit.contains("Main.java"), "{edit}");
    assert_eq!(
        action["command"]["command"],
        "java-analyzer.acceptSignature"
    );

    // 应用之后客户端执行命令：签名记录结束，不再提供
    let result = client.request_raw(
        "workspace/executeCommand",
        json!({
            "command": action["command"]["command"],
            "arguments": action["command"]["arguments"],
        }),
    );
    assert!(result.is_null(), "{result}");
    let actions = code_actions_at(&mut client, &greeter_url, &edited, "greet(");
    assert!(!titles(&actions).iter().any(|t| t == UPDATE), "{actions:?}");

    client.shutdown();
}

#[test]
fn record_static_rename_is_rejected() {
    let text = "record Point(int x) { public static int y() { return 99; } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Point.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Point.java");
    client.open(&url, text);
    let id = client.send_request(
        "textDocument/rename",
        json!({
            "textDocument":{"uri":url}, "position":position_of(text, "int x", 0, 4), "newName":"y"
        }),
    );
    let response = client.wait_response(&id);
    assert!(response.result.is_none());
    let error = response.error.unwrap();
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(error.message.contains("y"), "{error:?}");
    client.shutdown();
}

#[test]
fn reference_code_lens_can_be_turned_off() {
    let project = manual_project();
    let options = json!({ "codeLens": { "references": false } });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    let references: Vec<&Value> = lenses
        .as_array()
        .unwrap()
        .iter()
        .filter(|lens| lens["data"]["implementations"] == false)
        .collect();
    assert!(references.is_empty(), "{references:?}");
    client.shutdown();
}

// ---------------------------------------------------------------------------
// Spring 配置文件
// ---------------------------------------------------------------------------

const APP_PROPERTIES: &str = "package app;\n\nimport org.springframework.boot.context.properties.ConfigurationProperties;\n\n@ConfigurationProperties(prefix = \"app\")\npublic class AppProperties {\n    /** Request timeout in seconds. */\n    private int timeout = 30;\n    private boolean enabled;\n}\n";

const CONFIGURATION_PROPERTIES: &str = "package org.springframework.boot.context.properties;\n\npublic @interface ConfigurationProperties {\n    String value() default \"\";\n    String prefix() default \"\";\n}\n";

#[test]
fn spring_view_names_open_templates() {
    let text = r#"package app;

@Controller
class PageController {
    @GetMapping("/a") String list(boolean b) { return b ? "order/list" : ("order/detail :: items"); }
    @GetMapping("/b") ModelAndView jsp() { return new ModelAndView("user/page"); }
    @GetMapping("/c") String forward() { return "forward:/index.html"; }
    @GetMapping("/d") String redirect() { return "redirect:order/list2"; }
    @GetMapping("/e") String missing() { return "order/nothing"; }
    @GetMapping("/f") @ResponseBody String body() { return "order/body"; }
    @GetMapping("/g") String lambda() { run(() -> { return "order/lambda"; }); return null; }
    @GetMapping("/h") String outside() { return "../secret"; }
    String helper() { return "order/helper"; }
}

@RestController
class Api {
    @GetMapping("/i") String rest() { return "order/rest"; }
}
"#;
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/PageController.java", text),
        (
            "src/main/resources/application.properties",
            "spring.mvc.view.prefix=/WEB-INF/views/\nspring.mvc.view.suffix=.jsp\n",
        ),
        ("src/main/webapp/WEB-INF/views/user/page.jsp", ""),
        ("src/main/resources/static/index.html", ""),
        ("src/main/resources/secret.html", ""),
    ];
    for name in [
        "list", "detail", "list2", "body", "lambda", "helper", "rest",
    ] {
        let path = format!("src/main/resources/templates/order/{name}.html");
        files.push((path.leak(), ""));
    }
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/PageController.java");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "java", "version": 1, "text": text } }),
    );
    let params = |needle: &str| {
        json!({
            "textDocument": { "uri": url },
            "position": position_of(text, needle, 0, 3),
        })
    };
    for () in polling() {
        let found = client.request_raw("textDocument/definition", params("\"order/list\""));
        if !found.is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for (needle, target, display) in [
        (
            "\"order/list\"",
            "src/main/resources/templates/order/list.html",
            "templates/order/list.html",
        ),
        (
            "\"order/detail ::",
            "src/main/resources/templates/order/detail.html",
            "templates/order/detail.html",
        ),
        (
            "\"user/page\"",
            "src/main/webapp/WEB-INF/views/user/page.jsp",
            "WEB-INF/views/user/page.jsp",
        ),
        (
            "\"forward:",
            "src/main/resources/static/index.html",
            "index.html",
        ),
    ] {
        let found = client.request_raw("textDocument/definition", params(needle));
        assert_eq!(
            found[0]["uri"],
            json!(project.url(target)),
            "{needle}: {found}"
        );
        let hover = client.request_raw("textDocument/hover", params(needle));
        let value = hover["contents"]["value"].as_str().unwrap_or_default();
        assert_eq!(value.trim_matches('`'), display, "{needle}: {hover}");
    }
    for needle in [
        "\"redirect:",
        "\"order/nothing\"",
        "\"order/body\"",
        "\"order/lambda\"",
        "\"../secret\"",
        "\"order/helper\"",
        "\"order/rest\"",
    ] {
        let found = client.request_raw("textDocument/definition", params(needle));
        assert!(found.is_null(), "{needle}: {found}");
        let hover = client.request_raw("textDocument/hover", params(needle));
        let value = hover["contents"]["value"].as_str().unwrap_or_default();
        assert!(!value.contains(".html"), "{needle}: {hover}");
    }
}

/// 从 `@ConfigurationProperties` 的字段或 setter 查引用：配置文件里给它赋值的键也算。
#[test]
fn references_of_a_configuration_property_include_its_keys() {
    let java = "package app;\n\nimport org.springframework.boot.context.properties.ConfigurationProperties;\n\n@ConfigurationProperties(prefix = \"db\")\npublic class DbProperties {\n    private Integer maxPoolSize;\n    private Integer minIdle;\n    private Pool pool;\n    public Integer getMaxPoolSize() { return maxPoolSize; }\n    public void setMaxPoolSize(Integer value) { maxPoolSize = value; }\n    public static class Pool { private String name; }\n}\n";
    let yml = "db:\n  max-pool-size: 20\n  pool:\n    name: main\nother:\n  max-pool-size: 1\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/DbProperties.java", java),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        ("src/main/resources/application.yml", yml),
        (
            "src/main/resources/application-dev.properties",
            "db.maxPoolSize=30\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/DbProperties.java");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "java", "version": 1, "text": java } }),
    );
    // 每个键所在的文件名和行号
    let mut keys = |needle: &str, nth: usize| -> Vec<(String, u64)> {
        let found = client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(java, needle, nth, 1),
                "context": { "includeDeclaration": false },
            }),
        );
        let mut res: Vec<(String, u64)> = found
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|location| {
                let name = location["uri"].as_str()?.rsplit('/').next()?.to_owned();
                (!name.ends_with(".java"))
                    .then(|| (name, location["range"]["start"]["line"].as_u64().unwrap()))
            })
            .collect();
        res.sort();
        res
    };
    let both = vec![
        ("application-dev.properties".to_owned(), 0),
        ("application.yml".to_owned(), 1),
    ];
    // 工程导入是异步的
    for () in polling() {
        if keys("maxPoolSize", 0) == both {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(keys("maxPoolSize", 0), both);
    assert_eq!(keys("setMaxPoolSize", 0), both);
    assert_eq!(keys("name", 0), [("application.yml".to_owned(), 3)]);
    assert_eq!(keys("minIdle", 0), []);
    client.shutdown();
}

#[test]
fn spring_config_file_completion_hover_and_diagnostics() {
    let config = "app.ti\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/AppProperties.java", APP_PROPERTIES),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        ("src/main/resources/application.properties", config),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "jproperties", "version": 1, "text": config } }),
    );

    // 工程导入是异步的：反复请求直到 `@ConfigurationProperties` 的键出现
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(config, "app.ti", 0, 6),
    });
    let mut items = Vec::new();
    for () in polling() {
        let completion = client.request_raw("textDocument/completion", params.clone());
        items = completion["items"].as_array().cloned().unwrap_or_default();
        if items.iter().any(|i| i["label"] == "app.timeout") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let timeout = item(&items, "app.timeout");
    assert_eq!(timeout["textEdit"]["newText"], "app.timeout=", "{timeout}");
    assert_eq!(
        timeout["textEdit"]["range"]["start"],
        json!({ "line": 0, "character": 0 }),
        "{timeout}"
    );
    assert!(
        !items.iter().any(|i| i["label"] == "app.enabled"),
        "前缀不匹配的键不该出现: {items:?}"
    );

    // 补全条目的文档来自字段的 Javadoc
    let resolved = client.request_raw("completionItem/resolve", timeout.clone());
    assert!(
        resolved["documentation"]["value"]
            .as_str()
            .is_some_and(|d| d.contains("Request timeout")),
        "{resolved}"
    );

    // 改成完整的键：悬停显示类型、默认值和说明
    let edited = "app.timeout=5\napp.timeot=1\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 2 },
            "contentChanges": [{ "text": edited }],
        }),
    );
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(edited, "timeout", 0, 2),
        }),
    );
    let value = hover["contents"]["value"].as_str().unwrap_or_default();
    assert!(value.contains("int app.timeout = 30"), "{hover}");
    assert!(value.contains("Request timeout"), "{hover}");

    // 拼错的键：`app` 是已知分组，推送警告
    let diagnostics = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 2
    });
    let unknown: Vec<&Value> = diagnostics["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "unknown-config-property")
        .collect();
    assert_eq!(unknown.len(), 1, "{diagnostics}");
    assert_eq!(unknown[0]["range"]["start"]["line"], 1, "{diagnostics}");
    client.shutdown();
}

#[test]
fn spring_yaml_completion_inserts_and_reuses_missing_mappings() {
    let java = r#"package app;
import org.springframework.boot.context.properties.ConfigurationProperties;
@ConfigurationProperties(prefix = "spring.jpa")
public class JpaProperties {
    private boolean openInView;
    private boolean showSql;
}"#;
    let initial = "open-in-view\n";
    let path = "src/main/resources/application.yml";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/JpaProperties.java", java),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        (path, initial),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url(path);
    client.notify_raw(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": url, "languageId": "yaml", "version": 1, "text": initial } }),
    );
    let complete = |client: &mut Client, input: &str, needle: &str| {
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(input, needle, 0, needle.len() as u32),
        });
        client.request_raw("textDocument/completion", params)["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let qualified = "spring.jpa.open-in-view";
    let find = |items: &[Value]| items.iter().any(|item| item["label"] == qualified);
    let apply = |input: &str, item: &Value| {
        let mut edits = vec![item["textEdit"].clone()];
        edits.extend(
            item["additionalTextEdits"]
                .as_array()
                .into_iter()
                .flatten()
                .cloned(),
        );
        // LSP 的主编辑和附加编辑以同一份原始文本为基准，范围不能重叠。
        if edits.len() == 2 {
            assert_ne!(
                edits[0]["range"]["start"]["line"],
                edits[1]["range"]["start"]["line"]
            );
        }
        apply_lsp_edits(input, &json!(edits))
    };
    let mut items = Vec::new();
    for () in polling() {
        items = complete(&mut client, initial, "open-in-view");
        if find(&items) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let root = item(&items, qualified);
    assert_eq!(root["filterText"], "open-in-view", "{root}");
    assert_eq!(
        apply(initial, root),
        "spring:\n  jpa:\n    open-in-view: \n"
    );

    let edit = |client: &mut Client, input: &str, version: u32| {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": url, "version": version },
                "contentChanges": [{ "text": input }],
            }),
        );
    };
    for (i, (input, needle, expected)) in [
        (
            "spring.jpa.open-in\n",
            "spring.jpa.open-in",
            "spring:\n  jpa:\n    open-in-view: \n",
        ),
        (
            "spring:\r\n    open-in-view\r\n",
            "open-in-view",
            "spring:\r\n    jpa:\r\n        open-in-view: \r\n",
        ),
        (
            "open-in-view\nspring: # keep\n    application:\n        name: sample\n",
            "open-in-view",
            "\nspring: # keep\n    jpa:\n        open-in-view: \n    application:\n        name: sample\n",
        ),
        (
            "spring:\r\n    jpa: # keep\r\n        show-sql: true\r\nopen-in-view\r\n",
            "open-in-view",
            "spring:\r\n    jpa: # keep\r\n        open-in-view: \r\n        show-sql: true\r\n\r\n",
        ),
        (
            "spring.jpa:\n  show-sql: true\nopen-in-view\n",
            "open-in-view",
            "spring.jpa:\n  open-in-view: \n  show-sql: true\n\n",
        ),
        (
            "spring:\n  jpa:\n    open-in-view: false\n--- # second profile\njpa.open-in\n",
            "jpa.open-in",
            "spring:\n  jpa:\n    open-in-view: false\n--- # second profile\nspring:\n  jpa:\n    open-in-view: \n",
        ),
    ].into_iter().enumerate() {
        edit(&mut client, input, (i + 2) as u32);
        let items = complete(&mut client, input, needle);
        assert_eq!(apply(input, item(&items, qualified)), expected);
    }

    for (i, input) in [
        "spring: {jpa: {}}\nopen-in-view\n",
        "spring:\n- value\nopen-in-view\n",
        "spring:\n  jpa:\n    open-in-view: false\nopen-in\n",
        "spring:\n  jpa: disabled\nopen-in-view\n",
        "open-in # keep\n",
        "spring: |\n  file text\nopen-in-view\n",
        "spring:\n  {jpa: {}}\nopen-in-view\n",
        "spring:\n  a plain scalar\nopen-in-view\n",
    ]
    .into_iter()
    .enumerate()
    {
        edit(&mut client, input, 20 + i as u32);
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(input, "open-in", if i == 2 { 1 } else { 0 }, 7),
        });
        let items = client.request_raw("textDocument/completion", params)["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!find(&items), "{input}: {items:?}");
    }

    let direct = "spring:\n  jpa:\n    open-in\n";
    edit(&mut client, direct, 30);
    let items = complete(&mut client, direct, "open-in");
    assert_eq!(
        apply(direct, item(&items, "open-in-view")),
        "spring:\n  jpa:\n    open-in-view: \n"
    );
    client.shutdown();
}

const CONDITIONAL_ON_PROPERTY: &str = "package org.springframework.boot.autoconfigure.condition;\n\npublic @interface ConditionalOnProperty {\n    String[] value() default {};\n    String prefix() default \"\";\n    String[] name() default {};\n    String havingValue() default \"\";\n}\n";

#[test]
fn spring_config_key_references_include_conditional_on_property() {
    let config = "petclinic.security.enable=true\n";
    let enabled = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(name = \"petclinic.security.enable\", havingValue = \"true\")\nclass BasicAuthenticationConfig {}\n";
    let disabled = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(prefix = \"petclinic.security\", value = {\"enable\"}, havingValue = \"false\")\nclass DisableSecurityConfig {\n    String text = \"petclinic.security.enable\";\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/BasicAuthenticationConfig.java", enabled),
        ("src/app/DisableSecurityConfig.java", disabled),
        (
            "src/org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java",
            CONDITIONAL_ON_PROPERTY,
        ),
        ("src/main/resources/application.properties", config),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "jproperties", "version": 1, "text": config } }),
    );

    // 工程导入是异步的：反复请求直到两个注解都找到
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(config, "security", 0, 2),
        "context": { "includeDeclaration": false },
    });
    let mut found = Vec::new();
    for () in polling() {
        let references = client.request_raw("textDocument/references", params.clone());
        found = references.as_array().cloned().unwrap_or_default();
        if found.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut locations: Vec<(String, Value)> = found
        .iter()
        .map(|l| {
            (
                l["uri"].as_str().unwrap_or_default().to_owned(),
                l["range"]["start"].clone(),
            )
        })
        .collect();
    locations.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        locations,
        vec![
            (
                project
                    .url("src/app/BasicAuthenticationConfig.java")
                    .to_string(),
                position_of(enabled, "petclinic", 0, 0),
            ),
            (
                project
                    .url("src/app/DisableSecurityConfig.java")
                    .to_string(),
                position_of(disabled, "\"enable\"", 0, 1),
            ),
        ],
        "{found:?}"
    );
    client.shutdown();
}

#[test]
fn new_empty_file_gets_package_and_class() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/util/Strings.java", ""),
    ]);
    let capabilities = json!({ "workspace": { "applyEdit": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let url = project.url("src/app/util/Strings.java");
    client.open(&url, "");
    let params = client.wait_server_request("workspace/applyEdit");
    let edits = &params["edit"]["changes"][url.as_str()];
    assert_eq!(
        edits[0]["newText"], "package app.util;\n\npublic class Strings {\n}\n",
        "{params}"
    );
    assert_eq!(
        edits[0]["range"]["start"],
        json!({ "line": 0, "character": 0 })
    );
    client.shutdown();
}

/// 只有类名、父类是 `Object` 的最小 class 文件。
pub(crate) fn class_bytes(name: &str) -> Vec<u8> {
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
    // 接口、字段、方法、属性都没有
    bytes.extend([0; 8]);
    bytes
}

/// 一份最小的 `module-info.class`，反编译后是 `module demo.mod { requires transitive java.base; ... }`。
pub(crate) fn module_info_class_bytes() -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 53];
    bytes.extend(16u16.to_be_bytes()); // 常量池 1..15
    utf8(&mut bytes, "module-info"); // 1
    bytes.extend([7, 0, 1]); // 2
    utf8(&mut bytes, "Module"); // 3
    utf8(&mut bytes, "demo.mod"); // 4
    bytes.extend([19, 0, 4]); // 5
    utf8(&mut bytes, "java.base"); // 6
    bytes.extend([19, 0, 6]); // 7
    utf8(&mut bytes, "demo/api"); // 8
    bytes.extend([20, 0, 8]); // 9
    utf8(&mut bytes, "other.mod"); // 10
    bytes.extend([19, 0, 10]); // 11
    utf8(&mut bytes, "demo/Svc"); // 12
    bytes.extend([7, 0, 12]); // 13
    utf8(&mut bytes, "demo/Impl"); // 14
    bytes.extend([7, 0, 14]); // 15
    bytes.extend([0x80, 0x00, 0, 2, 0, 0, 0, 0]);
    bytes.extend([0, 0, 0, 0]);
    bytes.extend([0, 1, 0, 3]);
    let body: Vec<u8> = vec![
        0, 5, 0, 0, 0, 0, // 名字、flags、版本
        0, 2, // requires
        0, 7, 0, 0x20, 0, 0, // requires transitive java.base
        0, 11, 0, 0x08, 0, 0, // requires static other.mod
        0, 1, 0, 9, 0, 0, 0, 1, 0, 11, // exports demo.api to other.mod
        0, 1, 0, 9, 0, 0, 0, 0, // opens demo.api
        0, 1, 0, 13, // uses demo.Svc
        0, 1, 0, 13, 0, 1, 0, 15, // provides demo.Svc with demo.Impl
    ];
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

/// 最小 class 文件：`name` 以 `access` 为访问标志、继承 `super_name`、实现 `interfaces`；
/// `method` 给出时带一个方法（名字，描述符，访问标志）。
fn class_bytes_full(
    name: &str,
    access: u16,
    super_name: &str,
    interfaces: &[&str],
    method: Option<(&str, &str, u16)>,
) -> Vec<u8> {
    enum Entry {
        Utf8(String),
        Class(u16),
    }
    fn utf8_entry(pool: &mut Vec<Entry>, text: &str) -> u16 {
        pool.push(Entry::Utf8(text.to_owned()));
        pool.len() as u16
    }
    fn write_utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut pool = Vec::new();
    let this_name = utf8_entry(&mut pool, name);
    pool.push(Entry::Class(this_name));
    let this_class = pool.len() as u16;
    let super_name = utf8_entry(&mut pool, super_name);
    pool.push(Entry::Class(super_name));
    let super_class = pool.len() as u16;
    let mut interface_classes = Vec::new();
    for interface in interfaces {
        let name = utf8_entry(&mut pool, interface);
        pool.push(Entry::Class(name));
        interface_classes.push(pool.len() as u16);
    }
    let method = method.map(|(name, descriptor, access)| {
        let name = utf8_entry(&mut pool, name);
        let descriptor = utf8_entry(&mut pool, descriptor);
        (name, descriptor, access)
    });
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    bytes.extend((pool.len() as u16 + 1).to_be_bytes());
    for entry in &pool {
        match entry {
            Entry::Utf8(text) => write_utf8(&mut bytes, text),
            Entry::Class(idx) => {
                bytes.push(7);
                bytes.extend(idx.to_be_bytes());
            }
        }
    }
    bytes.extend(access.to_be_bytes());
    bytes.extend(this_class.to_be_bytes());
    bytes.extend(super_class.to_be_bytes());
    bytes.extend((interface_classes.len() as u16).to_be_bytes());
    for idx in interface_classes {
        bytes.extend(idx.to_be_bytes());
    }
    bytes.extend(0u16.to_be_bytes()); // 字段
    match method {
        Some((name, descriptor, access)) => {
            bytes.extend(1u16.to_be_bytes());
            bytes.extend(access.to_be_bytes());
            bytes.extend(name.to_be_bytes());
            bytes.extend(descriptor.to_be_bytes());
            bytes.extend(0u16.to_be_bytes()); // 方法属性
        }
        None => bytes.extend(0u16.to_be_bytes()),
    }
    bytes.extend(0u16.to_be_bytes()); // 类属性
    bytes
}

pub(crate) fn write_jar(path: &Path, entries: &[(&str, Vec<u8>)]) {
    use std::io::Write;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        jar.start_file(*name, options).unwrap();
        jar.write_all(bytes).unwrap();
    }
    jar.finish().unwrap();
}

#[test]
fn binary_symbols_are_interned_on_demand_and_follow_the_class_path() {
    use base_db::Db;
    use std::sync::Arc;

    let source = "class NeedleSource {}";
    let project = TempProject::new(&[("src/NeedleSource.java", source)]);
    let library = |package: &str| {
        let jar = project.path(&format!("{package}.jar"));
        let name = format!("{package}/Needle");
        write_jar(
            &jar,
            &[
                (&format!("{name}.class"), class_bytes(&name)),
                ("lib/Unrelated.class", class_bytes("lib/Unrelated")),
            ],
        );
        Arc::new(base_db::ClassPaths::single(classfile::ClassPath::build(
            vec![Arc::new(classfile::JarContainer::new(jar))],
        )))
    };
    let file = ide::FileChange::at_path(
        "/src/NeedleSource.java",
        Arc::from(source),
        ide::FileKind::Workspace {
            module: None,
            root: base_db::SourceRootKind::Main,
        },
    );
    let mut host = ide::AnalysisHost::new();
    host.apply_change(ide::Change {
        class_paths: Some(library("original")),
        files: vec![(ide::FileId(0), Some(file))],
        ..Default::default()
    });
    host.analysis(ide::WindowScope::All).prime_caches().unwrap();
    assert_eq!(host.raw_database().interner().get("original/Needle"), None);
    let hits = host
        .analysis(ide::WindowScope::All)
        .workspace_symbols_with_library_limit("Needle", 10, 0)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "NeedleSource");
    assert_eq!(host.raw_database().interner().get("lib/Unrelated"), None);
    // 相同的简单名和摘要下标，类路径替换后必须使用新包名。
    for package in ["original", "replacement"] {
        if package == "replacement" {
            host.apply_change(ide::Change {
                class_paths: Some(library(package)),
                ..Default::default()
            });
        }
        let hits = host
            .analysis(ide::WindowScope::All)
            .workspace_symbols("Needle", 10)
            .unwrap();
        assert_eq!(hits.len(), 2);
        let expected = format!("{package}/Needle");
        assert!(hits.iter().any(|hit| {
            matches!(&hit.file, ide::NavFile::Library { class, .. } if class.as_str() == expected)
        }));
    }
}

/// 反编译出来的依赖库类保留类、字段、方法和形参上的声明注解（#694）。
#[test]
fn decompiled_library_class_keeps_declaration_annotations() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/demo.jar\"]\n";
    let use_text = "package app;\n\nclass Use {\n    demo.BillEntity entity;\n}\n";
    let source = "package demo;\n\nimport java.lang.annotation.*;\n\n@Retention(RetentionPolicy.RUNTIME)\n@Target({ElementType.TYPE, ElementType.FIELD, ElementType.METHOD, ElementType.PARAMETER})\n@interface TableField {\n    String value();\n}\n\n@TableField(\"class\")\npublic class BillEntity {\n    @TableField(\"field\")\n    private String dept;\n\n    @TableField(\"method\")\n    public String get(@TableField(\"param\") String id) {\n        return dept;\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Use.java", use_text),
        ("build/demo/BillEntity.java", source),
    ]);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(javac)
        .current_dir(project.path("build"))
        .args(["-g", "-parameters", "-d", "classes", "demo/BillEntity.java"])
        .status()
        .unwrap();
    assert!(status.success());
    let class = |name: &str| {
        std::fs::read(project.path(&format!("build/classes/demo/{name}.class"))).unwrap()
    };
    write_jar(
        &project.path("lib/demo.jar"),
        &[
            ("demo/BillEntity.class", class("BillEntity")),
            ("demo/TableField.class", class("TableField")),
        ],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    client.open(&project.url("app/src/app/Use.java"), use_text);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let result = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "demo.BillEntity" }),
    );
    let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
    let stub = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    for expected in [
        "@TableField(\"class\")\npublic class BillEntity",
        "    @TableField(\"field\")\n    private String dept;",
        "    @TableField(\"method\")\n    public String get(@TableField(\"param\") String id)",
    ] {
        assert!(stub.contains(expected), "缺少 `{expected}`:\n{stub}");
    }
    // 注解类型的 `@Target` 只写一次
    let result = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "demo.TableField" }),
    );
    let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
    let stub = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    assert_eq!(stub.matches("Target(").count(), 1, "{stub}");
    assert!(
        stub.contains("@Retention(RetentionPolicy.RUNTIME)\n"),
        "{stub}"
    );
    client.shutdown();
}

/// 类路径之外单独一个嵌套类、局部类、匿名类的 class 文件各自成桩（#843）；类路径上外层类在
/// 另一个 jar 里时，桩仍然是整个外层类。
#[test]
fn nested_class_file_alone_opens_as_its_own_stub() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/nested.jar\", \"../lib/outer.jar\"]\n";
    let source = "package demo;\n\npublic class Outer {\n    public static class Inner {\n        Inner next;\n\n        Inner copy() {\n            return new Inner();\n        }\n    }\n\n    static Object local() {\n        class Local {\n            Object self() {\n                return new Local();\n            }\n        }\n        return new Local();\n    }\n\n    static Runnable anonymous() {\n        return new Runnable() {\n            public void run() {\n            }\n        };\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", "package app;\nclass Main {}\n"),
        ("build/demo/Outer.java", source),
        ("build/split/Outer.java", &source.replace("demo", "split")),
    ]);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(javac)
        .current_dir(project.path("build"))
        .args(["-d", "classes", "demo/Outer.java", "split/Outer.java"])
        .status()
        .unwrap();
    assert!(status.success());
    let class =
        |name: &str| std::fs::read(project.path(&format!("build/classes/{name}.class"))).unwrap();
    write_jar(
        &project.path("lib/nested.jar"),
        &[("split/Outer$Inner.class", class("split/Outer$Inner"))],
    );
    write_jar(
        &project.path("lib/outer.jar"),
        &[("split/Outer.class", class("split/Outer"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let mut stub = |params: Value| -> String {
        let result = client.request_raw("java-analyzer/classFile", params);
        let uri: Url = serde_json::from_value(result["uri"].clone())
            .unwrap_or_else(|_| panic!("expected a uri: {result}"));
        std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap()
    };
    for (name, expected) in [
        (
            "Outer$Inner",
            ["public static class Inner {", "Inner next;", "new Inner()"],
        ),
        (
            "Outer$1Local",
            ["class Local {", "Local() {", "new Local()"],
        ),
        (
            "Outer$1",
            [
                "class Outer$1 implements Runnable {",
                "Outer$1() {",
                "public void run() {",
            ],
        ),
    ] {
        let text = stub(json!({
            "archive": project.path("build/classes"),
            "entry": format!("demo/{name}.class"),
        }));
        for expected in expected {
            assert!(text.contains(expected), "{name}: `{expected}`:\n{text}");
        }
        assert!(!text.contains("class Outer {"), "{name}:\n{text}");
    }
    let split = stub(json!({
        "archive": project.path("lib/nested.jar"),
        "entry": "split/Outer$Inner.class",
    }));
    assert!(split.contains("public class Outer {"), "{split}");
    client.shutdown();
}

/// 没有源码的记录类写出组件列表、不声明组件字段；接口和类里的静态常量带上 `ConstantValue`
/// 的初值。反编译出的桩代码能被 javac 编译。
#[test]
fn library_stubs_of_records_and_constants() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/demo.jar\"]\n";
    let use_text = "package app;\n\nclass Use {\n    demo.Point point;\n}\n";
    let sources = [
        ("Point", "package demo;\n\npublic record Point(int x, String... tags) {\n    public static final int ORIGIN = 0;\n}\n"),
        ("Api", "package demo;\n\npublic interface Api {\n    int VERSION = 1;\n    String NAME = \"a\\\"b\\n\";\n}\n"),
        ("Consts", "package demo;\n\npublic class Consts {\n    public static final long BIG = -5L;\n    public static final char QUOTE = '\\'';\n    public static final boolean ON = true;\n    public static final double NAN = Double.NaN;\n    public static final float HALF = 1.5f;\n    public static final byte SMALL = -3;\n    public final int instance = 7;\n}\n"),
    ];
    let mut files = vec![
        ("java-analyzer.toml".to_owned(), config.to_owned()),
        ("app/src/app/Use.java".to_owned(), use_text.to_owned()),
    ];
    for (name, text) in sources {
        files.push((format!("build/demo/{name}.java"), text.to_owned()));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let project = TempProject::new(&files);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(&javac)
        .current_dir(project.path("build"))
        .args(["-g", "-parameters", "-d", "classes"])
        .args(sources.map(|(name, _)| format!("demo/{name}.java")))
        .status()
        .unwrap();
    assert!(status.success());
    let entries: Vec<(String, Vec<u8>)> = sources
        .iter()
        .map(|(name, _)| {
            let path = format!("demo/{name}.class");
            let bytes = std::fs::read(project.path(&format!("build/classes/{path}"))).unwrap();
            (path, bytes)
        })
        .collect();
    let entries: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(p, b)| (p.as_str(), b.clone()))
        .collect();
    write_jar(&project.path("lib/demo.jar"), &entries);

    for decompile in [true, false] {
        let mut client = Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false, "decompiler": decompile }),
        );
        client.open(&project.url("app/src/app/Use.java"), use_text);
        client.wait_server_request("workspace/semanticTokens/refresh");
        let check_dir = project.path(&format!("check-{decompile}/demo"));
        std::fs::create_dir_all(&check_dir).unwrap();
        for (name, _) in sources {
            let result = client.request_raw(
                "java-analyzer/classFile",
                json!({ "binaryName": format!("demo.{name}") }),
            );
            let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
            let stub = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
            let expected: &[&str] = match name {
                "Point" => &[
                    "public record Point(int x, String... tags) {",
                    "    public static final int ORIGIN = 0;",
                ],
                "Api" => &[
                    "static final int VERSION = 1;",
                    "static final String NAME = \"a\\\"b\\n\";",
                ],
                _ => &[
                    "    public static final long BIG = -5L;",
                    "    public static final char QUOTE = '\\'';",
                    "    public static final boolean ON = true;",
                    "    public static final double NAN = 0.0 / 0.0;",
                    "    public static final float HALF = 1.5F;",
                    "    public static final byte SMALL = -3;",
                    "    public final int instance;",
                ],
            };
            for expected in expected {
                assert!(stub.contains(expected), "缺少 `{expected}`:\n{stub}");
            }
            if name == "Point" {
                assert!(!stub.contains("private final"), "{stub}");
            }
            std::fs::write(check_dir.join(format!("{name}.java")), stub).unwrap();
        }
        client.shutdown();
        // 签名桩的方法体是占位注释，编译不过；只检查反编译出的桩代码
        if decompile {
            let output = std::process::Command::new(&javac)
                .current_dir(project.path(&format!("check-{decompile}")))
                .args(["-d", "out"])
                .args(sources.map(|(name, _)| format!("demo/{name}.java")))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

const TOOL_USE: &str = "package app;\n\npublic class Use {\n    /** Joins **two** parts. */\n    static long join(int left, long right) {\n        return left + right;\n    }\n\n    void run() {\n        join(1, 2L);\n        lib.Tool.run();\n    }\n}\n";

/// 请求重复发送，直到结果不是 `null` / 空数组（工程导入是异步的）。
fn request_until_found(client: &mut Client, method: &str, params: &Value) -> Value {
    for () in polling() {
        let result = client.request_raw(method, params.clone());
        if !result.is_null() && result.as_array().is_none_or(|items| !items.is_empty()) {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{method} 一直没有结果");
}

/// 签名帮助的参数 label 和文档格式、类重命名是否带文件重命名都按客户端能力来；
/// 依赖库方法的向外调用是空列表。
#[test]
fn responses_follow_client_capabilities() {
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/tool.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/app/Use.java", TOOL_USE),
    ]);
    write_jar(
        &project.path("lib/tool.jar"),
        &[(
            "lib/Tool.class",
            class_bytes_full(
                "lib/Tool",
                0x0021,
                "java/lang/Object",
                &[],
                Some(("run", "()V", 0x0009)),
            ),
        )],
    );
    let url = project.url("src/app/Use.java");
    let help_params = json!({
        "textDocument": { "uri": url },
        "position": position_of(TOOL_USE, "1, 2L", 0, 0),
    });
    let rename_params = json!({
        "textDocument": { "uri": url },
        "position": position_of(TOOL_USE, "Use {", 0, 0),
        "newName": "Usage",
    });

    // 什么能力都没声明的客户端
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, TOOL_USE);
    let items = request_until_found(
        &mut client,
        "textDocument/prepareCallHierarchy",
        &json!({
            "textDocument": { "uri": url },
            "position": position_of(TOOL_USE, "run();", 0, 1),
        }),
    );
    let item = items[0].clone();
    assert_ne!(item["uri"], json!(url), "{item}");
    let calls = client.request_raw("callHierarchy/outgoingCalls", json!({ "item": item }));
    assert_eq!(calls, json!([]));

    let help = request_until_found(&mut client, "textDocument/signatureHelp", &help_params);
    let signature = &help["signatures"][0];
    assert_eq!(signature["parameters"][0]["label"], "int left", "{help}");
    assert_eq!(signature["parameters"][1]["label"], "long right", "{help}");
    assert_eq!(signature["documentation"]["kind"], "markdown", "{help}");

    let id = client.send_request("textDocument/rename", rename_params.clone());
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );
    client.shutdown();

    // 支持参数偏移、只要纯文本文档、支持重命名文件的客户端
    let caps = json!({
        "textDocument": { "signatureHelp": { "signatureInformation": {
            "documentationFormat": ["plaintext"],
            "parameterInformation": { "labelOffsetSupport": true },
        } } },
        "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["rename"] } },
    });
    let mut client = Client::start(&project.root, caps);
    client.open(&url, TOOL_USE);
    let help = request_until_found(&mut client, "textDocument/signatureHelp", &help_params);
    let signature = &help["signatures"][0];
    let label = signature["label"].as_str().unwrap();
    let offsets = signature["parameters"][0]["label"]
        .as_array()
        .unwrap_or_else(|| panic!("{help}"));
    let (start, end) = (
        offsets[0].as_u64().unwrap() as usize,
        offsets[1].as_u64().unwrap() as usize,
    );
    assert_eq!(&label[start..end], "int left");
    assert_eq!(signature["documentation"]["kind"], "plaintext", "{help}");

    let edit = client.request_raw("textDocument/rename", rename_params);
    let operations = edit["documentChanges"]
        .as_array()
        .unwrap_or_else(|| panic!("{edit}"));
    assert!(operations.iter().any(|op| op["kind"] == "rename"), "{edit}");
    client.shutdown();
}

/// 接口和中间的实现类都在依赖库里：工作区里继承那个中间类的覆写也算接口方法的实现（#578）。
#[test]
fn goto_implementation_descends_through_library_classes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/servlet.jar\"]\n";
    let direct = "package app;\n\nimport jakarta.servlet.Servlet;\n\npublic class DirectServlet implements Servlet {\n    @Override\n    public void service() {}\n}\n";
    let worker = "package app;\n\nimport jakarta.servlet.GenericServlet;\n\npublic class WorkerServlet extends GenericServlet {\n    @Override\n    public void service() {}\n}\n";
    let main = "package app;\n\nimport jakarta.servlet.Servlet;\n\nclass Main {\n    void run(Servlet servlet) {\n        servlet.service();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/DirectServlet.java", direct),
        ("app/src/app/WorkerServlet.java", worker),
        ("app/src/app/Main.java", main),
    ]);
    write_jar(
        &project.path("lib/servlet.jar"),
        &[
            (
                "jakarta/servlet/Servlet.class",
                class_bytes_full(
                    "jakarta/servlet/Servlet",
                    0x0601, // public interface abstract
                    "java/lang/Object",
                    &[],
                    Some(("service", "()V", 0x0401)), // public abstract
                ),
            ),
            (
                "jakarta/servlet/GenericServlet.class",
                class_bytes_full(
                    "jakarta/servlet/GenericServlet",
                    0x0421, // public abstract
                    "java/lang/Object",
                    &["jakarta/servlet/Servlet"],
                    None,
                ),
            ),
        ],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成（`classFile` 请求会等依赖库索引好）
    client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "jakarta.servlet.Servlet" }),
    );
    let main_url = project.url("app/src/app/Main.java");
    client.open(&main_url, main);

    let implementations =
        |client: &mut Client, url: &Url, text: &str, needle: &str| -> Vec<(Url, Value)> {
            let response = client.request_raw(
                "textDocument/implementation",
                json!({
                    "textDocument": { "uri": url },
                    "position": position_of(text, needle, 0, 0),
                }),
            );
            let mut found: Vec<(Url, Value)> = response
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| {
                    (
                        serde_json::from_value(item["uri"].clone()).unwrap(),
                        item["range"]["start"].clone(),
                    )
                })
                .collect();
            found.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
            found
        };
    let target =
        |source: &str, path: &str| (project.url(path), position_of(source, "service", 0, 0));
    let mut expected = vec![
        target(direct, "app/src/app/DirectServlet.java"),
        target(worker, "app/src/app/WorkerServlet.java"),
    ];
    expected.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    // 直接实现接口的和经过库中间类继承的都要列出
    assert_eq!(
        implementations(&mut client, &main_url, main, "service()"),
        expected
    );

    client.shutdown();
}

/// 写一个 class 文件目录（编译输出），条目名用 `/` 分隔。
fn write_class_dir(root: &Path, entries: &[(&str, Vec<u8>)]) {
    for (name, bytes) in entries {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

/// 语义 token 解码成 `(文本, 修饰符位)`。
fn decode_semantic_tokens(text: &str, data: &Value) -> Vec<(String, u64)> {
    let lines: Vec<&str> = text.lines().collect();
    let data: Vec<u64> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    let (mut line, mut start) = (0usize, 0usize);
    let mut res = Vec::new();
    for token in data.chunks(5) {
        let delta_line = token[0] as usize;
        line += delta_line;
        start = if delta_line == 0 {
            start + token[1] as usize
        } else {
            token[1] as usize
        };
        let word = &lines[line][start..start + token[2] as usize];
        res.push((word.to_owned(), token[4]));
    }
    res
}

/// 同名类一部分在依赖库（含嵌套类）、一部分在源码里：限定静态方法调用的那个名字，
/// 导入建议把声明了这个静态方法的库类排在最前，纯类型用法保持原来的顺序。
#[test]
fn add_import_prefers_library_class_declaring_the_called_static_method() {
    let main = "package app;\n\nclass Main {\n    Validation kept;\n    Object f() { return Validation.buildDefaultValidatorFactory(); }\n}\n";
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/deps.jar\"]\n",
        ),
        ("app/src/app/Main.java", main),
        (
            "app/src/org/apache/el/Validation.java",
            "package org.apache.el;\n\npublic class Validation {\n    public static boolean isIdentifier(String s) { return true; }\n}\n",
        ),
    ]);
    write_jar(
        &project.path("lib/deps.jar"),
        &[
            ("com/mysql/Schema.class", class_bytes("com/mysql/Schema")),
            (
                "com/mysql/Schema$Validation.class",
                class_bytes("com/mysql/Schema$Validation"),
            ),
            (
                "jakarta/validation/Validation.class",
                class_bytes_with_static_method(
                    "jakarta/validation/Validation",
                    "buildDefaultValidatorFactory",
                    "()Ljava/lang/Object;",
                ),
            ),
        ],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成
    client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "jakarta.validation.Validation" }),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    let imports = |client: &mut Client, needle: &str| -> Vec<String> {
        code_actions_at(client, &url, main, needle)
            .iter()
            .filter_map(|a| a["title"].as_str())
            .filter_map(|t| t.rsplit(' ').next())
            // JDK 内部也有同名嵌套类（`com.sun.tools.javac.util.Convert.Validation`），随 JDK 版本而变
            .filter(|name| name.ends_with(".Validation") && !name.starts_with("com.sun."))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        imports(&mut client, "Validation.build"),
        [
            "jakarta.validation.Validation",
            "com.mysql.Schema.Validation",
            "org.apache.el.Validation",
        ]
    );
    assert_eq!(
        imports(&mut client, "Validation kept"),
        [
            "com.mysql.Schema.Validation",
            "jakarta.validation.Validation",
            "org.apache.el.Validation",
        ]
    );
    client.shutdown();
}

#[test]
fn default_library_marks_only_jdk_references() {
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/plain.jar\"]\n",
        ),
        (
            "app/src/app/Main.java",
            "package app;\n\nimport plain.Thing;\n\npublic class Main {\n    String name;\n\n    void run(Thing thing) {\n        String local = name;\n        Object other = thing;\n    }\n}\n",
        ),
    ]);
    write_jar(
        &project.path("lib/plain.jar"),
        &[("plain/Thing.class", class_bytes("plain/Thing"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成；顺便拿到依赖库类的桩代码文件
    let thing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "plain.Thing" }),
    );
    let stub_url: Url = serde_json::from_value(thing["uri"].clone()).unwrap();
    let stub_text = std::fs::read_to_string(stub_url.to_file_path().unwrap()).unwrap();
    let main_url = project.url("app/src/app/Main.java");
    let main_text = std::fs::read_to_string(project.path("app/src/app/Main.java")).unwrap();
    client.open(&main_url, &main_text);
    client.open(&stub_url, &stub_text);

    // 图例里 `defaultLibrary` 是第 6 个修饰符
    const DEFAULT_LIBRARY: u64 = 1 << 5;
    let tokens = |client: &mut Client, url: &Url, text: &str| {
        let full = client.request_raw(
            "textDocument/semanticTokens/full",
            json!({ "textDocument": { "uri": url } }),
        );
        decode_semantic_tokens(text, &full["data"])
    };
    let main_tokens = tokens(&mut client, &main_url, &main_text);
    let marked = |word: &str| {
        let found: Vec<bool> = main_tokens
            .iter()
            .filter(|(w, _)| w == word)
            .map(|(_, mods)| mods & DEFAULT_LIBRARY != 0)
            .collect();
        assert!(!found.is_empty(), "`{word}` 没有 token：{main_tokens:?}");
        found
    };
    // 第三方库的类型、工作区的声明、参数、局部变量都不算标准库
    for word in ["Thing", "thing", "name", "local", "other", "Main", "run"] {
        assert!(
            marked(word).iter().all(|m| !m),
            "`{word}` 不应带 defaultLibrary：{main_tokens:?}"
        );
    }
    // JDK 的类型算
    if std::env::var_os("JAVA_HOME").is_some() {
        assert!(marked("String").iter().all(|m| *m), "{main_tokens:?}");
        assert!(marked("Object").iter().all(|m| *m), "{main_tokens:?}");
    }

    // 打开依赖库的桩代码：文件自己的声明不带 defaultLibrary
    let stub_tokens = tokens(&mut client, &stub_url, &stub_text);
    let own: Vec<&(String, u64)> = stub_tokens.iter().filter(|(w, _)| w == "Thing").collect();
    assert!(!own.is_empty(), "{stub_tokens:?}");
    assert!(
        own.iter().all(|(_, mods)| mods & DEFAULT_LIBRARY == 0),
        "{stub_tokens:?}"
    );
    client.shutdown();
}

const CLASS_FILE_CONFIG: &str = "[[module]]\nname = \"core\"\nroot = \"core\"\nsources = [\"src\"]\noutput = \"out\"\nclasspath = [\"../lib/demo.jar\", \"../lib/plain.jar\"]\ndependencies = []\n\n[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\noutput = \"out\"\nclasspath = [\"../lib/demo.jar\", \"../lib/plain.jar\"]\ndependencies = [\"core\"]\n";

#[test]
fn class_files_map_to_source_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", CLASS_FILE_CONFIG),
        (
            "core/src/shared/Dup.java",
            "package shared;\n\npublic class Dup {\n    Runnable task = new Runnable() {\n        public void run() {}\n    };\n}\n",
        ),
        ("app/src/shared/Dup.java", "package shared;\n\npublic class Dup {}\n"),
        (
            "app/src/app/Main.java",
            "package app;\n\npublic class Main {\n    static class Inner {}\n}\n",
        ),
        // 编译输出目录（内容无关紧要）
        ("core/out/shared/Dup.class", ""),
        ("app/out/shared/Dup.class", ""),
    ]);
    write_jar(
        &project.path("lib/demo.jar"),
        &[
            ("demo/Widget.class", class_bytes("demo/Widget")),
            ("demo/Widget$Part.class", class_bytes("demo/Widget$Part")),
            (
                "META-INF/versions/11/demo/Widget.class",
                class_bytes("demo/Widget"),
            ),
            ("module-info.class", module_info_class_bytes()),
        ],
    );
    write_jar(
        &project.path("lib/demo-sources.jar"),
        &[(
            "demo/Widget.java",
            b"package demo;\n\npublic class Widget {\n    public static class Part {}\n}\n"
                .to_vec(),
        )],
    );
    write_jar(
        &project.path("lib/plain.jar"),
        &[("plain/Thing.class", class_bytes("plain/Thing"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let demo_jar = project.path("lib/demo.jar");
    let path_of = |result: &Value| -> PathBuf {
        let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
        uri.to_file_path().unwrap()
    };

    // 工程还在导入时发出的请求等导入完成再回答：依赖 jar 里的内部类落到外层类的源码
    let part = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": demo_jar, "entry": "demo/Widget$Part.class" }),
    );
    let widget = path_of(&part);
    assert!(widget.ends_with("demo/Widget.java"), "{part}");
    assert!(std::fs::read_to_string(&widget)
        .unwrap()
        .contains("public static class Part"));

    // 多版本 jar 的条目、`file:` URI 形式的 archive
    let versioned = client.request_raw(
        "java-analyzer/classFile",
        json!({
            "archive": Url::from_file_path(&demo_jar).unwrap(),
            "entry": "META-INF/versions/11/demo/Widget.class",
        }),
    );
    assert_eq!(path_of(&versioned), widget);

    // 模块描述符 module-info.class：反编译成 module-info.java 并能定位回 jar 条目
    let module_info = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": demo_jar, "entry": "module-info.class" }),
    );
    let module_path = path_of(&module_info);
    assert!(module_path.ends_with("module-info.java"), "{module_info}");
    let module_text = std::fs::read_to_string(&module_path).unwrap();
    assert!(module_text.contains("module demo.mod"), "{module_text}");
    assert!(
        module_text.contains("requires transitive java.base"),
        "{module_text}"
    );
    let origin = client.request_raw(
        "java-analyzer/sourceOrigin",
        json!({ "uri": Url::from_file_path(&module_path).unwrap() }),
    );
    assert_eq!(origin["entry"], "module-info.class", "{origin}");

    // 没有源码包的类：生成桩代码
    let thing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("lib/plain.jar"), "entry": "plain/Thing.class" }),
    );
    let stub = path_of(&thing);
    assert!(stub.ends_with("plain/Thing.java"), "{thing}");
    assert!(std::fs::read_to_string(&stub).unwrap().contains("Thing"));

    // 工作区里的类按二进制名找到源文件
    let inner = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "app.Main$Inner" }),
    );
    assert_eq!(path_of(&inner), project.path("app/src/app/Main.java"));

    // 两个模块里都有的类：按编译输出目录选模块；匿名类落到外层类
    let core_dup = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("core/out"), "entry": "shared/Dup$1.class" }),
    );
    assert_eq!(path_of(&core_dup), project.path("core/src/shared/Dup.java"));
    let app_dup = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("app/out"), "entry": "shared/Dup.class" }),
    );
    assert_eq!(path_of(&app_dup), project.path("app/src/shared/Dup.java"));

    // 找不到的类
    let missing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "no.such.Type" }),
    );
    assert!(missing.is_null(), "{missing}");

    // JDK 的类：二进制名、运行时镜像和 jmod 里的条目
    if let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) {
        let itr = client.request_raw(
            "java-analyzer/classFile",
            json!({ "binaryName": "java.util.ArrayList$Itr" }),
        );
        let array_list = path_of(&itr);
        assert!(array_list.ends_with("java/util/ArrayList.java"), "{itr}");
        let modules = java_home.join("lib/modules");
        if modules.is_file() {
            let from_image = client.request_raw(
                "java-analyzer/classFile",
                json!({ "archive": modules, "entry": "/java.base/java/util/ArrayList.class" }),
            );
            assert_eq!(path_of(&from_image), array_list);
        }
        let jmod = java_home.join("jmods/java.base.jmod");
        if jmod.is_file() {
            let from_jmod = client.request_raw(
                "java-analyzer/classFile",
                json!({ "archive": jmod, "entry": "classes/java/util/ArrayList.class" }),
            );
            assert_eq!(path_of(&from_jmod), array_list);
        }
    }
    client.shutdown();
}

#[test]
fn module_info_prefers_sources_and_keeps_decompiled_false_after_reopen() {
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/mod-1.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/app/Main.java", "package app;\nclass Main {}\n"),
    ]);
    let jar = project.path("lib/mod-1.jar");
    write_jar(&jar, &[("module-info.class", module_info_class_bytes())]);
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );

    let path_of = |value: &Value| -> PathBuf {
        let uri: Url = serde_json::from_value(value["uri"].clone()).expect("应该返回 uri");
        uri.to_file_path().unwrap()
    };
    let class_file = |client: &mut Client| -> Value {
        client.request_raw(
            "java-analyzer/classFile",
            json!({ "archive": jar, "entry": "module-info.class" }),
        )
    };
    let origin_of = |client: &mut Client, path: &Path| -> Value {
        client.request_raw(
            "java-analyzer/sourceOrigin",
            json!({ "uri": Url::from_file_path(path).unwrap() }),
        )
    };

    // 没有源码包：反编译桩，decompiled=true
    let stub = class_file(&mut client);
    let stub_path = path_of(&stub);
    assert!(stub_path.ends_with("module-info.java"), "{stub}");
    assert_eq!(origin_of(&mut client, &stub_path)["decompiled"], true);

    // 挂上源码包，里面有真正的 module-info.java
    let real = "open module demo.mod {\n    requires transitive java.base;\n}\n";
    let sources = project.path("lib/mod-1-sources.jar");
    write_jar(&sources, &[("module-info.java", real.as_bytes().to_vec())]);
    let attached = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/mod-1.jar") }),
    );
    assert_eq!(attached["attached"], true, "{attached}");

    // 重新打开：走 src 目录里的真源码，sourceOrigin 报 decompiled=false
    let opened = class_file(&mut client);
    let path = path_of(&opened);
    assert!(path.to_string_lossy().contains("sources"), "{path:?}");
    assert!(
        !path.to_string_lossy().contains("stubs"),
        "挂源码后不该再落到桩目录: {path:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), real);
    let origin = origin_of(&mut client, &path);
    assert_eq!(origin["decompiled"], false, "{origin}");
    assert_eq!(origin["entry"], "module-info.java", "{origin}");
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/mod-1-sources.jar")),
        "{origin}"
    );

    // 再打开一次（模拟重启后重复物化）：origin 仍带 sources、仍 decompiled=false，
    // 不会被 sources=None 覆盖回"没有可用源代码"
    let reopened = class_file(&mut client);
    assert_eq!(path_of(&reopened), path);
    let origin_again = origin_of(&mut client, &path);
    assert_eq!(origin_again["decompiled"], false, "{origin_again}");
    assert_eq!(origin_again["archive"], origin["archive"], "{origin_again}");

    client.shutdown();
}

#[test]
fn opening_an_unmodified_file_publishes_its_diagnostics() {
    // 磁盘上的 Main.java 本身有一处错误
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN_WITH_ERROR),
    ]);
    // 让服务器在导入完成时发 `workspace/semanticTokens/refresh`：用它确定工程已经导入
    // （`wait_until_loaded` 要请求的 Main.java 还没打开，导入完成前不在 VFS 里）
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
    );
    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    client.wait_server_request("workspace/semanticTokens/refresh");
    wait_until_loaded(&mut client, &project);

    // 工程导入完之后再打开一个文件：内容和磁盘上一致，没有文件变更，服务器仍要给出它的诊断
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN_WITH_ERROR);
    let pushed = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url)
    });
    assert!(
        pushed["diagnostics"]
            .as_array()
            .is_some_and(|d| !d.is_empty()),
        "{pushed}"
    );
    client.shutdown();
}

const METHOD_DECL: &str = "package app;\n\npublic class Decl {\n    public void m() {}\n}\n";
const METHOD_USE: &str =
    "package app;\n\npublic class Use {\n    void run(Decl d) {\n        d.m();\n    }\n}\n";

#[test]
fn dependent_diagnostics_refresh_when_method_declaration_changes() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Decl.java", METHOD_DECL),
        ("src/app/Use.java", METHOD_USE),
    ]);
    // 客户端支持语义 token 刷新：导入完成时服务器会发请求，用它确定类路径（JDK）也准备好了
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "semanticTokens": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start(&project.root, capabilities);
    let decl_url = project.url("src/app/Decl.java");
    let use_url = project.url("src/app/Use.java");
    client.open(&decl_url, METHOD_DECL);
    client.open(&use_url, METHOD_USE);
    client.wait_server_request("workspace/semanticTokens/refresh");
    // 没有 JDK 时不报语义诊断（同 `wait_pulled_unresolved`）
    if std::env::var_os("JAVA_HOME").is_none() {
        client.shutdown();
        return;
    }

    let unresolved_methods = |client: &mut Client| -> usize {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": use_url } }),
        );
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "unresolved-method")
            .count()
    };
    assert_eq!(unresolved_methods(&mut client), 0);

    // 先只在 Use 里改成不存在的方法：自己的编辑必须让诊断更新
    let changed_use = METHOD_USE.replace("d.m()", "d.nope()");
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": use_url, "version": 2 },
            "contentChanges": [{ "text": changed_use }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 1);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": use_url, "version": 3 },
            "contentChanges": [{ "text": METHOD_USE }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 0);

    // 删掉方法：调用它的文件要报未解析的方法
    let without = "package app;\n\npublic class Decl {\n}\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": decl_url, "version": 2 },
            "contentChanges": [{ "text": without }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 1);

    // 再加回来：错误要消失
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": decl_url, "version": 3 },
            "contentChanges": [{ "text": METHOD_DECL }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 0);
    client.shutdown();
}

#[test]
fn dependent_diagnostics_refresh_when_a_class_path_jar_changes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/deps.jar\"]\n";
    let caller = "package app;\n\nimport api.Meta;\n\nclass Caller {\n    void run() {\n        Meta.m();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Caller.java", caller),
    ]);
    write_jar(
        &project.path("lib/deps.jar"),
        &[(
            "api/Meta.class",
            class_bytes_with_static_method("api/Meta", "m", "()V"),
        )],
    );
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "semanticTokens": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start_with_options(
        &project.root,
        capabilities,
        json!({ "downloadSources": false }),
    );
    let caller_url = project.url("app/src/app/Caller.java");
    client.open(&caller_url, caller);
    client.wait_server_request("workspace/semanticTokens/refresh");
    // 没有 JDK 时不报语义诊断（同 `wait_pulled_unresolved`）
    if std::env::var_os("JAVA_HOME").is_none() {
        client.shutdown();
        return;
    }

    let unresolved_methods = |client: &mut Client| -> usize {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": caller_url } }),
        );
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "unresolved-method")
            .count()
    };
    assert_eq!(unresolved_methods(&mut client), 0);

    // 依赖包在磁盘上换了新版本（构建工具覆盖了同一个 jar），编辑器没有打开它
    let jar = project.path("lib/deps.jar");
    write_jar(&jar, &[("api/Meta.class", class_bytes("api/Meta"))]);
    std::fs::File::options()
        .write(true)
        .open(&jar)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
        .unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("lib/deps.jar"), "type": 2 }] }),
    );
    // 重建类路径是合并之后做的（见 `class_path_refresh_at`）：刷新请求到了再拉诊断
    client.wait_server_request("workspace/semanticTokens/refresh");
    assert_eq!(unresolved_methods(&mut client), 1);
    client.shutdown();
}

/// The Maven repository can be outside the workspace, where client glob
/// watchers do not report SNAPSHOT replacements. Refresh without client events.
#[test]
fn external_dependency_jar_refreshes_without_client_notification() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"../repo/deps-SNAPSHOT.jar\"]\n";
    let caller =
        "package app; import api.Meta; class Caller { void run() { Meta.m(); } api.Added added; }";
    let project = TempProject::new(&[
        ("workspace/java-analyzer.toml", config),
        ("workspace/src/app/Caller.java", caller),
    ]);
    let jar = project.path("repo/deps-SNAPSHOT.jar");
    let caller_url = project.url("workspace/src/app/Caller.java");
    for dynamic in [true, false] {
        write_jar(&jar, &[("api/Meta.class", class_bytes("api/Meta"))]);
        let mut client = Client::start_with_options(
            &project.path("workspace"),
            json!({
                "textDocument": { "diagnostic": {} },
                "workspace": {
                    "semanticTokens": { "refreshSupport": true },
                    "didChangeWatchedFiles": { "dynamicRegistration": dynamic },
                }
            }),
            json!({ "downloadSources": false }),
        );
        client.open(&caller_url, caller);
        client.wait_server_request("workspace/semanticTokens/refresh");
        wait_pulled_unresolved(&mut client, &caller_url, 1);
        wait_pulled(&mut client, &caller_url, "unresolved-type", 1);

        let replacement = project.path("repo/deps-SNAPSHOT.jar.tmp");
        write_jar(
            &replacement,
            &[
                (
                    "api/Meta.class",
                    class_bytes_with_static_method("api/Meta", "m", "()V"),
                ),
                ("api/Added.class", class_bytes("api/Added")),
            ],
        );
        std::fs::rename(&replacement, &jar).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let report = client.request_raw(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": caller_url } }),
            );
            let errors = report["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["code"] == "unresolved-method" || d["code"] == "unresolved-type")
                .count();
            if errors == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "external jar change was not detected (dynamic={dynamic}): {report}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let added = definition_target(&mut client, &caller_url, caller, "Added");
        assert_ne!(added, caller_url);
        assert!(std::fs::read_to_string(added.to_file_path().unwrap())
            .unwrap()
            .contains("class Added"));
        // Replacing the same archive again must invalidate the new symbols too.
        // This also exercises a direct overwrite, rather than a rename.
        if dynamic {
            write_jar(&jar, &[("api/Meta.class", class_bytes("api/Meta"))]);
            wait_pulled_unresolved(&mut client, &caller_url, 1);
            wait_pulled(&mut client, &caller_url, "unresolved-type", 1);
        }
        client.shutdown();
    }
}

/// Writes the model that Gradle would export for modules in directories of these names, whose `main`
/// compiles `src` against the given jars, and starts a client on it.
fn start_with_gradle_model(project: &TempProject, modules: &[(&str, &[&str])]) -> Client {
    let modules: Vec<Value> = modules
        .iter()
        .map(|(name, jars)| {
            let jars: Vec<PathBuf> = jars.iter().map(|jar| project.path(jar)).collect();
            json!({
                "name": name,
                "dir": project.path(name),
                "buildDir": project.path(&format!("{name}/build")),
                "sourceSets": [{
                    "name": "main",
                    "srcDirs": [project.path(&format!("{name}/src"))],
                    "classpath": jars,
                    "outputDirs": [project.path(&format!("{name}/build/classes/java/main"))],
                }],
            })
        })
        .collect();
    let cache_file = project_model::gradle_cache_file(&project.root).unwrap();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, json!(modules).to_string()).unwrap();
    Client::start_with_options(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "semanticTokens": { "refreshSupport": true } },
        }),
        json!({ "gradle": { "enabled": false }, "downloadSources": false }),
    )
}

fn wait_error_codes(client: &mut Client, url: &Url, expected: &[&str]) {
    let mut last = Value::Null;
    for () in polling() {
        last = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": url } }),
        );
        let items = last["items"].as_array().unwrap();
        let errors = items.iter().filter(|d| d["severity"] == 1);
        let codes: Vec<&str> = errors.filter_map(|d| d["code"].as_str()).collect();
        if codes == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("expected {expected:?}: {last}");
}

/// A jar in the build directory of `lib` holds a class of `lib`, another class of its package, a
/// relocated library and an old copy of a class that an ordinary library has.
#[test]
fn classes_only_a_repackaged_jar_has() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let own = "package lib;\npublic class OwnThing { public static int good() { return 1; } }\n";
    let user = "package app;\nimport lib.*;\nimport shaded.*;\nimport api.Thing;\nclass Use {\n    int a = DepThing.other().n();\n    int b = OwnThing.good();\n    MoreThing more;\n    int c = Thing.current();\n}\n";
    let unrelated = "package other;\nimport shaded.DepThing;\nclass Unrelated { }\n";
    let complete = "package app;\nclass Complete { void f() { DepThin } void g() { OwnThin } }\n";
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", ""),
        ("lib/src/lib/OwnThing.java", own),
        ("app/src/app/Use.java", user),
        ("app/src/app/Complete.java", complete),
        ("other/src/other/Unrelated.java", unrelated),
    ]);
    let method = |class: &str, name: &str, descriptor: &str| {
        let bytes = class_bytes_with_static_method(class, name, descriptor);
        (format!("{class}.class"), bytes)
    };
    let jar = |path: &str, classes: &[(String, Vec<u8>)]| {
        let classes: Vec<(&str, Vec<u8>)> = classes
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.clone()))
            .collect();
        write_jar(&project.path(path), &classes);
    };
    jar(
        "lib/build/libs/all.jar",
        &[
            method("lib/OwnThing", "old", "()I"),
            method("lib/MoreThing", "more", "()I"),
            method("shaded/DepThing", "other", "()Lshaded/Other;"),
            method("shaded/Other", "n", "()I"),
            method("api/Thing", "old", "()I"),
        ],
    );
    jar("libs/api.jar", &[method("api/Thing", "current", "()I")]);
    let mut client = start_with_gradle_model(
        &project,
        &[
            ("lib", &[]),
            ("app", &["lib/build/libs/all.jar", "libs/api.jar"]),
            ("other", &[]),
        ],
    );
    let url = project.url("app/src/app/Use.java");
    let own_url = project.url("lib/src/lib/OwnThing.java");
    let other_url = project.url("other/src/other/Unrelated.java");
    let complete_url = project.url("app/src/app/Complete.java");
    client.open(&url, user);
    client.open(&other_url, unrelated);
    client.open(&complete_url, complete);
    client.wait_server_request("workspace/semanticTokens/refresh");
    wait_error_codes(&mut client, &url, &[]);
    // Only the modules that compile against the jar see it
    wait_error_codes(&mut client, &other_url, &["unresolved-import"]);

    assert_eq!(
        definition_target(&mut client, &url, user, "OwnThing"),
        own_url
    );
    let shaded = definition_target(&mut client, &url, user, "DepThing");
    let shaded = std::fs::read_to_string(shaded.to_file_path().unwrap()).unwrap();
    assert!(shaded.contains("class DepThing"), "{shaded}");

    for (prefix, class) in [("DepThin", "DepThing"), ("OwnThin", "OwnThing")] {
        let position = position_of(complete, prefix, 0, prefix.len() as u32);
        let result = client.request_raw(
            "textDocument/completion",
            json!({ "textDocument": { "uri": complete_url }, "position": position }),
        );
        let items = result["items"].as_array().unwrap();
        let found = items.iter().filter(|item| item["label"] == class).count();
        assert_eq!(found, 1, "{class}: {result}");
    }

    let renamed = client.request_raw(
        "textDocument/rename",
        json!({ "textDocument": { "uri": url }, "position": position_of(user, "good", 0, 0), "newName": "better" }),
    );
    let mut files: Vec<&String> = renamed["changes"].as_object().unwrap().keys().collect();
    files.sort();
    assert_eq!(files, [url.as_str(), own_url.as_str()]);
    let id = client.send_request(
        "textDocument/rename",
        json!({ "textDocument": { "uri": url }, "position": position_of(user, "DepThing", 0, 0), "newName": "Better" }),
    );
    assert!(client.wait_response(&id).error.is_some());

    let class_path = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": url, "scope": "runtime" }),
    );
    let class_path = class_path["classPaths"].to_string();
    assert!(class_path.contains("api.jar"), "{class_path}");
    assert!(!class_path.contains("all.jar"), "{class_path}");

    // The editor gives another module the same jar as an ordinary library
    client.request_raw(
        "java-analyzer/replaceLibraries",
        json!({ "projects": [{
            "uri": Url::from_file_path(project.path("other")).unwrap(),
            "libraries": [{ "path": project.path("lib/build/libs/all.jar") }],
        }] }),
    );
    wait_error_codes(&mut client, &other_url, &[]);
    wait_error_codes(&mut client, &url, &[]);
    client.shutdown();
}

/// A module that does not compile against a repackaged jar works as if the jar did not exist: the
/// member type that `Client` inherits is not the one of the old `Client` in the jar, and a class in the
/// jar that implements an interface with the name of ours does not keep us from renaming its method.
#[test]
fn repackaged_jar_does_not_affect_other_modules() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let api = "package own;\npublic interface CoreApi { int value(); }\n";
    let user = "package app;\nimport api.Client;\nclass Use {\n    Client.Options options;\n    int a = options.latest();\n    int b(own.CoreApi core) { return core.value(); }\n}\n";
    let options = "package app;\npublic class Base { public static class Options { public int latest() { return 1; } } }\n";
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", ""),
        ("app/src/own/CoreApi.java", api),
        ("app/src/app/Base.java", options),
        ("app/src/app/Use.java", user),
        ("old/src/old/Old.java", "package old; class Old { }\n"),
    ]);
    let (public, interface) = (0x0021, 0x0601);
    write_jar(
        &project.path("old/build/old.jar"),
        &[
            ("api/Client.class", class_bytes("api/Client")),
            (
                "api/Client$Options.class",
                class_bytes("api/Client$Options"),
            ),
            (
                "own/CoreApi.class",
                class_bytes_full(
                    "own/CoreApi",
                    interface,
                    "java/lang/Object",
                    &[],
                    Some(("value", "()I", 0x0401)),
                ),
            ),
            (
                "shaded/Impl.class",
                class_bytes_full(
                    "shaded/Impl",
                    public,
                    "java/lang/Object",
                    &["own/CoreApi"],
                    Some(("value", "()I", 0x0001)),
                ),
            ),
        ],
    );
    write_jar(
        &project.path("libs/client.jar"),
        &[(
            "api/Client.class",
            class_bytes_full("api/Client", public, "app/Base", &[], None),
        )],
    );
    let mut client = start_with_gradle_model(
        &project,
        &[
            ("app", &["libs/client.jar"]),
            ("old", &["old/build/old.jar"]),
        ],
    );
    let url = project.url("app/src/app/Use.java");
    client.open(&url, user);
    client.wait_server_request("workspace/semanticTokens/refresh");
    wait_error_codes(&mut client, &url, &[]);
    let mut edits = |name: &str| {
        let renamed = client.request_raw(
            "textDocument/rename",
            json!({ "textDocument": { "uri": url }, "position": position_of(user, name, 0, 0), "newName": "Renamed" }),
        );
        let files = renamed["changes"].as_object().unwrap().values();
        files
            .map(|edits| edits.as_array().unwrap().len())
            .sum::<usize>()
    };
    assert_eq!(edits("Options"), 2);
    assert_eq!(edits("latest"), 2);
    assert_eq!(edits("value"), 2);
    client.shutdown();
}

const LIBRARY_USER: &str = "import api.Same;\nclass User { int id = Same.id(); }\n";
const MODULE_WITHOUT_LIBRARIES: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";

/// A project whose `src/User.java` uses a class of a jar, and the file that shows the source of the class.
fn project_with_library_file() -> (TempProject, Url, String) {
    let config = format!("{MODULE_WITHOUT_LIBRARIES}classpath = [\"lib/same.jar\"]\n");
    let project = TempProject::new(&[
        ("java-analyzer.toml", config.as_str()),
        ("src/User.java", LIBRARY_USER),
    ]);
    let class = class_bytes_with_static_method("api/Same", "id", "()I");
    write_jar(&project.path("lib/same.jar"), &[("api/Same.class", class)]);
    let mut client = start_for_library_file(&project);
    let user = project.url("src/User.java");
    client.open(&user, LIBRARY_USER);
    let found = wait_definition(&mut client, &user, LIBRARY_USER, "Same", |result| {
        !definition_is_empty(result)
    });
    let library = definition_uri(&found);
    let text = std::fs::read_to_string(library.to_file_path().unwrap()).unwrap();
    client.shutdown();
    (project, library, text)
}

fn start_for_library_file(project: &TempProject) -> Client {
    Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    )
}

/// The number of errors in `user`, whether its `Same` has a hover, and the lines of `user` where the
/// declaration in the library file finds usages.
fn library_use(
    client: &mut Client,
    user: &Url,
    library: &Url,
    text: &str,
) -> (usize, bool, Vec<u64>) {
    let document = json!({ "uri": user });
    let errors = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": document }),
    );
    let at = position_of(LIBRARY_USER, "Same", 1, 1);
    let hover = client.request_raw(
        "textDocument/hover",
        json!({ "textDocument": document, "position": at }),
    );
    let usages = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": library },
            "position": position_of(text, "class Same", 0, 7),
            "context": { "includeDeclaration": false },
        }),
    );
    let mut lines: Vec<u64> = usages
        .as_array()
        .into_iter()
        .flatten()
        .filter(|usage| usage["uri"] == json!(user))
        .map(|usage| usage["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    lines.sort();
    (
        errors["items"].as_array().unwrap().len(),
        !hover.is_null(),
        lines,
    )
}

/// A tab with the source of a library stays open when the library leaves the class path: its classes
/// are as unresolved in the project as without the tab. Only a build file that can be read says so.
#[test]
fn open_library_file_does_not_hide_a_removed_library() {
    let (project, library, text) = project_with_library_file();
    let user = project.url("src/User.java");
    let config = project.path("java-analyzer.toml");
    // The import still leads to the open file by its full name
    let without_library = (2, false, vec![0]);
    let as_open = (0, true, vec![0, 1]);

    std::fs::write(&config, MODULE_WITHOUT_LIBRARIES).unwrap();
    let mut client = start_for_library_file(&project);
    client.open(&user, LIBRARY_USER);
    client.open(&library, &text);
    for (text_of_config, expected) in [
        (MODULE_WITHOUT_LIBRARIES, &without_library),
        ("[[module", &as_open),
        (MODULE_WITHOUT_LIBRARIES, &without_library),
    ] {
        std::fs::write(&config, text_of_config).unwrap();
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": project.url("java-analyzer.toml"), "type": 2 }] }),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let found = library_use(&mut client, &user, &library, &text);
            if found == *expected {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "found {found:?}, expected {expected:?}: {text_of_config}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    client.shutdown();
}

/// The class path has the outer class but not the nested one that the open file declares: the import of its
/// members stays as it is, and the other names of the file are still checked.
#[test]
fn nested_class_of_open_library_file_leaves_other_names_checked() {
    let (project, library, text) = project_with_library_file();
    let user = "import static api.Same.State.*;\nclass User { Object on = ON; Missing missing; }\n";
    let mut client = start_for_library_file(&project);
    client.open(&project.url("src/User.java"), user);
    let end = text.rfind('}').unwrap();
    let with_nested = format!("{}public enum State {{ ON }}\n}}\n", &text[..end]);
    client.open(&library, &with_nested);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": project.url("src/User.java") } }),
    );
    let errors = report["items"].as_array().unwrap().iter();
    let errors: Vec<_> = errors
        .filter(|d| d["severity"] == 1)
        .map(|d| &d["message"])
        .collect();
    assert_eq!(errors, ["Cannot resolve type `Missing`"]);
    client.shutdown();
}

/// Without a build file that can be read, nothing says what the class path is: a file finds the class of
/// an open library file, and is found from there.
#[test]
fn open_library_file_is_visible_without_a_build() {
    let (project, library, text) = project_with_library_file();
    std::fs::write(project.path("java-analyzer.toml"), "[[module").unwrap();
    let no_build = TempProject::new(&[("src/User.java", LIBRARY_USER)]);
    let loose = TempProject::new(&[("User.java", LIBRARY_USER)]);
    for (root, user) in [
        (&project, project.url("src/User.java")),
        (&no_build, no_build.url("src/User.java")),
        (&project, loose.url("User.java")),
    ] {
        for library_first in [true, false] {
            let mut client = start_for_library_file(root);
            let mut tabs = [(&library, text.as_str()), (&user, LIBRARY_USER)];
            if !library_first {
                tabs.reverse();
            }
            for (url, text) in tabs {
                client.open(url, text);
            }
            client.wait_server_request("workspace/semanticTokens/refresh");
            let found = library_use(&mut client, &user, &library, &text);
            assert_eq!(
                found,
                (0, true, vec![0, 1]),
                "{user}, library first: {library_first}"
            );
            client.shutdown();
        }
    }
}

/// Simple names follow javac, which has the jar on the class path: a class of the package goes before
/// one from an on-demand import, and two on-demand imports of the same name are ambiguous.
#[test]
fn simple_names_with_a_repackaged_jar() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let same = "package app;\nimport other.*;\nclass Same { int a = X.jar(); }\n";
    let clash = "package client;\nimport other.*;\nimport more.*;\nclass Clash { X x; }\n";
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", ""),
        ("app/src/app/Same.java", same),
        ("app/src/client/Clash.java", clash),
    ]);
    let x = |class: &str, name: &str| class_bytes_with_static_method(class, name, "()I");
    write_jar(
        &project.path("app/build/repackaged.jar"),
        &[
            ("app/X.class", x("app/X", "jar")),
            ("more/X.class", x("more/X", "more")),
        ],
    );
    write_jar(
        &project.path("libs/other.jar"),
        &[("other/X.class", x("other/X", "lib"))],
    );
    let mut client = start_with_gradle_model(
        &project,
        &[("app", &["libs/other.jar", "app/build/repackaged.jar"])],
    );
    let same_url = project.url("app/src/app/Same.java");
    let clash_url = project.url("app/src/client/Clash.java");
    client.open(&same_url, same);
    client.open(&clash_url, clash);
    client.wait_server_request("workspace/semanticTokens/refresh");
    wait_error_codes(&mut client, &same_url, &[]);
    wait_error_codes(&mut client, &clash_url, &["unresolved-type"]);
    client.shutdown();
}

/// Builds write the jars with only classes of the modules again and again: they are not watched.
#[test]
fn watched_archives_are_on_the_class_path_or_unfinished() {
    let container = classfile::JarContainer::new(PathBuf::from("/repackaged.jar"));
    let class_path = classfile::ClassPath::build(vec![std::sync::Arc::new(container)]);
    let project = TempProject::new(&[("half.jar", "PK")]);
    let (own, half) = (project.path("own.jar"), project.path("half.jar"));
    write_jar(&own, &[("own/A.class", class_bytes("own/A"))]);
    let stamp = classfile::FileStamp::new(&std::fs::metadata(&half).unwrap());
    let stamps = [
        (PathBuf::from("/repackaged.jar"), stamp),
        (own, stamp),
        (half.clone(), stamp),
        (PathBuf::from("/missing.jar"), None),
    ];
    let class_paths = base_db::ClassPaths::single(class_path);
    let watched = crate::global_state::watched_archives(stamps.into_iter().collect(), &class_paths);
    let watched: std::collections::BTreeSet<PathBuf> = watched.into_keys().collect();
    let expected = [
        PathBuf::from("/repackaged.jar"),
        half,
        PathBuf::from("/missing.jar"),
    ];
    assert_eq!(watched, expected.into());
}

/// Without a new import or a client event: a repackaged jar that did not exist yet, one that is
/// rebuilt, and one that a clean build deletes for a while.
#[test]
fn rebuilt_repackaged_jar_is_read_again() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let user = "package app;\nclass Use { shaded.Dep dep; shaded.Added added; }\n";
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", ""),
        ("app/src/app/Use.java", user),
    ]);
    let mut client = start_with_gradle_model(&project, &[("app", &["app/build/all.jar"])]);
    let url = project.url("app/src/app/Use.java");
    client.open(&url, user);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let missing = |client: &mut Client, expected: usize| {
        for () in polling() {
            let params = json!({ "textDocument": { "uri": url } });
            let report = client.request_raw("textDocument/diagnostic", params);
            let items = report["items"].as_array().unwrap();
            if items.iter().filter(|d| d["severity"] == 1).count() == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the errors never became {expected}");
    };
    missing(&mut client, 2);
    let jar = project.path("app/build/all.jar");
    let dep = ("shaded/Dep.class", class_bytes("shaded/Dep"));
    let added = ("shaded/Added.class", class_bytes("shaded/Added"));
    write_jar(&jar, std::slice::from_ref(&dep));
    missing(&mut client, 1);
    write_jar(&jar, &[dep.clone(), added.clone()]);
    missing(&mut client, 0);
    std::fs::remove_file(&jar).unwrap();
    missing(&mut client, 2);
    write_jar(&jar, &[dep, added]);
    missing(&mut client, 0);
    client.shutdown();
}

/// The jar of a Maven module holds a class of the module, one that was deleted since, a relocated
/// library, and a library that the module declares optional: one class as it was, one rewritten. Then
/// the jar is half written, rebuilt with less in it, and deleted.
#[test]
fn classes_a_maven_module_packages() {
    let Some(_) = std::env::var_os("JAVA_HOME") else {
        return;
    };
    // The local repository is one for the whole process
    const CHILD: &str = "JAVA_ANALYZER_TEST_PACKAGED_JAR";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::classes_a_maven_module_packages",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }
    let pom = |artifact: &str, rest: &str| {
        format!("<project><modelVersion>4.0.0</modelVersion><groupId>com.example</groupId><artifactId>{artifact}</artifactId><version>1.0</version>{rest}</project>")
    };
    let dependency = |artifact: &str, rest: &str| {
        format!("<dependencies><dependency><groupId>com.example</groupId><artifactId>{artifact}</artifactId><version>1.0</version>{rest}</dependency></dependencies>")
    };
    let modules =
        "<packaging>pom</packaging><modules><module>lib</module><module>patch</module><module>app</module></modules>";
    let optional = dependency("dep", "<optional>true</optional>")
        + &dependency("whole", "<scope>runtime</scope>");
    let optional = optional.replace("</dependencies><dependencies>", "");
    let user = "package app;\nclass Use {\n    int a = lib.Own.own();\n    int b = moved.Dep.dep();\n    int c = orig.Same.same();\n    int d = orig.Changed.after();\n    lib.Gone e;\n    int f = whole.One.one();\n}\n";
    let own = "package lib;\npublic class Own { public static int own() { return 1; } }\n";
    // Not a dependency of the module that uses the jar, nor of the one that packages it
    let patch = "package orig;\npublic class Changed { public static int after() { return 1; } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", "[maven]\nlocal_repository = \"m2\"\n"),
        ("pom.xml", &pom("root", modules)),
        ("lib/pom.xml", &pom("lib", &optional)),
        ("patch/pom.xml", &pom("patch", "")),
        ("patch/src/main/java/orig/Changed.java", patch),
        (
            "patch/src/main/java/moved/Dep.java",
            "package moved;\npublic class Dep {}\n",
        ),
        ("app/pom.xml", &pom("app", &dependency("lib", ""))),
        ("m2/com/example/dep/1.0/dep-1.0.pom", &pom("dep", "")),
        ("m2/com/example/whole/1.0/whole-1.0.pom", &pom("whole", "")),
        ("lib/src/main/java/lib/Own.java", own),
        ("app/src/main/java/app/Use.java", user),
    ]);
    let method = |class: &str, name: &str| class_bytes_with_static_method(class, name, "()I");
    write_jar(
        &project.path("m2/com/example/dep/1.0/dep-1.0.jar"),
        &[
            ("orig/Same.class", method("orig/Same", "same")),
            ("orig/Changed.class", method("orig/Changed", "before")),
        ],
    );
    let whole = ("whole/One.class", method("whole/One", "one"));
    write_jar(
        &project.path("m2/com/example/whole/1.0/whole-1.0.jar"),
        std::slice::from_ref(&whole),
    );
    let jar = project.path("lib/target/lib-1.0.jar");
    let moved = ("moved/Dep.class", method("moved/Dep", "dep"));
    let packaged = [
        ("lib/Own.class", method("lib/Own", "old")),
        ("lib/Gone.class", class_bytes("lib/Gone")),
        ("orig/Same.class", method("orig/Same", "same")),
        ("orig/Changed.class", method("orig/Changed", "after")),
        moved,
        whole,
    ];
    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "semanticTokens": { "refreshSupport": true } },
        }),
        json!({ "downloadSources": false, "maven": { "useCli": false } }),
    );
    let url = project.url("app/src/main/java/app/Use.java");
    client.open(&url, user);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let gone = "Cannot resolve type `lib.Gone`";
    let missing = [
        "Cannot resolve symbol `moved.Dep`",
        "Cannot resolve symbol `orig.Same`",
        "Cannot resolve symbol `orig.Changed`",
        gone,
        "Cannot resolve symbol `whole.One`",
    ];
    let wait = |client: &mut Client, expected: &[&str]| {
        let mut last = Value::Null;
        for () in polling() {
            last = client.request_raw(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": url } }),
            );
            let items = last["items"].as_array().unwrap();
            let errors = items.iter().filter(|d| d["severity"] == 1);
            let errors: Vec<&str> = errors.filter_map(|d| d["message"].as_str()).collect();
            if errors == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("expected {expected:?}: {last}");
    };
    wait(&mut client, &missing);
    write_jar(&jar, &packaged);
    wait(&mut client, &[gone]);

    let own_url = project.url("lib/src/main/java/lib/Own.java");
    assert_eq!(definition_target(&mut client, &url, user, "Own"), own_url);
    let moved = definition_target(&mut client, &url, user, "Dep");
    let moved = std::fs::read_to_string(moved.to_file_path().unwrap()).unwrap();
    assert!(moved.contains("class Dep"), "{moved}");

    let whole = std::fs::read(&jar).unwrap();
    std::fs::write(&jar, &whole[..whole.len() / 2]).unwrap();
    wait(&mut client, &missing);
    std::fs::write(&jar, &whole).unwrap();
    wait(&mut client, &[gone]);
    write_jar(&jar, &packaged[..3]);
    // Only the class that is still in the jar, not the rest of its library
    wait(&mut client, &[missing[0], missing[2], gone, missing[4]]);
    std::fs::remove_file(&jar).unwrap();
    wait(&mut client, &missing);
    client.shutdown();
}

/// 依赖 jar 里带着 JDK 的类（`xml-apis` 里旧版的 `org.w3c.dom`、打进 jar 的 `java.util`）：
/// 和 javac 一样用 JDK 的那一份，jar 里的遮不住它。
#[test]
fn jdk_classes_win_over_copies_in_dependency_jars() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/old-apis.jar\"]\n";
    let caller = "package app;\n\nimport java.util.ArrayList;\nimport java.util.List;\nimport org.w3c.dom.Node;\n\nclass Caller {\n    long run(Node node) {\n        List<String> names = new ArrayList<>();\n        names.forEach(n -> {});\n        return names.stream().count() + node.getTextContent().length();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Caller.java", caller),
    ]);
    write_jar(
        &project.path("lib/old-apis.jar"),
        &[
            ("java/util/List.class", class_bytes("java/util/List")),
            ("org/w3c/dom/Node.class", class_bytes("org/w3c/dom/Node")),
        ],
    );
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "semanticTokens": { "refreshSupport": true } },
    });
    let mut client = Client::start_with_options(
        &project.root,
        capabilities,
        json!({ "downloadSources": false }),
    );
    let caller_url = project.url("app/src/app/Caller.java");
    client.open(&caller_url, caller);
    client.wait_server_request("workspace/semanticTokens/refresh");
    // 没有 JDK 时不报语义诊断（同 `wait_pulled_unresolved`）
    if std::env::var_os("JAVA_HOME").is_none() {
        client.shutdown();
        return;
    }
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": caller_url } }),
    );
    let errors: Vec<_> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == 1)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    client.shutdown();
}

/// jar 里放错路径的类（插件 jar 的子目录里另一个版本的 `p.C`）编译器读不到：排在前面也不能代替
/// 后面的 jar 里的那一份。
#[test]
fn misplaced_classes_do_not_hide_the_one_the_compiler_reads() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/plugin.jar\", \"../lib/real.jar\"]\n";
    let caller = "package app;\n\nclass Caller {\n    Throwable cause(p.C c) {\n        return c;\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Caller.java", caller),
    ]);
    write_jar(
        &project.path("lib/plugin.jar"),
        &[("plugin/p/C.class", class_bytes("p/C"))],
    );
    let real = class_bytes_full("p/C", 0x21, "java/lang/RuntimeException", &[], None);
    write_jar(&project.path("lib/real.jar"), &[("p/C.class", real)]);
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "semanticTokens": { "refreshSupport": true } },
    });
    let mut client = Client::start_with_options(
        &project.root,
        capabilities,
        json!({ "downloadSources": false }),
    );
    let url = project.url("app/src/app/Caller.java");
    client.open(&url, caller);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    let items = report["items"].as_array().unwrap();
    let errors: Vec<_> = items.iter().filter(|d| d["severity"] == 1).collect();
    assert!(errors.is_empty(), "{errors:?}");
    client.shutdown();
}

/// 依赖的 jar 换成工作区里另一个版本的工程后，单类型 import 指向 jar 里才有的顶层类时不报；
/// 别的写法和 javac 拒绝的写法照常报。
#[test]
fn imports_of_classes_only_the_replaced_jar_has() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        eprintln!("skipped: JAVA_HOME is not set");
        return;
    };
    // 本地仓库的位置整个进程共用，同时运行的别的测试载入工程时会改掉它：在单独的进程里跑
    const CHILD: &str = "JAVA_ANALYZER_TEST_REPLACED_JARS";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::imports_of_classes_only_the_replaced_jar_has",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }
    let dependency = |artifact: &str, version: &str, rest: &str| {
        format!("<dependency><groupId>com.example</groupId><artifactId>{artifact}</artifactId><version>{version}</version>{rest}</dependency>")
    };
    let pom = |artifact: &str, version: &str, dependencies: &[String]| {
        format!("<project><modelVersion>4.0.0</modelVersion><groupId>com.example</groupId><artifactId>{artifact}</artifactId><version>{version}</version><properties><maven.compiler.release>17</maven.compiler.release></properties><dependencies>{}</dependencies></project>", dependencies.concat())
    };
    // （jar 的路径，源码）：安装在本地仓库里的版本
    let installed = [
        ("common/1.0/common-1.0", "p/Outer", "package p; public class Outer { public class Inner {} public static class Valid { public static class Deep {} } private static class Secret {} }"),
        ("common/1.0/common-1.0", "p/Lib", "package p; public class Lib { private static final int KEY = 1; static final int NUMBER = 2; protected static final int PROT = 3; private static void hidden() {} static void func() {} protected static void run() {} private static class Secret {} static class Local {} protected static class Protected {} }"),
        ("common/1.0/common-1.0", "q/Base", "package q; public class Base { public static class Kid {} }"),
        ("common/1.0/common-1.0", "q/Both", "package q; public class Both extends Base { public class Inner {} }"),
        ("common/1.0/common-1.0", "t/Old", "package t; public class Old { public static final int N = 1; public static void run() {} public class Inner {} }"),
        ("common/1.0/common-1.0-tests", "x/TestOnly", "package x; public class TestOnly {}"),
        ("common/1.0/common-1.0-tests", "p/Outer", "package p; public class Outer { public static class OnlyInTests {} }"),
        ("common/1.1/common-1.1", "y/NewerOnly", "package y; public class NewerOnly {}"),
        ("common/1.1/common-1.1", "p/Outer", "package p; public class Outer { public static class OnlyInNewer {} }"),
        ("same/1.0/same-1.0", "z/Deleted", "package z; public class Deleted {}"),
        ("same/1.0/same-1.0", "z/Moved", "package z; public class Moved { public static final int N = 1; public static void run() {} public class Inner {} }"),
        ("copy/1.0/copy-1.0", "d/Late", "package d; public class Late {}"),
        ("foo/1.0/foo-1.0", "r/Twice", "package r; public class Twice {}"),
        ("bar/1.0/bar-1.0", "r/Twice", "package r; class Twice {}"),
        ("named/1.0/named-1.0", "module-info", "module named { exports n; exports n.friends to java.base; }"),
        ("named/1.0/named-1.0", "n/Open", "package n; public class Open { public static final int N = 1; }"),
        ("named/1.0/named-1.0", "n/friends/Friend", "package n.friends; public class Friend {}"),
    ];
    // （文件，源码，应该报的错误）
    let cases: &[(&str, &str, &[&str])] = &[
        // javac 接受，不报
        ("app/src/main/java/a/Uses.java", "package a; import t.Old; class Uses { Old f; int n = Old.N; Class<?> c = Old.class; Runnable r = Old::run; Object o() { Old.run(); return new Old(); } }", &[]),
        ("app/src/main/java/a/FullName.java", "package a; class FullName { t.Old f = new t.Old(); int n = t.Old.N; Object o = t.Old.class; Runnable r = t.Old::run; void m() { t.Old.run(); } }", &[]),
        ("app/src/main/java/a/InAnnotation.java", "package a; @interface InAnnotation { Class<?> c(); } @InAnnotation(c = t.Old.class) class Annotated {}", &[]),
        // 版本相同，类搬到了工作区的另一个模块
        ("app/src/main/java/a/Moved1.java", "package a; import z.Moved; class Moved1 { Moved f; int n = Moved.N; Class<?> c = Moved.class; Runnable r = Moved::run; }", &[]),
        ("app/src/main/java/a/Moved2.java", "package a; class Moved2 { z.Moved f = new z.Moved(); int n = z.Moved.N; Object o = z.Moved.class; Runnable r = z.Moved::run; }", &[]),
        ("app/src/main/java/a/Clash.java", "package a; class Clash { q.w.D f; }", &[]),
        // 同一个坐标开着两份，换掉 jar 的那份没有这个类
        ("app/src/main/java/a/TwoCopies.java", "package a; import d.Late; class TwoCopies { Late f; Object o = d.Late.class; }", &[]),
        ("app/src/main/java/r/SamePackage.java", "package r; import r.Twice; class SamePackage { Twice f; }", &[]),
        ("app/src/test/java/a/InTests.java", "package a; import x.TestOnly; class InTests { TestOnly f; }", &[]),
        ("aaa/src/main/java/k/PublicFirst.java", "package k; import r.Twice; class PublicFirst { Twice f; }", &[]),
        // javac 接受，但这些写法不处理，照常报
        ("app/src/main/java/a/Star.java", "package a; import t.*; class Star { Old f; }", &["Cannot resolve import `t`", "Cannot resolve type `Old`"]),
        ("app/src/main/java/a/MovedStatic.java", "package a; import static z.Moved.N; class MovedStatic { int n = N; }", &["Cannot resolve import `z.Moved.N`"]),
        ("app/src/main/java/a/Nested.java", "package a; import p.Outer.Valid; class Nested { Valid f; Class<?> c = Valid.class; }", &[]),
        ("app/src/main/java/a/NestedDeep.java", "package a; import p.Outer.Valid.Deep; class NestedDeep { Deep f; }", &[]),
        ("app/src/main/java/a/NestedInner.java", "package a; import p.Outer.Inner; class NestedInner { Inner f; }", &[]),
        ("app/src/main/java/a/Static.java", "package a; import static t.Old.N; class Static { int n = N; }", &[]),
        ("app/src/main/java/a/StaticMethod.java", "package a; import static t.Old.run; class StaticMethod { void m() { run(); } }", &[]),
        ("app/src/main/java/a/StaticType.java", "package a; import static p.Outer.Valid; class StaticType { Valid f; Class<?> c = Valid.class; }", &[]),
        ("app/src/main/java/a/StaticDeep.java", "package a; import static p.Outer.Valid.Deep; class StaticDeep { Deep f; }", &[]),
        ("app/src/main/java/p/PackageAccess.java", "package p; import static p.Lib.NUMBER; import static p.Lib.func; import p.Lib.Local; class PackageAccess { int n = NUMBER; Local f; void m() { func(); } }", &[]),
        ("app/src/main/java/a/MissingNested.java", "package a; import p.Outer.Missing; class MissingNested {}", &["Cannot resolve import `p.Outer.Missing`"]),
        ("app/src/main/java/a/PrivateNested.java", "package a; import p.Outer.Secret; class PrivateNested {}", &["Cannot resolve import `p.Outer.Secret`"]),
        ("app/src/main/java/a/StaticNonStatic.java", "package a; import static p.Outer.Inner; class StaticNonStatic {}", &["Cannot resolve import `p.Outer.Inner`"]),
        ("app/src/main/java/a/StaticMissing.java", "package a; import static t.Old.MISSING; class StaticMissing {}", &["Cannot resolve import `t.Old.MISSING`"]),
        ("app/src/main/java/a/StaticValueAsType.java", "package a; import static t.Old.N; class StaticValueAsType { N f; }", &["Cannot resolve type `N`"]),
        ("app/src/main/java/a/StaticOtherVersion.java", "package a; import static p.Outer.OnlyInNewer; class StaticOtherVersion {}", &["Cannot resolve import `p.Outer.OnlyInNewer`"]),
        ("app/src/main/java/a/StaticTestJar.java", "package a; import static p.Outer.OnlyInTests; class StaticTestJar {}", &["Cannot resolve import `p.Outer.OnlyInTests`"]),
        ("app/src/main/java/a/StaticNested.java", "package a; import static p.Outer.*; class StaticNested { Valid f; }", &["Cannot resolve import `p.Outer`", "Cannot resolve type `Valid`"]),
        // 版本相同：工作区的源码比装好的 jar 新，类已经删掉了
        ("app/src/main/java/a/SameVersion.java", "package a; import z.Deleted; class SameVersion { Deleted f; }", &["Cannot resolve import `z.Deleted`"]),
        ("app/src/main/java/a/SameVersionFull.java", "package a; class SameVersionFull { Object o = z.Deleted.class; }", &["Cannot resolve symbol `z.Deleted`"]),
        // javac 拒绝
        ("app/src/main/java/a/Value.java", "package a; import t.Old; class Value { Object f = Old; Object g() { return Old.new Inner(); } }", &["Cannot resolve symbol `Old`", "Cannot resolve symbol `Old`"]),
        ("app/src/main/java/a/FullValue.java", "package a; class FullValue { Object f = t.Old; Object g() { return t.Old.new Inner(); } }", &["Cannot resolve symbol `t.Old`", "Cannot resolve symbol `t.Old`"]),
        ("app/src/main/java/a/FullOther.java", "package a; class FullOther { Object a = y.NewerOnly.class; Object b = x.TestOnly.class; Object c = r.Twice.class; }", &["Cannot resolve symbol `y.NewerOnly`", "Cannot resolve symbol `x.TestOnly`", "Cannot resolve symbol `r.Twice`"]),
        ("client/src/main/java/c/NoDependency.java", "package c; import z.Moved; class NoDependency { Object o = z.Moved.class; }", &["Cannot resolve import `z.Moved`", "Cannot resolve symbol `z.Moved`"]),
        ("app/src/main/java/a/OtherProject.java", "package a; import y.NewerOnly; class OtherProject { NewerOnly f; }", &["Cannot resolve import `y.NewerOnly`"]),
        ("app/src/main/java/a/TestScope.java", "package a; import x.TestOnly; class TestScope { TestOnly f; }", &["Cannot resolve import `x.TestOnly`"]),
        ("unread/src/test/java/u/UnreadTest.java", "package u; import n.Open; class UnreadTest { Open f; }", &["Cannot resolve import `n.Open`"]),
        ("twin/src/main/java/w/Twin.java", "package w; import n.Open; class Twin { Open f; }", &["Cannot resolve import `n.Open`"]),
        ("app/src/main/java/a/Typo.java", "package a; import p.*; class Typo { Outer.Missing f; }", &["Cannot resolve type `Outer.Missing`"]),
        ("app/src/main/java/a/Secret.java", "package a; import p.*; class Secret { Outer.Secret f; }", &["Cannot resolve type `Outer.Secret`"]),
        ("app/src/main/java/a/OtherVersion.java", "package a; import p.Outer.OnlyInNewer; class OtherVersion { OnlyInNewer f; }", &["Cannot resolve import `p.Outer.OnlyInNewer`"]),
        ("app/src/main/java/a/TestJar.java", "package a; import p.Outer.OnlyInTests; class TestJar { OnlyInTests f; }", &["Cannot resolve import `p.Outer.OnlyInTests`"]),
        ("app/src/main/java/a/StaticAccess.java", "package a; import static p.Lib.KEY; import static p.Lib.NUMBER; import static p.Lib.PROT; import static p.Lib.hidden; import static p.Lib.func; import static p.Lib.run; import static p.Lib.Secret; import static p.Lib.Local; import static p.Lib.Protected; class StaticAccess {}", &["Cannot resolve import `p.Lib.KEY`", "Cannot resolve import `p.Lib.NUMBER`", "Cannot resolve import `p.Lib.PROT`", "Cannot resolve import `p.Lib.hidden`", "Cannot resolve import `p.Lib.func`", "Cannot resolve import `p.Lib.run`", "Cannot resolve import `p.Lib.Secret`", "Cannot resolve import `p.Lib.Local`", "Cannot resolve import `p.Lib.Protected`"]),
        ("app/src/main/java/a/InnerStaticStar.java", "package a; import static q.Both.*; class InnerStaticStar { Inner f; }", &["Cannot resolve type `Inner`"]),
        ("app/src/main/java/a/InheritedStar.java", "package a; import q.Both.*; class InheritedStar { Kid f; }", &["Cannot resolve type `Kid`"]),
        ("app/src/main/java/a/FirstJar.java", "package a; import r.Twice; class FirstJar { Twice f; }", &["Cannot resolve import `r.Twice`"]),
        ("app/src/main/java/a/NoInstance.java", "package a; import p.*; class NoInstance { Object f() { return Outer.new Inner(); } }", &["Cannot resolve symbol `Outer`"]),
        ("unread/src/main/java/u/Unread.java", "package u; import n.Open; import static n.Open.N; class Unread { Open f; int n = N; }", &["Cannot resolve import `n.Open`", "Cannot resolve import `n.Open.N`"]),
        ("reads/src/main/java/s/Unexported.java", "package s; import n.friends.Friend; class Unexported { Friend f; }", &["Cannot resolve import `n.friends.Friend`"]),
    ];
    let mut files: Vec<(String, String)> = vec![];
    let common = dependency("common", "1.0", "");
    let tests_jar = dependency(
        "common",
        "1.0",
        "<classifier>tests</classifier><scope>test</scope>",
    );
    let foo = dependency("foo", "1.0", "");
    let bar = dependency("bar", "1.0", "");
    let named = dependency("named", "1.0", "");
    for (artifact, version, dependencies) in [
        // 先载入、依赖顺序和 app 相反
        ("aaa", "1.0", vec![foo.clone(), bar.clone()]),
        (
            "app",
            "1.0",
            vec![
                common,
                tests_jar,
                bar,
                foo,
                dependency("same", "1.0", ""),
                dependency("copy", "1.0", ""),
            ],
        ),
        ("client", "1.0", vec![dependency("common", "1.1", "")]),
        ("unread", "1.0", vec![named.clone()]),
        ("twin", "1.0", vec![named.clone()]),
        ("same", "1.0", vec![]),
        ("copy", "1.0", vec![]),
        ("reads", "1.0", vec![named]),
        ("common", "2.0", vec![]),
        ("foo", "2.0", vec![]),
        ("bar", "2.0", vec![]),
        ("named", "2.0", vec![]),
    ] {
        files.push((
            format!("{artifact}/java-analyzer.toml"),
            "[maven]\nlocal_repository = \"../m2\"\n".to_owned(),
        ));
        files.push((
            format!("{artifact}/pom.xml"),
            pom(artifact, version, &dependencies),
        ));
        files.push((
            format!("{artifact}/src/main/java/kept/{artifact}/Kept.java"),
            format!("package kept.{artifact};\n\npublic class Kept {{}}\n"),
        ));
    }
    files.push(("copy2/pom.xml".to_owned(), pom("copy", "1.0", &[])));
    for (path, text) in [
        (
            "copy2/java-analyzer.toml",
            "[maven]\nlocal_repository = \"../m2\"\n",
        ),
        (
            "copy2/src/main/java/d/Late.java",
            "package d; public class Late {}",
        ),
        (
            "common/src/main/java/p/Kept.java",
            "package p; public class Kept {}",
        ),
        (
            "aaa/src/main/java/z/Moved.java",
            "package z; public class Moved {}",
        ),
        (
            "aaa/src/main/java/q/w/D.java",
            "package q.w; public class D {}",
        ),
        (
            "client/src/main/java/q/w.java",
            "package q; public class w { public static class D {} }",
        ),
        (
            "common/src/main/java/q/Both.java",
            "package q; public class Both {}",
        ),
        ("unread/src/main/java/module-info.java", "module unread {}"),
        // 和 unread 声明同名的模块
        ("twin/src/main/java/module-info.java", "module unread {}"),
        (
            "reads/src/main/java/module-info.java",
            "module reads { requires named; }",
        ),
    ] {
        files.push((path.to_owned(), text.to_owned()));
    }
    for (artifact, version) in [
        ("common", "1.0"),
        ("common", "1.1"),
        ("same", "1.0"),
        ("copy", "1.0"),
        ("foo", "1.0"),
        ("bar", "1.0"),
        ("named", "1.0"),
    ] {
        files.push((
            format!("m2/com/example/{artifact}/{version}/{artifact}-{version}.pom"),
            pom(artifact, version, &[]),
        ));
    }
    files.extend(
        cases
            .iter()
            .map(|(path, text, _)| (path.to_string(), text.to_string())),
    );
    files.extend(
        installed
            .iter()
            .map(|(jar, class, text)| (format!("build/{jar}/{class}.java"), text.to_string())),
    );
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let project = TempProject::new(&files);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let mut jars: Vec<&str> = installed.iter().map(|(jar, ..)| *jar).collect();
    jars.dedup();
    for jar in jars {
        let build = project.path(&format!("build/{jar}"));
        let sources = installed.iter().filter(|(of, ..)| *of == jar);
        let status = std::process::Command::new(&javac)
            .current_dir(&build)
            .args(["-d", "classes"])
            .args(sources.map(|(_, class, _)| format!("{class}.java")))
            .status()
            .unwrap();
        assert!(status.success());
        let mut entries = vec![];
        let mut dirs = vec![build.join("classes")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let name = path.strip_prefix(build.join("classes")).unwrap();
                    let name = name.to_str().unwrap().replace('\\', "/");
                    entries.push((name, std::fs::read(&path).unwrap()));
                }
            }
        }
        let entries: Vec<(&str, Vec<u8>)> = entries
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.clone()))
            .collect();
        write_jar(
            &project.path(&format!("m2/com/example/{jar}.jar")),
            &entries,
        );
    }

    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": {
                "semanticTokens": { "refreshSupport": true },
                "workspaceEdit": { "documentChanges": true, "resourceOperations": ["rename"] },
            },
        }),
        json!({ "downloadSources": false }),
    );
    client.open(&project.url(cases[0].0), cases[0].1);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let mut wrong = vec![];
    for (path, text, expected) in cases {
        let url = project.url(path);
        if *path != cases[0].0 {
            client.open(&url, text);
        }
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": url } }),
        );
        let errors: Vec<&str> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["severity"] == 1)
            .map(|d| d["message"].as_str().unwrap())
            .collect();
        if errors != *expected {
            wrong.push(format!("{path}: {errors:?}"));
        }
    }
    // 全限定名和 import 一样能跳到不在依赖里的源码
    let full = "app/src/main/java/a/Moved2.java";
    let text = cases.iter().find(|(path, ..)| *path == full).unwrap().1;
    let (user, source) = (
        project.url(full),
        project.url("aaa/src/main/java/z/Moved.java"),
    );
    for needle in ["Moved f", "Moved()", "Moved.N", "Moved.class", "Moved::run"] {
        let target = definition_target(&mut client, &user, text, needle);
        assert_eq!(target, source, "{needle}");
        let hover = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": user }, "position": position_of(text, needle, 0, 0) }),
        );
        assert!(
            hover.to_string().contains("class Moved"),
            "{needle}: {hover}"
        );
    }
    // 不相干的 `q.w` 类里的嵌套类 `D` 不是包 `q.w` 里的 `D`
    let nested = "app/src/main/java/a/Clash.java";
    let text = cases.iter().find(|(path, ..)| *path == nested).unwrap().1;
    let target = definition_target(&mut client, &project.url(nested), text, "D f");
    assert_eq!(target, project.url("aaa/src/main/java/q/w/D.java"));
    // 但不算对那个类的引用：重命名不能改到它
    let declaration = "package z; public class Moved {}";
    client.open(&source, declaration);
    let at = json!({
        "textDocument": { "uri": source },
        "position": position_of(declaration, "Moved", 0, 0),
        "context": { "includeDeclaration": true },
        "newName": "Renamed",
    });
    for method in ["textDocument/references", "textDocument/rename"] {
        let found = client.request_raw(method, at.clone()).to_string();
        assert!(found.contains(source.as_str()), "{method}: {found}");
        assert!(!found.contains(user.as_str()), "{method}: {found}");
    }
    client.shutdown();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn class_file_off_the_class_path_opens_the_same_stub_as_a_library_class() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\n";
    let tool = class_bytes_with_static_method("com/example/Tool", "id", "()I");
    // 同一个类放在类路径上没有源码包的 jar 里
    let on_class_path = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/tool.jar\"]\n",
        ),
        ("app/src/app/Main.java", "package app;\nclass Main {}\n"),
    ]);
    write_jar(
        &on_class_path.path("lib/tool.jar"),
        &[("com/example/Tool.class", tool.clone())],
    );
    let mut client = Client::start_with_options(
        &on_class_path.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let library = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "com.example.Tool" }),
    );
    client.shutdown();
    let text_of = |result: &Value| -> String {
        let uri: Url = serde_json::from_value(result["uri"].clone())
            .unwrap_or_else(|_| panic!("expected a uri: {result}"));
        std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap()
    };
    let library = text_of(&library);

    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", "package app;\nclass Main {}\n"),
    ]);
    // 工程之外的文件夹，例如桌面
    let outside = TempProject::new(&[("notes.txt", "")]);
    std::fs::create_dir_all(outside.path("com/example")).unwrap();
    std::fs::create_dir_all(outside.path("app")).unwrap();
    std::fs::write(outside.path("Server.class"), class_bytes("Server")).unwrap();
    std::fs::write(outside.path("com/example/Tool.class"), &tool).unwrap();
    std::fs::write(outside.path("Copy.class"), &tool).unwrap();
    std::fs::write(outside.path("app/Main.class"), class_bytes("app/Main")).unwrap();
    std::fs::write(outside.path("Odd.class"), class_bytes("../../Odd")).unwrap();
    std::fs::write(
        outside.path("com/example/Tool$Part.class"),
        class_bytes("com/example/Tool$Part"),
    )
    .unwrap();
    std::fs::write(
        outside.path("com/example/Tool$1.class"),
        class_bytes_with_static_method("com/example/Tool$1", "run", "()Lcom/example/Tool;"),
    )
    .unwrap();
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let mut request = |params: Value| client.request_raw("java-analyzer/classFile", params);
    let in_folder =
        request(json!({ "archive": outside.url(""), "entry": "com/example/Tool.class" }));
    let as_file = request(json!({ "archive": outside.url("com/example/Tool.class") }));
    let server = request(json!({ "archive": outside.url(""), "entry": "Server.class" }));
    let workspace_class = request(json!({ "archive": outside.url(""), "entry": "app/Main.class" }));
    let by_name = request(json!({ "binaryName": "com.example.Tool" }));
    let wrong_name = request(json!({ "archive": outside.url(""), "entry": "Copy.class" }));
    let nested =
        request(json!({ "archive": outside.url(""), "entry": "com/example/Tool$Part.class" }));
    let nested_as_file = request(json!({ "archive": outside.url("com/example/Tool$Part.class") }));
    let anonymous =
        request(json!({ "archive": outside.url(""), "entry": "com/example/Tool$1.class" }));
    let nested_by_name = request(json!({ "binaryName": "com.example.Tool$Part" }));
    let odd_name = request(json!({ "archive": outside.url("Odd.class") }));
    let escaping = request(json!({
        "archive": outside.url("com/example"),
        "entry": "../../Server.class",
    }));
    client.shutdown();

    assert_eq!(text_of(&in_folder), library);
    assert_eq!(text_of(&as_file), library);
    assert!(text_of(&server).contains("class Server"), "{server}");
    // 工作区里也有的类照样打开源文件
    let main: Url = serde_json::from_value(workspace_class["uri"].clone()).unwrap();
    assert_eq!(
        main.to_file_path().unwrap(),
        project.path("app/src/app/Main.java")
    );
    // 只读 `archive` 和 `entry` 指定的那个文件
    assert!(by_name.is_null(), "{by_name}");
    assert!(wrong_name.is_null(), "{wrong_name}");
    assert!(escaping.is_null(), "{escaping}");
    assert!(odd_name.is_null(), "{odd_name}");
    // 只读这一个文件：嵌套类单独成桩，旁边的外层类不读
    let part = text_of(&nested);
    assert!(part.contains("package com.example;"), "{part}");
    assert!(part.contains("public class Tool$Part {"), "{part}");
    assert_eq!(text_of(&nested_as_file), part);
    // 匿名类没有名字，用 class 文件的名字
    let anonymous = text_of(&anonymous);
    assert!(anonymous.contains("public class Tool$1 {"), "{anonymous}");
    assert!(nested_by_name.is_null(), "{nested_by_name}");
}

/// 带一个 `public static` 方法的最小 class 文件（`descriptor` 如 `"()I"`、`"()J"`）。
fn class_bytes_with_static_method(name: &str, method_name: &str, descriptor: &str) -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    // 6 entries => constant_pool_count = 7
    bytes.extend(7u16.to_be_bytes());
    utf8(&mut bytes, name); // #1
    bytes.push(7);
    bytes.extend(1u16.to_be_bytes()); // #2 this_class
    utf8(&mut bytes, "java/lang/Object"); // #3
    bytes.push(7);
    bytes.extend(3u16.to_be_bytes()); // #4 super_class
    utf8(&mut bytes, method_name); // #5
    utf8(&mut bytes, descriptor); // #6
    bytes.extend(0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SUPER
    bytes.extend(2u16.to_be_bytes()); // this_class
    bytes.extend(4u16.to_be_bytes()); // super_class
    bytes.extend(0u16.to_be_bytes()); // interfaces_count
    bytes.extend(0u16.to_be_bytes()); // fields_count
    bytes.extend(1u16.to_be_bytes()); // methods_count
    bytes.extend(0x0009u16.to_be_bytes()); // ACC_PUBLIC | ACC_STATIC
    bytes.extend(5u16.to_be_bytes()); // name_index
    bytes.extend(6u16.to_be_bytes()); // descriptor_index
    bytes.extend(0u16.to_be_bytes()); // method attributes_count
    bytes.extend(0u16.to_be_bytes()); // class attributes_count
    bytes
}

#[test]
fn goto_definition_opens_selected_jar_sources_when_two_jars_define_same_class() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let provider_src = "package api;\npublic class Same {\n    /** provider doc */\n    public static int id() { return 1; }\n    public static int onlyProvider() { return 2; }\n}\n";
    let external_src = "package api;\npublic class Same {\n    /** external doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    write_jar(
        &project.path("lib/provider-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/provider-1-sources.jar"),
        &[("api/Same.java", provider_src.as_bytes().to_vec())],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/external-1-sources.jar"),
        &[("api/Same.java", external_src.as_bytes().to_vec())],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    client.open(&url_a, use_a);
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let def_uri = |client: &mut Client, url: &Url, text: &str, needle: &str| -> Url {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = resp
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}"));
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("missing uri in {item}"));
        Url::parse(raw).unwrap()
    };

    let hover_value = |client: &mut Client, url: &Url, text: &str, needle: &str| -> String {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover for `{needle}`: {resp}"))
            .to_owned()
    };

    // 打开库源码之前，悬停就已经读取各自 sources jar 的 Javadoc
    let hover_b = hover_value(&mut client, &url_b, use_b, "id()");
    assert!(
        hover_b.contains("long id()") && hover_b.contains("external doc"),
        "expected external signature & Javadoc, got:\n{hover_b}"
    );
    let hover_a = hover_value(&mut client, &url_a, use_a, "id()");
    assert!(
        hover_a.contains("int id()") && hover_a.contains("provider doc"),
        "expected provider signature & Javadoc, got:\n{hover_a}"
    );

    // 先打开 provider 的源码：不应劫持 app 里的跳转，也不应把 onlyProvider 泄漏给 app
    let prov_call = def_uri(&mut client, &url_a, use_a, "id()");
    let prov_text = std::fs::read_to_string(prov_call.to_file_path().unwrap()).unwrap();
    assert!(
        prov_text.contains("public static int id()"),
        "expected provider sources, got:\n{prov_text}"
    );
    client.open(&prov_call, &prov_text);

    // app 里的 import、类型、方法调用都应该跳到 external 的 Same.java
    let ext_import = def_uri(&mut client, &url_b, use_b, "Same;");
    let ext_type = def_uri(&mut client, &url_b, use_b, "Same.id");
    let ext_call = def_uri(&mut client, &url_b, use_b, "id()");
    assert_eq!(ext_import, ext_type);
    assert_eq!(ext_type, ext_call);
    let ext_text = std::fs::read_to_string(ext_call.to_file_path().unwrap()).unwrap();
    assert!(
        ext_text.contains("public static long id()"),
        "expected external sources, got:\n{ext_text}"
    );
    assert_ne!(prov_call, ext_call);

    // 物化出来的文件能查到来源：源码包里的条目，以及对应的二进制 jar
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": ext_call }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/external-1-sources.jar")),
        "{origin}"
    );
    assert_eq!(origin["entry"], "api/Same.java");
    assert_eq!(
        origin["binaryArchive"],
        json!(project.url("lib/external-1.jar"))
    );
    assert_eq!(origin["decompiled"], false);
    // 工程里的文件不是物化出来的
    let none = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": url_a }));
    assert_eq!(none, Value::Null);

    // 两份物化的源码都在编辑器里打开后，两个模块的跳转和各自的悬停互不干扰
    client.open(&ext_call, &ext_text);

    assert_eq!(def_uri(&mut client, &url_a, use_a, "id()"), prov_call);
    assert_eq!(def_uri(&mut client, &url_b, use_b, "id()"), ext_call);

    assert!(
        hover_value(&mut client, &prov_call, &prov_text, "id()").contains("int id()"),
        "provider source hover should show int id()"
    );
    assert!(
        hover_value(&mut client, &ext_call, &ext_text, "id()").contains("long id()"),
        "external source hover should show long id()"
    );

    // provider 源码里独有的 onlyProvider() 不应泄漏到 app 里的 Same
    let use_b_bad = "package use;\nimport api.Same;\nclass UseB { int read() { return Same.onlyProvider(); } }\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url_b, "version": 2 },
            "contentChanges": [{ "text": use_b_bad }],
        }),
    );
    let diag = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url_b } }),
    );
    assert!(
        diag["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|d| d["code"] == "unresolved-method")),
        "provider-only method leaked into external copy: {diag}"
    );

    client.shutdown();
}

/// `classFile` 的 `archive` 指定了某个 jar 时，从那个 jar 里读类，而不是类路径上第一个同名的 jar（#172）。
#[test]
fn class_file_with_jar_archive_opens_that_jars_copy() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", "package use;\nclass UseA {}\n"),
        ("app/src/use/UseB.java", "package use;\nclass UseB {}\n"),
    ]);
    for (name, desc, src) in [
        (
            "provider-1",
            "()I",
            "package api;\npublic class Same {\n    public static int id() { return 1; }\n}\n",
        ),
        (
            "external-1",
            "()J",
            "package api;\npublic class Same {\n    public static long id() { return 2L; }\n}\n",
        ),
    ] {
        write_jar(
            &project.path(&format!("lib/{name}.jar")),
            &[(
                "api/Same.class",
                class_bytes_with_static_method("api/Same", "id", desc),
            )],
        );
        write_jar(
            &project.path(&format!("lib/{name}-sources.jar")),
            &[("api/Same.java", src.as_bytes().to_vec())],
        );
    }
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let resp = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.url("lib/external-1.jar"), "entry": "api/Same.class" }),
    );
    let uri = Url::parse(resp["uri"].as_str().unwrap_or_else(|| panic!("{resp}"))).unwrap();
    let text = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": uri }));
    client.shutdown();
    assert!(
        text.contains("long id()"),
        "expected external-1 sources, got:\n{text}\norigin: {origin}"
    );
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/external-1-sources.jar")),
        "{origin}"
    );
    assert_eq!(
        origin["binaryArchive"],
        json!(project.url("lib/external-1.jar")),
        "{origin}"
    );
}

/// 悬停的最后一行是定义所在的库：有坐标时是坐标，没有时是 jar 的文件名。两个 jar 里有同名类时
/// 是各自模块用的那一个，打开的库源码文件里也一样。
#[test]
fn hover_names_the_library_of_the_definition() {
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let provider_src = "package api;\npublic class Same {\n    /** provider doc */\n    public static int id() { return 1; }\n}\n";
    let external_src = "package api;\npublic class Same {\n    /** external doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", "plugins { id 'java' }\n"),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    let provider = project.path("lib/provider-1.jar");
    write_jar(
        &provider,
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/provider-1-sources.jar"),
        &[("api/Same.java", provider_src.as_bytes().to_vec())],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/external-1-sources.jar"),
        &[("api/Same.java", external_src.as_bytes().to_vec())],
    );
    let source_set = |module: &str, jar: PathBuf| {
        json!({
            "name": "main",
            "srcDirs": [project.path(&format!("{module}/src"))],
            "classpath": [jar],
            "outputDirs": [project.path(&format!("{module}/build/classes/java/main"))],
        })
    };
    let mut aaa = source_set("aaa", provider.clone());
    aaa["coordinates"] = json!({ provider.display().to_string(): "com.acme:provider:1" });
    let model = json!([
        { "name": "demo", "dir": project.root, "buildDir": project.path("build"), "sourceSets": [] },
        { "name": "aaa", "dir": project.path("aaa"), "buildDir": project.path("aaa/build"),
          "sourceSets": [aaa] },
        { "name": "app", "dir": project.path("app"), "buildDir": project.path("app/build"),
          "sourceSets": [source_set("app", project.path("lib/external-1.jar"))] },
    ]);
    let cache_file = project_model::gradle_cache_file(&project.root).expect("没有可用的缓存目录");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    let start = || {
        let mut client = Client::start_with_locale(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "gradle": { "enabled": false }, "downloadSources": false }),
            Some("en"),
        );
        client.open(&url_a, use_a);
        client.open(&url_b, use_b);
        client.wait_server_request("workspace/semanticTokens/refresh");
        client
    };
    let mut client = start();

    let hover_value = |client: &mut Client, url: &Url, text: &str, needle: &str| -> String {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover for `{needle}`: {resp}"))
            .to_owned()
    };

    let hover_a = hover_value(&mut client, &url_a, use_a, "id()");
    assert!(
        hover_a.ends_with("provider doc\n\n---\n\nLibrary: `com.acme:provider:1`"),
        "{hover_a}"
    );
    let hover_b = hover_value(&mut client, &url_b, use_b, "Same.id");
    assert!(hover_b.ends_with("Library: `external-1.jar`"), "{hover_b}");
    assert!(!hover_b.contains("provider"), "{hover_b}");

    // 跳转打开的库源码文件里悬停：同一个库
    let open_definition = |client: &mut Client, url: &Url, text: &str| -> (Url, String) {
        let pos = position_of(text, "id()", 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = &resp[0];
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("expected definition: {resp}"));
        let source_url = Url::parse(raw).unwrap();
        let source_text = std::fs::read_to_string(source_url.to_file_path().unwrap()).unwrap();
        client.open(&source_url, &source_text);
        (source_url, source_text)
    };
    let (provider_url, provider_text) = open_definition(&mut client, &url_a, use_a);
    let hover_source = hover_value(&mut client, &provider_url, &provider_text, "Same {");
    assert!(
        hover_source.ends_with("Library: `com.acme:provider:1`"),
        "{hover_source}"
    );
    let (external_url, external_text) = open_definition(&mut client, &url_b, use_b);
    let hover_source = hover_value(&mut client, &external_url, &external_text, "Same {");
    assert!(
        hover_source.ends_with("Library: `external-1.jar`"),
        "{hover_source}"
    );
    client.shutdown();

    // 重启后重新打开的库源码文件：缓存目录里记着它来自哪个 jar，仍然是同一个库
    let mut client = start();
    let _ = std::fs::remove_file(&cache_file);
    client.open(&external_url, &external_text);
    let hover_source = hover_value(&mut client, &external_url, &external_text, "Same {");
    assert!(
        hover_source.ends_with("Library: `external-1.jar`"),
        "{hover_source}"
    );
    client.shutdown();
}

/// JDK 的类不加这一行，JDK 自己的 jar 被列成依赖时（例如 `tools.jar`，路径里带 `..`）也不加。
#[test]
fn hover_has_no_library_line_for_jdk_classes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../jdk/lib/tools.jar\", \"../lib/lib-1.jar\"]\n";
    let main = "package app;\nimport jdkapi.Runtime;\nimport com.sun.tools.Tool;\nimport api.Same;\nclass Main { int a() { return Runtime.id(); } int b() { return Tool.id(); } int c() { return Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
        ("jdk/release", "JAVA_VERSION=\"1.8.0_402\"\n"),
    ]);
    write_jar(
        &project.path("jdk/jre/lib/rt.jar"),
        &[(
            "jdkapi/Runtime.class",
            class_bytes_with_static_method("jdkapi/Runtime", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("jdk/lib/tools.jar"),
        &[(
            "com/sun/tools/Tool.class",
            class_bytes_with_static_method("com/sun/tools/Tool", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/lib-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    let mut client = Client::start_with_locale(
        &project.root,
        json!({}),
        json!({ "jdkHome": project.path("jdk"), "downloadSources": false }),
        Some("en"),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    let hover_value = |client: &mut Client, needle: &str| -> String {
        let pos = position_of(main, needle, 0, 0);
        for () in polling() {
            let resp = client.request_raw(
                "textDocument/hover",
                json!({ "textDocument": { "uri": url }, "position": pos }),
            );
            if let Some(value) = resp["contents"]["value"].as_str() {
                return value.to_owned();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no hover for {needle}");
    };
    // 对照：普通的库有这一行，说明工程已经导入
    let library = hover_value(&mut client, "Same.id");
    assert!(library.ends_with("Library: `lib-1.jar`"), "{library}");
    for (needle, class) in [("Runtime.id", "class Runtime"), ("Tool.id", "class Tool")] {
        let value = hover_value(&mut client, needle);
        assert!(value.contains(class), "{needle}: {value}");
        assert!(!value.contains("Library:"), "{needle}: {value}");
    }
    client.shutdown();
}

#[test]
fn reopened_library_source_keeps_its_jar_after_restart() {
    reopened_library_file_keeps_its_jar_after_restart(true);
}

#[test]
fn reopened_library_stub_keeps_its_jar_after_restart() {
    reopened_library_file_keeps_its_jar_after_restart(false);
}

/// 有源码包时打开的是解压出来的源码，没有时是反编译的桩代码；两者都在缓存目录里记着来源 jar。
fn reopened_library_file_keeps_its_jar_after_restart(with_sources: bool) {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/a.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/b.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let a_src = "package api;\npublic class Same {\n    /** a doc */\n    public static int id() { return 1; }\n}\n";
    let b_src = "package api;\npublic class Same {\n    /** b doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    for (name, descriptor, src) in [("a", "()I", a_src), ("b", "()J", b_src)] {
        write_jar(
            &project.path(&format!("lib/{name}.jar")),
            &[(
                "api/Same.class",
                class_bytes_with_static_method("api/Same", "id", descriptor),
            )],
        );
        if with_sources {
            write_jar(
                &project.path(&format!("lib/{name}-sources.jar")),
                &[("api/Same.java", src.as_bytes().to_vec())],
            );
        }
    }
    let start = || {
        Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false }),
        )
    };
    let url_b = project.url("app/src/use/UseB.java");
    let hover_id = |client: &mut Client, url: &Url, text: &str| -> String {
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": position_of(text, "id()", 0, 0) }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover: {resp}"))
            .to_owned()
    };

    // 第一次运行：从 app 跳进 b.jar 的源码（没有源码包时是桩代码）并打开
    let mut client = start();
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let resp = client.request_raw(
        "textDocument/definition",
        json!({ "textDocument": { "uri": url_b }, "position": position_of(use_b, "id()", 0, 0) }),
    );
    let item = &resp[0];
    let b_url = Url::parse(
        item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("expected definition: {resp}")),
    )
    .unwrap();
    let b_text = std::fs::read_to_string(b_url.to_file_path().unwrap()).unwrap();
    assert!(b_text.contains("long id()"), "{b_text}");
    client.open(&b_url, &b_text);
    let before = hover_id(&mut client, &b_url, &b_text);
    assert!(before.contains("long id()"), "before restart:\n{before}");
    client.shutdown();

    // 重启后编辑器恢复同一个标签页：缓存目录的 .origin.json 记着它来自 b.jar
    let mut client = start();
    client.open(&b_url, &b_text);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": b_url }));
    let jar = if with_sources {
        &origin["binaryArchive"]
    } else {
        &origin["archive"]
    };
    assert_eq!(jar, &json!(project.url("lib/b.jar")), "{origin}");
    let after = hover_id(&mut client, &b_url, &b_text);
    assert!(
        after.contains("long id()"),
        "reopened b.jar file resolved against another jar after restart:\n{after}"
    );
    client.shutdown();
}

/// 第一次运行里从 `url` 的 `needle` 跳到的库文件（物化出来的路径）。
fn definition_target(client: &mut Client, url: &Url, text: &str, needle: &str) -> Url {
    let resp = client.request_raw(
        "textDocument/definition",
        json!({ "textDocument": { "uri": url }, "position": position_of(text, needle, 0, 0) }),
    );
    let item = &resp[0];
    Url::parse(
        item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}")),
    )
    .unwrap()
}

#[test]
fn reopened_source_from_a_shared_sources_jar_keeps_its_class_after_restart() {
    // 两个 jar 挂上同一个源码包：解压出来的文件在同一个缓存目录，
    // 目录里的 .origin.json 只记着最后物化的那个 jar
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/a.jar\", \"lib/b.jar\"]\n";
    let use_src = "package use;\nimport api.A;\nimport api.B;\nclass Use { int a() { return A.id(); } long b() { return B.id(); } }\n";
    let a_src = "package api;\npublic class A {\n    /** a doc */\n    public static int id() { return 1; }\n}\n";
    let b_src = "package api;\npublic class B {\n    /** b doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/use/Use.java", use_src),
    ]);
    write_jar(
        &project.path("lib/a.jar"),
        &[(
            "api/A.class",
            class_bytes_with_static_method("api/A", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/b.jar"),
        &[(
            "api/B.class",
            class_bytes_with_static_method("api/B", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/shared-sources.jar"),
        &[
            ("api/A.java", a_src.as_bytes().to_vec()),
            ("api/B.java", b_src.as_bytes().to_vec()),
        ],
    );
    let start = || {
        Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false }),
        )
    };
    let url = project.url("src/use/Use.java");

    let mut client = start();
    client.open(&url, use_src);
    client.wait_server_request("workspace/semanticTokens/refresh");
    for jar in ["lib/a.jar", "lib/b.jar"] {
        let result = client.request_raw(
            "java-analyzer/attachSources",
            json!({ "archive": project.url(jar), "sources": project.url("lib/shared-sources.jar") }),
        );
        assert_eq!(result["attached"], true, "{result}");
    }
    let a_url = definition_target(&mut client, &url, use_src, "id()");
    let b_url = definition_target(&mut client, &url, use_src, "B.id()");
    assert_ne!(a_url, b_url);
    client.shutdown();

    // 重启后两个 jar 又挂上同一个源码包，目录对两个 jar 都是现在会用的那个
    let mut client = start();
    client.open(&url, use_src);
    client.wait_server_request("workspace/semanticTokens/refresh");
    for jar in ["lib/a.jar", "lib/b.jar"] {
        let result = client.request_raw(
            "java-analyzer/attachSources",
            json!({ "archive": project.url(jar), "sources": project.url("lib/shared-sources.jar") }),
        );
        assert_eq!(result["attached"], true, "{result}");
    }
    let a_text = std::fs::read_to_string(a_url.to_file_path().unwrap()).unwrap();
    client.open(&a_url, &a_text);
    let resp = client.request_raw(
        "textDocument/hover",
        json!({ "textDocument": { "uri": a_url }, "position": position_of(&a_text, "id()", 0, 0) }),
    );
    let hover = resp["contents"]["value"].as_str().unwrap_or_default();
    assert!(
        hover.contains("int id()"),
        "reopened A.java lost its class after restart: {resp}"
    );
    client.shutdown();
}

#[test]
fn reopened_stub_of_a_replaced_jar_is_not_tied_to_the_new_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::StubJar);
}

#[test]
fn reopened_source_of_a_replaced_jar_is_not_tied_to_the_new_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::Jar);
}

#[test]
fn reopened_source_of_a_replaced_jar_and_sources_is_not_tied_to_the_new_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::JarAndSources);
}

#[test]
fn reopened_source_from_detached_sources_is_not_tied_to_the_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::Sources);
}

#[derive(Clone, Copy, PartialEq)]
enum LibraryChange {
    /// 没有源码包，打开的是桩代码；之后 b.jar 在原路径换成新版本
    StubJar,
    /// b.jar 在原路径换成新版本，源码包没变
    Jar,
    /// b.jar 和它的源码包都在原路径换成新版本
    JarAndSources,
    /// 重启后给 b.jar 挂上了另一个源码包
    Sources,
}

/// 重启前打开的库文件，在库变了之后是旧内容，不能关联到 b.jar（main 这时退回类路径上的第一份）。
fn reopened_file_of_a_changed_library_is_not_tied_to_the_jar(change: LibraryChange) {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/a.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/b.jar\"]
";
    let use_b = "package use;\nimport api.Same;\nclass UseB { void read() { Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", "package use;\nclass UseA {}\n"),
        ("app/src/use/UseB.java", use_b),
    ]);
    let same = |descriptor| {
        vec![(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", descriptor),
        )]
    };
    let sources = |ret: &str| {
        let src = format!(
            "package api;\npublic class Same {{\n    public static {ret} id() {{ return 1; }}\n}}\n"
        );
        vec![("api/Same.java", src.into_bytes())]
    };
    let with_sources = change != LibraryChange::StubJar;
    write_jar(&project.path("lib/a.jar"), &same("()I"));
    if with_sources {
        write_jar(&project.path("lib/a-sources.jar"), &sources("int"));
    }
    if change == LibraryChange::Sources {
        write_jar(&project.path("lib/b.jar"), &same("()J"));
        write_jar(&project.path("lib/b-sources.jar"), &sources("int"));
        write_jar(&project.path("lib/b-new-sources.jar"), &sources("long"));
    } else {
        write_jar(&project.path("lib/b.jar"), &same("()I"));
        if with_sources {
            write_jar(&project.path("lib/b-sources.jar"), &sources("int"));
        }
    }
    let start = || {
        Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false }),
        )
    };
    let url_b = project.url("app/src/use/UseB.java");

    let mut client = start();
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let file_url = definition_target(&mut client, &url_b, use_b, "id()");
    let file_text = std::fs::read_to_string(file_url.to_file_path().unwrap()).unwrap();
    assert!(file_text.contains("int id()"), "{file_text}");
    client.shutdown();

    let replace = |path: PathBuf, entries: Vec<(&str, Vec<u8>)>| {
        write_jar(&path, &entries);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
            .unwrap();
    };
    if change != LibraryChange::Sources {
        replace(project.path("lib/b.jar"), same("()J"));
    }
    if change == LibraryChange::JarAndSources {
        replace(project.path("lib/b-sources.jar"), sources("long"));
    }

    let mut client = start();
    if change == LibraryChange::Sources {
        client.open(&url_b, use_b);
        client.wait_server_request("workspace/semanticTokens/refresh");
        let result = client.request_raw(
            "java-analyzer/attachSources",
            // 工程里的路径带着 `..`，URL 会把它规范化掉
            json!({ "archive": project.path("app/../lib/b.jar"), "sources": project.url("lib/b-new-sources.jar") }),
        );
        assert_eq!(result["attached"], true, "{result}");
        client.open(&file_url, &file_text);
    } else {
        client.open(&file_url, &file_text);
        client.wait_server_request("workspace/semanticTokens/refresh");
    }
    let resp = client.request_raw(
        "textDocument/hover",
        json!({ "textDocument": { "uri": file_url }, "position": position_of(&file_text, "id()", 0, 0) }),
    );
    let hover = resp["contents"]["value"].as_str().unwrap_or_default();
    assert!(
        hover.contains("int id()"),
        "old file resolved against b.jar after the library changed: {resp}"
    );
    client.shutdown();
}

#[test]
fn attached_sources_replace_stubs() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/lib-1.jar\", \"lib/other-1.jar\"]\n";
    let main = "package app;\nimport api.Same;\nimport api.Other;\nclass Main { int a() { return Same.id(); } int b() { return Other.id(); } }\n";
    let project = TempProject::new(&[("java-analyzer.toml", config), ("src/app/Main.java", main)]);
    write_jar(
        &project.path("lib/lib-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/other-1.jar"),
        &[(
            "api/Other.class",
            class_bytes_with_static_method("api/Other", "id", "()I"),
        )],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let url = project.url("src/app/Main.java");
    client.open(&url, main);
    let definition = |client: &mut Client, needle: &str| -> Url {
        let pos = position_of(main, needle, 0, 0);
        for () in polling() {
            let resp = client.request_raw(
                "textDocument/definition",
                json!({ "textDocument": { "uri": url }, "position": pos }),
            );
            if let Some(item) = resp.as_array().and_then(|a| a.first()) {
                let raw = item["targetUri"]
                    .as_str()
                    .or_else(|| item["uri"].as_str())
                    .unwrap();
                return Url::parse(raw).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no definition for {needle}");
    };
    let read = |url: &Url| std::fs::read_to_string(url.to_file_path().unwrap()).unwrap();

    // 还没有源码包：跳到桩文件；旁边也找不到源码包
    let stub = definition(&mut client, "Same.id");
    assert!(!read(&stub).contains("real source"), "{}", read(&stub));
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/lib-1.jar") }),
    );
    assert_eq!(result["attached"], false, "{result}");

    // 编辑器下载了 jar 旁边的 `-sources.jar`：桩文件就地换成源码，之后的跳转打开源码
    let source = "package api;\n/** real source */\npublic class Same { public static int id() { return 1; } }\n";
    write_jar(
        &project.path("lib/lib-1-sources.jar"),
        &[("api/Same.java", source.as_bytes().to_vec())],
    );
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/lib-1.jar") }),
    );
    assert_eq!(result["attached"], true, "{result}");
    assert_eq!(
        result["sources"],
        json!(project.url("lib/lib-1-sources.jar"))
    );
    assert_eq!(read(&stub), source);
    let opened = definition(&mut client, "Same.id");
    assert_eq!(read(&opened), source);
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": opened }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/lib-1-sources.jar")),
        "{origin}"
    );

    // 用户手动选的源码包，名字不必是 `-sources.jar`
    let other_stub = definition(&mut client, "Other.id");
    let other = "package api;\n/** chosen */\npublic class Other { public static int id() { return 2; } }\n";
    write_jar(
        &project.path("picked/other-src.zip"),
        &[("api/Other.java", other.as_bytes().to_vec())],
    );
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({
            "archive": project.path("lib/other-1.jar").to_string_lossy(),
            "sources": project.url("picked/other-src.zip"),
        }),
    );
    assert_eq!(result["attached"], true, "{result}");
    assert_eq!(read(&other_stub), other);
    assert_eq!(read(&definition(&mut client, "Other.id")), other);
    client.shutdown();
}

#[test]
fn goto_definition_generates_selected_jar_stub_when_two_jars_have_no_sources() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    write_jar(
        &project.path("lib/provider-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    client.open(&url_a, use_a);
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let def_uri = |client: &mut Client, url: &Url, text: &str, needle: &str| -> Url {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = resp
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}"));
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("missing uri in {item}"));
        Url::parse(raw).unwrap()
    };

    let ext_stub = def_uri(&mut client, &url_b, use_b, "id()");
    let ext_text = std::fs::read_to_string(ext_stub.to_file_path().unwrap()).unwrap();
    assert!(
        ext_text.contains("long id()"),
        "expected external stub with long id(), got:\n{ext_text}"
    );

    let prov_stub = def_uri(&mut client, &url_a, use_a, "id()");
    let prov_text = std::fs::read_to_string(prov_stub.to_file_path().unwrap()).unwrap();
    assert!(
        prov_text.contains("int id()"),
        "expected provider stub with int id(), got:\n{prov_text}"
    );
    assert_ne!(prov_stub, ext_stub);

    // 桩代码的来源是 jar 里的类文件
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": prov_stub }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/provider-1.jar")),
        "{origin}"
    );
    assert_eq!(origin["entry"], "api/Same.class");
    assert_eq!(origin["binaryArchive"], Value::Null);
    assert_eq!(origin["decompiled"], true);

    client.open(&prov_stub, &prov_text);
    client.open(&ext_stub, &ext_text);
    assert_eq!(def_uri(&mut client, &url_a, use_a, "id()"), prov_stub);
    assert_eq!(def_uri(&mut client, &url_b, use_b, "id()"), ext_stub);

    client.shutdown();
}

const SPRING_FILES: &[(&str, &str)] = &[
    (
        "src/org/springframework/stereotype/Component.java",
        "package org.springframework.stereotype;\npublic @interface Component { String value() default \"\"; }\n",
    ),
    (
        "src/org/springframework/beans/factory/annotation/Qualifier.java",
        "package org.springframework.beans.factory.annotation;\npublic @interface Qualifier { String value() default \"\"; }\n",
    ),
    ("src/app/Notifier.java", "package app;\npublic interface Notifier {}\n"),
    (
        "src/app/Email.java",
        "package app;\nimport org.springframework.stereotype.Component;\n@Component\nclass Email implements Notifier {}\n",
    ),
];

const SMS: &str = "package app;\nimport org.springframework.stereotype.Component;\n@Component(\"sms\")\nclass Sms implements Notifier {}\n";

const ALERTS: &str = "package app;\nimport org.springframework.beans.factory.annotation.Qualifier;\nimport org.springframework.stereotype.Component;\n@Component\nclass Alerts {\n    Alerts(@Qualifier(\"sms\") Notifier channel, Notifier other) {}\n}\n";

fn spring_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Sms.java", SMS),
        ("src/app/Alerts.java", ALERTS),
    ];
    files.extend_from_slice(SPRING_FILES);
    TempProject::new(&files)
}

/// 每个标记一行：`名字 方向 -> 目标文件:行 resolution, ...`，按来源位置排好
fn bean_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springBeanMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    let uri = t["location"]["uri"].as_str().unwrap();
                    format!(
                        "{}:{} {}",
                        uri.rsplit('/').next().unwrap(),
                        t["location"]["range"]["start"]["line"],
                        t["resolution"].as_str().unwrap()
                    )
                })
                .collect();
            format!(
                "{} {} -> {}",
                m["name"].as_str().unwrap(),
                m["direction"].as_str().unwrap(),
                targets.join(", ")
            )
        })
        .collect()
}

#[test]
fn spring_bean_markers_follow_edits_in_other_files() {
    let project = spring_project();
    let capabilities =
        json!({ "experimental": { "java-analyzer/springBeanMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/springBeanMarkers",
        json!({ "textDocument": { "uri": alerts } }),
    );
    let markers = result["markers"].as_array().unwrap();
    // 同一行的两个形参各有自己的范围
    assert_eq!(
        markers[0]["range"]["start"],
        position_of(ALERTS, "channel", 0, 0),
        "{result}"
    );
    assert_eq!(
        markers[1]["range"]["start"],
        position_of(ALERTS, "other", 0, 0),
        "{result}"
    );
    assert_eq!(
        bean_markers(&mut client, &alerts),
        [
            "channel toBean -> Sms.java:3 resolved",
            "other toBean -> Email.java:3 candidate, Sms.java:3 candidate",
        ]
    );

    // 另一个文件里去掉 `@Component`（不保存）：通知客户端，`channel` 不再有目标，`other` 只剩 Email
    let sms = project.url("src/app/Sms.java");
    client.open(&sms, SMS);
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": sms, "version": 2 },
            "contentChanges": [{ "text": SMS.replace("@Component(\"sms\")\n", "") }],
        }),
    );
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    assert_eq!(
        bean_markers(&mut client, &alerts),
        ["other toBean -> Email.java:3 resolved"]
    );
    client.shutdown();
}

#[test]
fn spring_bean_markers_changed_needs_the_client_capability() {
    let project = spring_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(bean_markers(&mut client, &alerts).len(), 2);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springBeanMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_bean_markers_changed_is_coalesced() {
    let project = spring_project();
    let capabilities =
        json!({ "experimental": { "java-analyzer/springBeanMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    let sms = project.url("src/app/Sms.java");
    client.open(&sms, SMS);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    bean_markers(&mut client, &alerts);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": sms, "version": version },
                "contentChanges": [{ "text": format!("{SMS}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    std::thread::sleep(settle);
    bean_markers(&mut client, &alerts);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springBeanMarkersChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": sms, "version": 7 },
            "contentChanges": [{ "text": SMS }],
        }),
    );
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    client.shutdown();
}

const AOP_STUBS: &[(&str, &str)] = &[
    (
        "src/org/aspectj/lang/annotation/Aspect.java",
        "package org.aspectj.lang.annotation;\npublic @interface Aspect {}\n",
    ),
    (
        "src/org/aspectj/lang/annotation/Before.java",
        "package org.aspectj.lang.annotation;\npublic @interface Before { String value(); }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/After.java",
        "package org.aspectj.lang.annotation;\npublic @interface After { String value(); }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/AfterReturning.java",
        "package org.aspectj.lang.annotation;\npublic @interface AfterReturning { String value() default \"\"; String pointcut() default \"\"; String returning() default \"\"; }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/AfterThrowing.java",
        "package org.aspectj.lang.annotation;\npublic @interface AfterThrowing { String value() default \"\"; String pointcut() default \"\"; String throwing() default \"\"; }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/Around.java",
        "package org.aspectj.lang.annotation;\npublic @interface Around { String value(); }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/Pointcut.java",
        "package org.aspectj.lang.annotation;\npublic @interface Pointcut { String value() default \"\"; }\n",
    ),
    (
        "src/org/springframework/core/annotation/Order.java",
        "package org.springframework.core.annotation;\npublic @interface Order { int value() default 0; }\n",
    ),
    (
        "src/org/springframework/core/Ordered.java",
        "package org.springframework.core;\npublic interface Ordered { int HIGHEST_PRECEDENCE = 5; int getOrder(); }\n",
    ),
    (
        "src/org/springframework/stereotype/Component.java",
        "package org.springframework.stereotype;\npublic @interface Component {}\n",
    ),
];

const LOGGED: &str = "package app;\npublic @interface Logged {}\n";
const OTHER_LOGGED: &str = "package other;\npublic @interface Logged {}\n";

const CHECKOUT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\n@Logged\npublic class Checkout {\n    public void pay(String card) {}\n\n    @Logged\n    public String status() { return \"\"; }\n\n    @other.Logged\n    public void save() {}\n\n    public void cancel() {}\n}\n";

const EXCLUDED: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class Excluded {\n    public void run() {}\n}\n";

const ORDERS: &str =
    "package app;\n\npublic final class Orders {\n    static final int AUDIT = 1;\n}\n";

const AUDIT_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.AfterReturning;\nimport org.aspectj.lang.annotation.AfterThrowing;\nimport org.aspectj.lang.annotation.Around;\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.aspectj.lang.annotation.Pointcut;\nimport org.springframework.core.annotation.Order;\n\n@Component\n@Aspect\n@Order(Orders.AUDIT)\npublic class AuditAspect {\n    @Pointcut(\"execution(* app.Checkout.pay(..))\")\n    public void payments() {}\n\n    @Before(\"payments() && !within(app.Excluded)\")\n    public void auditPay() {}\n\n    @AfterReturning(pointcut = \"execution(* app.Checkout.status(..))\", returning = \"result\")\n    public void afterStatus() {}\n\n    @Around(\"execution(* app.Checkout.*(..)) && !execution(* app.Checkout.pay(..))\")\n    public Object timing() { return null; }\n\n    @After(\"args(java.lang.String)\")\n    public void unsupported() {}\n\n    @Before(\"@annotation(Logged)\")\n    public void loggedMethod() {}\n\n    @Before(\"@within(Logged)\")\n    public void loggedType() {}\n\n    @AfterThrowing(pointcut = \"@annotation(Logged)\", throwing = \"error\")\n    public void onError() {}\n}\n";

const SECURITY_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.Ordered;\n\n@Component\n@Aspect\npublic class SecurityAspect implements Ordered {\n    @Override\n    public int getOrder() {\n        return 2;\n    }\n\n    @Before(\"AuditAspect.payments() || within(app.Excluded)\")\n    public void guard() {}\n}\n";

// `aspect.Logged` 不存在：`@annotation(Logged)` / `@within(Logged)` 解析不到类型，
// 不能退化成按简单名匹配 `app.Logged` / `other.Logged`。
const UNRESOLVED_ASPECT: &str = "package aspect;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class UnresolvedAspect {\n    @Before(\"@annotation(Logged)\")\n    public void unresolvedAnnotation() {}\n\n    @Before(\"@within(Logged)\")\n    public void unresolvedType() {}\n}\n";

fn aop_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Checkout.java", CHECKOUT),
        ("src/app/Excluded.java", EXCLUDED),
        ("src/app/Orders.java", ORDERS),
        ("src/app/Logged.java", LOGGED),
        ("src/app/AuditAspect.java", AUDIT_ASPECT),
        ("src/app/SecurityAspect.java", SECURITY_ASPECT),
        ("src/aspect/UnresolvedAspect.java", UNRESOLVED_ASPECT),
        ("src/other/Logged.java", OTHER_LOGGED),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

/// 每个标记一行：`toAdvice` 是 `名字 方向 -> 标签 种类 order, ...`，`toAdvised` 只显示
/// `targetCount`（`名字 方向 #数量`），目标用 [`aop_advised`] 懒加载。
fn aop_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let name = m["name"].as_str().unwrap();
            let direction = m["direction"].as_str().unwrap();
            let target_count = m["targetCount"].as_u64().unwrap();
            if direction == "toAdvised" {
                // 内联目标是空数组，数量单独给出
                assert!(m["targets"].as_array().unwrap().is_empty(), "{m}");
                return format!("{name} {direction} #{target_count}");
            }
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    format!(
                        "{} {} {}",
                        t["label"].as_str().unwrap(),
                        t["adviceKind"].as_str().unwrap_or("-"),
                        t["order"]
                            .as_i64()
                            .map(|o| o.to_string())
                            .unwrap_or_else(|| "-".to_owned())
                    )
                })
                .collect();
            assert_eq!(target_count as usize, targets.len(), "{m}");
            format!("{name} {direction} -> {}", targets.join(", "))
        })
        .collect()
}

/// 在 `url` 里名为 `name` 的 `toAdvised` 标记上发懒加载请求，返回目标标签；
/// 同时校验 `targetCount` 和懒加载的目标数一致。
fn aop_advised(client: &mut Client, url: &Url, name: &str) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    let marker = result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == name && m["direction"] == "toAdvised")
        .unwrap_or_else(|| panic!("{url} 里没有 advice {name}: {result}"));
    assert!(marker["targets"].as_array().unwrap().is_empty(), "{marker}");
    let targets = aop_advised_at(client, url, marker["range"]["start"].clone());
    assert_eq!(
        marker["targetCount"].as_u64().unwrap() as usize,
        targets.len(),
        "{marker}"
    );
    targets
}

/// 在 `position`（UTF-16 位置，默认协商编码）上发懒加载请求，返回目标标签。
fn aop_advised_at(client: &mut Client, url: &Url, position: Value) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springAopAdvised",
        json!({ "textDocument": { "uri": url }, "position": position }),
    );
    result["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["label"].as_str().unwrap().to_owned())
        .collect()
}

const CACHE_SERVICE: &str =
    "package app;\n\npublic interface CacheService {\n    String get(String key);\n}\n";
const USER_CACHE_SERVICE: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class UserCacheService implements CacheService {\n    @Override\n    public String get(String key) { return key; }\n}\n";
const ABSTRACT_WORKER: &str =
    "package app;\n\npublic abstract class AbstractWorker {\n    public abstract void work();\n}\n";
const WORKER: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class Worker extends AbstractWorker {\n    @Override\n    public void work() {}\n}\n";
const UTILS: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class Utils {\n    public static void help() {}\n\n    private void secret() {}\n\n    public final void locked() {}\n\n    public void open() {}\n}\n";
const PROXY_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class ProxyAspect {\n    @Before(\"execution(* app.CacheService.get(..))\")\n    public void interfaceGet() {}\n\n    @Before(\"execution(* app.CacheService+.get(..))\")\n    public void interfaceGetSubtype() {}\n\n    @Before(\"execution(* app.AbstractWorker.work(..))\")\n    public void abstractWork() {}\n\n    @Before(\"execution(* app.AbstractWorker+.work(..))\")\n    public void abstractWorkSubtype() {}\n\n    @Before(\"execution(* app.Utils.help(..))\")\n    public void staticHelp() {}\n\n    @Before(\"execution(* app.Utils.secret(..))\")\n    public void privateSecret() {}\n\n    @Before(\"execution(* app.Utils.locked(..))\")\n    public void finalLocked() {}\n\n    @Before(\"execution(* app.Utils.open(..))\")\n    public void open() {}\n}\n";

/// 接口 / 抽象声明和 Spring 代理通知不到的方法；`+` 和实现类自己的名字是预期的替代写法。
fn aop_proxy_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/CacheService.java", CACHE_SERVICE),
        ("src/app/UserCacheService.java", USER_CACHE_SERVICE),
        ("src/app/AbstractWorker.java", ABSTRACT_WORKER),
        ("src/app/Worker.java", WORKER),
        ("src/app/Utils.java", UTILS),
        ("src/app/ProxyAspect.java", PROXY_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

const ARRAY_SERVICE: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class ArrayService {\n    public void log(String... lines) {}\n\n    public void copy(byte[] bytes) {}\n\n    public byte[] bytes() { return null; }\n\n    public void grid(int[][] matrix) {}\n}\n";
const ARRAY_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class ArrayAspect {\n    @Before(\"execution(* app.ArrayService.log(java.lang.String[]))\")\n    public void logArray() {}\n\n    @Before(\"execution(* app.ArrayService.log(String...))\")\n    public void logVarargs() {}\n\n    @Before(\"execution(* app.ArrayService.copy(byte[]))\")\n    public void copyArray() {}\n\n    @After(\"execution(byte[] app.ArrayService.bytes())\")\n    public void afterBytes() {}\n\n    @Before(\"execution(* app.ArrayService.grid(int[][]))\")\n    public void grid() {}\n}\n";

fn aop_array_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/ArrayService.java", ARRAY_SERVICE),
        ("src/app/ArrayAspect.java", ARRAY_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

const ORDERED_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class OrderedSubject {\n    public void run() {}\n}\n";
const ORDERED_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.annotation.Order;\n\n@Component\n@Aspect\n@Order(1)\npublic class OrderedAspect {\n    @Before(\"within(app.OrderedSubject)\")\n    public void ordered() {}\n}\n";
/// 实现 `org.springframework.core.Ordered` 的切面：order 来自 `getOrder()` 的常量返回值。
const MIDDLE_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.Ordered;\n\n@Component\n@Aspect\npublic class MiddleAspect implements Ordered {\n    @Override\n    public int getOrder() {\n        return 2;\n    }\n\n    @Before(\"within(app.OrderedSubject)\")\n    public void middle() {}\n}\n";
const LAST_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.annotation.Order;\n\n@Component\n@Aspect\n@Order(3)\npublic class LastAspect {\n    @Before(\"within(app.OrderedSubject)\")\n    public void last() {}\n}\n";
const UNKNOWN_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class UnknownAspect {\n    @Before(\"within(app.OrderedSubject)\")\n    public void unknown() {}\n}\n";
const AFTER_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class AfterSubject {\n    public void run() {}\n}\n";
const AFTER_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.Aspect;\n\n@Component\n@Aspect\npublic class AfterAspect {\n    @After(\"execution(* app.AfterSubject.run(..))\")\n    public void afterRun() {}\n}\n";

fn aop_order_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/OrderedSubject.java", ORDERED_SUBJECT),
        ("src/app/OrderedAspect.java", ORDERED_ASPECT),
        ("src/app/MiddleAspect.java", MIDDLE_ASPECT),
        ("src/app/LastAspect.java", LAST_ASPECT),
        ("src/app/UnknownAspect.java", UNKNOWN_ASPECT),
        ("src/app/AfterSubject.java", AFTER_SUBJECT),
        ("src/app/AfterAspect.java", AFTER_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

const INHERITED_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class InheritedSubject {\n    public void run() {}\n}\n";
const BASE_ASPECT: &str = "package app;\n\nimport org.aspectj.lang.annotation.Pointcut;\n\npublic abstract class BaseAspect {\n    @Pointcut(\"within(app.InheritedSubject)\")\n    public void inSubject() {}\n}\n";
const CHILD_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class ChildAspect extends BaseAspect {\n    @Before(\"inSubject()\")\n    public void inheritedRef() {}\n}\n";

/// 父类里的 `@Pointcut`：裸引用不沿继承关系查找，整条 advice 丢弃（漏报）。
fn aop_inherited_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/InheritedSubject.java", INHERITED_SUBJECT),
        ("src/app/BaseAspect.java", BASE_ASPECT),
        ("src/app/ChildAspect.java", CHILD_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

#[test]
fn spring_aop_markers_both_directions() {
    let project = aop_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    let audit = project.url("src/app/AuditAspect.java");
    client.open(&audit, AUDIT_ASPECT);
    let security = project.url("src/app/SecurityAspect.java");
    client.open(&security, SECURITY_ASPECT);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": checkout } }),
    );
    let markers = result["markers"].as_array().unwrap();
    assert_eq!(
        markers[0]["range"]["start"],
        position_of(CHECKOUT, "pay", 0, 0),
        "{result}"
    );
    assert_eq!(
        aop_markers(&mut client, &checkout),
        [
            "pay toAdvice -> AuditAspect.auditPay before 1, AuditAspect.loggedType before 1, SecurityAspect.guard before 2",
            "status toAdvice -> AuditAspect.afterStatus afterReturning 1, AuditAspect.timing around 1, AuditAspect.loggedMethod before 1, AuditAspect.loggedType before 1, AuditAspect.onError afterThrowing 1",
            // `@other.Logged` 和切面 import 的 `app.Logged` 同名但不是同一个注解
            "save toAdvice -> AuditAspect.timing around 1, AuditAspect.loggedType before 1",
            "cancel toAdvice -> AuditAspect.timing around 1, AuditAspect.loggedType before 1",
        ]
    );
    assert_eq!(
        aop_markers(&mut client, &audit),
        [
            "auditPay toAdvised #1",
            "afterStatus toAdvised #1",
            "timing toAdvised #3",
            "loggedMethod toAdvised #1",
            "loggedType toAdvised #4",
            "onError toAdvised #1",
        ]
    );
    // 跨切面的具名引用和 `||`
    assert_eq!(aop_markers(&mut client, &security), ["guard toAdvised #2"]);
    // toAdvised 标记不内联目标，按需从 java-analyzer/springAopAdvised 取
    assert_eq!(
        aop_advised(&mut client, &audit, "auditPay"),
        ["Checkout.pay"]
    );
    assert_eq!(
        aop_advised(&mut client, &audit, "timing"),
        ["Checkout.status", "Checkout.save", "Checkout.cancel"]
    );
    assert_eq!(
        aop_advised(&mut client, &audit, "loggedType"),
        [
            "Checkout.pay",
            "Checkout.status",
            "Checkout.save",
            "Checkout.cancel"
        ]
    );
    assert_eq!(
        aop_advised(&mut client, &security, "guard"),
        ["Checkout.pay", "Excluded.run"]
    );
    // 位置不在 advice 方法名上时懒加载返回空：`@Pointcut` 方法和普通方法都不算
    assert!(aop_advised_at(
        &mut client,
        &audit,
        position_of(AUDIT_ASPECT, "payments", 1, 1)
    )
    .is_empty());
    assert!(aop_advised_at(&mut client, &checkout, position_of(CHECKOUT, "pay", 0, 1)).is_empty());
    client.shutdown();
}

#[test]
fn spring_aop_abstract_and_interface_declarations_are_not_join_points() {
    let project = aop_proxy_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let cache = project.url("src/app/CacheService.java");
    client.open(&cache, CACHE_SERVICE);
    let abstract_worker = project.url("src/app/AbstractWorker.java");
    client.open(&abstract_worker, ABSTRACT_WORKER);
    let user_cache = project.url("src/app/UserCacheService.java");
    client.open(&user_cache, USER_CACHE_SERVICE);
    let worker = project.url("src/app/Worker.java");
    client.open(&worker, WORKER);
    let aspect = project.url("src/app/ProxyAspect.java");
    client.open(&aspect, PROXY_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 接口和抽象方法没有方法体，不是 execution 连接点
    let cache_markers = aop_markers(&mut client, &cache);
    assert!(cache_markers.is_empty(), "{cache_markers:?}");
    let abstract_markers = aop_markers(&mut client, &abstract_worker);
    assert!(abstract_markers.is_empty(), "{abstract_markers:?}");

    // 接口到实现的派发没有建模：实现类只按自己的声明类型匹配，`CacheService+` 才命中它
    assert_eq!(
        aop_markers(&mut client, &user_cache),
        ["get toAdvice -> ProxyAspect.interfaceGetSubtype before -"]
    );
    assert_eq!(
        aop_markers(&mut client, &worker),
        ["work toAdvice -> ProxyAspect.abstractWorkSubtype before -"]
    );
    // advice 的 toAdvised 方向也不列出接口 / 抽象声明
    assert_eq!(
        aop_markers(&mut client, &aspect),
        [
            "interfaceGetSubtype toAdvised #1",
            "abstractWorkSubtype toAdvised #1",
            "open toAdvised #1",
        ]
    );
    client.shutdown();
}

#[test]
fn spring_aop_static_private_final_methods_are_not_join_points() {
    let project = aop_proxy_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let utils = project.url("src/app/Utils.java");
    client.open(&utils, UTILS);
    let aspect = project.url("src/app/ProxyAspect.java");
    client.open(&aspect, PROXY_ASPECT);
    wait_until_loaded(&mut client, &project);

    // Spring 代理通知不到 static / private / final 方法，只有普通的实例方法有标记
    assert_eq!(
        aop_markers(&mut client, &utils),
        ["open toAdvice -> ProxyAspect.open before -"]
    );
    let advice = aop_markers(&mut client, &aspect);
    for absent in ["staticHelp", "privateSecret", "finalLocked"] {
        assert!(
            !advice.iter().any(|line| line.starts_with(absent)),
            "{absent}: {advice:?}"
        );
    }
    client.shutdown();
}

#[test]
fn spring_aop_array_types_in_execution_patterns() {
    let project = aop_array_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let service = project.url("src/app/ArrayService.java");
    client.open(&service, ARRAY_SERVICE);
    let aspect = project.url("src/app/ArrayAspect.java");
    client.open(&aspect, ARRAY_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 数组参数、`String...`、数组返回类型都能解析并匹配；数组 pattern 不再让整条 advice 消失
    assert_eq!(
        aop_markers(&mut client, &service),
        [
            "log toAdvice -> ArrayAspect.logArray before -, ArrayAspect.logVarargs before -",
            "copy toAdvice -> ArrayAspect.copyArray before -",
            "bytes toAdvice -> ArrayAspect.afterBytes after -",
            "grid toAdvice -> ArrayAspect.grid before -",
        ]
    );
    assert_eq!(
        aop_markers(&mut client, &aspect),
        [
            "logArray toAdvised #1",
            "logVarargs toAdvised #1",
            "copyArray toAdvised #1",
            "afterBytes toAdvised #1",
            "grid toAdvised #1",
        ]
    );
    client.shutdown();
}

#[test]
fn spring_aop_unresolved_annotation_name_matches_nothing() {
    let project = aop_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    let unresolved = project.url("src/aspect/UnresolvedAspect.java");
    client.open(&unresolved, UNRESOLVED_ASPECT);
    wait_until_loaded(&mut client, &project);

    // `aspect.Logged` 不存在：不带通配符的名字解析不到，整条 advice 不匹配，
    // 不会退化成按简单名匹配 app.Logged / other.Logged
    let aspect_markers = aop_markers(&mut client, &unresolved);
    assert!(aspect_markers.is_empty(), "{aspect_markers:?}");
    for line in aop_markers(&mut client, &checkout) {
        assert!(!line.contains("UnresolvedAspect"), "{line}");
    }
    client.shutdown();
}

#[test]
fn spring_aop_unknown_order_is_null_and_sorted_last() {
    let project = aop_order_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject = project.url("src/app/OrderedSubject.java");
    client.open(&subject, ORDERED_SUBJECT);
    let ordered = project.url("src/app/OrderedAspect.java");
    client.open(&ordered, ORDERED_ASPECT);
    let unknown = project.url("src/app/UnknownAspect.java");
    client.open(&unknown, UNKNOWN_ASPECT);
    wait_until_loaded(&mut client, &project);

    // `@Order` 的 1 和 3、`Ordered.getOrder()` 的 2 按 order 排序；不知道 order 的切面排在最后
    assert_eq!(
        aop_markers(&mut client, &subject),
        ["run toAdvice -> OrderedAspect.ordered before 1, MiddleAspect.middle before 2, LastAspect.last before 3, UnknownAspect.unknown before -"]
    );
    // 指向被通知方法的标记不带种类和 order
    assert_eq!(aop_markers(&mut client, &unknown), ["unknown toAdvised #1"]);
    client.shutdown();
}

#[test]
fn spring_aop_after_advice_kind() {
    let project = aop_order_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject = project.url("src/app/AfterSubject.java");
    client.open(&subject, AFTER_SUBJECT);
    let aspect = project.url("src/app/AfterAspect.java");
    client.open(&aspect, AFTER_ASPECT);
    wait_until_loaded(&mut client, &project);

    assert_eq!(
        aop_markers(&mut client, &subject),
        ["run toAdvice -> AfterAspect.afterRun after -"]
    );
    assert_eq!(aop_markers(&mut client, &aspect), ["afterRun toAdvised #1"]);
    client.shutdown();
}

/// 只有 Spring 会代理、会用的才算：Bean 类的方法、Bean 切面的 advice。切面自己不是连接点。
/// pointcut 里写出的修饰符和返回类型参与匹配；不带点的名字只在切面所在的包和 `java.lang`
/// 里找；拼上常量的 pointcut 不产生标记；实现了 `Ordered` 的切面看 `getOrder()`。
#[test]
fn spring_aop_follows_spring_proxy_rules() {
    let bean = "package app;
import org.springframework.stereotype.Component;

@Component
public class Bean {
    public void run() {}
    protected void prot() {}
    void pkg() {}
    public String name() { return null; }
    @Logged
    public void logged() {}
}
";
    let plain = "package app;

public class Plain {
    public void run() {}
}
";
    let commands = "package app;
import org.springframework.stereotype.Component;

public class Commands {
    public interface Command {}

    public static class Order {
        @Component
        public static class Create implements Command {
            public void exec() {}
        }
    }

    public static class User {
        @Component
        public static class Create {
            public void exec() {}
        }
    }
}
";
    let rules = "package app;
import org.springframework.stereotype.Component;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import org.springframework.core.Ordered;
import org.springframework.core.annotation.Order;

@Component
@Aspect
@Order(1)
public class RulesAspect implements Ordered {
    static final String EXTRA = \" && !within(app.Plain)\";

    @Override
    public int getOrder() {
        return 7;
    }

    @Before(\"within(app..*)\")
    public void wide() {}

    @Before(\"execution(public void app.Bean.*(..))\")
    public void publicVoid() {}

    @Before(\"execution(String app.Bean.*(..))\")
    public void returnsString() {}

    @Before(\"execution(* app.Commands.Command+.exec(..))\")
    public void command() {}

    @Before(\"within(app.Bean)\" + EXTRA)
    public void withConstant() {}

    @Before(\"within(app.\" + \"Bean) && execution(* run(..))\")
    public void literalConcat() {}
}
";
    let branch = "package app;
import org.springframework.stereotype.Component;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import org.springframework.core.Ordered;

@Component
@Aspect
public class BranchAspect implements Ordered {
    boolean early;

    @Override
    public int getOrder() {
        if (early) {
            return 1;
        }
        return 2;
    }

    @Before(\"execution(* app.Bean.pkg(..))\")
    public void branch() {}
}
";
    let not_bean = "package app;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;

@Aspect
public class NotBeanAspect {
    @Before(\"within(app..*)\")
    public void ignored() {}
}
";
    let imported = "package app.aspect;
import org.springframework.stereotype.Component;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import app.Logged;

@Component
@Aspect
public class ImportAspect {
    @Before(\"@annotation(Logged)\")
    public void viaImport() {}

    @Before(\"within(Bean)\")
    public void simpleName() {}
}
";
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Logged.java", LOGGED),
        ("src/app/Bean.java", bean),
        ("src/app/Plain.java", plain),
        ("src/app/Commands.java", commands),
        ("src/app/RulesAspect.java", rules),
        ("src/app/BranchAspect.java", branch),
        ("src/app/NotBeanAspect.java", not_bean),
        ("src/app/aspect/ImportAspect.java", imported),
    ];
    files.extend_from_slice(AOP_STUBS);
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let urls: Vec<(Url, &str)> = [
        ("src/app/Bean.java", bean),
        ("src/app/Plain.java", plain),
        ("src/app/Commands.java", commands),
        ("src/app/RulesAspect.java", rules),
        ("src/app/NotBeanAspect.java", not_bean),
        ("src/app/aspect/ImportAspect.java", imported),
    ]
    .into_iter()
    .map(|(path, text)| {
        let url = project.url(path);
        client.open(&url, text);
        (url, text)
    })
    .collect();
    wait_until_loaded(&mut client, &project);

    assert_eq!(
        aop_markers(&mut client, &urls[0].0),
        [
            "run toAdvice -> RulesAspect.wide before 7, RulesAspect.publicVoid before 7, RulesAspect.literalConcat before 7",
            "prot toAdvice -> RulesAspect.wide before 7",
            // `getOrder()` 里有分支：order 算不出来，不退回 `@Order`
            "pkg toAdvice -> RulesAspect.wide before 7, BranchAspect.branch before -",
            "name toAdvice -> RulesAspect.wide before 7, RulesAspect.returnsString before 7",
            "logged toAdvice -> RulesAspect.wide before 7, RulesAspect.publicVoid before 7",
        ]
    );
    // 不是 Bean 的类没有标记
    assert_eq!(aop_markers(&mut client, &urls[1].0), Vec::<String>::new());
    // `+` 的实际类型用连接点自己的类：同名的另一个 `Create` 不实现 `Command`
    assert_eq!(
        aop_markers(&mut client, &urls[2].0),
        [
            "exec toAdvice -> RulesAspect.wide before 7, RulesAspect.command before 7",
            "exec toAdvice -> RulesAspect.wide before 7",
        ]
    );
    // 切面自己的方法不是连接点；拼上常量的 advice 没有标记
    assert_eq!(
        aop_markers(&mut client, &urls[3].0),
        [
            "wide toAdvised #7",
            "publicVoid toAdvised #2",
            "returnsString toAdvised #1",
            "command toAdvised #1",
            "literalConcat toAdvised #1",
        ]
    );
    // 不是 Bean 的切面没有 advice
    assert_eq!(aop_markers(&mut client, &urls[4].0), Vec::<String>::new());
    // import 不算：`Logged` 和 `Bean` 不在 `app.aspect` 包里
    assert_eq!(aop_markers(&mut client, &urls[5].0), Vec::<String>::new());
    client.shutdown();
}

/// 一条宽泛的 advice 通知到很多方法：标记响应只带 targetCount，目标是懒加载请求给出的。
#[test]
fn spring_aop_broad_advice_returns_count_only() {
    const METHODS: usize = 40;
    let mut subject = String::from("package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class BroadSubject {\n");
    for i in 0..METHODS {
        subject.push_str(&format!("    public void method{i}() {{}}\n"));
    }
    subject.push_str("}\n");
    let aspect = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class BroadAspect {\n    @Before(\"execution(* app.BroadSubject.*(..))\")\n    public void broad() {}\n}\n";
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/BroadSubject.java", subject.as_str()),
        ("src/app/BroadAspect.java", aspect),
    ];
    files.extend_from_slice(AOP_STUBS);
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject_url = project.url("src/app/BroadSubject.java");
    client.open(&subject_url, &subject);
    let aspect_url = project.url("src/app/BroadAspect.java");
    client.open(&aspect_url, aspect);
    wait_until_loaded(&mut client, &project);

    let response = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": aspect_url } }),
    );
    let markers = response["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1, "{response}");
    let marker = &markers[0];
    assert_eq!(marker["direction"], "toAdvised");
    assert_eq!(marker["targetCount"], json!(METHODS));
    assert!(marker["targets"].as_array().unwrap().is_empty(), "{marker}");

    // 懒加载请求返回完整目标，数量和标记里的一致
    let lazy = client.request_raw(
        "java-analyzer/springAopAdvised",
        json!({
            "textDocument": { "uri": aspect_url },
            "position": marker["range"]["start"].clone(),
        }),
    );
    let targets = lazy["targets"].as_array().unwrap();
    assert_eq!(targets.len(), METHODS, "{lazy}");
    assert!(targets.iter().all(|t| t["label"]
        .as_str()
        .unwrap()
        .starts_with("BroadSubject.method")));
    // 宽泛 advice 的标记响应只带数量，远小于懒加载的目标列表
    let marker_len = response.to_string().len();
    let lazy_len = lazy.to_string().len();
    assert!(
        marker_len * 10 < lazy_len,
        "marker {marker_len} bytes, lazy {lazy_len} bytes"
    );

    // 被通知的方法一侧不受影响：每个方法只内联它自己的 advice
    let methods = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": subject_url } }),
    );
    let methods = methods["markers"].as_array().unwrap();
    assert_eq!(methods.len(), METHODS);
    assert!(methods
        .iter()
        .all(|m| m["direction"] == "toAdvice" && m["targets"].as_array().unwrap().len() == 1));
    client.shutdown();
}

const SPLIT_BEFORE_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class SplitBeforeSubject {\n    public void one() {}\n}\n";
const SPLIT_AFTER_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class SplitAfterSubject {\n    public void two() {}\n}\n";
const SPLIT_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.aspectj.lang.annotation.Pointcut;\n\n@Component\n@Aspect\npublic class SplitAspect {\n    @Before(\"within(app.SplitBeforeSubject)\")\n    @After(\"within(app.SplitAfterSubject)\")\n    public void split() {}\n\n    @Pointcut(\"within(app.SplitAfterSubject)\")\n    @Before(\"within(app.SplitAfterSubject)\")\n    public void both() {}\n}\n";

/// Spring 的 `AbstractAspectJAdvisorFactory` 一个方法只取一个 AspectJ 注解：`@Pointcut` 优先
/// （带它是 pointcut 定义，不是 advice），其余按 Around / Before / After / AfterReturning /
/// AfterThrowing 的顺序取第一个。同一方法上的第二个 advice 注解因此不产生第二个标记，
/// `targetCount` 和懒加载目标数始终一致。
#[test]
fn spring_aop_one_advice_annotation_per_method() {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/SplitBeforeSubject.java", SPLIT_BEFORE_SUBJECT),
        ("src/app/SplitAfterSubject.java", SPLIT_AFTER_SUBJECT),
        ("src/app/SplitAspect.java", SPLIT_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let before = project.url("src/app/SplitBeforeSubject.java");
    client.open(&before, SPLIT_BEFORE_SUBJECT);
    let after = project.url("src/app/SplitAfterSubject.java");
    client.open(&after, SPLIT_AFTER_SUBJECT);
    let aspect = project.url("src/app/SplitAspect.java");
    client.open(&aspect, SPLIT_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 一个方法只有一个 toAdvised 标记：@Before 按 Spring 的顺序胜出，@After 被忽略
    assert_eq!(aop_markers(&mut client, &aspect), ["split toAdvised #1"]);
    assert_eq!(
        aop_advised(&mut client, &aspect, "split"),
        ["SplitBeforeSubject.one"]
    );
    // 只有选中的 @Before 生效：被忽略的 @After 不再通知 SplitAfterSubject
    assert_eq!(
        aop_markers(&mut client, &before),
        ["one toAdvice -> SplitAspect.split before -"]
    );
    assert!(aop_markers(&mut client, &after).is_empty());
    // 带 @Pointcut 的方法是 pointcut 定义，不是 advice：`both` 没有标记，也不能懒加载
    assert!(!aop_markers(&mut client, &aspect)
        .iter()
        .any(|line| line.starts_with("both ")));
    assert!(aop_advised_at(
        &mut client,
        &aspect,
        position_of(SPLIT_ASPECT, "both", 0, 0)
    )
    .is_empty());
    client.shutdown();
}

#[test]
fn spring_aop_inherited_pointcut_reference_is_unsupported() {
    let project = aop_inherited_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject = project.url("src/app/InheritedSubject.java");
    client.open(&subject, INHERITED_SUBJECT);
    let child = project.url("src/app/ChildAspect.java");
    client.open(&child, CHILD_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 第一个切片的限制：裸引用不查父类的 @Pointcut，advice 整体丢弃（漏报，不会误报）
    assert!(aop_markers(&mut client, &subject).is_empty());
    assert!(aop_markers(&mut client, &child).is_empty());
    client.shutdown();
}

#[test]
fn spring_aop_markers_follow_edits_in_other_files() {
    let project = aop_project();
    let capabilities = json!({ "experimental": { "java-analyzer/springAopMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    let audit = project.url("src/app/AuditAspect.java");
    client.open(&audit, AUDIT_ASPECT);
    let security = project.url("src/app/SecurityAspect.java");
    client.open(&security, SECURITY_ASPECT);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);
    assert!(aop_markers(&mut client, &checkout)
        .iter()
        .any(|line| line.starts_with("pay toAdvice") && line.contains("SecurityAspect.guard")));

    // 另一个文件里去掉 `@Aspect`：客户端收到通知，`guard` 不再出现在 Checkout 上
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": security, "version": 2 },
            "contentChanges": [{ "text": SECURITY_ASPECT.replace("@Aspect\n", "") }],
        }),
    );
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    assert_eq!(
        aop_markers(&mut client, &checkout)[0],
        "pay toAdvice -> AuditAspect.auditPay before 1, AuditAspect.loggedType before 1"
    );
    client.shutdown();
}

#[test]
fn spring_aop_markers_changed_needs_the_client_capability() {
    let project = aop_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    client.open(&project.url("src/app/AuditAspect.java"), AUDIT_ASPECT);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(aop_markers(&mut client, &checkout).len(), 4);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springAopMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_aop_markers_changed_is_coalesced() {
    let project = aop_project();
    let capabilities = json!({ "experimental": { "java-analyzer/springAopMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    client.open(&project.url("src/app/AuditAspect.java"), AUDIT_ASPECT);
    let security = project.url("src/app/SecurityAspect.java");
    client.open(&security, SECURITY_ASPECT);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    aop_markers(&mut client, &checkout);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": security, "version": version },
                "contentChanges": [{ "text": format!("{SECURITY_ASPECT}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    std::thread::sleep(settle);
    aop_markers(&mut client, &checkout);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springAopMarkersChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": security, "version": 7 },
            "contentChanges": [{ "text": SECURITY_ASPECT }],
        }),
    );
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    client.shutdown();
}

const EVENT_FILES: &[(&str, &str)] = &[
    ("java-analyzer.toml", MANUAL_CONFIG),
    ("src/app/Greeter.java", GREETER),
    ("src/app/Main.java", MAIN),
    (
        "src/org/springframework/context/ApplicationEventPublisher.java",
        "package org.springframework.context;\npublic interface ApplicationEventPublisher { void publishEvent(Object event); }\n",
    ),
    (
        "src/org/springframework/context/event/EventListener.java",
        "package org.springframework.context.event;\npublic @interface EventListener { Class<?>[] value() default {}; Class<?>[] classes() default {}; }\n",
    ),
    ("src/app/Placed.java", "package app;\nclass Placed {}\n"),
    ("src/app/Cancelled.java", "package app;\nclass Cancelled {}\n"),
    ("src/app/Orders.java", ORDERS_PUBLISHER),
    ("src/app/Mail.java", MAIL_LISTENER),
];

// `"订单😀"` 在前：列按 UTF-16 计
const ORDERS_PUBLISHER: &str = "package app;\nimport org.springframework.context.ApplicationEventPublisher;\nclass Orders {\n    ApplicationEventPublisher events;\n    void place() { log(\"订单😀\"); events.publishEvent(new Placed()); }\n    void log(String text) {}\n}\n";

const MAIL_LISTENER: &str = "package app;\nimport org.springframework.context.event.EventListener;\nclass Mail {\n    @EventListener void onPlaced(Placed event) {}\n    @EventListener void onCancelled(Cancelled event) {}\n}\n";

/// 每个标记一行：`名字@行:列 方向 -> 标签@文件:行:列, ...`
fn event_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springEventMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    let start = |range: &serde_json::Value| {
        format!("{}:{}", range["start"]["line"], range["start"]["character"])
    };
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    let location = &t["location"];
                    let uri = location["uri"].as_str().unwrap();
                    format!(
                        "{}@{}:{}",
                        t["label"].as_str().unwrap(),
                        uri.rsplit('/').next().unwrap(),
                        start(&location["range"])
                    )
                })
                .collect();
            format!(
                "{}@{} {} -> {}",
                m["name"].as_str().unwrap(),
                start(&m["range"]),
                m["direction"].as_str().unwrap(),
                targets.join(", ")
            )
        })
        .collect()
}

#[test]
fn spring_event_markers_follow_edits_in_other_files() {
    let project = TempProject::new(EVENT_FILES);
    let capabilities =
        json!({ "experimental": { "java-analyzer/springEventMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let orders = project.url("src/app/Orders.java");
    client.open(&orders, ORDERS_PUBLISHER);
    let mail = project.url("src/app/Mail.java");
    client.open(&mail, MAIL_LISTENER);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springEventMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);
    assert_eq!(
        event_markers(&mut client, &orders),
        ["publishEvent@4:39 toListener -> Mail.onPlaced@Mail.java:3:24"]
    );
    assert_eq!(
        event_markers(&mut client, &mail),
        ["onPlaced@3:24 toPublisher -> Orders.place@Orders.java:4:39"]
    );

    // 没有保存的修改：改成发布另一个事件，两边的标记都跟着变
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": orders, "version": 2 },
            "contentChanges": [{ "text": ORDERS_PUBLISHER.replace("new Placed()", "new Cancelled()") }],
        }),
    );
    client.wait_notification("java-analyzer/springEventMarkersChanged", |_| true);
    assert_eq!(
        event_markers(&mut client, &mail),
        ["onCancelled@4:24 toPublisher -> Orders.place@Orders.java:4:39"]
    );
    assert_eq!(
        event_markers(&mut client, &orders),
        ["publishEvent@4:39 toListener -> Mail.onCancelled@Mail.java:4:24"]
    );

    // 去掉监听器的注解：发布处没有目标，不再有标记
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": mail, "version": 2 },
            "contentChanges": [{ "text": MAIL_LISTENER.replace("@EventListener ", "") }],
        }),
    );
    assert!(event_markers(&mut client, &orders).is_empty());
    client.shutdown();
}

#[test]
fn spring_event_markers_changed_needs_the_client_capability() {
    let project = TempProject::new(EVENT_FILES);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let orders = project.url("src/app/Orders.java");
    client.open(&orders, ORDERS_PUBLISHER);
    wait_until_loaded(&mut client, &project);
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(event_markers(&mut client, &orders).len(), 1);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springEventMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn extract_interface_info_and_edit() {
    let project = TempProject::new(&[(
        "src/app/MainImpl.java",
        "package app;\npublic class MainImpl {\n    public void hello() {}\n    public int count() { return 1; }\n}\n",
    )]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    let url = project.url("src/app/MainImpl.java");
    let text = std::fs::read_to_string(project.path("src/app/MainImpl.java")).unwrap();
    client.open(&url, &text);
    let position = json!({ "line": 1, "character": 16 });

    let info = client.request_raw(
        "java-analyzer/extractInterfaceInfo",
        json!({ "textDocument": { "uri": url }, "position": position }),
    );
    assert_eq!(info["interfaceName"], "Main");
    assert_eq!(info["packages"], json!(["app"]));
    let members = info["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["name"], "hello");
    assert_eq!(members[0]["typeName"], "void");
    assert_eq!(members[0]["parameters"], json!([]));
    assert_eq!(members[0]["handleIdentifier"], "hello()");
    let handle = members[0]["handleIdentifier"].as_str().unwrap().to_owned();

    let result = client.request_raw(
        "java-analyzer/extractInterface",
        json!({
            "textDocument": { "uri": url },
            "position": position,
            "name": "Main",
            "package": "app",
            "members": [handle],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    assert!(changes
        .iter()
        .any(|c| c["kind"] == "create" && c["uri"].as_str().unwrap().ends_with("/Main.java")));
    let created_uri = changes.iter().find(|c| c["kind"] == "create").unwrap()["uri"].clone();
    let created = changes
        .iter()
        .find(|c| c["edits"].is_array() && c["textDocument"]["uri"] == created_uri)
        .unwrap()["edits"][0]["newText"]
        .as_str()
        .unwrap();
    assert!(created.contains("public interface Main {"));
    assert!(created.contains("void hello();"));
    assert!(!created.contains("count();"));
    let class_edit = changes
        .iter()
        .find(|c| c["edits"].is_array() && c["textDocument"]["uri"] == json!(url))
        .unwrap();
    let edits = class_edit["edits"].as_array().unwrap();
    assert!(edits.iter().any(|e| e["newText"] == " implements Main"));
    assert!(edits.iter().any(|e| e["newText"] == "@Override\n    "));

    // 同名类已存在时只返回问题，编辑为 null（服务器不保存状态，可用同一会话再试）
    let conflict = client.request_raw(
        "java-analyzer/extractInterface",
        json!({
            "textDocument": { "uri": url },
            "position": position,
            "name": "MainImpl",
            "package": "app",
            "members": [handle],
        }),
    );
    assert_eq!(conflict["edit"], Value::Null);
    assert_eq!(conflict["problems"][0]["severity"], "error");

    // 不传 package 时用类所在的包；别的包、关键字、已经不存在的方法都只返回问题
    let request = |client: &mut Client, extra: Value| {
        let mut params =
            json!({ "textDocument": { "uri": url }, "position": position, "name": "Main" });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        client.request_raw("java-analyzer/extractInterface", params)
    };
    let default_package = request(&mut client, json!({}));
    assert_eq!(default_package["problems"], json!([]));
    assert!(default_package["edit"]["documentChanges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["edits"][0]["newText"]
            .as_str()
            .is_some_and(|t| t.starts_with("package app;\n"))));
    for extra in [
        json!({ "package": "other" }),
        json!({ "name": "class" }),
        json!({ "members": ["gone()"] }),
    ] {
        let result = request(&mut client, extra.clone());
        assert_eq!(result["edit"], Value::Null, "{extra}");
        assert_eq!(result["problems"][0]["severity"], "error", "{extra}");
    }
    client.shutdown();

    // 客户端不能在编辑里建文件时不给编辑
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, &text);
    let result = client.request_raw(
        "java-analyzer/extractInterface",
        json!({ "textDocument": { "uri": url }, "position": position, "name": "Main" }),
    );
    assert_eq!(result["edit"], Value::Null);
    assert_eq!(result["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn change_signature_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Shape.java",
            "package app;\npublic class Shape {\n    public void scale(String label, double factor) {}\n    public Shape(int size) {}\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    void run(Shape shape) { shape.scale(\"x\", 2.0); }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Shape.java");
    let text = std::fs::read_to_string(project.path("src/app/Shape.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/changeSignatureInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 16 } }),
    );
    assert_eq!(info["isConstructor"], false);
    assert_eq!(info["modifier"], "public");
    assert_eq!(info["returnType"], "void");
    assert_eq!(info["methodName"], "scale");
    assert_eq!(info["parameters"][1]["type"], "double");
    assert_eq!(info["exceptions"], json!([]));

    let ctor = client.request_raw(
        "java-analyzer/changeSignatureInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 3, "character": 18 } }),
    );
    assert_eq!(ctor["isConstructor"], true);
    assert_eq!(ctor["returnType"], "");
    assert_eq!(ctor["methodName"], "Shape");

    let result = client.request_raw(
        "java-analyzer/changeSignature",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 16 },
            "isConstructor": false,
            "modifier": "public",
            "returnType": "void",
            "methodName": "scale",
            "parameters": [
                { "name": "label", "type": "String" },
                { "name": "factor", "type": "double" },
                { "name": "round", "type": "boolean", "defaultValue": "false" },
            ],
            "exceptions": [],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("boolean round"), "{json}");
    assert!(json.contains("2.0, false"), "{json}");

    // 非法的新签名只返回问题，编辑为 null
    let refused = client.request_raw(
        "java-analyzer/changeSignature",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 16 },
            "modifier": "public",
            "returnType": "",
            "methodName": "scale",
            "parameters": [],
        }),
    );
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn invert_boolean_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Door.java",
            "package app;\npublic class Door {\n    public boolean open;\n    public boolean locked;\n    void toggle(boolean b) { open &= b; locked = b; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    boolean run(Door door) { return !door.locked; }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Door.java");
    let text = std::fs::read_to_string(project.path("src/app/Door.java")).unwrap();
    client.open(&url, &text);
    let at = |line: u32, character: u32| json!({ "textDocument": { "uri": url }, "position": { "line": line, "character": character } });

    let info = client.request_raw("java-analyzer/invertBooleanInfo", at(3, 20));
    assert_eq!(info["kind"], "field");
    assert_eq!(info["name"], "locked");
    assert_eq!(info["suggestedName"], "notLocked");
    assert_eq!(info["problems"], json!([]));

    let mut params = at(3, 20);
    params["newName"] = json!("unlocked");
    let result = client.request_raw("java-analyzer/invertBoolean", params);
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("unlocked = true"), "{json}");
    assert!(json.contains("!b"), "{json}");
    assert!(json.contains("\"newText\":\"door.unlocked\""), "{json}");

    // `open &= b` 不能改写：Info 列出问题，Edit 只返回问题
    let info = client.request_raw("java-analyzer/invertBooleanInfo", at(2, 20));
    assert_eq!(info["problems"][0]["severity"], "error");
    assert!(
        info["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("&="),
        "{info}"
    );
    let mut params = at(2, 20);
    params["newName"] = json!("closed");
    let refused = client.request_raw("java-analyzer/invertBoolean", params);
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");

    // 不是布尔符号
    let none = client.request_raw("java-analyzer/invertBooleanInfo", at(1, 15));
    assert_eq!(none, Value::Null);
    client.shutdown();
}

#[test]
fn invert_boolean_lsp_preserves_nan_semantics() {
    // The exact transformed source below is executable Java, including NaN,
    // infinities, signed zero, and boxed/mixed comparisons.
    let original = r#"public class Compare {
    public static boolean compare(double x, Float y, int z, int op) {
        if (op == 0) return x < y;
        if (op == 1) return x > y;
        if (op == 2) return x <= z;
        if (op == 3) return z >= y;
        if (op == 4) return z < 1;
        if (op == 5) return x == y;
        return x != y;
    }
    public static void main(String[] args) {
        for (double x : new double[]{Double.NaN, Double.NEGATIVE_INFINITY, -1.0, -0.0, 0.0, 1.0, Double.POSITIVE_INFINITY}) {
            for (float y : new float[]{Float.NaN, Float.NEGATIVE_INFINITY, -1.0f, -0.0f, 0.0f, 1.0f, Float.POSITIVE_INFINITY}) {
                for (int z : new int[]{-1, 0, 1}) {
                    for (int op = 0; op < 7; op++) {
                        System.out.println(compare(x, y, z, op));
                    }
                }
            }
        }
    }
}
"#;
    let expected = r#"public class Compare {
    public static boolean notCompare(double x, Float y, int z, int op) {
        if (op == 0) return !(x < y);
        if (op == 1) return !(x > y);
        if (op == 2) return !(x <= z);
        if (op == 3) return !(z >= y);
        if (op == 4) return z >= 1;
        if (op == 5) return x != y;
        return x == y;
    }
    public static void main(String[] args) {
        for (double x : new double[]{Double.NaN, Double.NEGATIVE_INFINITY, -1.0, -0.0, 0.0, 1.0, Double.POSITIVE_INFINITY}) {
            for (float y : new float[]{Float.NaN, Float.NEGATIVE_INFINITY, -1.0f, -0.0f, 0.0f, 1.0f, Float.POSITIVE_INFINITY}) {
                for (int z : new int[]{-1, 0, 1}) {
                    for (int op = 0; op < 7; op++) {
                        System.out.println(!notCompare(x, y, z, op));
                    }
                }
            }
        }
    }
}
"#;
    let project = TempProject::new(&[("src/Compare.java", original)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Compare.java");
    client.open(&url, original);
    let mut params = json!({
        "textDocument": { "uri": url },
        "position": { "line": 1, "character": 27 }
    });
    let info = client.request_raw("java-analyzer/invertBooleanInfo", params.clone());
    assert_eq!(info["name"], "compare");
    assert_eq!(info["problems"], json!([]));
    params["newName"] = json!("notCompare");
    let result = client.request_raw("java-analyzer/invertBoolean", params);
    assert_eq!(result["problems"], json!([]));
    let transformed = apply_lsp_edits(original, &result["edit"]["changes"][url.as_str()]);
    assert_eq!(transformed, expected);
    client.shutdown();
}

#[test]
fn introduce_parameter_object_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Shop.java",
            "package app;\npublic class Shop {\n    public String charge(String customer, int amount, String currency) {\n        return customer + amount + currency;\n    }\n    public void rest(int... values) {}\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    String run(Shop shop) { return shop.charge(\"a\", 1, \"EUR\"); }\n}\n",
        ),
    ]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    let url = project.url("src/app/Shop.java");
    let text = std::fs::read_to_string(project.path("src/app/Shop.java")).unwrap();
    client.open(&url, &text);
    let at = |line: u32, character: u32| json!({ "textDocument": { "uri": url }, "position": { "line": line, "character": character } });

    let info = client.request_raw("java-analyzer/introduceParameterObjectInfo", at(2, 20));
    assert_eq!(info["isConstructor"], false);
    assert_eq!(info["methodName"], "charge");
    assert_eq!(info["suggestedClassName"], "ChargeParameter");
    assert_eq!(info["suggestedParameterName"], "chargeParameter");
    assert_eq!(info["package"], "app");
    assert_eq!(
        info["parameters"][1],
        json!({ "name": "amount", "type": "int" })
    );
    assert_eq!(info["problems"], json!([]));

    let mut params = at(2, 20);
    params["parameters"] = json!(["amount", "currency"]);
    params["className"] = json!("ChargeParameter");
    params["package"] = json!("app");
    params["kind"] = json!("record");
    let result = client.request_raw("java-analyzer/introduceParameterObject", params);
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(
        json.contains("charge(String customer, ChargeParameter chargeParameter)"),
        "{json}"
    );
    assert!(json.contains("chargeParameter.amount()"), "{json}");
    assert!(
        json.contains("new ChargeParameter(1, \\\"EUR\\\")"),
        "{json}"
    );
    assert!(
        json.contains("public record ChargeParameter(int amount, String currency)"),
        "{json}"
    );
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    assert!(changes.iter().any(|c| c["kind"] == "create"
        && c["uri"]
            .as_str()
            .unwrap()
            .ends_with("/ChargeParameter.java")));

    // 可变参数不能收进对象：只返回问题，编辑为 null
    let mut params = at(5, 20);
    params["parameters"] = json!(["values"]);
    params["className"] = json!("Values");
    params["kind"] = json!("class");
    let refused = client.request_raw("java-analyzer/introduceParameterObject", params);
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");

    // 不在方法声明上
    let none = client.request_raw("java-analyzer/introduceParameterObjectInfo", at(1, 15));
    assert_eq!(none, Value::Null);
    client.shutdown();
}

#[test]
fn extract_superclass_info_and_edit() {
    let text = "package app;\npublic class Dog {\n    public int bark() { return 1; }\n    public int wag() { return 2; }\n}\n";
    let project = TempProject::new(&[("src/app/Dog.java", text)]);
    let url = project.url("src/app/Dog.java");
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "workspaceEdit": {
            "documentChanges": true,
            "resourceOperations": ["create"]
        } } }),
    );
    client.open(&url, text);

    let at = |line: u32, character: u32| {
        json!({
            "textDocument": { "uri": url },
            "position": { "line": line, "character": character },
        })
    };
    // Edit can run before Info: the server does not persist selections or dialog state.
    let mut params = at(1, 13);
    params["name"] = json!("Animal");
    params["members"] = json!(["method:wag()", "method:bark()"]);
    params["abstractMembers"] = json!(["method:bark()"]);
    let result = client.request_raw("java-analyzer/extractSuperclass", params.clone());

    let info = client.request_raw("java-analyzer/extractSuperclassInfo", at(2, 16));
    assert_eq!(info["className"], "Dog");
    assert_eq!(info["suggestedName"], "DogBase");
    assert_eq!(info["package"], "app");
    assert_eq!(info["problems"], json!([]));
    let members = info["members"].as_array().unwrap();
    let bark = members
        .iter()
        .find(|member| member["id"] == "method:bark()")
        .unwrap();
    assert_eq!(bark["kind"], "method");
    assert_eq!(bark["abstractable"], true);
    assert_eq!(bark["selected"], true);
    assert!(members.iter().any(|member| member["id"] == "method:wag()"));
    assert_eq!(result["problems"], json!([]), "{result}");
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    let animal = project.url("src/app/Animal.java");
    assert_eq!(changes.len(), 3, "{result}");
    // A stale destination should make CreateFile fail before changing the subclass.
    assert_eq!(changes[0]["kind"], "create");
    assert_eq!(changes[0]["uri"], animal.as_str());
    assert_eq!(changes[0]["options"]["overwrite"], false);
    assert_eq!(changes[0]["options"]["ignoreIfExists"], false);
    assert_eq!(changes[1]["textDocument"]["uri"], animal.as_str());
    let parent_text = changes[1]["edits"][0]["newText"].as_str().unwrap();
    assert!(
        parent_text.contains("abstract class Animal"),
        "{parent_text}"
    );
    assert!(
        parent_text
            .lines()
            .any(|line| line.contains("abstract") && line.contains("int bark();")),
        "{parent_text}"
    );
    assert!(parent_text.contains("int wag()"), "{parent_text}");
    assert_eq!(changes[2]["textDocument"]["uri"], url.as_str());
    let child_text = apply_lsp_edits(text, &changes[2]["edits"]);
    assert!(
        child_text.contains("class Dog extends Animal"),
        "{child_text}"
    );
    assert!(
        child_text.contains("int bark() { return 1; }"),
        "{child_text}"
    );
    assert!(!child_text.contains("int wag()"), "{child_text}");
    assert!(!project.path("src/app/Animal.java").exists());

    let mut stale = params.clone();
    stale["members"] = json!(["method:removed()"]);
    stale["abstractMembers"] = json!([]);
    let refused = client.request_raw("java-analyzer/extractSuperclass", stale);
    assert_eq!(refused["edit"], Value::Null, "{refused}");
    assert_eq!(refused["problems"][0]["severity"], "error", "{refused}");

    let none = client.request_raw("java-analyzer/extractSuperclassInfo", at(0, 8));
    assert_eq!(none, Value::Null);
    client.shutdown();

    // A plain changes map cannot create the superclass file.
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, text);
    let refused = client.request_raw("java-analyzer/extractSuperclass", params);
    assert_eq!(refused["edit"], Value::Null, "{refused}");
    assert_eq!(refused["problems"][0]["severity"], "error", "{refused}");
    client.shutdown();
}

#[test]
fn pull_up_info_and_edit_move_dependencies() {
    let project = TempProject::new(&[
        (
            "src/app/Animal.java",
            "package app;\npublic class Animal {\n}\n",
        ),
        (
            "src/app/Dog.java",
            "package app;\npublic class Dog extends Animal {\n    int tail;\n    int wag() { return tail; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    int run(Dog dog) { return dog.wag(); }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let dog_url = project.url("src/app/Dog.java");
    let dog_text = std::fs::read_to_string(project.path("src/app/Dog.java")).unwrap();
    client.open(&dog_url, &dog_text);

    let info = client.request_raw(
        "java-analyzer/pullUpInfo",
        json!({ "textDocument": { "uri": dog_url }, "position": { "line": 1, "character": 13 } }),
    );
    assert_eq!(info["className"], "Dog");
    assert_eq!(info["targets"][0]["id"], "app.Animal");
    assert!(info["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|member| member["id"] == "method:wag()"));
    assert!(info["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|member| member["id"] == "field:tail"));

    let result = client.request_raw(
        "java-analyzer/pullUp",
        json!({
            "textDocument": { "uri": dog_url },
            "position": { "line": 1, "character": 13 },
            "target": "app.Animal",
            "members": [{ "id": "method:wag()", "makeAbstract": false }],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("int tail;"), "{json}");
    assert!(json.contains("int wag()"), "{json}");
    assert!(json.contains("return tail;"), "{json}");
    client.shutdown();
}

#[test]
fn push_down_info_and_edit_reach_direct_subclasses() {
    let project = TempProject::new(&[
        (
            "src/app/Animal.java",
            "package app;\npublic class Animal {\n    String name;\n    String describe() { return name; }\n}\n",
        ),
        ("src/app/Dog.java", "package app;\npublic class Dog extends Animal {\n}\n"),
        ("src/app/Cat.java", "package app;\npublic class Cat extends Animal {\n}\n"),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Animal.java");
    let text = std::fs::read_to_string(project.path("src/app/Animal.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/pushDownInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 1, "character": 13 } }),
    );
    assert_eq!(info["className"], "Animal");
    let mut targets: Vec<String> = info["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| target["id"].as_str().unwrap().to_owned())
        .collect();
    targets.sort();
    assert_eq!(targets, ["app.Cat", "app.Dog"]);

    let result = client.request_raw(
        "java-analyzer/pushDown",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "members": [{ "id": "method:describe()", "makeAbstract": true }],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("abstract String describe();"), "{json}");
    assert!(json.contains("\"abstract \""), "{json}");
    assert!(json.contains("abstract String describe();"), "{json}");
    assert_eq!(json.matches("@Override").count(), 2, "{json}");
    client.shutdown();
}

#[test]
fn move_static_member_to_another_class() {
    let project = TempProject::new(&[
        (
            "src/a/Source.java",
            "package a;\npublic class Source {\n    public static int util(int x) { return x + 1; }\n}\n",
        ),
        ("src/b/Target.java", "package b;\npublic class Target {\n}\n"),
        (
            "src/c/Main.java",
            "package c;\nclass Main {\n    int run() { return a.Source.util(2); }\n}\n",
        ),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/a/Source.java");
    let text = std::fs::read_to_string(project.path("src/a/Source.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/moveInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 24 } }),
    );
    assert_eq!(info["kind"], "staticMember");
    assert_eq!(info["topLevel"], false);
    assert_eq!(info["destinations"], json!([]));

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 24 },
            "kind": "staticMember",
            "destination": { "kind": "class", "id": "b.Target", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("static int util"), "{json}");
    assert!(json.contains("import b.Target;"), "{json}");
    assert!(json.contains("\"newText\":\"Target\""), "{json}");
    client.shutdown();
}

/// 一个文件只改一次 package 声明：同一批里的改名和目录移动不能再改被删掉的那段。
#[test]
fn a_batch_edits_a_removed_package_declaration_once() {
    const CAT: &str = "package /** @see Bee */ app;\nclass Cat { Dog dog; }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Cat.java", CAT),
        ("src/app/Dog.java", "package app;\npublic class Dog {}\n"),
        ("src/app/Bee.java", "package app;\npublic class Bee {}\n"),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let file =
        |old: &str, new: &str| json!({ "oldUri": project.url(old), "newUri": project.url(new) });
    let cat = file("src/app/Cat.java", "src/Cat.java");
    for (other, import) in [
        (
            file("src/app/Bee.java", "src/app/Be.java"),
            "import app.Dog;",
        ),
        (file("src/app", "src/lib"), "import lib.Dog;"),
    ] {
        for files in [[&cat, &other], [&other, &cat]] {
            let edit = client.request_raw("workspace/willRenameFiles", json!({ "files": files }));
            let edits = edit["changes"][project.url("src/app/Cat.java").as_str()]
                .as_array()
                .unwrap();
            assert_eq!(edits.len(), 1, "{edit}");
            assert_eq!(
                edits[0]["range"],
                json!({
                    "start": { "line": 0, "character": 0 },
                    "end": position_of(CAT, "app;", 0, 4),
                })
            );
            assert!(
                edits[0]["newText"].as_str().unwrap().contains(import),
                "{edit}"
            );
        }
    }
    client.shutdown();
}

#[test]
fn move_file_to_another_package_renames_it() {
    let project = TempProject::new(&[
        (
            "src/app/Dog.java",
            "package app;\npublic class Dog {\n    public int bark() { return 1; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    int run(Dog dog) { return dog.bark(); }\n}\n",
        ),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/app/Dog.java");
    let text = std::fs::read_to_string(project.path("src/app/Dog.java")).unwrap();
    client.open(&url, &text);

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "kind": "type",
            "destination": { "kind": "package", "id": "app.text", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("\"newText\":\"app.text\""), "{json}");
    assert!(json.contains("rename"), "{json}");
    assert!(json.contains("text/Dog.java"), "{json}");
    client.shutdown();

    // Without `rename` the handler refuses instead of returning a partial edit.
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, &text);
    let refused = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "kind": "type",
            "destination": { "kind": "package", "id": "app.text", "name": "" },
        }),
    );
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn moving_sole_type_deletes_saved_source_only_with_safe_client_capabilities() {
    let clean = "package a;\npublic class Source {\n    public int value() { return 7; }\n}\n";
    for (disk, opened, resource_delete, failure_handling, expect_delete) in [
        (clean, clean, true, Some("abort"), true),
        (clean, clean, true, Some("transactional"), true),
        (clean, clean, true, Some("textOnlyTransactional"), true),
        (clean, clean, false, Some("abort"), false),
        (clean, clean, true, None, false),
        (clean, clean, true, Some("undo"), false),
        // A valid but unsaved source may be moved as text; never delete it.
        (
            clean,
            "package a;\npublic class Source {\n    public int value() { return 8; }\n}\n",
            true,
            Some("abort"),
            false,
        ),
        // A file header comment and another top-level declaration must survive.
        (
            "package a;\npublic class Source {}\n// Keep this note.\n",
            "package a;\npublic class Source {}\n// Keep this note.\n",
            true,
            Some("abort"),
            false,
        ),
        (
            "package a;\npublic class Source {}\nclass Other {}\n",
            "package a;\npublic class Source {}\nclass Other {}\n",
            true,
            Some("abort"),
            false,
        ),
    ] {
        let project = TempProject::new(&[
            ("src/a/Source.java", disk),
            ("src/b/Target.java", "package b;\npublic class Target {}\n"),
            (
                "src/c/User.java",
                "package c;\nclass User { a.Source value; }\n",
            ),
        ]);
        // A macOS temporary path can be accessed through a symlink.
        // Test the positive case using the actual non-aliased directory.
        #[cfg(unix)]
        let project = {
            let mut project = project;
            project.root = project.root.canonicalize().unwrap();
            project
        };
        let resource_ops = if resource_delete {
            json!(["create", "rename", "delete"])
        } else {
            json!(["create", "rename"])
        };
        let mut edit_caps = json!({ "documentChanges": true, "resourceOperations": resource_ops });
        if let Some(kind) = failure_handling {
            edit_caps["failureHandling"] = json!(kind);
        }
        let mut client = Client::start(
            &project.root,
            json!({ "workspace": { "workspaceEdit": edit_caps } }),
        );
        let source = project.url("src/a/Source.java");
        let target = project.url("src/b/Target.java");
        client.open(&source, opened);
        let result = client.request_raw(
            "java-analyzer/move",
            json!({
                "textDocument": { "uri": source }, "position": { "line": 1, "character": 14 },
                "kind": "type", "destination": { "kind": "class", "id": "b.Target", "name": "" },
            }),
        );
        assert_eq!(result["problems"], json!([]), "{result}");
        let ops = result["edit"]["documentChanges"].as_array();
        if expect_delete {
            let ops = ops.expect("versioned move and resource operation");
            let delete = ops.last().unwrap();
            assert_eq!(delete["kind"], "delete", "{result}");
            assert_eq!(delete["uri"], json!(source), "{result}");
            assert_eq!(delete["options"]["recursive"], false, "{result}");
            assert_eq!(delete["options"]["ignoreIfNotExists"], false, "{result}");
            let source_edit = &ops[ops.len() - 2];
            assert_eq!(
                source_edit["textDocument"]["uri"],
                json!(source),
                "{result}"
            );
            assert_eq!(source_edit["textDocument"]["version"], 1, "{result}");
            assert!(
                ops[..ops.len() - 2]
                    .iter()
                    .any(|op| op["textDocument"]["uri"] == json!(target)),
                "{result}"
            );
        } else {
            assert!(
                ops.is_none_or(|ops| ops.iter().all(|op| op["kind"] != "delete")),
                "{result}"
            );
            assert!(!result["edit"].is_null(), "{result}");
        }
        assert_eq!(
            std::fs::read_to_string(project.path("src/a/Source.java")).unwrap(),
            disk
        );
        client.shutdown();
    }
}

#[test]
fn moving_closed_source_retains_the_file_even_with_delete_capability() {
    let project = TempProject::new(&[
        ("src/a/Source.java", "package a;\npublic class Source {}\n"),
        ("src/b/Target.java", "package b;\npublic class Target {}\n"),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["delete"], "failureHandling": "abort" } }
        }),
    );
    client.open(
        &project.url("src/b/Target.java"),
        "package b;\npublic class Target {}\n",
    );
    let source = project.url("src/a/Source.java");
    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": source }, "position": { "line": 1, "character": 14 },
            "kind": "type", "destination": { "kind": "class", "id": "b.Target", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]), "{result}");
    assert!(!result["edit"].is_null(), "{result}");
    assert!(
        result["edit"]["documentChanges"]
            .as_array()
            .is_none_or(|ops| ops.iter().all(|op| op["kind"] != "delete")),
        "{result}"
    );
    client.shutdown();
}

#[test]
fn moving_nested_type_never_deletes_the_enclosing_source() {
    let source_text = "package a;\npublic class Source {\n    public static class Inner {}\n}\n";
    let project = TempProject::new(&[
        ("src/a/Source.java", source_text),
        ("src/b/Target.java", "package b;\npublic class Target {}\n"),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["delete"], "failureHandling": "abort" } }
        }),
    );
    let source = project.url("src/a/Source.java");
    client.open(&source, source_text);
    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": source }, "position": { "line": 2, "character": 25 },
            "kind": "type", "destination": { "kind": "class", "id": "b.Target", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]), "{result}");
    assert!(!result["edit"].is_null(), "{result}");
    assert!(
        result["edit"]["documentChanges"]
            .as_array()
            .is_none_or(|ops| ops.iter().all(|op| op["kind"] != "delete")),
        "{result}"
    );
    client.shutdown();
}

#[test]
fn move_type_to_new_file_with_a_name() {
    let project = TempProject::new(&[(
        "src/app/Outer.java",
        "package app;\nclass Outer {\n    static class Inner {\n    }\n}\n",
    )]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/app/Outer.java");
    let text = std::fs::read_to_string(project.path("src/app/Outer.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/moveInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 13 } }),
    );
    assert_eq!(info["kind"], "type");
    assert_eq!(info["topLevel"], false);
    assert_eq!(info["destinations"][0]["kind"], "newFile");
    assert_eq!(info["destinations"][0]["name"], "Inner");

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 13 },
            "kind": "type",
            "destination": { "kind": "newFile", "id": "newFile", "name": "Inner" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("Inner.java"), "{json}");
    assert!(json.contains("class Inner"), "{json}");
    client.shutdown();
}

#[test]
fn move_refuses_a_kind_mismatch() {
    let project = TempProject::new(&[(
        "src/app/Outer.java",
        "package app;\nclass Outer {\n    static class Inner {\n    }\n}\n",
    )]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/app/Outer.java");
    let text = std::fs::read_to_string(project.path("src/app/Outer.java")).unwrap();
    client.open(&url, &text);

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 13 },
            "kind": "staticMember",
            "destination": { "kind": "class", "id": "app.Outer", "name": "" },
        }),
    );
    assert_eq!(result["edit"], Value::Null);
    assert_eq!(result["problems"][0]["severity"], "error");
    let message = result["problems"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("no longer") || message.contains("不再是"),
        "{message}"
    );
    client.shutdown();
}

#[test]
fn move_instance_method_to_a_parameter() {
    let project = TempProject::new(&[
        (
            "src/app/A.java",
            "package app;\nclass A {\n    int value;\n    int m(B b) { return value + b.other(); }\n}\n",
        ),
        (
            "src/app/B.java",
            "package app;\nclass B {\n    int other() { return 2; }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/A.java");
    let text = std::fs::read_to_string(project.path("src/app/A.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/moveInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 3, "character": 8 } }),
    );
    assert_eq!(info["kind"], "instanceMethod");
    assert_eq!(info["topLevel"], false);
    assert!(info["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |destination| destination["kind"] == "parameter" && destination["id"] == "parameter:b"
        ));

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 3, "character": 8 },
            "kind": "instanceMethod",
            "destination": { "kind": "parameter", "id": "parameter:b", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("int m(A a)"), "{json}");
    assert!(json.contains("a.value"), "{json}");
    client.shutdown();
}

#[test]
fn java_identifiers_reference_and_rename_ranges() {
    let decl = "class A { static int value; }";
    let usage = r"class B { int read() { return A.v\u200Calue; } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/A.java", decl),
        ("src/B.java", usage),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let a = project.url("src/A.java");
    let b = project.url("src/B.java");
    client.open(&a, decl);
    client.open(&b, usage);
    let pos = position_of(decl, "value", 0, 0);
    let use_range = json!({"start": position_of(usage, r"v\u200Calue", 0, 0), "end":position_of(usage, ";", 0, 0)});
    let decl_range = json!({"start":pos, "end":position_of(decl, ";", 0, 0)});
    let refs = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument":{"uri":a}, "position":pos, "context":{"includeDeclaration":false}
        }),
    );
    assert_eq!(refs, json!([{"uri":b,"range":use_range}]));
    let edit = client.request_raw(
        "textDocument/rename",
        json!({
            "textDocument":{"uri":a}, "position":pos, "newName":"price"
        }),
    );
    assert_eq!(
        edit["changes"],
        json!({
            (a.as_str()):[{"range":decl_range,"newText":"price"}],
            (b.as_str()):[{"range":use_range,"newText":"price"}]
        })
    );
    client.shutdown();
}

/// 引用分类（#181）只改内部元数据：`textDocument/references` 仍以普通 `Location` 返回
/// 读、写、复合赋值和 `++` 的全部位置，顺序按位置。
#[test]
fn references_locations_are_unchanged_for_classified_field_accesses() {
    let foo = "package app;\n\nclass Foo {\n    int value;\n\n    int read() {\n        return value;\n    }\n\n    void write() {\n        value = 1;\n    }\n\n    void compound() {\n        value += 2;\n    }\n\n    void increment() {\n        value++;\n    }\n\n    void receiver(Foo other) {\n        other.value = 3;\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Foo.java", foo)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Foo.java");
    client.open(&url, foo);

    let request = |client: &mut Client, include_declaration: bool| {
        client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(foo, "value;", 0, 4),
                "context": { "includeDeclaration": include_declaration },
            }),
        )
    };
    let locations = |result: &Value| -> Vec<(String, Value)> {
        result
            .as_array()
            .expect("references 应当返回数组")
            .iter()
            .map(|location| {
                // 线上格式仍是 `Location`：只有 `uri` 和 `range`
                assert_eq!(
                    location.as_object().map(|object| object.len()),
                    Some(2),
                    "{location}"
                );
                (
                    location["uri"].as_str().unwrap_or_default().to_owned(),
                    location["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let without_declaration = request(&mut client, false);
    assert_eq!(
        locations(&without_declaration),
        vec![
            (url.to_string(), position_of(foo, "return value", 0, 7)),
            (url.to_string(), position_of(foo, "value = 1", 0, 0)),
            (url.to_string(), position_of(foo, "value += 2", 0, 0)),
            (url.to_string(), position_of(foo, "value++", 0, 0)),
            (url.to_string(), position_of(foo, "other.value", 0, 6)),
        ],
        "{without_declaration}"
    );

    let with_declaration = request(&mut client, true);
    let mut expected = vec![(url.to_string(), position_of(foo, "int value;", 0, 4))];
    expected.extend(locations(&without_declaration));
    assert_eq!(locations(&with_declaration), expected, "{with_declaration}");
    client.shutdown();
}

#[test]
fn escaped_pairs_reference_and_rename_ranges() {
    let decl = "class A { static int 𐐀value; }";
    let usage = r"class B { int read() { return A.\uD801\uDC00value; } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/A.java", decl),
        ("src/B.java", usage),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let a = project.url("src/A.java");
    let b = project.url("src/B.java");
    client.open(&a, decl);
    client.open(&b, usage);
    let pos = position_of(decl, "𐐀value", 0, 0);
    let use_range = json!({"start": position_of(usage, r"\uD801\uDC00value", 0, 0), "end":position_of(usage, ";", 0, 0)});
    let decl_range = json!({"start":pos, "end":position_of(decl, ";", 0, 0)});
    let refs = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument":{"uri":a}, "position":pos, "context":{"includeDeclaration":false}
        }),
    );
    assert_eq!(refs, json!([{"uri":b,"range":use_range}]));
    let edit = client.request_raw(
        "textDocument/rename",
        json!({
            "textDocument":{"uri":a}, "position":pos, "newName":"price"
        }),
    );
    assert_eq!(
        edit["changes"],
        json!({
            (a.as_str()):[{"range":decl_range,"newText":"price"}],
            (b.as_str()):[{"range":use_range,"newText":"price"}]
        })
    );
    client.shutdown();
}

/// 方法引用会记为 `Unknown`，但 `textDocument/references` 仍把调用点和 `::` 一起返回。
#[test]
fn references_locations_are_unchanged_for_calls_and_method_references() {
    let handler = "package app;\n\ninterface Consumer {\n    void accept(int n);\n}\n\nclass Handler {\n    private int total;\n\n    void setTotal(int total) {\n        this.total = total;\n    }\n\n    void call(Handler handler) {\n        handler.setTotal(1);\n    }\n\n    void reference(Handler handler) {\n        Consumer consumer = handler::setTotal;\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Handler.java", handler)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Handler.java");
    client.open(&url, handler);

    let request = |client: &mut Client, include_declaration: bool| {
        client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(handler, "void setTotal", 0, 5),
                "context": { "includeDeclaration": include_declaration },
            }),
        )
    };
    let starts = |result: &Value| -> Vec<(String, Value)> {
        result
            .as_array()
            .expect("references 应当返回数组")
            .iter()
            .map(|location| {
                (
                    location["uri"].as_str().unwrap_or_default().to_owned(),
                    location["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let without_declaration = request(&mut client, false);
    assert_eq!(
        starts(&without_declaration),
        vec![
            (
                url.to_string(),
                position_of(handler, "handler.setTotal(1)", 0, 8)
            ),
            (
                url.to_string(),
                position_of(handler, "handler::setTotal", 0, 9)
            ),
        ],
        "{without_declaration}"
    );

    let with_declaration = request(&mut client, true);
    let mut expected = vec![(url.to_string(), position_of(handler, "void setTotal", 0, 5))];
    expected.extend(starts(&without_declaration));
    assert_eq!(starts(&with_declaration), expected, "{with_declaration}");
    client.shutdown();
}

/// Lombok 生成的访问器、构建器方法和 wither 仍作为字段引用的位置返回，尽管它们的
/// 访问方式和用法种类现在单独分类。
#[test]
fn references_locations_are_unchanged_for_lombok_accessors() {
    let bean = "package app;\n\nimport lombok.Builder;\nimport lombok.Data;\nimport lombok.With;\n\n@Data\n@Builder\nclass Bean {\n    @With\n    private String title;\n}\n\nclass Main {\n    Bean run(Bean bean) {\n        Bean built = Bean.builder().title(\"x\").build();\n        bean.setTitle(\"y\");\n        String read = bean.getTitle();\n        return bean.withTitle(\"z\");\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Bean.java", bean)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Bean.java");
    client.open(&url, bean);

    let request = |client: &mut Client, include_declaration: bool| {
        client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(bean, "private String title;", 0, 15),
                "context": { "includeDeclaration": include_declaration },
            }),
        )
    };
    let starts = |result: &Value| -> Vec<(String, Value)> {
        result
            .as_array()
            .expect("references 应当返回数组")
            .iter()
            .map(|location| {
                (
                    location["uri"].as_str().unwrap_or_default().to_owned(),
                    location["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let without_declaration = request(&mut client, false);
    assert_eq!(
        starts(&without_declaration),
        vec![
            (
                url.to_string(),
                position_of(bean, "Bean.builder().title", 0, 15)
            ),
            (url.to_string(), position_of(bean, "bean.setTitle", 0, 5)),
            (url.to_string(), position_of(bean, "bean.getTitle", 0, 5)),
            (url.to_string(), position_of(bean, "bean.withTitle", 0, 5)),
        ],
        "{without_declaration}"
    );

    let with_declaration = request(&mut client, true);
    let mut expected = vec![(
        url.to_string(),
        position_of(bean, "private String title;", 0, 15),
    )];
    expected.extend(starts(&without_declaration));
    assert_eq!(starts(&with_declaration), expected, "{with_declaration}");
    client.shutdown();
}

#[test]
fn references_of_binary_lombok_field_include_accessor_calls() {
    let java_home = std::env::var_os("JAVA_HOME")
        .map(PathBuf::from)
        .expect("JAVA_HOME");
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/api.jar\", \"../lib/api-sources.jar\"]\n";
    let source =
        "package api;\n\n@lombok.Data\npublic class Bean {\n    private int unavailable;\n}\n";
    let compiled = "package api; public class Bean { private int unavailable; public int getUnavailable() { return unavailable; } public void setUnavailable(int value) { unavailable = value; } }";
    let main = "package app;\n\nimport api.Bean;\n\nclass Main {\n    int run(Bean bean) {\n        bean.setUnavailable(1);\n        return bean.getUnavailable();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
        ("build/api/Bean.java", compiled),
    ]);
    let status = std::process::Command::new(
        java_home
            .join("bin")
            .join(format!("javac{}", std::env::consts::EXE_SUFFIX)),
    )
    .current_dir(project.path("build"))
    .args(["-g", "-d", "classes", "api/Bean.java"])
    .status()
    .unwrap();
    assert!(status.success());
    let bytes = std::fs::read(project.path("build/classes/api/Bean.class")).unwrap();
    let binary = classfile::parse_class(&bytes).unwrap();
    assert!(binary
        .methods
        .iter()
        .filter(|method| method.name.contains("Unavailable"))
        .all(|method| method.access & classfile::access::SYNTHETIC == 0));
    write_jar(&project.path("lib/api.jar"), &[("api/Bean.class", bytes)]);
    write_jar(
        &project.path("lib/api-sources.jar"),
        &[("api/Bean.java", source.as_bytes().to_vec())],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let main_url = project.url("app/src/app/Main.java");
    client.open(&main_url, main);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let materialized = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "api.Bean" }),
    );
    let source_url: Url = serde_json::from_value(materialized["uri"].clone()).unwrap();
    client.open(&source_url, source);
    let field = position_of(source, "private int unavailable", 0, 12);
    let setter = position_of(main, "bean.setUnavailable", 0, 5);
    let getter = position_of(main, "bean.getUnavailable", 0, 5);
    let references = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": source_url },
            "position": field,
            "context": { "includeDeclaration": false },
        }),
    );
    let starts = |result: &Value| -> Vec<Value> {
        result
            .as_array()
            .unwrap()
            .iter()
            .map(|location| location["range"]["start"].clone())
            .collect()
    };
    assert_eq!(
        starts(&references),
        vec![setter.clone(), getter.clone()],
        "{references}"
    );
    assert!(references
        .as_array()
        .unwrap()
        .iter()
        .all(|location| location["uri"] == main_url.as_str()));
    for scope in ["sources", "all"] {
        let usages = client.request_raw(
            "java-analyzer/findUsages",
            json!({
                "textDocument": { "uri": source_url },
                "position": field,
                "scope": scope,
                "includeDeclaration": false,
            }),
        );
        let classified: Vec<_> = usages["usages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|usage| {
                (
                    usage["kind"].as_str().unwrap(),
                    usage["access"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            classified,
            vec![("setter", "write"), ("getter", "read")],
            "{usages}"
        );
    }
    let usages_from_setter = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": main_url },
            "position": setter,
            "context": { "includeDeclaration": false },
        }),
    );
    assert_eq!(starts(&usages_from_setter), starts(&references));
    let with_declaration = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": source_url },
            "position": field,
            "context": { "includeDeclaration": true },
        }),
    );
    assert_eq!(with_declaration.as_array().unwrap().len(), 3);
    assert!(with_declaration
        .as_array()
        .unwrap()
        .iter()
        .any(|location| location["uri"] == source_url.as_str()
            && location["range"]["start"] == field));
    client.shutdown();
}

/// `scope: "all"` 搜索类路径上全部依赖库：别的库里没打开过的类对库符号的引用也找得到，
/// 搜完就卸掉，之后的 `sources` 搜索和从前一样。
#[test]
fn find_usages_in_libraries_searches_unopened_library_classes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/api.jar\", \"../lib/api-sources.jar\", \"../lib/consumer.jar\", \"../lib/consumer-sources.jar\"]\n";
    let main = "package app;\n\nimport api.Same;\n\nclass Main {\n    int run() {\n        return Same.id();\n    }\n}\n";
    let api_src =
        "package api;\npublic class Same {\n    public static int id() { return 1; }\n}\n";
    let consumer_src = "package lib;\n\nimport api.Same;\n\npublic class Consumer {\n    public static int twice() {\n        return Same.id() * 2;\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
    ]);
    write_jar(
        &project.path("lib/api.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/api-sources.jar"),
        &[("api/Same.java", api_src.as_bytes().to_vec())],
    );
    // 引用了 `api.Same` 和 `id` 的库类：常量池里有这两个名字
    write_jar(
        &project.path("lib/consumer.jar"),
        &[(
            "lib/Consumer.class",
            class_bytes_full(
                "lib/Consumer",
                0x0021,
                "api/Same",
                &[],
                Some(("id", "()I", 0x0009)),
            ),
        )],
    );
    write_jar(
        &project.path("lib/consumer-sources.jar"),
        &[("lib/Consumer.java", consumer_src.as_bytes().to_vec())],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let request = |client: &mut Client, scope: &str| {
        client.request_raw(
            "java-analyzer/findUsages",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(main, "id()", 0, 0),
                "scope": scope,
                "includeDeclaration": false,
            }),
        )
    };
    let files = |result: &Value| -> Vec<String> {
        let mut files: Vec<String> = result["usages"]
            .as_array()
            .expect("usages 应当返回数组")
            .iter()
            .map(|usage| {
                let uri = usage["location"]["uri"].as_str().unwrap_or_default();
                uri.rsplit('/').next().unwrap_or_default().to_owned()
            })
            .collect();
        files.sort();
        files
    };

    let sources = request(&mut client, "sources");
    assert_eq!(files(&sources), vec!["Main.java"]);

    let all = request(&mut client, "all");
    assert_eq!(files(&all), vec!["Consumer.java", "Main.java"]);
    assert_eq!(all["complete"], true);

    // 临时载入的库文件已经卸掉：搜索范围回到工作区
    let again = request(&mut client, "sources");
    assert_eq!(files(&again), vec!["Main.java"]);
    // 库文件不经过编辑器打开，不会为它们推送诊断
    assert!(client
        .notifications
        .iter()
        .all(|n| n.method != "textDocument/publishDiagnostics"
            || !n.params.to_string().contains("Consumer.java")));
}

#[test]
fn detached_shared_find_usages_all_routes_same_id_requests_to_both_windows() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/api.jar\", \"../lib/api-sources.jar\", \"../lib/consumer.jar\", \"../lib/consumer-sources.jar\"]\n";
    let main = "package app; import api.Same; class Main { int run(){return Same.id();} }";
    let api_src = "package api; public class Same { public static int id(){return 1;} }";
    let consumer_src = "package lib; import api.Same; public class Consumer { public static int twice(){return Same.id()*2;} }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
    ]);
    write_jar(
        &project.path("lib/api.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/api-sources.jar"),
        &[("api/Same.java", api_src.as_bytes().to_vec())],
    );
    write_jar(
        &project.path("lib/consumer.jar"),
        &[(
            "lib/Consumer.class",
            class_bytes_full(
                "lib/Consumer",
                0x0021,
                "api/Same",
                &[],
                Some(("id", "()I", 0x0009)),
            ),
        )],
    );
    write_jar(
        &project.path("lib/consumer-sources.jar"),
        &[("lib/Consumer.java", consumer_src.as_bytes().to_vec())],
    );

    let shared = SharedDaemon::start_detached(Duration::from_secs(2));
    let capabilities = json!({"workspace":{"semanticTokens":{"refreshSupport":true}}});
    let options = json!({"downloadSources":false});
    let mut first = shared.connect_with(&project.root, capabilities.clone(), options.clone(), None);
    let url = project.url("app/src/app/Main.java");
    first.open(&url, main);
    first.wait_server_request("workspace/semanticTokens/refresh");
    let mut second = shared.connect_with(&project.root, capabilities, options, None);
    second.open(&url, main);
    let params = json!({"textDocument":{"uri":url},"position":position_of(main,"id()",0,0),"scope":"all","includeDeclaration":false});
    let sources = first.request_raw("java-analyzer/findUsages", json!({"textDocument":{"uri":url},"position":position_of(main,"id()",0,0),"scope":"sources","includeDeclaration":false}));
    assert_eq!(sources["usages"].as_array().unwrap().len(), 1);
    // LSP request ids are local to a client. Overlap these two scans, using
    // an identical numerical id, and allow standard ContentModified retry.
    for round in 0..8 {
        first.next_id = 500 + round * 50;
        second.next_id = 500 + round * 50;
        let id1 = first.send_request("java-analyzer/findUsages", params.clone());
        let id2 = second.send_request("java-analyzer/findUsages", params.clone());
        assert_eq!(id1, id2);
        for (client, id) in [(&mut first, id1), (&mut second, id2)] {
            let response = client.wait_response(&id);
            let result = if response
                .error
                .as_ref()
                .is_some_and(|e| e.code == lsp_server::ErrorCode::ContentModified as i32)
            {
                client.request_raw("java-analyzer/findUsages", params.clone())
            } else {
                assert!(response.error.is_none(), "{response:?}");
                response.result.unwrap()
            };
            let mut files: Vec<_> = result["usages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|u| {
                    u["location"]["uri"]
                        .as_str()
                        .unwrap()
                        .rsplit('/')
                        .next()
                        .unwrap()
                })
                .collect();
            files.sort();
            assert_eq!(files, vec!["Consumer.java", "Main.java"]);
            assert_eq!(result["complete"], true);
        }
    }
    let source_only = first.request_raw(
        "java-analyzer/findUsages",
        json!({"textDocument":{"uri":url},"position":position_of(main,"id()",0,0),"scope":"sources","includeDeclaration":false}),
    );
    assert_eq!(source_only["usages"].as_array().unwrap().len(), 1);

    // A real reload failure must also respond to the initiating daemon client,
    // regardless of whether Gradle is installed on the test host.
    let missing = project.path("missing-gradle-root");
    let reload = second.request_raw("java-analyzer/gradleReload", json!({"roots":[missing]}));
    let outcomes = reload.as_array().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0]["message"].as_str().is_some(), "{reload}");
    first.shutdown();
    second.shutdown();
    shared.join();
}

/// 依赖库没有源码包、需要反编译时，`scope: "all"` 的后台计划在 rayon 线程上生成桩文件；
/// 桩文件里的界面文案必须跟发起搜索的客户端语言一致，不能落到线程默认的中文。
#[test]
fn library_usage_stubs_follow_client_locale() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/api.jar\", \"../lib/consumer.jar\"]\n";
    let main = "package app;\n\nimport api.Same;\n\nclass Main {\n    int run() {\n        return Same.id();\n    }\n}\n";
    let api_src =
        "package api;\npublic class Same {\n    public static int id() { return 1; }\n}\n";
    let consumer_src = "package lib;\n\nimport api.Same;\n\npublic class Consumer {\n    public static int twice() {\n        return Same.id() * 2;\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
        ("build/api/Same.java", api_src),
        ("build/lib/Consumer.java", consumer_src),
    ]);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(&javac)
        .current_dir(project.path("build"))
        .args([
            "-g",
            "-parameters",
            "-d",
            "classes",
            "api/Same.java",
            "lib/Consumer.java",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let api = std::fs::read(project.path("build/classes/api/Same.class")).unwrap();
    let consumer = std::fs::read(project.path("build/classes/lib/Consumer.class")).unwrap();
    write_jar(&project.path("lib/api.jar"), &[("api/Same.class", api)]);
    write_jar(
        &project.path("lib/consumer.jar"),
        &[("lib/Consumer.class", consumer)],
    );
    let capabilities = json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } });
    let options = json!({ "downloadSources": false, "decompiler": true });
    let mut client = Client::start_with_locale(&project.root, capabilities, options, Some("en"));
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let all = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(main, "id()", 0, 0),
            "scope": "all",
            "includeDeclaration": false,
        }),
    );
    let consumer = all["usages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|usage| {
            let uri = usage["location"]["uri"].as_str()?;
            uri.ends_with("/Consumer.java").then_some(uri)
        })
        .unwrap_or_else(|| panic!("没有找到 Consumer 库用法: {all}"));
    let path = Url::parse(consumer).unwrap().to_file_path().unwrap();
    let stub = std::fs::read_to_string(&path).unwrap();
    assert!(
        stub.contains("Generated by java-analyzer from the class file"),
        "{stub}"
    );
    assert!(!stub.contains("由 java-analyzer"), "{stub}");
    client.shutdown();
}

/// `java-analyzer/findUsages`：字段的读、写、复合赋值和 `++` 带上访问方式，
/// 通过接收者写入也算写入。
#[test]
fn find_usages_classifies_field_accesses() {
    let foo = "package app;\n\nclass Foo {\n    int value;\n\n    int read() {\n        return value;\n    }\n\n    void write() {\n        value = 1;\n    }\n\n    void compound() {\n        value += 2;\n    }\n\n    void increment() {\n        value++;\n    }\n\n    void receiver(Foo other) {\n        other.value = 3;\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Foo.java", foo)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Foo.java");
    client.open(&url, foo);

    let request = |client: &mut Client, include_declaration: bool, scope: &str| {
        client.request_raw(
            "java-analyzer/findUsages",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(foo, "value;", 0, 4),
                "scope": scope,
                "includeDeclaration": include_declaration,
            }),
        )
    };
    let usages = |result: &Value| -> Vec<(String, String, bool, Value)> {
        result["usages"]
            .as_array()
            .expect("usages 应当返回数组")
            .iter()
            .map(|usage| {
                (
                    usage["access"].as_str().unwrap_or_default().to_owned(),
                    usage["kind"].as_str().unwrap_or_default().to_owned(),
                    usage["declaration"].as_bool().unwrap_or_default(),
                    usage["location"]["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let result = request(&mut client, false, "sources");
    assert_eq!(result["complete"], true);
    assert_eq!(
        usages(&result),
        vec![
            (
                "read".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "return value", 0, 7)
            ),
            (
                "write".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "value = 1", 0, 0)
            ),
            (
                "readWrite".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "value += 2", 0, 0)
            ),
            (
                "readWrite".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "value++", 0, 0)
            ),
            (
                "write".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "other.value", 0, 6)
            ),
        ],
        "{result}"
    );

    // `all` 对工作区符号与 `sources` 相同，并且仍然完整
    let all = request(&mut client, false, "all");
    assert_eq!(usages(&all), usages(&result), "{all}");
    assert_eq!(all["complete"], true);

    // 声明带上 `declaration`，访问方式未知
    let declared = request(&mut client, true, "sources");
    let mut expected = vec![(
        "unknown".to_owned(),
        "field".to_owned(),
        true,
        position_of(foo, "int value;", 0, 4),
    )];
    expected.extend(usages(&result));
    assert_eq!(usages(&declared), expected, "{declared}");
    client.shutdown();
}

/// 方法的调用和覆写链上的调用都是用法，方法引用记为 `unknown`；类型记为 `type`。
#[test]
fn find_usages_classifies_methods_overrides_and_types() {
    let app = "package app;\n\ninterface IntAction {\n    void run(int n);\n}\n\nclass Base {\n    void handle(int n) {\n    }\n}\n\nclass Handler extends Base {\n    @Override\n    void handle(int n) {\n    }\n\n    void call(Base base, Handler handler) {\n        base.handle(1);\n        handler.handle(2);\n        IntAction action = handler::handle;\n    }\n\n    Handler make() {\n        return new Handler();\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Handler.java", app)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Handler.java");
    client.open(&url, app);

    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            // Handler.handle，第二个 `void handle`
            "position": position_of(app, "    void handle", 1, 9),
            "includeDeclaration": false,
        }),
    );
    let usages: Vec<(String, String)> = result["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| {
            (
                usage["access"].as_str().unwrap_or_default().to_owned(),
                usage["kind"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        usages,
        vec![
            ("read".to_owned(), "method".to_owned()),
            ("read".to_owned(), "method".to_owned()),
            ("unknown".to_owned(), "method".to_owned()),
        ],
        "{result}"
    );
    assert_eq!(result["complete"], true);

    // 类型：`new Handler()` 和 `Handler make()`
    let types = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(app, "class Handler", 0, 6),
            "includeDeclaration": false,
        }),
    );
    let kinds: Vec<&str> = types["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| usage["kind"].as_str().unwrap_or_default())
        .collect();
    assert!(
        !kinds.is_empty() && kinds.iter().all(|kind| *kind == "type"),
        "{types}"
    );
    client.shutdown();
}

/// Lombok 生成的 getter / setter / 构建器 / wither 作为字段用法返回，并带上用法种类。
#[test]
fn find_usages_classifies_lombok_accessors() {
    let bean = "package app;\n\nimport lombok.Builder;\nimport lombok.Data;\nimport lombok.With;\n\n@Data\n@Builder\nclass Bean {\n    @With\n    private String title;\n}\n\nclass Main {\n    Bean run(Bean bean) {\n        Bean built = Bean.builder().title(\"x\").build();\n        bean.setTitle(\"y\");\n        String read = bean.getTitle();\n        return bean.withTitle(\"z\");\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Bean.java", bean)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Bean.java");
    client.open(&url, bean);

    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(bean, "private String title;", 0, 15),
            "includeDeclaration": false,
        }),
    );
    let usages: Vec<(String, String)> = result["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| {
            (
                usage["access"].as_str().unwrap_or_default().to_owned(),
                usage["kind"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        usages,
        vec![
            ("write".to_owned(), "builder".to_owned()),
            ("write".to_owned(), "setter".to_owned()),
            ("read".to_owned(), "getter".to_owned()),
            ("write".to_owned(), "builder".to_owned()),
        ],
        "{result}"
    );
    client.shutdown();
}

#[test]
fn record_explicit_accessor_rename_edits_the_declaration() {
    let text =
        "record Point(int x) { public int x() { return x + 1; } int read() { return x(); } }";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/Point.java", text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Point.java");
    client.open(&url, text);
    let edit = client.request_raw(
        "textDocument/rename",
        json!({
            "textDocument":{"uri":url}, "position":position_of(text, "int x", 0, 4), "newName":"y"
        }),
    );
    let changes = edit["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(
        apply_lsp_edits(text, &changes[url.as_str()]),
        "record Point(int y) { public int y() { return y + 1; } int read() { return y(); } }"
    );
    client.shutdown();
}

/// 记录组件的访问器调用既是字段用法也是访问器用法，声明标记在组件上。
#[test]
fn find_usages_covers_record_accessors() {
    let app = "package app;\n\nrecord Point(int x) {\n}\n\nclass Main {\n    int run(Point point) {\n        return point.x();\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Point.java", app)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Point.java");
    client.open(&url, app);

    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(app, "int x", 0, 4),
            "includeDeclaration": true,
        }),
    );
    let usages: Vec<(String, String, bool)> = result["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| {
            (
                usage["access"].as_str().unwrap_or_default().to_owned(),
                usage["kind"].as_str().unwrap_or_default().to_owned(),
                usage["declaration"].as_bool().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        usages,
        vec![
            ("unknown".to_owned(), "field".to_owned(), true),
            ("read".to_owned(), "getter".to_owned(), false),
        ],
        "{result}"
    );
    client.shutdown();
}

/// 光标下没有可解析的符号时结果为 `null`。
#[test]
fn find_usages_without_a_symbol_is_null() {
    let foo = "package app;\n\nclass Foo {\n}\n";
    let project = TempProject::new(&[("src/app/Foo.java", foo)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Foo.java");
    client.open(&url, foo);
    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(foo, "package", 0, 2),
        }),
    );
    assert_eq!(result, Value::Null);
    client.shutdown();
}

/// 多版本 jar 的 `META-INF/versions/N/` 可以给类换掉方法（javac 按 `--release` 读那一份），
/// 只看基础版本时候选不全，方法引用的静态性和参数个数不能下结论。
#[test]
fn method_ref_shape_skips_classes_replaced_in_multi_release_jars() {
    let config = "\
[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/api-0.jar\", \"../lib/api-1.jar\"]
";
    let main = "package app;\nimport api.G;\nimport api.H;\nimport api.K;\nimport api.S;\nimport java.util.function.ToIntBiFunction;\nimport java.util.function.ToIntFunction;\nclass Main {\n    ToIntFunction<G> versioned = G::m;\n    ToIntFunction<H> plain = H::m;\n    ToIntFunction<K> earlier = K::m;\n    ToIntBiFunction<Sub, Object> inherited = Sub::m;\n}\nclass Sub extends S {\n    static int m() { return 0; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
    ]);
    // Java 25 版本里的 `m` 是实例方法：`G::m` 对 javac 合法
    let mut instance = class_bytes_with_static_method("api/G", "m", "()I");
    let flags = instance.len() - 10;
    instance[flags..flags + 2].copy_from_slice(&0x0001u16.to_be_bytes());
    // 父类 `S` 的 Java 25 版本才有实例方法 `m(Object)`：`Sub::m` 对 javac 合法
    let mut s_instance = class_bytes_with_static_method("api/S", "m", "(Ljava/lang/Object;)I");
    let flags = s_instance.len() - 10;
    s_instance[flags..flags + 2].copy_from_slice(&0x0001u16.to_be_bytes());
    write_jar(
        &project.path("lib/api-1.jar"),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
            ),
            (
                "api/G.class",
                class_bytes_with_static_method("api/G", "m", "()I"),
            ),
            (
                "api/H.class",
                class_bytes_with_static_method("api/H", "m", "()I"),
            ),
            (
                "api/K.class",
                class_bytes_with_static_method("api/K", "m", "()I"),
            ),
            (
                "api/S.class",
                class_bytes_with_static_method("api/S", "x", "()I"),
            ),
            ("META-INF/versions/25/api/G.class", instance),
            ("META-INF/versions/25/api/S.class", s_instance),
        ],
    );

    // 类路径上更靠前的 jar 只在版本目录里有 `K`：javac 用的是它，不是后面 jar 的基础版本
    let mut k_instance = class_bytes_with_static_method("api/K", "m", "()I");
    let flags = k_instance.len() - 10;
    k_instance[flags..flags + 2].copy_from_slice(&0x0001u16.to_be_bytes());
    write_jar(
        &project.path("lib/api-0.jar"),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
            ),
            ("META-INF/versions/25/api/K.class", k_instance),
        ],
    );
    let mut client = Client::start_with_locale(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "semanticTokens": { "refreshSupport": true } }
        }),
        Value::Null,
        Some("en"),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    let lines: Vec<u64> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| {
            d["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("Invalid method reference"))
        })
        .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, vec![9], "{report}");
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 依赖文件的诊断：客户端不知道的改动
// ---------------------------------------------------------------------------

const META: &str = "package app;\n\npublic class Meta {\n    private String extObj;\n}\n";

const META_WITH_SETTER: &str = "package app;\n\npublic class Meta {\n    private String extObj;\n\n    public void setExtObj(String extObj) {\n        this.extObj = extObj;\n    }\n}\n";

const CALLER: &str = "package app;\n\npublic class Caller {\n    void run(Meta meta) {\n        meta.setExtObj(\"x\");\n    }\n}\n";

/// 用 pull 诊断、能刷新的客户端打开 `Caller.java`，等到导入完成、`setExtObj` 报错。
fn start_with_caller(project: &TempProject) -> (Client, Url) {
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "diagnostics": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start(&project.root, capabilities);
    let caller = project.url("src/app/Caller.java");
    client.open(&caller, CALLER);
    // 导入完成时的那次刷新
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_pulled_unresolved(&mut client, &caller, 1);
    (client, caller)
}

/// 反复拉取诊断，直到 `unresolved-method` 的个数是 `expected`。没有 JDK 时不报语义诊断，不检查。
fn wait_pulled_unresolved(client: &mut Client, url: &Url, expected: usize) {
    wait_pulled(client, url, "unresolved-method", expected);
}

/// 反复拉取诊断，直到 `code` 的个数是 `expected`。没有 JDK 时同样不检查。
fn wait_pulled(client: &mut Client, url: &Url, code: &str, expected: usize) {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    for () in polling() {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": url } }),
        );
        let count = report["items"].as_array().map_or(0, |items| {
            items.iter().filter(|d| d["code"] == code).count()
        });
        if count == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{code} 一直不是 {expected} 个");
}

#[test]
fn files_changed_on_disk_refresh_pulled_diagnostics() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Meta.java", META),
        ("src/app/Caller.java", CALLER),
    ]);
    let (mut client, caller) = start_with_caller(&project);

    // 没打开的声明在磁盘上变了（git、外部工具）：客户端不知道，要请它重新拉取
    std::fs::write(project.path("src/app/Meta.java"), META_WITH_SETTER).unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("src/app/Meta.java"), "type": 2 }] }),
    );
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_pulled_unresolved(&mut client, &caller, 0);
    client.shutdown();
}

/// 包目录只改了大小写，编辑器里旧路径的文档还开着。不区分大小写的文件系统上两个路径是同一个文件，
/// 只能索引一次，关掉旧文档后也不能留下它；区分大小写时是两个文件，照常报重复的类。
#[test]
fn a_file_open_under_two_spellings_is_indexed_once() {
    let old_text = "package app.Tools;\n\npublic class Widget {}\n";
    let new_text = "package app.tools;\n\npublic class Widget {}\n";
    let user = "package app;\n\nimport app.tools.Widget;\n\nclass Use {\n    Widget w;\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Tools/Widget.java", old_text),
        ("src/app/Use.java", user),
    ]);
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "semanticTokens": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start(&project.root, capabilities);
    let old_url = project.url("src/app/Tools/Widget.java");
    let new_url = project.url("src/app/tools/Widget.java");
    let user_url = project.url("src/app/Use.java");
    client.open(&old_url, old_text);
    client.open(&user_url, user);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let ignores_case = project.path("src/app/tools").exists();
    if ignores_case {
        std::fs::rename(project.path("src/app/Tools"), project.path("src/app/tools")).unwrap();
    } else {
        std::fs::create_dir(project.path("src/app/tools")).unwrap();
    }
    std::fs::write(project.path("src/app/tools/Widget.java"), new_text).unwrap();
    // 旧文档也换成了新的文本
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": old_url, "version": 2 },
            "contentChanges": [{ "text": new_text }],
        }),
    );
    client.open(&new_url, new_text);
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [
            { "uri": old_url, "type": 1 },
            { "uri": new_url, "type": 1 },
        ] }),
    );

    let widgets = |client: &mut Client| -> Vec<Url> {
        let result = client.request_raw("workspace/symbol", json!({ "query": "Widget" }));
        let mut urls: Vec<Url> = result
            .as_array()
            .unwrap()
            .iter()
            .map(|symbol| Url::parse(symbol["location"]["uri"].as_str().unwrap()).unwrap())
            // 模糊搜索也会找到 JDK 里的类
            .filter(|url| *url == old_url || *url == new_url)
            .collect();
        urls.sort();
        urls
    };
    // 只报在靠后的那个文件上；没有 JDK 时不报语义诊断
    let duplicates = |client: &mut Client| -> usize {
        [&old_url, &new_url]
            .map(|url| {
                let report = client.request_raw(
                    "textDocument/diagnostic",
                    json!({ "textDocument": { "uri": url } }),
                );
                let items = report["items"].as_array().unwrap();
                items
                    .iter()
                    .filter(|d| d["code"] == "duplicate-class")
                    .count()
            })
            .iter()
            .sum()
    };
    let expected = usize::from(!ignores_case && std::env::var_os("JAVA_HOME").is_some());
    assert_eq!(duplicates(&mut client), expected);
    if ignores_case {
        assert_eq!(widgets(&mut client), std::slice::from_ref(&new_url));
        wait_pulled(&mut client, &old_url, "package-mismatch", 0);
    } else {
        assert_eq!(widgets(&mut client), [old_url.clone(), new_url.clone()]);
    }

    // 移除一个根会重建分析库，重建后也一样
    let before = widgets(&mut client);
    let other = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/app/OtherRootOnly.java",
            "package app;\n\nclass OtherRootOnly {}\n",
        ),
    ]);
    let folder = json!({ "uri": Url::from_file_path(&other.root).unwrap(), "name": "other" });
    for (added, removed, count) in [
        (json!([folder]), json!([]), 1),
        (json!([]), json!([folder]), 0),
    ] {
        client.notify_raw(
            "workspace/didChangeWorkspaceFolders",
            json!({ "event": { "added": added, "removed": removed } }),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let found = client.request_raw("workspace/symbol", json!({ "query": "OtherRootOnly" }));
            if found.as_array().unwrap().len() == count {
                break;
            }
            assert!(Instant::now() < deadline, "{found}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(widgets(&mut client), before);
    }

    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": old_url } }),
    );
    if ignores_case {
        assert_eq!(widgets(&mut client), std::slice::from_ref(&new_url));
        assert_eq!(
            definition_target(&mut client, &user_url, user, "Widget w"),
            new_url
        );
    }
    client.shutdown();
}

#[test]
fn spring_config_associations_cover_both_directions() {
    let properties = "app.timeout=60\napp.enabled=true\n";
    let service = "package app;\n\nimport org.springframework.beans.factory.annotation.Value;\n\nclass SmsService {\n    @Value(\"${app.timeout:30}\")\n    private int timeout;\n\n    @Value(\"${app.enabled}\")\n    private boolean enabled;\n\n    @Value(\"${app.missing}\")\n    private String missing;\n}\n";
    let value_annotation = "package org.springframework.beans.factory.annotation;\npublic @interface Value { String value(); }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/AppProperties.java", APP_PROPERTIES),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        (
            "src/org/springframework/beans/factory/annotation/Value.java",
            value_annotation,
        ),
        ("src/app/SmsService.java", service),
        ("src/main/resources/application.properties", properties),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let properties_url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": properties_url, "languageId": "jproperties", "version": 1, "text": properties } }),
    );
    let service_url = project.url("src/app/SmsService.java");
    client.open(&service_url, service);

    let associations = |client: &mut Client, url: &Url| {
        client.request_raw(
            "java-analyzer/springConfigAssociations",
            json!({ "textDocument": { "uri": url } }),
        )
    };
    // 工程导入是异步的：等到键和绑定成员都解析出来
    let mut result = Value::Null;
    for () in polling() {
        result = associations(&mut client, &properties_url);
        let bound = result["keys"].as_array().is_some_and(|keys| {
            keys.iter().any(|key| {
                key["key"] == "app.timeout" && !key["declarations"].as_array().unwrap().is_empty()
            })
        });
        if bound {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let keys = result["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2, "{result}");
    let timeout = keys.iter().find(|key| key["key"] == "app.timeout").unwrap();
    assert_eq!(timeout["value"], "60", "{timeout}");
    assert_eq!(timeout["metadata"]["ty"], "int", "{timeout}");
    assert_eq!(
        timeout["declarations"][0]["kind"], "configurationProperties",
        "{timeout}"
    );
    assert!(
        timeout["declarations"][0]["location"]["uri"]
            .as_str()
            .unwrap()
            .ends_with("AppProperties.java"),
        "{timeout}"
    );
    let uses = timeout["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 1, "{timeout}");
    assert_eq!(uses[0]["kind"], "value", "{timeout}");
    assert_eq!(uses[0]["label"], "SmsService.timeout", "{timeout}");
    assert!(
        uses[0]["location"]["uri"]
            .as_str()
            .unwrap()
            .ends_with("SmsService.java"),
        "{timeout}"
    );
    assert_eq!(result["complete"], true, "{result}");

    let result = associations(&mut client, &service_url);
    let uses = result["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 3, "{result}");
    let timeout = uses
        .iter()
        .find(|use_| use_["key"] == "app.timeout")
        .unwrap();
    assert_eq!(timeout["kind"], "value", "{timeout}");
    assert_eq!(timeout["metadata"]["ty"], "int", "{timeout}");
    let definitions = timeout["definitions"].as_array().unwrap();
    assert_eq!(definitions.len(), 1, "{timeout}");
    assert_eq!(definitions[0]["value"], "60", "{timeout}");
    assert_eq!(
        definitions[0]["location"]["uri"],
        json!(properties_url),
        "{timeout}"
    );
    assert_eq!(
        timeout["declarations"][0]["kind"], "configurationProperties",
        "{timeout}"
    );

    let missing = uses
        .iter()
        .find(|use_| use_["key"] == "app.missing")
        .unwrap();
    assert!(missing["metadata"].is_null(), "{missing}");
    assert!(
        missing["definitions"].as_array().unwrap().is_empty(),
        "{missing}"
    );

    client.shutdown();
}

#[test]
fn discarded_unsaved_edits_refresh_pulled_diagnostics() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Meta.java", META),
        ("src/app/Caller.java", CALLER),
    ]);
    let (mut client, caller) = start_with_caller(&project);
    let meta = project.url("src/app/Meta.java");
    client.open(&meta, META);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": meta, "version": 2 },
            "contentChanges": [{ "text": META_WITH_SETTER }],
        }),
    );
    wait_pulled_unresolved(&mut client, &caller, 0);

    // 不保存就关闭：声明回到磁盘上的版本
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": meta } }),
    );
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_pulled_unresolved(&mut client, &caller, 1);
    client.shutdown();
}

#[test]
fn saved_edits_are_kept_when_the_editor_closes() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Meta.java", META),
        ("src/app/Caller.java", CALLER),
    ]);
    let (mut client, caller) = start_with_caller(&project);
    let meta = project.url("src/app/Meta.java");
    client.open(&meta, META);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": meta, "version": 2 },
            "contentChanges": [{ "text": META_WITH_SETTER }],
        }),
    );
    wait_pulled_unresolved(&mut client, &caller, 0);

    // 保存后关闭：VFS 的磁盘侧跟着更新，关闭时不能回落到保存前的旧内容
    std::fs::write(project.path("src/app/Meta.java"), META_WITH_SETTER).unwrap();
    client.notify_raw(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": meta } }),
    );
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": meta } }),
    );
    // 关闭本身不产生文本变化（磁盘侧已经更新），不会有 refresh 请求；等主循环处理完关闭再检查，
    // 免得读到关闭前的诊断。旧实现会在这里回落到保存前的内容，报出 unresolved-method。
    std::thread::sleep(Duration::from_millis(500));
    wait_pulled_unresolved(&mut client, &caller, 0);

    // 带 text 的 didSave 也要更新磁盘侧（客户端不保证文件监听事件先到）
    client.open(&meta, META_WITH_SETTER);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": meta, "version": 2 },
            "contentChanges": [{ "text": META }],
        }),
    );
    wait_pulled_unresolved(&mut client, &caller, 1);
    std::fs::write(project.path("src/app/Meta.java"), META).unwrap();
    client.notify_raw(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": meta }, "text": META }),
    );
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": meta } }),
    );
    wait_pulled_unresolved(&mut client, &caller, 1);
    client.shutdown();
}

/// 磁盘上新建的文件只经过 didOpen / didClose、没有监听事件（#851）：关闭后仍在工程里。
/// 打开期间在磁盘上被删掉的，关闭后不再留着旧内容。
#[test]
fn closing_a_file_falls_back_to_its_current_disk_contents() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Caller.java", CALLER),
    ]);
    // 声明支持动态注册，服务器就不启动自带的监听器
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": true } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let caller = project.url("src/app/Caller.java");
    let meta = project.url("src/app/Meta.java");
    let close = json!({ "textDocument": { "uri": meta } });
    client.open(&caller, CALLER);
    wait_pulled(&mut client, &caller, "unresolved-type", 1);

    std::fs::write(project.path("src/app/Meta.java"), META_WITH_SETTER).unwrap();
    client.open(&meta, META_WITH_SETTER);
    wait_pulled(&mut client, &caller, "unresolved-type", 0);
    client.notify_raw("textDocument/didClose", close.clone());
    // 等主循环处理完关闭，免得读到关闭前的诊断
    std::thread::sleep(Duration::from_millis(500));
    wait_pulled(&mut client, &caller, "unresolved-type", 0);

    client.open(&meta, META_WITH_SETTER);
    std::fs::remove_file(project.path("src/app/Meta.java")).unwrap();
    client.notify_raw("textDocument/didClose", close);
    wait_pulled(&mut client, &caller, "unresolved-type", 1);
    client.shutdown();
}

/// 反复用 `workspace/symbol` 搜索，直到结果的有无符合预期；返回最后一次的个数。
fn wait_workspace_symbol(client: &mut Client, query: &str, present: bool) -> usize {
    let mut count = usize::MAX;
    for () in polling() {
        let symbols = client.request_raw("workspace/symbol", json!({ "query": query }));
        count = symbols.as_array().map_or(0, Vec::len);
        if (count > 0) == present {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    count
}

/// 重新导入时，已经不在工程里的文件要从 VFS / 数据库删掉；磁盘上的文件本身不动。
/// 编辑器里打开着的文件保留为 loose file，关闭之后再删。
#[test]
fn reimport_drops_files_that_left_the_project() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n\n[[module]]\nname = \"extra\"\nroot = \"extra\"\nsources = [\"src\"]\n";
    let open_text = "package extra;\n\npublic class RemovedOpen {}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/app/Main.java", "package app;\n\nclass Main {}\n"),
        (
            "extra/src/extra/RemovedClosed.java",
            "package extra;\n\npublic class RemovedClosed {}\n",
        ),
        ("extra/src/extra/RemovedOpen.java", open_text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let closed = project.path("extra/src/extra/RemovedClosed.java");
    let open = project.path("extra/src/extra/RemovedOpen.java");
    let open_url = project.url("extra/src/extra/RemovedOpen.java");

    // 等第一次导入完成：两个模块里的类都能搜到
    assert!(
        wait_workspace_symbol(&mut client, "RemovedClosed", true) > 0,
        "导入后应能搜到第二个模块里的类"
    );
    assert!(wait_workspace_symbol(&mut client, "RemovedOpen", true) > 0);
    assert!(closed.is_file());

    // 打开其中一个：它不在下次导入的源文件列表里，但编辑器里开着，必须继续可用
    client.open(&open_url, open_text);

    // 去掉第二个模块后重新导入：文件还在磁盘上，但已经不属于工程
    std::fs::write(project.path("java-analyzer.toml"), MANUAL_CONFIG).unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("java-analyzer.toml"), "type": 2 }] }),
    );
    assert_eq!(
        wait_workspace_symbol(&mut client, "RemovedClosed", false),
        0,
        "移除模块后仍能搜到已经关闭的文件"
    );
    assert!(
        wait_workspace_symbol(&mut client, "RemovedOpen", true) > 0,
        "打开着的文件应作为 loose file 保留"
    );

    // 关闭之后按删除处理，不再留在索引里
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": open_url } }),
    );
    assert_eq!(
        wait_workspace_symbol(&mut client, "RemovedOpen", false),
        0,
        "关闭后仍能搜到已经离开工程的文件"
    );
    assert!(closed.is_file(), "重新导入不应删除磁盘上的文件");
    assert!(open.is_file());
    client.shutdown();
}

#[test]
fn spring_config_associations_include_conditions_and_environment_lookups() {
    let properties = "feature.enabled=true\napp.timeout=60\n";
    let conditional = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(name = \"feature.enabled\")\nclass FeatureConfig {}\n";
    let environment = "package org.springframework.core.env;\n\npublic class Environment {\n    public String getProperty(String key) { return null; }\n    public <T> T getProperty(String key, Class<T> targetType, T defaultValue) { return defaultValue; }\n}\n";
    let settings = "package app;\n\nimport org.springframework.core.env.Environment;\n\nclass Settings {\n    private final Environment environment;\n\n    Settings(Environment environment) {\n        this.environment = environment;\n    }\n\n    int timeout() {\n        return environment.getProperty(\"app.timeout\", Integer.class, 30);\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java",
            "package org.springframework.boot.autoconfigure.condition;\npublic @interface ConditionalOnProperty { String[] name() default {}; String[] value() default {}; String prefix() default \"\"; }\n",
        ),
        ("src/org/springframework/core/env/Environment.java", environment),
        ("src/app/FeatureConfig.java", conditional),
        ("src/app/Settings.java", settings),
        ("src/main/resources/application.properties", properties),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let properties_url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": properties_url, "languageId": "jproperties", "version": 1, "text": properties } }),
    );
    let settings_url = project.url("src/app/Settings.java");
    client.open(&settings_url, settings);
    let conditional_url = project.url("src/app/FeatureConfig.java");
    client.open(&conditional_url, conditional);

    let associations = |client: &mut Client, url: &Url| {
        client.request_raw(
            "java-analyzer/springConfigAssociations",
            json!({ "textDocument": { "uri": url } }),
        )
    };
    let mut result = Value::Null;
    for () in polling() {
        result = associations(&mut client, &settings_url);
        if result["uses"]
            .as_array()
            .is_some_and(|uses| !uses.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let uses = result["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 1, "{result}");
    let timeout = uses
        .iter()
        .find(|use_| use_["key"] == "app.timeout")
        .unwrap();
    assert_eq!(timeout["kind"], "environment", "{timeout}");
    assert_eq!(timeout["definitions"][0]["value"], "60", "{timeout}");

    let result = associations(&mut client, &conditional_url);
    let uses = result["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 1, "{result}");
    assert_eq!(uses[0]["key"], "feature.enabled", "{result}");
    assert_eq!(uses[0]["kind"], "conditionalOnProperty", "{result}");
    assert_eq!(
        uses[0]["definitions"][0]["location"]["uri"],
        json!(properties_url),
        "{result}"
    );

    // 配置文件一侧也列出这两处读取
    let result = associations(&mut client, &properties_url);
    let keys = result["keys"].as_array().unwrap();
    let enabled = keys
        .iter()
        .find(|key| key["key"] == "feature.enabled")
        .unwrap();
    assert_eq!(
        enabled["uses"][0]["kind"], "conditionalOnProperty",
        "{enabled}"
    );
    assert_eq!(enabled["uses"][0]["label"], "FeatureConfig", "{enabled}");
    let timeout = keys.iter().find(|key| key["key"] == "app.timeout").unwrap();
    assert_eq!(timeout["uses"][0]["kind"], "environment", "{timeout}");
    assert_eq!(timeout["uses"][0]["label"], "Settings.timeout", "{timeout}");
    client.shutdown();
}

#[test]
fn spring_config_associations_changed_needs_the_client_capability() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springConfigAssociationsChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_config_associations_changed_is_coalesced() {
    let project = manual_project();
    let capabilities = json!({
        "experimental": { "java-analyzer/springConfigAssociationsChanged": true },
    });
    let mut client = Client::start(&project.root, capabilities);
    let main = project.url("src/app/Main.java");
    client.open(&main, MAIN);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": main, "version": version },
                "contentChanges": [{ "text": format!("{MAIN}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springConfigAssociationsChanged", |_| true);
    std::thread::sleep(settle);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springConfigAssociationsChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": main, "version": 7 },
            "contentChanges": [{ "text": MAIN }],
        }),
    );
    client.wait_notification("java-analyzer/springConfigAssociationsChanged", |_| true);
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 外部库快照（编译好的 Kotlin 等）
// ---------------------------------------------------------------------------

const KOTLIN_USER: &str = "package app;\n\npublic class KotlinUser {\n    int read() {\n        return KotlinHelper.id();\n    }\n}\n";

fn replace_libraries_params(
    project: &TempProject,
    libraries: &[(&Path, bool)],
    unresolved: Option<Url>,
) -> Value {
    let mut projects = vec![json!({
        "uri": Url::from_file_path(&project.root).unwrap(),
        "libraries": libraries
            .iter()
            .map(|(path, test)| json!({ "path": path.display().to_string(), "test": test }))
            .collect::<Vec<_>>(),
    })];
    if let Some(uri) = unresolved {
        projects.push(json!({ "uri": uri, "libraries": [] }));
    }
    json!({ "projects": projects })
}

#[test]
fn replace_libraries_adds_class_directories_and_withdraws_them() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
    ]);
    let main_dir = project.path("build/kotlin-classes");
    let test_dir = project.path("build/kotlin-test-classes");
    let missing_dir = project.path("build/not-built");
    write_class_dir(
        &main_dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    write_class_dir(
        &test_dir,
        &[(
            "app/KotlinTestHelper.class",
            class_bytes_with_static_method("app/KotlinTestHelper", "testId", "()I"),
        )],
    );
    let unresolved: Url =
        Url::from_file_path(std::env::temp_dir().join("java-analyzer-unresolved-module")).unwrap();

    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let user_url = project.url("src/app/KotlinUser.java");
    client.open(&user_url, KOTLIN_USER);

    let definition = |client: &mut Client| {
        client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": user_url },
                "position": position_of(KOTLIN_USER, "KotlinHelper", 0, 1),
            }),
        )
    };
    let before = definition(&mut client);
    assert!(
        before.is_null()
            || before
                .as_array()
                .is_some_and(|locations| locations.is_empty()),
        "{before}"
    );

    let result = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(
            &project,
            &[(&main_dir, false), (&test_dir, true), (&missing_dir, false)],
            Some(unresolved.clone()),
        ),
    );
    assert_eq!(result["changed"], 1, "{result}");
    assert_eq!(result["projects"], 1, "{result}");
    assert_eq!(result["libraries"], 3, "{result}");
    assert_eq!(
        result["missing"],
        json!([missing_dir.display().to_string()]),
        "{result}"
    );
    assert_eq!(
        result["unresolved"].as_array().unwrap().len(),
        1,
        "{result}"
    );
    // 同一份快照重复发送是幂等的
    let again = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(
            &project,
            &[(&main_dir, false), (&test_dir, true), (&missing_dir, false)],
            Some(unresolved.clone()),
        ),
    );
    assert_eq!(again["changed"], 0, "{again}");

    let mut found = Value::Null;
    for () in polling() {
        found = definition(&mut client);
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let location = &found.as_array().unwrap()[0];
    let raw = location["targetUri"]
        .as_str()
        .or_else(|| location["uri"].as_str())
        .unwrap_or_else(|| panic!("没有定义位置: {found}"));
    let stub = Url::parse(raw).unwrap().to_file_path().unwrap();
    let text = std::fs::read_to_string(&stub).unwrap();
    assert!(text.contains("int id()"), "{text}");

    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": raw }));
    assert_eq!(
        origin["archive"],
        json!(Url::from_file_path(&main_dir).unwrap()),
        "{origin}"
    );
    assert_eq!(origin["entry"], "app/KotlinHelper.class", "{origin}");

    // 编辑器打开着生成的桩文件：撤回之后它的声明也要从分析里消失
    client.open(&Url::from_file_path(&stub).unwrap(), &text);

    let class_paths = |client: &mut Client, scope: &str| -> Vec<PathBuf> {
        let result = client.request_raw(
            "java-analyzer/projectClasspath",
            json!({ "uri": user_url, "scope": scope }),
        );
        result["classPaths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| PathBuf::from(path.as_str().unwrap()))
            .collect()
    };
    let runtime = class_paths(&mut client, "runtime");
    assert!(runtime.contains(&main_dir), "{runtime:?}");
    assert!(!runtime.contains(&test_dir), "{runtime:?}");
    assert!(!runtime.contains(&missing_dir), "{runtime:?}");
    let test = class_paths(&mut client, "test");
    assert!(test.contains(&main_dir), "{test:?}");
    assert!(test.contains(&test_dir), "{test:?}");
    assert!(!test.contains(&missing_dir), "{test:?}");

    // 空快照撤回全部外部库；磁盘上的 class 文件还在，但不再参与分析
    let withdrawn = client.request_raw("java-analyzer/replaceLibraries", json!({ "projects": [] }));
    assert_eq!(withdrawn["changed"], 1, "{withdrawn}");
    assert_eq!(withdrawn["projects"], 0, "{withdrawn}");
    assert_eq!(withdrawn["libraries"], 0, "{withdrawn}");
    let after = definition(&mut client);
    assert!(
        after.is_null()
            || after
                .as_array()
                .is_some_and(|locations| locations.is_empty()),
        "{after}"
    );
    assert!(!class_paths(&mut client, "runtime").contains(&main_dir));
    client.shutdown();
}

#[test]
fn replace_libraries_survives_project_reimport() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
    ]);
    let main_dir = project.path("build/kotlin-classes");
    write_class_dir(
        &main_dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(&project, &[(&main_dir, false)], None),
    );
    assert_eq!(result["changed"], 1, "{result}");

    // 改模块名触发重新导入；快照按模块根重新挂上
    std::fs::write(
        project.path("java-analyzer.toml"),
        "[[module]]\nname = \"renamed\"\nsources = [\"src\"]\n",
    )
    .unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [ { "uri": project.url("java-analyzer.toml"), "type": 2 } ] }),
    );

    let mut module = String::new();
    let mut paths = Vec::new();
    for () in polling() {
        let result = client.request_raw(
            "java-analyzer/projectClasspath",
            json!({ "uri": project.url("src/app/KotlinUser.java"), "scope": "runtime" }),
        );
        if result["module"] == "renamed" {
            module = result["module"].as_str().unwrap().to_owned();
            paths = result["classPaths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|path| PathBuf::from(path.as_str().unwrap()))
                .collect();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(module, "renamed");
    assert!(paths.contains(&main_dir), "{paths:?}");

    // 撤回也只需要在当前工程模型上生效
    let withdrawn = client.request_raw("java-analyzer/replaceLibraries", json!({ "projects": [] }));
    assert_eq!(withdrawn["changed"], 1, "{withdrawn}");
    client.shutdown();
}

/// 定义结果为空（`null` 或空数组）。
fn definition_is_empty(result: &Value) -> bool {
    result.is_null()
        || result
            .as_array()
            .is_some_and(|locations| locations.is_empty())
}

/// 定义结果的第一个位置。
fn definition_uri(result: &Value) -> Url {
    definition_uri_opt(result).unwrap_or_else(|| panic!("没有定义位置: {result}"))
}

fn definition_uri_opt(result: &Value) -> Option<Url> {
    let item = result.as_array()?.first()?;
    let raw = item["targetUri"]
        .as_str()
        .or_else(|| item["uri"].as_str())?;
    Url::parse(raw).ok()
}

/// 反复请求定义，直到 `accept` 接受结果。
fn wait_definition(
    client: &mut Client,
    url: &Url,
    text: &str,
    needle: &str,
    accept: impl Fn(&Value) -> bool,
) -> Value {
    for () in polling() {
        let result = client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(text, needle, 0, 0),
            }),
        );
        if accept(&result) {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("等待 `{needle}` 的定义超时");
}

const REBUILT_USER: &str = "package app;\n\npublic class RebuiltUser {\n    int read() {\n        return Rebuilt.id();\n    }\n}\n";

#[test]
fn replace_libraries_reindexes_a_rebuilt_directory() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
        ("src/app/RebuiltUser.java", REBUILT_USER),
    ]);
    let dir = project.path("build/kotlin-classes");
    write_class_dir(
        &dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let rebuilt_url = project.url("src/app/RebuiltUser.java");
    client.open(&rebuilt_url, REBUILT_USER);

    let snapshot = |client: &mut Client| {
        client.request_raw(
            "java-analyzer/replaceLibraries",
            replace_libraries_params(&project, &[(&dir, false)], None),
        )
    };
    let first = snapshot(&mut client);
    assert_eq!(first["changed"], 1, "{first}");
    // 目录没有磁盘缓存：同一份快照会重新读一遍目录，内容没变时不重建类路径
    let same = snapshot(&mut client);
    assert_eq!(same["changed"], 0, "{same}");
    let before = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": rebuilt_url },
            "position": position_of(REBUILT_USER, "Rebuilt.id", 0, 0),
        }),
    );
    // 目录里还没有 Rebuilt：不会解析到库文件
    assert!(
        definition_uri_opt(&before).is_none_or(|uri| uri == rebuilt_url),
        "{before}"
    );

    // 客户端在同一个目录里重新构建：类集合变了，必须重新索引并刷新
    std::fs::remove_file(dir.join("app/KotlinHelper.class")).unwrap();
    write_class_dir(
        &dir,
        &[(
            "app/Rebuilt.class",
            class_bytes_with_static_method("app/Rebuilt", "id", "()I"),
        )],
    );
    let rebuilt = snapshot(&mut client);
    assert_eq!(rebuilt["changed"], 1, "{rebuilt}");
    let found = wait_definition(
        &mut client,
        &rebuilt_url,
        REBUILT_USER,
        "Rebuilt.id",
        |result| definition_uri_opt(result).is_some_and(|uri| uri != rebuilt_url),
    );
    let stub = definition_uri(&found).to_file_path().unwrap();
    let text = std::fs::read_to_string(&stub).unwrap();
    assert!(text.contains("int id()"), "{text}");
    client.shutdown();
}

const DUP_SOURCE: &str = "package app;\n\npublic class Dup {\n    public static int fromSource() {\n        return 1;\n    }\n}\n";

const DUP_USER: &str = "package app;\n\npublic class DupUser {\n    int readSource() {\n        return Dup.fromSource();\n    }\n\n    int readDir() {\n        return OnlyInDir.fromDir();\n    }\n}\n";

#[test]
fn replace_libraries_prefers_workspace_source_over_a_managed_directory() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Dup.java", DUP_SOURCE),
        ("src/app/DupUser.java", DUP_USER),
    ]);
    let dir = project.path("target/classes");
    write_class_dir(
        &dir,
        &[
            (
                "app/Dup.class",
                class_bytes_with_static_method("app/Dup", "fromDir", "()I"),
            ),
            (
                "app/OnlyInDir.class",
                class_bytes_with_static_method("app/OnlyInDir", "fromDir", "()I"),
            ),
        ],
    );
    let mut client = Client::start(&project.root, json!({}));
    let user_url = project.url("src/app/DupUser.java");
    client.open(&user_url, DUP_USER);
    // 等工程导入：源码里的 Dup 能解析
    wait_definition(
        &mut client,
        &user_url,
        DUP_USER,
        "Dup.fromSource",
        |result| !definition_is_empty(result),
    );

    let result = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(&project, &[(&dir, false)], None),
    );
    assert_eq!(result["changed"], 1, "{result}");

    // 同名类在源码和受管目录里都有（客户端传 target/classes）：解析到源码
    let found = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": user_url },
            "position": position_of(DUP_USER, "Dup.fromSource", 0, 0),
        }),
    );
    assert_eq!(
        definition_uri(&found),
        project.url("src/app/Dup.java"),
        "{found}"
    );

    // 只在目录里的类仍然从目录解析
    let found = wait_definition(&mut client, &user_url, DUP_USER, "OnlyInDir", |result| {
        !definition_is_empty(result)
    });
    let stub = definition_uri(&found).to_file_path().unwrap();
    let text = std::fs::read_to_string(&stub).unwrap();
    assert!(text.contains("int fromDir()"), "{text}");
    client.shutdown();
}

const CONTAINER_USER: &str = "package app;\n\nimport api.OnlyB;\n\npublic class ContainerUser {\n    Object read() {\n        return OnlyB.get();\n    }\n}\n";

/// 快照顺序变了之后，打开着的库文件的容器下标也要跟着变：否则文件里的同名类会解析到
/// 另一个容器的副本。
#[test]
fn replace_libraries_recomputes_container_of_open_library_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/ContainerUser.java", CONTAINER_USER),
    ]);
    let a = project.path("lib/a.jar");
    let b = project.path("lib/b.jar");
    write_jar(
        &a,
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &b,
        &[
            (
                "api/Same.class",
                class_bytes_with_static_method("api/Same", "id", "()J"),
            ),
            (
                "api/OnlyB.class",
                class_bytes_with_static_method("api/OnlyB", "get", "()Lapi/Same;"),
            ),
        ],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let url = project.url("src/app/ContainerUser.java");
    client.open(&url, CONTAINER_USER);
    wait_until_loaded(&mut client, &project);
    let replace = |client: &mut Client, libraries: &[&Path]| {
        let libraries: Vec<(&Path, bool)> = libraries.iter().map(|path| (*path, false)).collect();
        client.request_raw(
            "java-analyzer/replaceLibraries",
            replace_libraries_params(&project, &libraries, None),
        )
    };
    let first = replace(&mut client, &[&a, &b]);
    assert_eq!(first["changed"], 1, "{first}");

    // OnlyB 只在 b.jar 里：跳转打开的桩文件来自容器 1（b）
    let found = wait_definition(&mut client, &url, CONTAINER_USER, "OnlyB.get", |result| {
        !definition_is_empty(result)
    });
    let stub_url = definition_uri(&found);
    let stub_text = std::fs::read_to_string(stub_url.to_file_path().unwrap()).unwrap();
    assert!(stub_text.contains("Same"), "{stub_text}");
    client.open(&stub_url, &stub_text);

    // 顺序反过来：b 从容器 1 变成 0
    let second = replace(&mut client, &[&b, &a]);
    assert_eq!(second["changed"], 1, "{second}");

    // 打开的桩文件里的 Same 仍然解析到 b 的副本（long），而不是 a 的（int）
    let same = wait_definition(&mut client, &stub_url, &stub_text, "Same", |result| {
        !definition_is_empty(result)
    });
    let same_url = definition_uri(&same);
    let text = std::fs::read_to_string(same_url.to_file_path().unwrap()).unwrap();
    assert!(text.contains("long id()"), "{text}");
    client.shutdown();
}

/// 只在快照里的 jar 挂上源码包之后，打开类应该读源码包而不是生成桩代码。
#[test]
fn attach_sources_applies_to_snapshot_only_libraries() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
    ]);
    let main_dir = project.path("build/kotlin-classes");
    write_class_dir(
        &main_dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    let source = "package app;\n/** real source */\npublic class KotlinHelper { public static int id() { return 1; } }\n";
    write_jar(
        &project.path("build/kotlin-sources.jar"),
        &[("app/KotlinHelper.java", source.as_bytes().to_vec())],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let user_url = project.url("src/app/KotlinUser.java");
    client.open(&user_url, KOTLIN_USER);

    let replaced = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(&project, &[(&main_dir, false)], None),
    );
    assert_eq!(replaced["changed"], 1, "{replaced}");
    let attached = client.request_raw(
        "java-analyzer/attachSources",
        json!({
            "archive": main_dir.to_string_lossy(),
            "sources": project.url("build/kotlin-sources.jar"),
        }),
    );
    assert_eq!(attached["attached"], true, "{attached}");

    let found = wait_definition(
        &mut client,
        &user_url,
        KOTLIN_USER,
        "KotlinHelper",
        |result| !definition_is_empty(result),
    );
    let target = definition_uri(&found);
    let text = std::fs::read_to_string(target.to_file_path().unwrap()).unwrap();
    assert!(text.contains("real source"), "{text}");
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": target }));
    assert_eq!(
        origin["archive"],
        json!(project.url("build/kotlin-sources.jar")),
        "{origin}"
    );
    client.shutdown();
}

/// 只导出 `demo/api` 的 `module demo.mod` 的 `module-info.class`。
fn module_info_bytes() -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 53];
    bytes.extend(8u16.to_be_bytes()); // 常量池 1..7
    utf8(&mut bytes, "Module"); // 1
    utf8(&mut bytes, "demo.mod"); // 2
    bytes.extend([19, 0, 2]); // 3
    utf8(&mut bytes, "demo/api"); // 4
    bytes.extend([20, 0, 4]); // 5
    utf8(&mut bytes, "module-info"); // 6
    bytes.extend([7, 0, 6]); // 7
    bytes.extend([0x80, 0x00, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend([0, 1, 0, 1]);
    let body: [u8; 22] = [
        0, 3, 0, 0, 0, 0, // 名字、flags、版本
        0, 0, // requires
        0, 1, 0, 5, 0, 0, 0, 0, // exports demo.api
        0, 0, 0, 0, 0, 0, // opens、uses、provides
    ];
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

#[test]
fn module_names_navigate_to_library_and_jdk_module_info() {
    const MODULE_INFO: &str =
        "module app {\n    requires demo.mod;\n    requires java.logging;\n}\n";
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/mod-1.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/module-info.java", MODULE_INFO),
    ]);
    write_jar(
        &project.path("lib/mod-1.jar"),
        &[("module-info.class", module_info_bytes())],
    );
    let real = "/** Demo. */\nmodule demo.mod {\n    exports demo.api;\n}\n";
    write_jar(
        &project.path("lib/mod-1-sources.jar"),
        &[("module-info.java", real.as_bytes().to_vec())],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url = project.url("src/module-info.java");
    client.open(&url, MODULE_INFO);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let definition = |client: &mut Client, needle: &str| -> Value {
        client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(MODULE_INFO, needle, 0, 1),
            }),
        )
    };
    let target = |value: &Value| -> (PathBuf, u64) {
        let location = &value[0];
        let uri: Url = serde_json::from_value(location["uri"].clone()).expect("应该返回 uri");
        let line = location["range"]["start"]["line"].as_u64().unwrap();
        (uri.to_file_path().unwrap(), line)
    };

    // jar 旁边的 `-sources.jar` 会自动挂上
    let declared = client.request_raw(
        "textDocument/declaration",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(MODULE_INFO, "demo.mod", 0, 1),
        }),
    );
    assert!(target(&declared).0.ends_with("module-info.java"));
    let (path, line) = target(&definition(&mut client, "demo.mod"));
    assert!(path.ends_with("module-info.java"), "{path:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), real);
    assert_eq!(line, 1);

    // JDK 的模块从 `src.zip` 里打开
    let has_sources = std::env::var_os("JAVA_HOME")
        .is_some_and(|home| Path::new(&home).join("lib/src.zip").is_file());
    if has_sources {
        let (path, _) = target(&definition(&mut client, "java.logging"));
        assert!(path.ends_with("java.logging/module-info.java"), "{path:?}");
    }
    client.shutdown();
}

#[test]
fn catch_finally_code_actions_preserve_dispatch_and_compile_with_javac() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let source = r#"
package app;
class CatchCase {
    static class Base extends Exception {}
    static class A extends Base {}
    static class B extends Base {}
    static String handle(Base e) { return "base"; }
    static String handle(A e) { return "wrong"; }
    static void fail() throws A, B { throw new A(); }
    static String split() { try { fail(); return "none"; } catch (A | B e) { return handle(e); } }
    private static void propagate() throws A, B { try { fail(); } catch (A | B propagated) { throw propagated; } }
    private static void local() throws A { throw new A(); }
    public static void main(String[] args) {
        System.out.println(split());
        try { propagate(); } catch (Base ex) { System.out.println(ex.getClass().getSimpleName()); }
    }
}
"#;
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/CatchCase.java", source),
    ]);
    let path = project.path("src/app/CatchCase.java");
    let output_dir = project.path("compiled");
    std::fs::create_dir_all(&output_dir).unwrap();
    let compile_run = |text: &str| {
        std::fs::write(&path, text).unwrap();
        let javac = java_home
            .join("bin")
            .join(if cfg!(windows) { "javac.exe" } else { "javac" });
        let output = std::process::Command::new(&javac)
            .arg("-d")
            .arg(&output_dir)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "javac: {}\n{text}",
            String::from_utf8_lossy(&output.stderr)
        );
        let java = java_home
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" });
        let output = std::process::Command::new(java)
            .arg("-cp")
            .arg(&output_dir)
            .arg("app.CatchCase")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "java: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let baseline = compile_run(source);
    assert!(
        baseline.contains("base") && baseline.contains("A"),
        "{baseline}"
    );

    let mut client = Client::start(
        &project.root,
        json!({
            "textDocument": { "codeAction": { "resolveSupport": { "properties": ["edit"] } } }
        }),
    );
    let url = project.url("src/app/CatchCase.java");
    client.open(&url, source);
    let actions = wait_for_code_action(&mut client, &url, source, "A | B e", "Replace multi-catch");
    let selected = actions
        .iter()
        .find(|action| action["title"] == "Replace multi-catch with separate catch blocks")
        .unwrap()
        .clone();
    assert_eq!(selected["kind"], "refactor.rewrite");
    let resolved = client.request_raw("codeAction/resolve", selected);
    let rewritten = apply_lsp_edits(source, &resolved["edit"]["changes"][url.as_str()]);
    let options = wait_for_code_action(
        &mut client,
        &url,
        source,
        "A | B propagated",
        "Replace rethrow-only catch clause with throws",
    );
    let propagation = options
        .iter()
        .find(|action| action["title"] == "Replace rethrow-only catch clause with throws")
        .unwrap()
        .clone();
    let propagation = client.request_raw("codeAction/resolve", propagation);
    let propagated = apply_lsp_edits(source, &propagation["edit"]["changes"][url.as_str()]);
    let options = wait_for_code_action(
        &mut client,
        &url,
        source,
        "A { throw new A(); }",
        "Handle A with catch",
    );
    let local = options
        .iter()
        .find(|action| action["title"] == "Handle A with catch (wrap checked exception)")
        .unwrap()
        .clone();
    let local = client.request_raw("codeAction/resolve", local);
    let handled = apply_lsp_edits(source, &local["edit"]["changes"][url.as_str()]);
    client.shutdown();
    assert!(rewritten.contains("final Base e = caught;"), "{rewritten}");
    assert_eq!(compile_run(&rewritten), baseline);
    assert_eq!(compile_run(&propagated), baseline);
    assert_eq!(compile_run(&handled), baseline);
}

/// 共享模式下第二个窗口接入后，在主窗口文件里查 Greeter 的 definition 参数。
fn main_greeter_definition_params(project: &TempProject) -> Value {
    json!({
        "textDocument": { "uri": project.url("src/app/Main.java") },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    })
}

#[test]
fn secondary_shutdown_does_not_affect_other_windows() {
    let project = manual_project();
    let (mut primary, shared) = SharedDaemon::start(&project.root);
    let main_url = project.url("src/app/Main.java");
    primary.open(&main_url, MAIN);
    wait_until_loaded(&mut primary, &project);

    let mut secondary = shared.connect(&project.root);
    let params = main_greeter_definition_params(&project);
    let result = secondary.request_raw("textDocument/definition", params.clone());
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "secondary definition: {result}"
    );

    // 第二个窗口自己 shutdown+exit：不能污染其他窗口
    secondary.shutdown();
    let result = primary.request_raw("textDocument/definition", params);
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "secondary shutdown 后 primary 的请求被拒绝: {result}"
    );

    primary.shutdown();
    shared.join();
}

#[test]
fn primary_exit_keeps_shared_window_working() {
    let project = manual_project();
    let (mut primary, shared) = SharedDaemon::start(&project.root);
    let main_url = project.url("src/app/Main.java");
    primary.open(&main_url, MAIN);
    wait_until_loaded(&mut primary, &project);

    let mut secondary = shared.connect(&project.root);
    let params = main_greeter_definition_params(&project);

    // 主窗口退出（shutdown + exit）：共享窗口还在，daemon 应继续服务
    primary.shutdown();
    let result = secondary.request_raw("textDocument/definition", params);
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "primary 退出后 secondary definition: {result}"
    );

    secondary.shutdown();
    shared.join();
}

#[test]
fn single_client_shutdown_still_rejects_later_requests() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    // 原 stdio 单客户端语义不变：shutdown 之后自己的请求被拒绝
    let shutdown = client.send_request(lsp_types::request::Shutdown::METHOD, Value::Null);
    let response = client.wait_response(&shutdown);
    assert!(response.error.is_none(), "shutdown 响应: {response:?}");

    let id = client.send_request(
        "textDocument/definition",
        main_greeter_definition_params(&project),
    );
    let response = client.wait_response(&id);
    let error = response.error.expect("shutdown 之后请求应被拒绝");
    assert_eq!(error.message, "The server is shutting down", "{error:?}");

    client.notify_raw(lsp_types::notification::Exit::METHOD, Value::Null);
    let server = client.server.take().unwrap();
    server
        .join()
        .expect("服务器线程 panic")
        .expect("服务器以错误退出");
}

fn workspace_symbol_names(client: &mut Client, query: &str) -> Vec<String> {
    client
        .request_raw("workspace/symbol", json!({ "query": query }))
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|symbol| symbol["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn closing_last_window_of_project_unloads_its_files() {
    let project_a = manual_project();
    let project_b = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/app/UniqueBClass.java",
            "package app;\n\npublic class UniqueBClass {\n}\n",
        ),
    ]);
    let (mut primary, shared) = SharedDaemon::start(&project_a.root);
    primary.open(&project_a.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut primary, &project_a);

    let secondary = shared.connect(&project_b.root);
    let mut loaded_b = false;
    for _ in polling() {
        if workspace_symbol_names(&mut primary, "UniqueBClass")
            .iter()
            .any(|name| name == "UniqueBClass")
        {
            loaded_b = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(loaded_b, "第二个工程没有导入完成");

    // 最后一个引用 B 的窗口断开：B 的根卸载，剩余工程重新导入
    secondary.shutdown();
    let mut unloaded_b = false;
    for _ in polling() {
        if !workspace_symbol_names(&mut primary, "UniqueBClass")
            .iter()
            .any(|name| name == "UniqueBClass")
        {
            unloaded_b = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(unloaded_b, "关闭窗口后 B 的符号仍然存在，工程没有卸载");

    let result = primary.request_raw(
        "textDocument/definition",
        main_greeter_definition_params(&project_a),
    );
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "卸载 B 后 A 的跳转: {result}"
    );

    primary.shutdown();
    shared.join();
}

#[test]
fn closing_one_of_two_windows_sharing_root_keeps_project_loaded() {
    let project = manual_project();
    let (mut primary, shared) = SharedDaemon::start(&project.root);
    primary.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut primary, &project);

    let mut secondary = shared.connect(&project.root);
    wait_until_loaded(&mut secondary, &project);
    secondary.shutdown();

    // A 仍被主窗口引用：不卸载，跳转和符号都还在
    let result = primary.request_raw(
        "textDocument/definition",
        main_greeter_definition_params(&project),
    );
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "关闭共享同一根的窗口后 primary 的跳转: {result}"
    );
    assert!(workspace_symbol_names(&mut primary, "Greeter")
        .iter()
        .any(|name| name == "Greeter"));

    primary.shutdown();
    shared.join();
}

#[test]
fn did_change_workspace_folders_unloads_removed_root() {
    let project_a = manual_project();
    let project_b = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/app/UniqueBClass.java",
            "package app;\n\npublic class UniqueBClass {\n}\n",
        ),
    ]);
    let mut client = Client::start(&project_a.root, json!({}));
    client.open(&project_a.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project_a);

    client.notify_raw(
        lsp_types::notification::DidChangeWorkspaceFolders::METHOD,
        json!({ "event": { "added": [{ "uri": project_b.url(""), "name": "b" }], "removed": [] } }),
    );
    let mut loaded_b = false;
    for _ in polling() {
        if workspace_symbol_names(&mut client, "UniqueBClass")
            .iter()
            .any(|name| name == "UniqueBClass")
        {
            loaded_b = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(loaded_b, "动态添加的根没有导入完成");

    client.notify_raw(
        lsp_types::notification::DidChangeWorkspaceFolders::METHOD,
        json!({ "event": { "added": [], "removed": [{ "uri": project_b.url(""), "name": "b" }] } }),
    );
    let mut unloaded_b = false;
    for _ in polling() {
        if !workspace_symbol_names(&mut client, "UniqueBClass")
            .iter()
            .any(|name| name == "UniqueBClass")
        {
            unloaded_b = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(unloaded_b, "移除根后 B 的符号仍然存在");

    let result = client.request_raw(
        "textDocument/definition",
        main_greeter_definition_params(&project_a),
    );
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "移除 B 根后 A 的跳转: {result}"
    );
    client.shutdown();
}

const RENAME_UTIL_DISK: &str =
    "package app;\n\npublic class Util {\n    void oldMethod() {\n    }\n}\n";
const RENAME_UTIL_UNSAVED: &str = "package app;\n\npublic class Util {\n    // unsaved line 1\n    // unsaved line 2\n    void oldMethod() {\n    }\n\n    void unsavedOnly() {\n    }\n}\n";
const RENAME_USE: &str = "package app;\n\npublic class Use {\n    void run() {\n        Util util = new Util();\n        util.oldMethod();\n    }\n}\n";
const RENAME_DISK_ONLY: &str = "package app;\n\npublic class DiskOnly {\n}\n";

fn shared_rename_project() -> TempProject {
    TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Util.java", RENAME_UTIL_DISK),
        ("src/app/Use.java", RENAME_USE),
        ("src/app/DiskOnly.java", RENAME_DISK_ONLY),
    ])
}

fn wait_for_client_count(shared: &SharedDaemon, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if shared.clients.lock().unwrap().len() == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("daemon 客户端数量没有变成 {expected}");
}

fn wait_until_symbol_absent(client: &mut Client, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if !workspace_symbol_names(client, name)
            .iter()
            .any(|symbol| symbol == name)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("符号 {name} 在 15 秒内没有消失");
}

/// 等到工程导入完成：没被任何窗口打开的磁盘文件里的类也能被工作区符号查到。
fn wait_until_disk_only_loaded(client: &mut Client) {
    let mut loaded = false;
    for () in polling() {
        if workspace_symbol_names(client, "DiskOnly")
            .iter()
            .any(|symbol| symbol == "DiskOnly")
        {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(loaded, "工程导入没有完成");
    assert!(
        workspace_symbol_names(client, "unsavedOnly")
            .iter()
            .any(|symbol| symbol == "unsavedOnly"),
        "A 的未保存文本没有进入分析层"
    );
}

/// 一个窗口带着未保存文本离开（没有 didClose）后，另一个窗口的重命名要按磁盘内容算位置。
fn assert_rename_after_window_leaves(leave: fn(Client)) {
    let project = shared_rename_project();
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let a = daemon.connect(&project.root);
    let mut b = daemon.connect(&project.root);
    let use_url = project.url("src/app/Use.java");
    let util_url = project.url("src/app/Util.java");
    b.open(&use_url, RENAME_USE);
    a.open(&util_url, RENAME_UTIL_UNSAVED);

    wait_until_disk_only_loaded(&mut b);

    leave(a);
    wait_for_client_count(&daemon, 1);
    wait_until_symbol_absent(&mut b, "unsavedOnly");

    let edit = b.request_raw(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": use_url },
            "position": position_of(RENAME_USE, "oldMethod()", 0, 1),
            "newName": "newMethod",
        }),
    );
    let changes = edit["changes"]
        .as_object()
        .unwrap_or_else(|| panic!("rename 没有返回 changes: {edit}"));
    let use_edits = changes
        .get(use_url.as_str())
        .unwrap_or_else(|| panic!("rename 缺少 Use.java 的编辑: {edit}"));
    let util_edits = changes
        .get(util_url.as_str())
        .unwrap_or_else(|| panic!("rename 缺少 Util.java 的编辑: {edit}"));
    let updated_use = apply_lsp_edits(RENAME_USE, use_edits);
    let updated_util = apply_lsp_edits(RENAME_UTIL_DISK, util_edits);
    assert!(
        updated_use.contains("util.newMethod();"),
        "Use.java 没有改到调用: {updated_use}\n{edit}"
    );
    assert!(
        updated_util.contains("void newMethod()"),
        "Util.java 按旧未保存文本算错了位置: {updated_util}\n{edit}"
    );

    b.shutdown();
    daemon.join();
}

fn drop_client(client: Client) {
    drop(client);
}

fn shutdown_client(client: Client) {
    client.shutdown();
}

/// 窗口被直接杀掉（连接断开、没有 didClose）后，未保存文本不能继续影响别的窗口。
#[test]
fn disconnected_window_unsaved_text_does_not_shift_other_window_rename() {
    assert_rename_after_window_leaves(drop_client);
}

/// 窗口发 `shutdown`/`exit` 但不发 `didClose` 就退出，也不能继续影响别的窗口。
#[test]
fn exited_window_unsaved_text_does_not_shift_other_window_rename() {
    assert_rename_after_window_leaves(shutdown_client);
}

/// 两个窗口开着同一个文件：一个窗口 didClose 不能丢掉另一个窗口还没保存的文本；
/// 最后一个窗口也关闭后才回到磁盘内容。
#[test]
fn closing_file_in_one_window_keeps_other_windows_unsaved_text() {
    let project = shared_rename_project();
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut a = daemon.connect(&project.root);
    let mut b = daemon.connect(&project.root);
    let util_url = project.url("src/app/Util.java");
    a.open(&util_url, RENAME_UTIL_UNSAVED);
    b.open(&util_url, RENAME_UTIL_UNSAVED);

    wait_until_disk_only_loaded(&mut b);

    a.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": util_url } }),
    );
    // 同一个连接上的后续请求排在 didClose 之后，等它返回就说明 didClose 已处理。
    let _ = a.request_raw("workspace/symbol", json!({ "query": "unsavedOnly" }));
    assert!(
        workspace_symbol_names(&mut b, "unsavedOnly")
            .iter()
            .any(|symbol| symbol == "unsavedOnly"),
        "A 关闭文件后把 B 的未保存文本也清掉了"
    );

    b.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": util_url } }),
    );
    let _ = b.request_raw("workspace/symbol", json!({ "query": "unsavedOnly" }));
    wait_until_symbol_absent(&mut b, "unsavedOnly");

    a.shutdown();
    b.shutdown();
    daemon.join();
}

// ---------------------------------------------------------------------------
// 独立 daemon：每个窗口自己的初始化选项/能力/语言，空闲退出与重连
// ---------------------------------------------------------------------------

fn wait_clients_empty(shared: &SharedDaemon) {
    for () in polling() {
        if shared.clients.lock().unwrap().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("daemon 客户端迟迟没有全部断开");
}

fn code_lens_commands(client: &mut Client, url: &Url) -> Vec<String> {
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": url } }),
    );
    lenses
        .as_array()
        .unwrap_or_else(|| panic!("codeLens 不是数组: {lenses}"))
        .iter()
        .map(|lens| {
            let resolved = client.request_raw("codeLens/resolve", lens.clone());
            resolved["command"]["command"]
                .as_str()
                .unwrap_or_else(|| panic!("codeLens 没有 command: {resolved}"))
                .to_owned()
        })
        .collect()
}

#[test]
fn daemon_gives_each_window_its_own_options_and_capabilities() {
    let project = manual_project();
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut primary = daemon.connect_with(
        &project.root,
        json!({
            "textDocument": { "completion": { "completionItem": { "snippetSupport": false } } },
        }),
        json!({ "codeLens": { "command": "primary.showLocations" } }),
        None,
    );
    let mut secondary = daemon.connect_with(
        &project.root,
        json!({
            "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } },
        }),
        json!({ "codeLens": { "command": "secondary.showLocations" } }),
        None,
    );

    let main_url = project.url("src/app/Main.java");
    primary.open(&main_url, MAIN);
    wait_until_loaded(&mut primary, &project);

    // 第一个窗口不支持 snippet：补全项用纯文本
    let primary_items = member_completion_items(&mut primary, &project);
    let primary_equals = item(&primary_items, "equals");
    assert_eq!(
        primary_equals["textEdit"]["newText"], "equals()",
        "{primary_equals}"
    );
    assert_eq!(primary_equals["insertTextFormat"], 1, "{primary_equals}");

    // 第二个窗口自己的 capabilities 支持 snippet：同一个 daemon 返回片段
    let secondary_items = member_completion_items(&mut secondary, &project);
    let secondary_equals = item(&secondary_items, "equals");
    assert_eq!(
        secondary_equals["textEdit"]["newText"], "equals($0)",
        "{secondary_equals}"
    );
    assert_eq!(
        secondary_equals["insertTextFormat"], 2,
        "{secondary_equals}"
    );

    // 两个窗口各自的 initializationOptions 决定 codeLens 的命令
    let greeter_url = project.url("src/app/Greeter.java");
    primary.open(&greeter_url, GREETER);
    secondary.open(&greeter_url, GREETER);
    let primary_commands = code_lens_commands(&mut primary, &greeter_url);
    assert!(
        primary_commands
            .iter()
            .any(|command| command == "primary.showLocations"),
        "primary codeLens 命令: {primary_commands:?}"
    );
    let secondary_commands = code_lens_commands(&mut secondary, &greeter_url);
    assert!(
        secondary_commands
            .iter()
            .any(|command| command == "secondary.showLocations"),
        "secondary codeLens 命令: {secondary_commands:?}"
    );
    assert!(
        !primary_commands
            .iter()
            .any(|command| command == "secondary.showLocations"),
        "primary 不应看到 secondary 的选项: {primary_commands:?}"
    );

    secondary.shutdown();
    primary.shutdown();
    daemon.join();
}

#[test]
fn daemon_keeps_each_windows_language_for_responses() {
    let project = manual_project();
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let caps = json!({ "textDocument": { "diagnostic": {} } });
    let mut primary = daemon.connect_with(&project.root, caps.clone(), Value::Null, Some("en"));
    let mut secondary = daemon.connect_with(&project.root, caps, Value::Null, Some("zh-cn"));

    let main_url = project.url("src/app/Main.java");
    primary.open(&main_url, MAIN_WITH_ERROR);
    wait_until_loaded(&mut primary, &project);
    secondary.open(&main_url, MAIN_WITH_ERROR);

    let pull = |client: &mut Client| -> Vec<String> {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": main_url } }),
        );
        report["items"]
            .as_array()
            .unwrap_or_else(|| panic!("诊断结果不对: {report}"))
            .iter()
            .filter_map(|item| item["message"].as_str().map(str::to_owned))
            .collect()
    };

    let english = pull(&mut primary);
    assert!(!english.is_empty(), "英文窗口没有诊断");
    assert!(
        english.iter().all(|message| message.is_ascii()),
        "英文窗口收到了非英文诊断: {english:?}"
    );

    let chinese = pull(&mut secondary);
    assert!(!chinese.is_empty(), "中文窗口没有诊断");
    assert!(
        chinese.iter().any(|message| !message.is_ascii()),
        "中文窗口的诊断没有本地化: {chinese:?}"
    );

    // 中文窗口请求之后，英文窗口仍然拿英文
    let english_again = pull(&mut primary);
    assert!(
        english_again.iter().all(|message| message.is_ascii()),
        "英文窗口被中文窗口污染: {english_again:?}"
    );

    secondary.shutdown();
    primary.shutdown();
    daemon.join();
}

#[test]
fn daemon_reloads_when_new_engine_has_different_encoding() {
    let gbk_text = "package app;\n\npublic class Chinese {\n    public void 问候() {}\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Chinese.java", ""),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(gbk_text);
    std::fs::write(project.path("src/app/Chinese.java"), &gbk_bytes).unwrap();

    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut primary =
        daemon.connect_with(&project.root, json!({}), json!({ "encoding": "GBK" }), None);
    let mut secondary = daemon.connect_with(
        &project.root,
        json!({}),
        json!({ "encoding": "UTF-8" }),
        None,
    );

    // 引擎窗口（primary）按 GBK 导入，GBK 源文件里的中文方法名能查出来。
    let mut loaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候")
        {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(loaded, "GBK 引擎没有按 GBK 导入中文标识符");

    // 第一个窗口关闭；剩下的窗口变成引擎，自己的 UTF-8 选项必须触发重新导入。
    let primary_id = crate::transport::ClientId(1);
    primary.shutdown();
    for () in polling() {
        if !daemon.clients.lock().unwrap().contains_key(&primary_id) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut reloaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut secondary, "问候").is_empty() {
            reloaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(reloaded, "新引擎的编码选项没有触发工程重新导入");

    // 新引擎自己改回 GBK：因为它是引擎，改配置也要触发重新导入。
    secondary.notify_raw(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "java-analyzer": { "encoding": "GBK" } } }),
    );
    let mut restored = false;
    for () in polling() {
        if workspace_symbol_names(&mut secondary, "问候")
            .iter()
            .any(|name| name == "问候")
        {
            restored = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(restored, "引擎窗口改 encoding 后工程没有重新导入");

    secondary.shutdown();
    daemon.join();
}

#[test]
fn uninitialized_window_does_not_block_engine_handoff() {
    // 与 daemon_reloads_when_new_engine_has_different_encoding 相同的 GBK 工程：
    // 引擎窗口退出时，另一个已初始化的 UTF-8 窗口应接管引擎并重新导入；
    // 同时存在的“已连接但未 initialize”窗口不能抢先成为引擎，否则不会重载。
    let gbk_text = "package app;\n\npublic class Chinese {\n    public void 问候() {}\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Chinese.java", ""),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(gbk_text);
    std::fs::write(project.path("src/app/Chinese.java"), &gbk_bytes).unwrap();

    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut primary =
        daemon.connect_with(&project.root, json!({}), json!({ "encoding": "GBK" }), None);
    // 已连上但还没 initialize 的窗口，排在 primary 之后、secondary 之前。
    let uninitialized = daemon.attach_uninitialized();
    let mut secondary = daemon.connect_with(
        &project.root,
        json!({}),
        json!({ "encoding": "UTF-8" }),
        None,
    );

    let mut loaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候")
        {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(loaded, "GBK 引擎没有按 GBK 导入中文标识符");

    let primary_id = crate::transport::ClientId(1);
    primary.shutdown();
    for () in polling() {
        if !daemon.clients.lock().unwrap().contains_key(&primary_id) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // 未初始化的窗口仍在客户端表里；引擎必须交给已初始化的 secondary 并触发重载。
    assert!(
        daemon.clients.lock().unwrap().len() >= 2,
        "未初始化窗口或 secondary 被提前移除了"
    );
    let mut reloaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut secondary, "问候").is_empty() {
            reloaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        reloaded,
        "未初始化窗口拦住了引擎交接，新引擎的 UTF-8 没有触发重新导入"
    );

    drop(uninitialized);
    secondary.shutdown();
    daemon.join();
}

#[test]
fn daemon_stays_alive_until_idle_timeout_after_last_window_leaves() {
    let project = manual_project();
    let idle = Duration::from_millis(600);
    let daemon = SharedDaemon::start_detached(idle);
    let mut first = daemon.connect(&project.root);
    first.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut first, &project);
    first.shutdown();
    wait_clients_empty(&daemon);

    // 空闲计时还没到：新窗口仍能接入并复用已导入的工程
    std::thread::sleep(Duration::from_millis(100));
    let mut second = daemon.connect(&project.root);
    let result = second.request_raw(
        "textDocument/definition",
        main_greeter_definition_params(&project),
    );
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "空闲期内重连的跳转: {result}"
    );

    // 有窗口在线时，即使超过空闲时间 daemon 也不能退出
    std::thread::sleep(idle + Duration::from_millis(250));
    let result = second.request_raw(
        "textDocument/definition",
        main_greeter_definition_params(&project),
    );
    assert!(
        result
            .as_array()
            .is_some_and(|locations| !locations.is_empty()),
        "超过空闲时间但仍有窗口时 daemon 不应退出: {result}"
    );

    second.shutdown();
    wait_clients_empty(&daemon);
    let empty_at = Instant::now();
    daemon.join();
    let waited = empty_at.elapsed();
    assert!(
        waited >= Duration::from_millis(300),
        "最后一个窗口断开后没有等待空闲时间就退出: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(5),
        "daemon 空闲后迟迟不退出: {waited:?}"
    );
}

#[test]
fn daemon_replaces_project_when_reconnected_to_a_different_root_after_idle() {
    let project_a = manual_project();
    let project_b = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/app/UniqueBClass.java",
            "package app;\n\npublic class UniqueBClass {\n}\n",
        ),
    ]);
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut first = daemon.connect(&project_a.root);
    first.open(&project_a.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut first, &project_a);
    first.shutdown();
    wait_clients_empty(&daemon);

    // 空闲保留期间，新窗口声明了另一个根：旧根卸载，新根导入
    let mut second = daemon.connect(&project_b.root);
    let mut switched = false;
    for () in polling() {
        if workspace_symbol_names(&mut second, "UniqueBClass")
            .iter()
            .any(|name| name == "UniqueBClass")
            && !workspace_symbol_names(&mut second, "Greeter")
                .iter()
                .any(|name| name == "Greeter")
        {
            switched = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(switched, "空闲重连后没有切换到新工程的根");

    second.shutdown();
    daemon.join();
}

#[test]
fn daemon_continues_and_applies_config_changes_after_engine_window_leaves() {
    let project = manual_project();
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut primary = daemon.connect_with(
        &project.root,
        json!({}),
        json!({ "codeLens": { "command": "primary.showLocations" } }),
        None,
    );
    let mut secondary = daemon.connect_with(
        &project.root,
        json!({}),
        json!({ "codeLens": { "command": "secondary.showLocations" } }),
        None,
    );
    primary.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut primary, &project);
    let greeter_url = project.url("src/app/Greeter.java");
    secondary.open(&greeter_url, GREETER);
    let before = code_lens_commands(&mut secondary, &greeter_url);
    assert!(
        before
            .iter()
            .any(|command| command == "secondary.showLocations"),
        "{before:?}"
    );

    // 第一个（引擎）窗口退出：剩下的窗口继续服务
    let primary_id = crate::transport::ClientId(1);
    primary.shutdown();
    for () in polling() {
        if !daemon.clients.lock().unwrap().contains_key(&primary_id) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !daemon.clients.lock().unwrap().contains_key(&primary_id),
        "primary 没有从 daemon 客户端表移除"
    );

    // 剩下的窗口仍是独立客户端，可以改自己的配置并继续用新配置
    secondary.notify_raw(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "java-analyzer": { "codeLens": { "command": "after.engineLeft" } } } }),
    );
    let mut updated = false;
    for () in polling() {
        let commands = code_lens_commands(&mut secondary, &greeter_url);
        if commands.iter().any(|command| command == "after.engineLeft") {
            updated = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(updated, "引擎窗口退出后的配置变更没有生效");

    secondary.shutdown();
    daemon.join();
}

#[test]
fn shared_secondary_config_change_does_not_replace_primary_engine() {
    // 磁盘文件是 GBK 字节：UTF-8 引擎会因非法 UTF-8 按替换字符解码，
    // 只有按 GBK 解码才能读出中文方法名 `问候`。
    let text = "package app;\n\npublic class Chinese {\n    public void 问候() {}\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Chinese.java", ""),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(text);
    std::fs::write(project.path("src/app/Chinese.java"), &gbk_bytes).unwrap();

    let (mut primary, shared) =
        SharedDaemon::start_with_options(&project.root, json!({ "encoding": "GBK" }));
    let mut loaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候")
        {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(loaded, "GBK 主窗口没有导入中文标识符");

    // stdio+shared 模式下 secondary 改自己的 encoding，不能覆盖 primary（引擎）的配置
    let secondary = shared.connect_with(
        &project.root,
        json!({}),
        json!({ "encoding": "UTF-8" }),
        None,
    );
    secondary.notify_raw(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "java-analyzer": { "encoding": "UTF-8" } } }),
    );
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候"),
        "secondary 的配置变更污染了 primary 引擎配置"
    );

    // primary 自己才是引擎：它改 encoding 必须触发全局工程重新导入
    primary.notify_raw(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "java-analyzer": { "encoding": "UTF-8" } } }),
    );
    let mut reloaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut primary, "问候").is_empty() {
            reloaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(reloaded, "primary 引擎修改 encoding 后没有重新导入");

    secondary.shutdown();
    primary.shutdown();
    shared.join();
}

#[test]
fn shared_primary_exit_hands_engine_to_secondary() {
    let text = "package app;\n\npublic class Chinese {\n    public void 问候() {}\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Chinese.java", ""),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(text);
    std::fs::write(project.path("src/app/Chinese.java"), &gbk_bytes).unwrap();

    let (mut primary, shared) =
        SharedDaemon::start_with_options(&project.root, json!({ "encoding": "GBK" }));
    let mut loaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候")
        {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(loaded, "GBK 主窗口没有导入中文标识符");

    let mut secondary = shared.connect_with(
        &project.root,
        json!({}),
        json!({ "encoding": "UTF-8" }),
        None,
    );
    primary.shutdown();
    // primary 退出后 secondary 接管引擎；它的 UTF-8 选项与旧引擎不同，必须重新导入
    let mut switched = false;
    for () in polling() {
        if workspace_symbol_names(&mut secondary, "问候").is_empty() {
            switched = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        switched,
        "stdio+shared 模式下 primary 退出后 secondary 没有接管引擎并按其编码重载"
    );

    secondary.shutdown();
    shared.join();
}

#[test]
fn daemon_non_engine_root_removal_reloads_with_engine_config() {
    let chinese = "package app;\n\npublic class Chinese {\n    public void 问候() {}\n}\n";
    let project_a = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Chinese.java", ""),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(chinese);
    std::fs::write(project_a.path("src/app/Chinese.java"), &gbk_bytes).unwrap();
    let project_b = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/app/UniqueBClass.java",
            "package app;\n\npublic class UniqueBClass {\n}\n",
        ),
    ]);
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let mut primary = daemon.connect_with(
        &project_a.root,
        json!({}),
        json!({ "encoding": "GBK" }),
        None,
    );
    let mut secondary = daemon.connect_with(
        &project_b.root,
        json!({}),
        json!({ "encoding": "UTF-8" }),
        None,
    );

    // 等双根工程都导入完成
    let mut loaded = false;
    for () in polling() {
        if workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候")
            && workspace_symbol_names(&mut secondary, "UniqueBClass")
                .iter()
                .any(|name| name == "UniqueBClass")
        {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(loaded, "双根工程没有按引擎 GBK 导入完成");

    // secondary 断开导致它的根 B 被卸载并重载剩余根；重载必须继续用 primary 引擎的 GBK，
    // 不能用正在离开的 secondary 自己的 UTF-8 配置。
    secondary.shutdown();
    // primary 本来就看不到 B 的类：看工程模型里还有没有 B
    let uri = Url::from_file_path(&project_b.root).unwrap();
    let mut reloaded = false;
    for () in polling() {
        let id = primary.send_request("java-analyzer/projectClasspath", json!({ "uri": uri }));
        if primary.wait_response(&id).error.is_some() {
            reloaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(reloaded, "移除 secondary 的根后没有完成重载");
    assert!(
        workspace_symbol_names(&mut primary, "问候")
            .iter()
            .any(|name| name == "问候"),
        "非引擎客户端断开后的重载错误地使用了它的 encoding"
    );

    primary.shutdown();
    daemon.join();
}

/// 一个窗口可以打开另一个窗口的工程里的文件：那个工程随它的窗口卸载后，文件还开着，
/// 编辑器里的文本不能丢。
#[test]
fn file_open_in_another_window_survives_unloading_its_project() {
    let owner_project = manual_project();
    let other_project = manual_project();
    let daemon = SharedDaemon::start_detached(Duration::from_secs(2));
    let owner = daemon.connect(&owner_project.root);
    let mut other = daemon.connect(&other_project.root);
    other.open(&other_project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut other, &other_project);
    let url = owner_project.url("src/app/Main.java");
    other.open(&url, "package app;\n\nclass Unsaved {}\n");

    drop(owner);
    wait_for_client_count(&daemon, 1);
    // 卸载引起的重新导入期间请求可能被取消或推迟，多看几次，每次都要是未保存的文本
    for _ in 0..20 {
        let symbols = other.request_raw(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": url } }),
        );
        assert_eq!(symbols[0]["name"], "Unsaved", "{symbols}");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(other);
    daemon.join();
}

#[test]
fn hover_preserves_external_javadoc_link_target() {
    let source = r#"
/**
 * Read <a href="https://example.org/guide">the guide</a>.
 * See {@link Widget} and {@link #refresh() reload}.
 */
public class Demo {
    public void refresh() {}
}
class Widget {}
"#;
    let project = TempProject::new(&[("Demo.java", source)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("Demo.java");
    client.open(&url, source);
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(source, "class Demo", 0, 7)
        }),
    );
    assert_eq!(hover["contents"]["kind"], "markdown");
    let markdown = hover["contents"]["value"].as_str().unwrap();
    let links = client.request_raw(
        "textDocument/documentLink",
        json!({ "textDocument": { "uri": url } }),
    );
    assert_eq!(links[0]["target"], "https://example.org/guide");
    client.shutdown();
    assert!(
        markdown.contains("Read [the guide](<https://example.org/guide>)."),
        "{markdown}"
    );
    // Java symbol navigation is independent from external anchor rendering.
    assert!(
        markdown.contains("`Widget`") && markdown.contains("`reload`"),
        "{markdown}"
    );
}

/// 重新导入时工程结构和类路径没变就不写进数据库（结果都留着）；真的变了时要看得出来。
/// `edit` 改掉工程，参数是原来的 `java-analyzer.toml`，返回新的；之后 `code` 的个数要从 1 变成 0。
fn reimport_follows(
    jdk: Option<&str>,
    uses: &str,
    code: &str,
    edit: impl FnOnce(&TempProject, String) -> String,
) {
    let caller =
        format!("package app;\n\nclass Caller {{\n    void run() {{\n        {uses}\n    }}\n}}\n");
    let project = TempProject::new(&[
        ("java-analyzer.toml", ""),
        ("src/app/Caller.java", &caller),
        (
            "more/src/app/Added.java",
            "package app;\n\nclass Added {}\n",
        ),
    ]);
    for (jdk, extra) in [("jdk-a", None), ("jdk-b", Some("java/util/OnlyInB.class"))] {
        let names = ["java/lang/Object.class", "java/lang/String.class"];
        let classes: Vec<(&str, Vec<u8>)> = names
            .into_iter()
            .chain(extra)
            .map(|entry| (entry, class_bytes(entry.strip_suffix(".class").unwrap())))
            .collect();
        write_jar(&project.path(&format!("{jdk}/jre/lib/rt.jar")), &classes);
        let release = project.path(&format!("{jdk}/release"));
        std::fs::write(release, "JAVA_VERSION=\"1.8.0_392\"\n").unwrap();
    }
    write_jar(
        &project.path("lib/old.jar"),
        &[("api/Meta.class", class_bytes("api/Meta"))],
    );
    let config = project.path("java-analyzer.toml");
    // 单引号：Windows 路径里的 `\` 不转义
    let jdk = jdk.map_or_else(String::new, |jdk| {
        format!("[jdk]\nhome = '{}'\n\n", project.path(jdk).display())
    });
    let original = format!(
        "{jdk}[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/old.jar\"]\nlanguage_level = 8\n"
    );
    std::fs::write(&config, &original).unwrap();
    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": {
                "semanticTokens": { "refreshSupport": true },
                "didChangeWatchedFiles": { "dynamicRegistration": true },
            },
        }),
        json!({ "downloadSources": false }),
    );
    let url = project.url("src/app/Caller.java");
    client.open(&url, &caller);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let reimport = |client: &mut Client| {
        client.notify_raw(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": project.url("java-analyzer.toml"), "type": 2 }] }),
        );
        client.wait_server_request("workspace/semanticTokens/refresh");
    };
    wait_pulled(&mut client, &url, code, 1);
    // 内容一样的重新导入
    reimport(&mut client);
    wait_pulled(&mut client, &url, code, 1);

    std::fs::write(&config, edit(&project, original)).unwrap();
    reimport(&mut client);
    wait_pulled(&mut client, &url, code, 0);
    client.shutdown();
}

#[test]
fn reimport_follows_a_replaced_dependency() {
    reimport_follows(
        None,
        "api.Meta.m();",
        "unresolved-method",
        |project, config| {
            // 路径不变、内容变了的 jar
            write_jar(
                &project.path("lib/old.jar"),
                &[(
                    "api/Meta.class",
                    class_bytes_with_static_method("api/Meta", "m", "()V"),
                )],
            );
            config
        },
    );
}

#[test]
fn reimport_follows_an_added_dependency() {
    reimport_follows(
        None,
        "api.New added;",
        "unresolved-type",
        |project, config| {
            write_jar(
                &project.path("lib/new.jar"),
                &[("api/New.class", class_bytes("api/New"))],
            );
            config.replace("[\"lib/old.jar\"]", "[\"lib/old.jar\", \"lib/new.jar\"]")
        },
    );
}

#[test]
fn reimport_follows_another_jdk() {
    reimport_follows(
        Some("jdk-a"),
        "java.util.OnlyInB added;",
        "unresolved-type",
        |_, config| config.replace("jdk-a", "jdk-b"),
    );
}

#[test]
fn reimport_follows_an_added_source_root() {
    reimport_follows(None, "Added added;", "unresolved-type", |_, config| {
        config.replace("[\"src\"]", "[\"src\", \"more/src\"]")
    });
}

#[test]
fn reimport_follows_another_language_level() {
    reimport_follows(
        None,
        "var text = \"\";",
        "feature-not-available",
        |_, config| config.replace("language_level = 8", "language_level = 17"),
    );
}

#[test]
fn semantic_tokens_keep_utf16_columns_on_one_long_line() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    let prefix = format!("class Main {{ /*{}*/ int ", "😀".repeat(1100));
    let text = format!("{}{prefix}field; }}", "\n".repeat(500));
    client.open(&url, &text);
    let full = client.request_raw(
        "textDocument/semanticTokens/full",
        json!({"textDocument":{"uri":url}}),
    );
    let mut line = 0;
    let mut col = 0;
    let mut positions = Vec::new();
    for token in full["data"].as_array().unwrap().chunks(5) {
        let delta = token[0].as_u64().unwrap();
        line += delta;
        col = if delta == 0 { col } else { 0 } + token[1].as_u64().unwrap();
        positions.push((line, col, token[2].as_u64().unwrap()));
    }
    assert!(
        positions.contains(&(500, prefix.encode_utf16().count() as u64, 5)),
        "{positions:?}"
    );
    client.shutdown();
}
