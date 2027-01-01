//! 端到端测试：用 javac 编译小程序，在进程内跑调试适配器，按 DAP 请求驱动一次完整的调试。
//! 找不到带 javac 的 JDK 时跳过。

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(60);

/// `bin` 下的可执行文件（Windows 上带 `.exe`）。
fn tool(jdk: &Path, name: &str) -> PathBuf {
    jdk.join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn jdk_home() -> Option<PathBuf> {
    let has_javac = |home: &Path| tool(home, "javac").is_file();
    std::env::var_os("JAVA_HOME")
        .map(PathBuf::from)
        .filter(|home| has_javac(home))
        .or_else(|| {
            project_model::discover_jdk(None)
                .map(|jdk| jdk.home)
                .filter(|home| has_javac(home))
        })
}

macro_rules! require_jdk {
    () => {
        match jdk_home() {
            Some(home) => home,
            None => {
                eprintln!("没有找到带 javac 的 JDK，跳过");
                return;
            }
        }
    };
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ja-dap-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn javac(jdk: &Path, out: &Path, sources: &[&Path]) {
    // JDK 8 的 javac 不会自己创建输出目录
    std::fs::create_dir_all(out).unwrap();
    let status = Command::new(tool(jdk, "javac"))
        .args(["-encoding", "UTF-8"])
        .arg("-g")
        .arg("-d")
        .arg(out)
        .args(sources)
        .status()
        .expect("无法运行 javac");
    assert!(status.success(), "javac 失败");
}

fn java(jdk: &Path) -> String {
    tool(jdk, "java").to_string_lossy().into_owned()
}

/// 界面语言是进程级的设置，每个会话在 `initialize` 时改它：用英文（不声明 locale 或 `en`）的会话
/// 可以同时跑，用中文的会话独占。
static LANG_LOCK: RwLock<()> = RwLock::new(());

/// 进程内的调试适配器加一个简单的 DAP 客户端。
struct Client {
    tx: Option<Sender<Value>>,
    rx: Receiver<Value>,
    seq: i64,
    backlog: Vec<Value>,
    output: String,
    /// 收到的全部消息
    transcript: Vec<Value>,
    caps: Value,
    thread: Option<JoinHandle<()>>,
    _shared_lang: Option<RwLockReadGuard<'static, ()>>,
    _exclusive_lang: Option<RwLockWriteGuard<'static, ()>>,
}

impl Client {
    fn start() -> Client {
        Client::start_with_locale(None)
    }

    /// `locale`：`initialize` 里客户端声明的界面语言。
    fn start_with_locale(locale: Option<&str>) -> Client {
        Client::start_with(locale, false)
    }

    /// `run_in_terminal`：客户端声明支持 `runInTerminal`。
    fn start_with(locale: Option<&str>, run_in_terminal: bool) -> Client {
        let english = locale.is_none_or(|locale| !locale.starts_with("zh"));
        let (shared_lang, exclusive_lang) = if english {
            let guard = LANG_LOCK.read().unwrap_or_else(PoisonError::into_inner);
            (Some(guard), None)
        } else {
            let guard = LANG_LOCK.write().unwrap_or_else(PoisonError::into_inner);
            (None, Some(guard))
        };
        let (tx, requests) = crossbeam_channel::unbounded();
        let (out_tx, rx) = crossbeam_channel::unbounded();
        let thread = std::thread::spawn(move || {
            dap::serve(requests, move |message: &Value| {
                let _ = out_tx.send(message.clone());
            })
        });
        let mut client = Client {
            tx: Some(tx),
            rx,
            seq: 0,
            backlog: Vec::new(),
            output: String::new(),
            transcript: Vec::new(),
            caps: Value::Null,
            thread: Some(thread),
            _shared_lang: shared_lang,
            _exclusive_lang: exclusive_lang,
        };
        let caps = client.request(
            "initialize",
            json!({
                "adapterID": "java",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "locale": locale,
                "supportsRunInTerminalRequest": run_in_terminal,
            }),
        );
        assert_eq!(caps["supportsConfigurationDoneRequest"], json!(true));
        assert_eq!(caps["supportsCompletionsRequest"], json!(true));
        assert_eq!(caps["completionTriggerCharacters"], json!(["."]));
        client.caps = caps;
        client
    }

    fn next(&mut self) -> Value {
        let message = self.rx.recv_timeout(TIMEOUT).unwrap_or_else(|_| {
            panic!(
                "等待调试适配器的消息超时。已收到但未处理的消息: {:#?}\n输出: {}",
                self.backlog, self.output
            )
        });
        if message["event"] == "output" {
            self.output
                .push_str(message["body"]["output"].as_str().unwrap_or_default());
        }
        self.transcript.push(message.clone());
        message
    }

    fn send(&mut self, command: &str, arguments: Value) -> i64 {
        self.seq += 1;
        let message =
            json!({"seq": self.seq, "type": "request", "command": command, "arguments": arguments});
        self.tx.as_ref().unwrap().send(message).unwrap();
        self.seq
    }

    fn response(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.send(command, arguments);
        loop {
            let message = self.next();
            if message["type"] == "response" && message["request_seq"] == json!(seq) {
                return message;
            }
            self.backlog.push(message);
        }
    }

    fn request(&mut self, command: &str, arguments: Value) -> Value {
        let response = self.response(command, arguments);
        assert_eq!(
            response["success"],
            json!(true),
            "{command} 失败: {response}\n输出: {}",
            self.output
        );
        response.get("body").cloned().unwrap_or(Value::Null)
    }

    fn wait_event(&mut self, event: &str) -> Value {
        if let Some(i) = self.backlog.iter().position(|m| m["event"] == event) {
            return self.backlog.remove(i)["body"].clone();
        }
        loop {
            let message = self.next();
            if message["event"] == event {
                return message["body"].clone();
            }
            self.backlog.push(message);
        }
    }

    /// 等到其中任意一种事件，返回整条消息。
    fn wait_any_event(&mut self, events: &[&str]) -> Value {
        let wanted = |m: &Value| m["event"].as_str().is_some_and(|e| events.contains(&e));
        if let Some(i) = self.backlog.iter().position(wanted) {
            return self.backlog.remove(i);
        }
        loop {
            let message = self.next();
            if wanted(&message) {
                return message;
            }
            self.backlog.push(message);
        }
    }

    /// 等到程序输出里出现 `text`。
    fn wait_output(&mut self, text: &str) {
        while !self.output.contains(text) {
            let message = self.next();
            if message["event"] != "output" {
                self.backlog.push(message);
            }
        }
    }

    fn wait_stopped(&mut self, reason: &str) -> i64 {
        let body = self.wait_event("stopped");
        assert_eq!(
            body["reason"],
            json!(reason),
            "{body}\n输出: {}",
            self.output
        );
        body["threadId"].as_i64().unwrap()
    }

    /// 栈顶帧：(帧 ID, 名字, 行, 源文件路径)
    fn top_frame(&mut self, thread: i64) -> (i64, String, i64, String) {
        let body = self.request("stackTrace", json!({"threadId": thread}));
        let frame = &body["stackFrames"][0];
        (
            frame["id"].as_i64().unwrap(),
            frame["name"].as_str().unwrap().to_owned(),
            frame["line"].as_i64().unwrap(),
            frame["source"]["path"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    }

    fn variables(&mut self, reference: i64) -> Vec<(String, String, i64)> {
        let body = self.request("variables", json!({"variablesReference": reference}));
        body["variables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["name"].as_str().unwrap().to_owned(),
                    v["value"].as_str().unwrap().to_owned(),
                    v["variablesReference"].as_i64().unwrap(),
                )
            })
            .collect()
    }

    fn locals(&mut self, frame: i64) -> Vec<(String, String, i64)> {
        let scopes = self.request("scopes", json!({"frameId": frame}));
        assert_eq!(scopes["scopes"][0]["name"], json!("Locals"));
        let reference = scopes["scopes"][0]["variablesReference"].as_i64().unwrap();
        self.variables(reference)
    }

    fn evaluate(&mut self, frame: i64, expression: &str) -> String {
        let body = self.request(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        body["result"].as_str().unwrap().to_owned()
    }

    /// `completions` 请求，光标在 `text` 末尾（单行）。
    fn complete(&mut self, frame: i64, text: &str) -> Vec<Value> {
        let column = text.encode_utf16().count() + 1;
        self.complete_with(json!({"frameId": frame, "text": text, "column": column}))
    }

    fn complete_with(&mut self, arguments: Value) -> Vec<Value> {
        let body = self.request("completions", arguments);
        body["targets"].as_array().unwrap().clone()
    }

    fn finish(mut self) {
        let _ = self.response("disconnect", json!({}));
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

fn value_of<'a>(vars: &'a [(String, String, i64)], name: &str) -> &'a (String, String, i64) {
    vars.iter()
        .find(|(n, _, _)| n == name)
        .unwrap_or_else(|| panic!("没有变量 {name}: {vars:?}"))
}

const MAIN_JAVA: &str = r#"package demo;

public class Main {
    private int counter = 7;
    private String label = "hello";

    public static void main(String[] args) {
        Main m = new Main();
        int total = 0;
        for (int i = 0; i < 3; i++) {
            total += m.step(i);
        }
        System.out.println("total=" + total);
        m.fail();
    }

    int step(int i) {
        String text = "value" + i;
        int doubled = i * 2;
        return doubled + counter + text.length();
    }

    void fail() {
        throw new IllegalStateException("boom");
    }
}
"#;

// Function breakpoints must stop at method entry, even without source/line metadata.
#[test]
fn function_breakpoints_match_overloads_and_late_classes_without_debug_info() {
    let jdk = require_jdk!();
    let dir = temp_dir("function-breakpoints-no-debug");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;
public class Main implements MainContract {
    static int value;
    public void other() {}
    static void tick(int n) { value += n; }
    static void tick(String s) { value += s.length(); }
    static class Nested { static void own() { value += 10; } }
    public static void main(String[] args) {
        tick(1); tick("abc"); tick(2); Nested.own();
        new Main().defaultMethod(); System.out.println(value);
    }
}
interface MainContract {
    void other();
    default void defaultMethod() { Main.value += 100; }
}
"#,
    );
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    assert!(Command::new(tool(&jdk, "javac"))
        .arg("-g:none")
        .arg("-d")
        .arg(&out)
        .arg(&source)
        .status()
        .unwrap()
        .success());
    let mut client = Client::start();
    assert_eq!(client.caps["supportsFunctionBreakpoints"], json!(true));
    // The list can be sent before launch and must survive VM connection.
    let set = client.request(
        "setFunctionBreakpoints",
        json!({"breakpoints": [
            {"name": "demo.Main.tick(int)", "hitCondition": "2"},
            {"name": "demo.Main$Nested.own"},
            {"name": "demo.MainContract.defaultMethod()"},
            {"name": "demo.Main.tick", "hitCondition": "3"},
            {"name": "demo.Main.tick(boolean)"},
            {"name": "demo.MainContract.other()"},
            {"name": "demo.Main.noSuchMethod"},
            {"name": "tick"},
            {"name": "java.lang.System.nanoTime()"}
        ]}),
    );
    let ids: Vec<i64> = set["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            assert_eq!(b["verified"], json!(false));
            b["id"].as_i64().unwrap()
        })
        .collect();
    assert_eq!(ids.len(), 9);
    client.request(
        "launch",
        json!({"mainClass":"demo.Main", "projectRoot":dir,
        "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    for (index, method) in [
        "demo.Main.tick",
        "demo.Main$Nested.own",
        "demo.MainContract.defaultMethod",
    ]
    .iter()
    .enumerate()
    {
        let stop = client.wait_event("stopped");
        assert_eq!(stop["reason"], json!("breakpoint"), "{stop}");
        let mut hits = stop["hitBreakpointIds"].as_array().unwrap().clone();
        hits.sort_by_key(|id| id.as_i64().unwrap());
        let expected = if index == 0 {
            json!([ids[0], ids[3]])
        } else {
            json!([ids[index]])
        };
        assert_eq!(json!(hits), expected, "{stop}");
        let thread = stop["threadId"].as_i64().unwrap();
        let (_, name, _, _) = client.top_frame(thread);
        assert_eq!(&name, method);
        client.request("continue", json!({"threadId":thread}));
    }
    client.wait_event("terminated");
    assert!(
        client.output.lines().any(|line| line.trim() == "116"),
        "{}",
        client.output
    );
    for id in &ids[..4] {
        assert!(
            client.transcript.iter().any(|m| m["event"] == "breakpoint"
                && m["body"]["breakpoint"]["id"] == json!(id)
                && m["body"]["breakpoint"]["verified"] == json!(true)),
            "never verified {id}"
        );
    }
    assert!(!client.transcript.iter().any(|m| m["event"] == "breakpoint"
        && ids[4..]
            .iter()
            .any(|id| m["body"]["breakpoint"]["id"] == json!(id))
        && m["body"]["breakpoint"]["verified"] == json!(true)));
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn function_breakpoints_condition_replacement_and_source_overlap() {
    let jdk = require_jdk!();
    let dir = temp_dir("function-breakpoints-replace");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;
public class Main {
    static int sum;
    static void hit(int n) { sum += n; }
    static void hit(String s) { sum += s.length(); }
    public static void main(String[] args) {
        hit(1); hit(2); hit("abc"); hit(3); hit("abcd");
        System.out.println(sum);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    let first = client.request(
        "setFunctionBreakpoints",
        json!({"breakpoints":[{"name":"demo.Main.hit(int)","condition":"n == 2"}]}),
    );
    let first_id = first["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("configurationDone", json!({}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["hitBreakpointIds"], json!([first_id]));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Main.hit");
    assert_eq!(client.evaluate(frame, "n"), "2");
    assert_eq!(client.evaluate(frame, "sum"), "1");
    let second = client.request(
        "setFunctionBreakpoints",
        json!({"breakpoints":[{"name":"demo.Main.hit(java.lang.String)"}]}),
    );
    assert_eq!(second["breakpoints"][0]["verified"], json!(true));
    let second_id = second["breakpoints"][0]["id"].as_i64().unwrap();
    // A source breakpoint and function breakpoint at the same code index must
    // report both IDs, and removing functions must not clear source requests.
    let line = client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":5}]}),
    );
    let source_id = line["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    let mut ids = stop["hitBreakpointIds"].as_array().unwrap().clone();
    ids.sort_by_key(|x| x.as_i64().unwrap());
    assert_eq!(
        ids,
        json!([second_id, source_id]).as_array().unwrap().clone()
    );
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, _, _, _) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "s"), "\"abc\"");
    client.request("setFunctionBreakpoints", json!({"breakpoints":[]}));
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["hitBreakpointIds"], json!([source_id]));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, _, _, _) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "s"), "\"abcd\"");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[]}),
    );
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(
        client.output.lines().any(|line| line.trim() == "13"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn data_breakpoints_follow_selected_field_identity_and_access_type() {
    let jdk = require_jdk!();
    let dir = temp_dir("data-breakpoints");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;
public class Main {
    static int global;
    static class Base { int inherited; int shadow; }
    static class Box extends Base {
        int shadow;
        void self() { inherited++; }
        void changeOther(Box other) { other.inherited += 5; }
        int peek() { return inherited; }
    }
    static void staticMutate(Box x) { x.inherited += 2; }
    public static void main(String[] args) {
        Box a = new Box(), b = new Box();
        int[] arr = {1};
        int marker = 0;
        a.self(); b.self(); staticMutate(a); staticMutate(b);
        a.changeOther(b); b.changeOther(a);
        global++;
        System.out.println(a.inherited + ":" + b.inherited + ":" + global);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":15}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    assert_eq!(client.caps["supportsDataBreakpoints"], json!(true));
    let scopes = client.request("scopes", json!({"frameId":frame}));
    let locals_ref = scopes["scopes"][0]["variablesReference"].as_i64().unwrap();
    let statics_ref = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Static")
        .unwrap()["variablesReference"]
        .as_i64()
        .unwrap();
    let locals = client.variables(locals_ref);
    let a = value_of(&locals, "a").2;
    let b = value_of(&locals, "b").2;
    let array = value_of(&locals, "arr").2;
    let info = |c: &mut Client, r: i64, name: &str| {
        c.request(
            "dataBreakpointInfo",
            json!({"variablesReference":r,"name":name}),
        )
    };
    let a_info = info(&mut client, a, "inherited");
    let a_id = a_info["dataId"].as_str().unwrap().to_owned();
    assert_eq!(a_info["canPersist"], json!(false));
    let modes = a_info["accessTypes"].as_array().unwrap();
    for mode in ["read", "write", "readWrite"] {
        assert!(modes.contains(&json!(mode)), "{modes:?}");
    }
    let b_id = info(&mut client, b, "inherited")["dataId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(a_id, b_id);
    let global_id = info(&mut client, statics_ref, "global")["dataId"]
        .as_str()
        .unwrap()
        .to_owned();
    for (reference, name) in [
        (a, "shadow"),
        (a, "missing"),
        (array, "[0]"),
        (locals_ref, "a"),
        (9_999_999, "inherited"),
    ] {
        assert!(
            info(&mut client, reference, name)["dataId"].is_null(),
            "{name}"
        );
    }
    assert!(client.request(
        "dataBreakpointInfo",
        json!({"frameId":frame,"name":"a.inherited"})
    )["dataId"]
        .is_null());
    let set = client.request(
        "setDataBreakpoints",
        json!({"breakpoints":[
            {"dataId":a_id,"accessType":"write","hitCondition":"2"},
            {"dataId":a_id,"accessType":"write","condition":"false"},
            {"dataId":global_id,"accessType":"readWrite"},
            {"dataId":"forged-id","accessType":"write"}
        ]}),
    );
    for i in 0..3 {
        assert_eq!(set["breakpoints"][i]["verified"], json!(true), "{set}");
    }
    assert_eq!(set["breakpoints"][3]["verified"], json!(false));
    let a_first = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[]}),
    );
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["reason"], json!("data breakpoint"), "{stop}");
    assert_eq!(stop["hitBreakpointIds"], json!([a_first]), "{stop}");
    assert_eq!(stop["description"], json!("Field write"));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Main.staticMutate");
    // The modification notification stops before the assignment.
    assert_eq!(client.evaluate(frame, "x.inherited"), "1");
    // The previously active data IDs can be kept in the replacement list;
    // the merely queried, never installed B data ID expired on continue.
    let set = client.request(
        "setDataBreakpoints",
        json!({"breakpoints":[
            {"dataId":a_id,"accessType":"read"},
            {"dataId":global_id,"accessType":"readWrite"},
            {"dataId":b_id,"accessType":"write"}
        ]}),
    );
    assert_eq!(set["breakpoints"][0]["verified"], json!(true), "{set}");
    assert_eq!(set["breakpoints"][1]["verified"], json!(true), "{set}");
    assert_eq!(set["breakpoints"][2]["verified"], json!(false), "{set}");
    let a_read = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["reason"], json!("data breakpoint"));
    assert_eq!(stop["hitBreakpointIds"], json!([a_read]));
    assert_eq!(stop["description"], json!("Field read"));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Main$Box.changeOther");
    // The caller's this is B, but the watched field belongs to A. Invoked
    // methods may touch it without recursively stopping the debugger.
    assert_eq!(client.evaluate(frame, "other.peek()"), "3");
    let set = client.request(
        "setDataBreakpoints",
        json!({"breakpoints":[{"dataId":global_id,"accessType":"readWrite"}]}),
    );
    let global = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["reason"], json!("data breakpoint"));
    assert_eq!(stop["hitBreakpointIds"], json!([global]));
    assert_eq!(stop["description"], json!("Field read"));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Main.main");
    assert_eq!(client.evaluate(frame, "global"), "0");
    // Previously active A is now removed and its old ID cannot be resurrected.
    let set=client.request("setDataBreakpoints",json!({"breakpoints":[{"dataId":global_id,"accessType":"readWrite"},{"dataId":a_id,"accessType":"read"}]}));
    assert_eq!(set["breakpoints"][1]["verified"], json!(false));
    let global = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["hitBreakpointIds"], json!([global]));
    assert_eq!(stop["description"], json!("Field write"));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, _, _, _) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "global"), "0");
    client.request("setDataBreakpoints", json!({"breakpoints":[]}));
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("8:8:1"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn data_breakpoint_reference_values_and_overlapping_line_stop() {
    let jdk = require_jdk!();
    let dir = temp_dir("data-reference-field");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;
public class Main {
    static Object ref;
    static Object read() { return ref; }
    public static void main(String[] args) {
        int marker=0;
        ref = new Object();
        ref = null;
        System.out.println(read() == null);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":6}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let scopes = client.request("scopes", json!({"frameId":frame}));
    let statics = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Static")
        .unwrap()["variablesReference"]
        .as_i64()
        .unwrap();
    let info = client.request(
        "dataBreakpointInfo",
        json!({"variablesReference":statics,"name":"ref"}),
    );
    let data_id = info["dataId"].as_str().unwrap().to_owned();
    let set = client.request(
        "setDataBreakpoints",
        json!({"breakpoints":[{"dataId":data_id},{"dataId":data_id,"accessType":"invalid"}]}),
    );
    assert_eq!(set["breakpoints"][0]["verified"], json!(true));
    assert_eq!(set["breakpoints"][1]["verified"], json!(false));
    let write_id = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[]}),
    );
    client.request("continue", json!({"threadId":thread}));
    let mut thread = thread;
    for i in 0..2 {
        let stop = client.wait_event("stopped");
        assert_eq!(stop["reason"], json!("data breakpoint"));
        assert_eq!(stop["description"], json!("Field write"));
        assert_eq!(stop["hitBreakpointIds"], json!([write_id]));
        thread = stop["threadId"].as_i64().unwrap();
        let (frame, _, _, _) = client.top_frame(thread);
        let old = client.evaluate(frame, "ref");
        if i == 0 {
            assert_eq!(old, "null");
        } else {
            assert!(old.starts_with("Object@"), "{old}");
        }
        if i == 0 {
            client.request("continue", json!({"threadId":thread}));
        }
    }
    let set = client.request(
        "setDataBreakpoints",
        json!({"breakpoints":[{"dataId":data_id,"accessType":"read"}]}),
    );
    let read_id = set["breakpoints"][0]["id"].as_i64().unwrap();
    let line = client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":4}]}),
    );
    let line_id = line["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("continue", json!({"threadId":thread}));
    // JVMs may deliver the source breakpoint before the field watchpoint as
    // separate suspensions, or combine them in one event set. Account for both
    // breakpoint IDs in either case, without swallowing a real data stop.
    let mut seen = Vec::new();
    for _ in 0..2 {
        let stop = client.wait_event("stopped");
        let ids = stop["hitBreakpointIds"].as_array().unwrap();
        if ids.contains(&json!(read_id)) {
            assert_eq!(stop["reason"], json!("data breakpoint"));
            assert_eq!(stop["description"], json!("Field read"));
        } else {
            assert_eq!(stop["reason"], json!("breakpoint"));
            assert_eq!(ids, &[json!(line_id)]);
        }
        for id in ids {
            assert!(!seen.contains(id), "duplicate stop {stop}");
            seen.push(id.clone());
        }
        thread = stop["threadId"].as_i64().unwrap();
        assert_eq!(client.top_frame(thread).1, "demo.Main.read");
        if seen.len() == 2 {
            break;
        }
        client.request("continue", json!({"threadId":thread}));
    }
    seen.sort_by_key(|id| id.as_i64().unwrap());
    assert_eq!(json!(seen), json!([read_id, line_id]));
    client.request("setDataBreakpoints", json!({"breakpoints":[]}));
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[]}),
    );
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(
        client.output.lines().any(|line| line.trim() == "true"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn data_breakpoint_survives_redefined_field_owner() {
    let jdk = require_jdk!();
    let dir = temp_dir("data-breakpoint-hotswap");
    let source = dir.join("src/demo/Hot.java");
    let code = |body: &str| {
        format!(
            r#"package demo;
public class Hot {{
    static int value;
    static void step(int i) {{ value = {body}; }}
    public static void main(String[] args) {{
        for(int i=0;i<3;i++) step(i);
        System.out.println(value);
    }}
}}
"#
        )
    };
    write(&source, &code("i + 1"));
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Hot","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":6}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let scopes = client.request("scopes", json!({"frameId":frame}));
    let statics = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Static")
        .unwrap()["variablesReference"]
        .as_i64()
        .unwrap();
    let info = client.request(
        "dataBreakpointInfo",
        json!({"variablesReference":statics,"name":"value"}),
    );
    let set = client.request(
        "setDataBreakpoints",
        json!({"breakpoints":[{"dataId":info["dataId"],"accessType":"write"}]}),
    );
    let id = set["breakpoints"][0]["id"].as_i64().unwrap();
    assert_eq!(set["breakpoints"][0]["verified"], json!(true));
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[]}),
    );
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["reason"], json!("data breakpoint"));
    assert_eq!(stop["hitBreakpointIds"], json!([id]));
    let thread = stop["threadId"].as_i64().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    write(&source, &code("i + 10"));
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    assert_eq!(
        result["classes"][0]["status"],
        json!("redefined"),
        "{result}"
    );
    let changed = loop {
        let event = client.wait_event("breakpoint");
        if event["breakpoint"]["id"] == json!(id) {
            break event;
        }
    };
    assert_eq!(changed["breakpoint"]["verified"], json!(true));
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["reason"], json!("data breakpoint"));
    assert_eq!(stop["hitBreakpointIds"], json!([id]));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Hot.step");
    assert_eq!(client.evaluate(frame, "i"), "1");
    client.request("setDataBreakpoints", json!({"breakpoints":[]}));
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(
        client.output.lines().any(|l| l.trim() == "12"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_breakpoints_stepping_variables_and_exceptions() {
    let jdk = require_jdk!();
    let dir = temp_dir("launch");
    let source = dir.join("src/demo/Main.java");
    write(&source, MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Main",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    let set = client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 11}]}),
    );
    // 类还没有加载：先报告未生效
    assert_eq!(set["breakpoints"][0]["verified"], json!(false));
    let bp_id = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("setExceptionBreakpoints", json!({"filters": ["uncaught"]}));
    client.request("configurationDone", json!({}));

    // 类加载后断点生效
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["id"], json!(bp_id));
    assert_eq!(changed["breakpoint"]["verified"], json!(true));

    let thread = client.wait_stopped("breakpoint");
    let threads = client.request("threads", json!({}));
    assert!(threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == json!(thread) && t["name"] == "main"));
    let (frame, name, line, path) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.main", 11));
    assert!(Path::new(&path).ends_with("demo/Main.java"), "{path}");

    let locals = client.locals(frame);
    let names: Vec<&str> = locals.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(names, ["args", "m", "total", "i"]);
    assert_eq!(value_of(&locals, "total").1, "0");
    assert_eq!(value_of(&locals, "i").1, "0");
    assert!(
        value_of(&locals, "args").1.starts_with("String[0]"),
        "{locals:?}"
    );
    let m = value_of(&locals, "m");
    assert!(m.1.starts_with("Main@"), "{m:?}");
    let fields = client.variables(m.2);
    assert_eq!(value_of(&fields, "counter").1, "7");
    assert_eq!(value_of(&fields, "label").1, "\"hello\"");

    assert_eq!(client.evaluate(frame, "m.counter"), "7");
    assert_eq!(client.evaluate(frame, "m.label"), "\"hello\"");
    assert_eq!(client.evaluate(frame, "args.length"), "0");
    assert_eq!(
        client.evaluate(frame, "i == 0 && m.label == \"hello\""),
        "true"
    );
    let error = client.response(
        "evaluate",
        json!({"expression": "nothing", "frameId": frame}),
    );
    assert_eq!(error["success"], json!(false));

    // 修改变量
    let set_var = client.request(
        "setVariable",
        json!({"variablesReference": m.2, "name": "counter", "value": "8"}),
    );
    assert_eq!(set_var["value"], json!("8"));
    assert_eq!(client.evaluate(frame, "m.counter"), "8");
    client.request(
        "setVariable",
        json!({"variablesReference": m.2, "name": "counter", "value": "7"}),
    );

    // 步入 step()
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.step", 18));

    // 单步跳过
    client.request("next", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (frame, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.step", 19));
    let locals = client.locals(frame);
    assert_eq!(value_of(&locals, "text").1, "\"value0\"");
    assert_eq!(value_of(&locals, "i").1, "0");
    let this = value_of(&locals, "this").2;
    let fields = client.variables(this);
    assert_eq!(value_of(&fields, "counter").1, "7");
    assert_eq!(client.evaluate(frame, "counter"), "7");
    assert_eq!(client.evaluate(frame, "this.label"), "\"hello\"");

    // 步出回到 main
    client.request("stepOut", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.main", 11));

    // 条件断点：只在 i == 2 时停
    let set = client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 19, "condition": "i == 2"}]}),
    );
    assert_eq!(set["breakpoints"][0]["verified"], json!(true));
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 19);
    assert_eq!(client.evaluate(frame, "i"), "2");

    // 去掉断点，停在未捕获的异常上
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    client.request("continue", json!({"threadId": thread}));
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("exception"), "{stopped}");
    assert!(
        stopped["text"].as_str().unwrap().contains("boom"),
        "{stopped}"
    );
    let thread = stopped["threadId"].as_i64().unwrap();
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(
        info["exceptionId"],
        json!("java.lang.IllegalStateException")
    );
    assert_eq!(info["breakMode"], json!("unhandled"));
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.fail", 24));

    // 运行到结束
    client.request("continue", json!({"threadId": thread}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(1));
    client.wait_event("terminated");
    assert!(client.output.contains("total=45"), "{}", client.output);
    assert!(
        client.output.contains("IllegalStateException"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const COLLECTIONS_JAVA: &str = r#"package demo;

import java.util.*;

public class Coll {
    static class Same {
        final String name;
        Same(String name) { this.name = name; }
        @Override public int hashCode() { return 0; }
    }

    static class Broken extends AbstractCollection<String> {
        @Override public Iterator<String> iterator() { throw new IllegalStateException("not loaded"); }
        @Override public int size() { return 1; }
        @Override public Object[] toArray() { throw new IllegalStateException("not loaded"); }
    }

    static class Shadow extends ArrayList<String> { int size = 0; }

    public static void main(String[] args) {
        List<String> list = new ArrayList<>(Arrays.asList("a", "b", "c"));
        Set<Same> set = new LinkedHashSet<>();
        for (int i = 0; i < 12; i++) set.add(new Same("s" + i));
        Map<String, Integer> map = new HashMap<>();
        map.put("k", 42);
        Map<String, Integer> sorted = new TreeMap<>(map);
        List<String> readOnly = Collections.unmodifiableList(list);
        List<String> empty = new ArrayList<>();
        Collection<String> broken = new Broken();
        NavigableMap<Integer, String> numbers = new TreeMap<>();
        for (int i = 1; i <= 3; i++) numbers.put(i, "n" + i);
        Map<Integer, String> range = numbers.subMap(2, true, 3, false);
        Set<Integer> rangeSet = new TreeSet<>(numbers.keySet()).subSet(2, 3);
        Shadow shadow = new Shadow(); shadow.add("x");
        List<Integer> big = new ArrayList<>(); for (int i = 0; i < 2500; i++) big.add(i);
        System.out.println("stop " + set.size());
    }
}
"#;

/// 匹配 `类型@ID 其余`，返回其余部分。
fn after_id<'a>(value: &'a str, simple: &str) -> &'a str {
    let rest = value
        .strip_prefix(simple)
        .and_then(|rest| rest.strip_prefix('@'))
        .unwrap_or_else(|| panic!("{value} 不是 {simple}@ID"));
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    assert!(digits > 0, "{value}");
    rest[digits..].trim_start()
}

/// Exact JDK UUIDs and atomic holders expose passive summaries, but retain
/// identity and raw-field expansion; application subclasses are not trusted.
#[test]
fn uuid_and_atomic_holders_have_passive_expandable_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("uuid-atomics");
    let source = dir.join("src/demo/Values.java");
    let fixture = r#"package demo;
import java.util.UUID;
import java.util.concurrent.atomic.*;
public class Values {
    static int calls;
    static class CustomInteger extends AtomicInteger {
        CustomInteger() { super(-99); }
        @Override public String toString() { calls++; return "wrong"; }
    }
    static class CustomLong extends AtomicLong {
        CustomLong() { super(-99); }
        @Override public String toString() { calls++; return "wrong"; }
    }
    static class CustomBoolean extends AtomicBoolean {
        CustomBoolean() { super(true); }
        @Override public String toString() { calls++; return "wrong"; }
    }
    static class Mimic {
        long mostSigBits = 0;
        long leastSigBits = 0;
        int value = 1;
        @Override public String toString() { calls++; return "wrong"; }
    }
    UUID zero = new UUID(0, 0);
    UUID mixed = new UUID(0x000123456789abcdL, 0x8001020304050607L);
    UUID ones = new UUID(-1, -1);
    UUID signed = new UUID(Long.MIN_VALUE, Long.MAX_VALUE);
    AtomicInteger intValue = new AtomicInteger(Integer.MIN_VALUE);
    AtomicLong longValue = new AtomicLong(Long.MAX_VALUE);
    AtomicBoolean boolValue = new AtomicBoolean(false);
    AtomicInteger customInt = new CustomInteger();
    AtomicLong customLong = new CustomLong();
    AtomicBoolean customBool = new CustomBoolean();
    Mimic mimic = new Mimic();
    AtomicReference<String> unsupported = new AtomicReference<>("text");
    UUID absent = null;
    Integer boxed = 42;
    String text = "abc";
    String oracle() {
        return zero.toString() + "|" + mixed + "|" + ones + "|" + signed + "|"
            + intValue + "|" + longValue + "|" + boolValue;
    }
    public static void main(String[] args) {
        Values row = new Values();
        System.out.println(row.oracle()); // BREAK
        row.intValue.set(2147483647);
        row.longValue.set(Long.MIN_VALUE);
        row.boolValue.set(true);
        System.out.println(row.oracle()); // BREAK
        System.out.println("calls=" + calls);
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let breakpoints: Vec<_> = fixture
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("// BREAK"))
        .map(|(i, _)| json!({"line": i + 1}))
        .collect();

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Values", "projectRoot":dir, "classPaths":[out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":breakpoints}),
    );
    client.request("configurationDone", json!({}));
    for (int_expected, long_expected, bool_expected, bool_raw) in [
        ("-2147483648", "9223372036854775807", "false", "0"),
        ("2147483647", "-9223372036854775808", "true", "1"),
    ] {
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, _, _) = client.top_frame(thread);
        let locals = client.locals(frame);
        let fields = client.variables(value_of(&locals, "row").2);
        let supported = [
            (
                "zero",
                "UUID",
                "00000000-0000-0000-0000-000000000000",
                "mostSigBits",
                "0",
            ),
            (
                "mixed",
                "UUID",
                "00012345-6789-abcd-8001-020304050607",
                "mostSigBits",
                "320255973501901",
            ),
            (
                "ones",
                "UUID",
                "ffffffff-ffff-ffff-ffff-ffffffffffff",
                "leastSigBits",
                "-1",
            ),
            (
                "signed",
                "UUID",
                "80000000-0000-0000-7fff-ffffffffffff",
                "mostSigBits",
                "-9223372036854775808",
            ),
            (
                "intValue",
                "AtomicInteger",
                int_expected,
                "value",
                int_expected,
            ),
            (
                "longValue",
                "AtomicLong",
                long_expected,
                "value",
                long_expected,
            ),
            (
                "boolValue",
                "AtomicBoolean",
                bool_expected,
                "value",
                bool_raw,
            ),
        ];
        for (field, class, expected, raw_field, raw_value) in supported {
            let (_, label, reference) = value_of(&fields, field);
            assert_eq!(after_id(label, class), expected, "{field}");
            assert!(*reference > 0, "{field}");
            assert_eq!(
                value_of(&client.variables(*reference), raw_field).1,
                raw_value
            );
            for context in ["watch", "hover"] {
                let evaluated = client.request(
                    "evaluate",
                    json!({"expression":format!("row.{field}"), "frameId":frame, "context":context}),
                );
                assert_eq!(evaluated["result"], *label, "{field} {context}");
                assert_ne!(evaluated["presentationHint"]["lazy"], true);
                let reference = evaluated["variablesReference"].as_i64().unwrap();
                assert!(reference > 0, "{field} {context}");
                assert_eq!(
                    value_of(&client.variables(reference), raw_field).1,
                    raw_value
                );
            }
        }
        for (field, class, raw_field) in [
            ("customInt", "Values$CustomInteger", "value"),
            ("customLong", "Values$CustomLong", "value"),
            ("customBool", "Values$CustomBoolean", "value"),
            ("mimic", "Values$Mimic", "value"),
            ("unsupported", "AtomicReference", "value"),
        ] {
            let (_, label, reference) = value_of(&fields, field);
            assert_eq!(after_id(label, class), "", "{field}");
            assert!(*reference > 0);
            value_of(&client.variables(*reference), raw_field);
            for context in ["watch", "hover"] {
                let evaluated = client.request(
                    "evaluate",
                    json!({"expression":format!("row.{field}"), "frameId":frame, "context":context}),
                );
                assert_eq!(evaluated["result"], *label, "{field} {context}");
                assert!(evaluated["variablesReference"].as_i64().unwrap() > 0);
            }
        }
        assert_eq!(value_of(&fields, "absent").1, "null");
        assert_eq!(value_of(&fields, "boxed").1, "42");
        assert_eq!(value_of(&fields, "text").1, "\"abc\"");
        let oracle = supported
            .iter()
            .map(|(_, _, summary, _, _)| *summary)
            .collect::<Vec<_>>()
            .join("|");
        client.request("continue", json!({"threadId":thread}));
        client.wait_output(&oracle);
    }
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 集合和 Map 按元素展开（`toArray()`、`entrySet()`），摘要带大小；悬停不调用方法，按字段展开。
#[test]
fn collections_expand_to_their_elements() {
    let jdk = require_jdk!();
    let dir = temp_dir("collections");
    let source = dir.join("src/demo/Coll.java");
    write(&source, COLLECTIONS_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Coll",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 36}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 36);
    let locals = client.locals(frame);

    let list = value_of(&locals, "list").clone();
    assert_eq!(after_id(&list.1, "ArrayList"), "size=3");
    let elements = client.variables(list.2);
    let shown: Vec<(&str, &str)> = elements
        .iter()
        .map(|(n, v, _)| (n.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        shown,
        [("[0]", "\"a\""), ("[1]", "\"b\""), ("[2]", "\"c\"")]
    );

    // HashSet 没有 size 字段：大小从包装的 map 读；所有元素同一个哈希也一个不少
    let set = value_of(&locals, "set").clone();
    assert_eq!(after_id(&set.1, "LinkedHashSet"), "size=12");
    let elements = client.variables(set.2);
    assert_eq!(elements.len(), 12, "{elements:?}");
    assert_eq!(elements[0].0, "[0]");
    after_id(&elements[0].1, "Coll$Same");
    let first = client.variables(elements[0].2);
    assert_eq!(value_of(&first, "name").1, "\"s0\"");

    let map = value_of(&locals, "map").clone();
    assert_eq!(after_id(&map.1, "HashMap"), "size=1");
    let entries = client.variables(map.2);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(after_id(&entries[0].1, "HashMap$Node"), "\"k\":42");
    let entry = client.variables(entries[0].2);
    assert_eq!(value_of(&entry, "key").1, "\"k\"");
    assert_eq!(value_of(&entry, "value").1, "42");

    let sorted = value_of(&locals, "sorted").clone();
    assert_eq!(after_id(&sorted.1, "TreeMap"), "size=1");
    let entries = client.variables(sorted.2);
    assert_eq!(after_id(&entries[0].1, "TreeMap$Entry"), "\"k\":42");

    // 包装别的集合：大小从被包装的集合读
    let read_only = value_of(&locals, "readOnly").clone();
    assert_eq!(
        after_id(&read_only.1, "Collections$UnmodifiableRandomAccessList"),
        "size=3"
    );
    assert_eq!(client.variables(read_only.2).len(), 3);

    let empty = value_of(&locals, "empty").clone();
    assert_eq!(after_id(&empty.1, "ArrayList"), "size=0");
    assert_eq!(empty.2, 0, "空集合不能展开");

    // toArray() 抛出异常：显示原因，再显示字段
    let broken = value_of(&locals, "broken").clone();
    let rows = client.variables(broken.2);
    assert_eq!(rows[0].0, "<elements>", "{rows:?}");
    assert!(
        rows[0].1.contains("IllegalStateException") && rows[0].1.contains("not loaded"),
        "{rows:?}"
    );

    // 范围视图的大小不是被包装的整个集合的大小：不显示，展开照常
    let range = value_of(&locals, "range").clone();
    assert_eq!(after_id(&range.1, "TreeMap$AscendingSubMap"), "");
    assert_eq!(client.variables(range.2).len(), 1);
    let range_set = value_of(&locals, "rangeSet").clone();
    assert_eq!(after_id(&range_set.1, "TreeSet"), "");
    assert_eq!(client.variables(range_set.2).len(), 1);

    // 应用的类自己声明的 size 字段不可靠：不显示大小，也不当成空集合
    let shadow = value_of(&locals, "shadow").clone();
    assert_eq!(after_id(&shadow.1, "Coll$Shadow"), "");
    assert_eq!(client.variables(shadow.2).len(), 1);

    // 元素太多：一次显示 1000 个，剩下的放进最后一行
    let big = value_of(&locals, "big").clone();
    assert_eq!(after_id(&big.1, "ArrayList"), "size=2500");
    let rows = client.variables(big.2);
    assert_eq!(rows.len(), 1001);
    assert_eq!(rows[999].1, "999");
    assert_eq!(
        (rows[1000].0.as_str(), rows[1000].1.as_str()),
        ("[1000…2499]", "1500 more elements")
    );
    let rows = client.variables(rows[1000].2);
    assert_eq!(rows.len(), 1001);
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("[1000]", "1000"));
    assert_eq!(rows[1000].0, "[2000…2499]");
    let rows = client.variables(rows[1000].2);
    assert_eq!(rows.len(), 500);
    assert_eq!(rows[499].0, "[2499]");
    // 客户端自己分页时照它要的给
    let page = client.request(
        "variables",
        json!({"variablesReference": big.2, "start": 2490, "count": 20}),
    );
    let page = page["variables"].as_array().unwrap();
    assert_eq!(page.len(), 10);
    assert_eq!(page[0]["name"], json!("[2490]"));

    // 再展开一次用缓存的数组，结果不变
    assert_eq!(client.variables(list.2).len(), 3);

    // 求值结果也按元素展开；悬停不调用方法，按字段展开
    let watch = client.request(
        "evaluate",
        json!({"expression": "list", "frameId": frame, "context": "watch"}),
    );
    let names: Vec<String> = client
        .variables(watch["variablesReference"].as_i64().unwrap())
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(names, ["[0]", "[1]", "[2]"]);
    let hover = client.request(
        "evaluate",
        json!({"expression": "list", "frameId": frame, "context": "hover"}),
    );
    assert_eq!(
        after_id(hover["result"].as_str().unwrap(), "ArrayList"),
        "size=3"
    );
    let fields = client.variables(hover["variablesReference"].as_i64().unwrap());
    value_of(&fields, "elementData");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("stop 12"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Passive numeric summaries must retain object identity, precise decimal formatting
/// and raw-field expansion in variables, watches and hover without running target code.
#[test]
fn big_numbers_have_passive_expandable_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("big-numbers");
    let source = dir.join("src/demo/Numbers.java");
    let fixture = r#"package demo;
import java.math.*;
public class Numbers {
    static int calls;
    static class Custom extends BigDecimal {
        Custom() { super("123.4500"); }
        @Override public String toString() { calls++; return "unexpected"; }
    }
    BigDecimal compact = new BigDecimal("123.4500");
    BigDecimal negative = new BigDecimal("-123456789012345678901234567890.01230");
    BigDecimal sentinel = new BigDecimal("-9223372036854775808");
    BigDecimal exponent = new BigDecimal("1E+10");
    BigDecimal tiny = new BigDecimal("0.00000012300");
    BigDecimal zero = new BigDecimal("0.000000");
    BigDecimal zeroExp = new BigDecimal("0E-7");
    BigDecimal scaleMin = new BigDecimal(BigInteger.ONE, Integer.MIN_VALUE);
    BigDecimal scaleMax = new BigDecimal(BigInteger.ZERO, Integer.MAX_VALUE);
    BigInteger large = new BigInteger("18446744073709551616123456789");
    BigInteger minus = large.negate();
    BigInteger intZero = BigInteger.ZERO;
    BigInteger huge = BigInteger.ONE.shiftLeft(4096);
    BigDecimal hugeDecimal = new BigDecimal(huge, 3);
    BigDecimal custom = new Custom();
    BigDecimal absent = null;
    Integer boxed = 42;
    String text = "abc";
    public static void main(String[] args) {
        Numbers row = new Numbers();
        System.out.println("calls=" + calls); // BREAK
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = fixture
        .lines()
        .position(|s| s.contains("// BREAK"))
        .unwrap()
        + 1;

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Numbers", "projectRoot":dir, "classPaths":[out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let locals = client.locals(frame);
    let fields = client.variables(value_of(&locals, "row").2);
    for (field, class, expected, raw_field) in [
        ("compact", "BigDecimal", "123.4500", "scale"),
        (
            "negative",
            "BigDecimal",
            "-123456789012345678901234567890.01230",
            "scale",
        ),
        ("sentinel", "BigDecimal", "-9223372036854775808", "scale"),
        ("exponent", "BigDecimal", "1E+10", "scale"),
        ("tiny", "BigDecimal", "1.2300E-7", "scale"),
        ("zero", "BigDecimal", "0.000000", "scale"),
        ("zeroExp", "BigDecimal", "0E-7", "scale"),
        ("scaleMin", "BigDecimal", "1E+2147483648", "scale"),
        ("scaleMax", "BigDecimal", "0E-2147483647", "scale"),
        (
            "large",
            "BigInteger",
            "18446744073709551616123456789",
            "mag",
        ),
        (
            "minus",
            "BigInteger",
            "-18446744073709551616123456789",
            "mag",
        ),
        ("intZero", "BigInteger", "0", "mag"),
        ("huge", "BigInteger", "", "mag"),
        ("hugeDecimal", "BigDecimal", "", "scale"),
        ("custom", "Numbers$Custom", "", "scale"),
    ] {
        let (_, label, reference) = value_of(&fields, field);
        assert_eq!(after_id(label, class), expected, "{field}");
        assert!(*reference > 0, "{field}");
        value_of(&client.variables(*reference), raw_field);
        for context in ["watch", "hover"] {
            let evaluated = client.request(
                "evaluate",
                json!({
                    "expression":format!("row.{field}"), "frameId":frame, "context":context
                }),
            );
            assert_eq!(
                after_id(evaluated["result"].as_str().unwrap(), class),
                expected,
                "{field} {context}"
            );
            let reference = evaluated["variablesReference"].as_i64().unwrap();
            assert!(reference > 0, "{field} {context}");
            value_of(&client.variables(reference), raw_field);
        }
    }
    assert_eq!(value_of(&fields, "absent").1, "null");
    assert_eq!(value_of(&fields, "boxed").1, "42");
    assert_eq!(value_of(&fields, "text").1, "\"abc\"");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Logical collection summaries must not confuse application backing
/// fields with the virtual Map.Entry/Collection contract.
#[test]
fn logical_collection_views_use_real_entries() {
    let jdk = require_jdk!();
    let dir = temp_dir("logical-collection-trust");
    let source = dir.join("src/demo/Coll.java");
    let text = r#"package demo;
import java.util.*;
import java.util.concurrent.*;
public class Coll {
    static int reads;
    static class Computed implements Map.Entry<String,Integer> {
        final String key = "raw"; final Integer value = -1;
        public String getKey() { reads++; return "computed"; }
        public Integer getValue() { reads++; return 42; }
        public Integer setValue(Integer v) { throw new UnsupportedOperationException(); }
    }
    static class OverrideEntry extends AbstractMap.SimpleEntry<String,Integer> {
        OverrideEntry() { super("raw", -2); }
        @Override public String getKey() { reads++; return "overridden"; }
        @Override public Integer getValue() { reads++; return null; }
    }
    static class BrokenEntry implements Map.Entry<String,Integer> {
        final String key = "raw-broken"; final Integer value = -3;
        public String getKey() { reads++; throw new IllegalStateException("broken entry"); }
        public Integer getValue() { reads++; return 43; }
        public Integer setValue(Integer v) { throw new UnsupportedOperationException(); }
    }
    static class ViewMap extends AbstractMap<String,Integer> {
        final Set<Map.Entry<String,Integer>> entries;
        ViewMap(Set<Map.Entry<String,Integer>> e) { entries = e; }
        @Override public Set<Map.Entry<String,Integer>> entrySet() { return entries; }
    }
    static class VirtualList extends ArrayList<String> {
        @Override public int size() { return 2; }
        @Override public String get(int i) { return List.of("a", "b").get(i); }
        @Override public Object[] toArray() { return new Object[] {"a", "b"}; }
    }
    public static void main(String[] args) {
        Map<String,Integer> computed = new ViewMap(Collections.singleton(new Computed()));
        Map<String,Integer> overridden = new ViewMap(Collections.singleton(new OverrideEntry()));
        Map<String,Integer> mixed = new ViewMap(new LinkedHashSet<>(List.of(new BrokenEntry(), new Computed())));
        List<String> virtual = new VirtualList();
        List<String> wrapped = Collections.unmodifiableList(virtual);
        List<String> empty = new ArrayList<>();
        Map<String,Integer> hash = new HashMap<>(Map.of("k", 42));
        Map<String,Integer> linked = new LinkedHashMap<>(Map.of("k", 42));
        Map<String,Integer> sorted = new TreeMap<>(Map.of("k", 42));
        Map<String,Integer> table = new Hashtable<>(Map.of("k", 42));
        Map<String,Integer> concurrent = new ConcurrentHashMap<>(Map.of("k", 42));
        Map<String,Integer> skip = new ConcurrentSkipListMap<>(Map.of("k", 42));
        Map<String,Integer> immutable = Map.of("k", 42);
        System.out.println("stop " + virtual.size()); // breakpoint
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Coll", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line_of(text, "// breakpoint")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    let locals = client.locals(frame);
    assert_eq!(client.evaluate(frame, "reads"), "0");
    let hover = client.request(
        "evaluate",
        json!({"expression":"computed", "frameId":frame, "context":"hover"}),
    );
    let fields = client.variables(hover["variablesReference"].as_i64().unwrap());
    value_of(&fields, "entries");
    assert_eq!(client.evaluate(frame, "reads"), "0");

    for (name, entry_type, key, value) in [
        ("computed", "Coll$Computed", "\"computed\"", "42"),
        ("overridden", "Coll$OverrideEntry", "\"overridden\"", "null"),
    ] {
        let rows = client.variables(value_of(&locals, name).2);
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(after_id(&rows[0].1, entry_type), format!("{key}:{value}"));
        let parts = client.variables(rows[0].2);
        assert_eq!(value_of(&parts, "key").1, key);
        assert_eq!(value_of(&parts, "value").1, value);
    }
    assert_eq!(client.evaluate(frame, "reads"), "4");

    // A throwing getter must not fabricate raw values or hide good siblings.
    let rows = client.variables(value_of(&locals, "mixed").2);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].1.contains("broken entry"), "{rows:?}");
    assert_eq!(after_id(&rows[1].1, "Coll$Computed"), "\"computed\":42");
    let raw = client.variables(rows[0].2);
    assert_eq!(value_of(&raw, "key").1, "\"raw-broken\"");
    let response = client.response(
        "setVariable",
        json!({"variablesReference":rows[0].2, "name":"key", "value":"changed"}),
    );
    assert_eq!(response["success"], json!(false), "{response}");
    assert_eq!(client.evaluate(frame, "reads"), "7");

    for name in ["virtual", "wrapped"] {
        let value = value_of(&locals, name);
        assert!(
            !value.1.contains("size=0") && value.2 != 0,
            "{name}: {value:?}"
        );
        let rows = client.variables(value.2);
        assert_eq!(rows.len(), 2, "{name}: {rows:?}");
        assert_eq!(rows[0].1, "\"a\"");
        assert_eq!(rows[1].1, "\"b\"");
    }
    assert_eq!(value_of(&locals, "empty").2, 0);
    for (name, entry_type) in [
        ("hash", "HashMap$Node"),
        ("linked", "LinkedHashMap$Entry"),
        ("sorted", "TreeMap$Entry"),
        ("table", "Hashtable$Entry"),
        ("concurrent", "ConcurrentHashMap$MapEntry"),
        ("skip", "AbstractMap$SimpleImmutableEntry"),
        ("immutable", "KeyValueHolder"),
    ] {
        let rows = client.variables(value_of(&locals, name).2);
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(after_id(&rows[0].1, entry_type), "\"k\":42");
        let parts = client.variables(rows[0].2);
        assert_eq!(value_of(&parts, "key").1, "\"k\"");
        assert_eq!(value_of(&parts, "value").1, "42");
    }
    assert_eq!(client.evaluate(frame, "reads"), "7");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("stop 2"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// An erased raw Map can violate the entrySet contract. Do not invoke
/// coincidentally named methods on an object which is not a Map.Entry.
#[test]
fn logical_map_view_rejects_non_entry_objects() {
    let jdk = require_jdk!();
    let dir = temp_dir("logical-non-entry");
    let source = dir.join("src/demo/Coll.java");
    let text = r#"package demo;
import java.util.*;
public class Coll {
    static int reads;
    static class NotEntry {
        String payload = "raw object";
        public Object getKey() { reads++; return "fake key"; }
        public Object getValue() { reads++; return "fake value"; }
    }
    static class InvalidMap extends AbstractMap<String,Integer> {
        @Override @SuppressWarnings({"rawtypes", "unchecked"})
        public Set<Map.Entry<String,Integer>> entrySet() {
            return (Set) Collections.singleton(new NotEntry());
        }
    }
    public static void main(String[] args) {
        Map<String,Integer> invalid = new InvalidMap();
        System.out.println("stop " + reads); // breakpoint
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Coll", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line_of(text, "// breakpoint")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    let locals = client.locals(frame);
    let rows = client.variables(value_of(&locals, "invalid").2);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].1.contains("not a Map.Entry"), "{rows:?}");
    assert!(!rows[0].1.contains("fake key"), "{rows:?}");
    assert_eq!(client.evaluate(frame, "reads"), "0");
    let fields = client.variables(rows[0].2);
    assert_eq!(value_of(&fields, "payload").1, "\"raw object\"");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("stop 0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 模仿 Hibernate 的类：包名、类名和字段名和真的一样，加载时给 `demo.Lazy.loads` 加一。
const HIBERNATE_SOURCES: &[(&str, &str)] = &[
    (
        "org/hibernate/LazyInitializationException.java",
        r#"package org.hibernate;

public class LazyInitializationException extends RuntimeException {
    public LazyInitializationException(String message) { super(message); }
}
"#,
    ),
    (
        "org/hibernate/collection/spi/AbstractPersistentCollection.java",
        r#"package org.hibernate.collection.spi;

import java.util.AbstractCollection;

public abstract class AbstractPersistentCollection<E> extends AbstractCollection<E> {
    private boolean initialized;
    public Object session = "open";
    public boolean allowLoadOutsideTransaction;
    protected abstract void load();
    public final void forceInitialization() {
        if (!initialized) { load(); initialized = true; demo.Lazy.loads++; }
    }
    protected final void read() { forceInitialization(); }
}
"#,
    ),
    (
        "org/hibernate/collection/spi/PersistentSet.java",
        r#"package org.hibernate.collection.spi;

import java.util.*;

public class PersistentSet<E> extends AbstractPersistentCollection<E> implements Set<E> {
    protected Set<E> set;
    private final Collection<E> source;
    public PersistentSet(Collection<E> source) { this.source = source; }
    @Override protected void load() {
        if (source == null) {
            throw new org.hibernate.LazyInitializationException("failed to lazily initialize a collection: no Session");
        }
        set = new LinkedHashSet<>(source);
    }
    @Override public Iterator<E> iterator() { read(); return set.iterator(); }
    @Override public int size() { read(); return set.size(); }
}
"#,
    ),
    (
        "org/hibernate/proxy/HibernateProxy.java",
        r#"package org.hibernate.proxy;

public interface HibernateProxy {}
"#,
    ),
    (
        "org/hibernate/proxy/AbstractLazyInitializer.java",
        r#"package org.hibernate.proxy;

public class AbstractLazyInitializer {
    private Object id;
    private Object target;
    private boolean initialized;
    public Object session = "open";
    public boolean allowLoadOutsideTransaction;
    private final Object source;
    public AbstractLazyInitializer(Object id, Object source) { this.id = id; this.source = source; }
    public final void initialize() {
        if (!initialized) {
            if (source == null) {
                throw new org.hibernate.LazyInitializationException("could not initialize proxy - no Session");
            }
            target = source; initialized = true; demo.Lazy.loads++;
        }
    }
}
"#,
    ),
];

const HIBERNATE_JAVA: &str = r#"package demo;

import java.util.Arrays;
import org.hibernate.collection.spi.PersistentSet;
import org.hibernate.proxy.AbstractLazyInitializer;
import org.hibernate.proxy.HibernateProxy;

public class Lazy {
    public static int loads = 0;

    static class Thing {
        String name;
        Thing(String name) { this.name = name; }
    }

    static class ThingProxy extends Thing implements HibernateProxy {
        final AbstractLazyInitializer $$_hibernate_interceptor;
        ThingProxy(AbstractLazyInitializer initializer) { super(null); $$_hibernate_interceptor = initializer; }
    }

    public static void main(String[] args) {
        PersistentSet<String> loaded = new PersistentSet<>(Arrays.asList("a", "b"));
        loaded.forceInitialization();
        PersistentSet<String> pending = new PersistentSet<>(Arrays.asList("x", "y", "z"));
        PersistentSet<String> closed = new PersistentSet<>(null);
        ThingProxy ready = new ThingProxy(new AbstractLazyInitializer(7L, new Thing("t7")));
        ready.$$_hibernate_interceptor.initialize();
        Thing waiting = new ThingProxy(new AbstractLazyInitializer(8L, new Thing("t8")));
        Thing broken = new ThingProxy(new AbstractLazyInitializer(9L, null));
        PersistentSet<String> detached = new PersistentSet<>(Arrays.asList("d")); detached.session = null;
        PersistentSet<String> noTrans = new PersistentSet<>(Arrays.asList("n")); noTrans.session = null; noTrans.allowLoadOutsideTransaction = true;
        ThingProxy gone = new ThingProxy(new AbstractLazyInitializer(10L, new Thing("t10"))); gone.$$_hibernate_interceptor.session = null;
        System.out.println("stop " + loads);
    }
}
"#;

/// 局部变量的原始 DAP 变量（带 `presentationHint`）。
fn raw_locals(client: &mut Client, frame: i64) -> Vec<Value> {
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let reference = scopes["scopes"][0]["variablesReference"].clone();
    let body = client.request("variables", json!({"variablesReference": reference}));
    body["variables"].as_array().unwrap().clone()
}

fn raw_var<'a>(vars: &'a [Value], name: &str) -> &'a Value {
    vars.iter()
        .find(|v| v["name"] == json!(name))
        .unwrap_or_else(|| panic!("没有变量 {name}: {vars:?}"))
}

fn is_lazy(var: &Value) -> bool {
    var["presentationHint"]["lazy"] == json!(true)
}

/// Hibernate 的集合和代理：显示和展开不加载，没加载的是 lazy 变量，要值时才加载。
#[test]
fn hibernate_collections_and_proxies_load_only_when_asked() {
    let jdk = require_jdk!();
    let dir = temp_dir("hibernate");
    let mut sources = Vec::new();
    for (path, text) in HIBERNATE_SOURCES {
        let path = dir.join("src").join(path);
        write(&path, text);
        sources.push(path);
    }
    let source = dir.join("src/demo/Lazy.java");
    write(&source, HIBERNATE_JAVA);
    sources.push(source.clone());
    let out = dir.join("out");
    let refs: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    javac(&jdk, &out, &refs);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Lazy",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 33}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 33);
    assert_eq!(client.evaluate(frame, "loads"), "2");
    let locals = raw_locals(&mut client, frame);
    let reference = |var: &Value| var["variablesReference"].as_i64().unwrap();

    // 加载过的集合照常按元素展开，不再查询
    let loaded = raw_var(&locals, "loaded");
    assert_eq!(
        after_id(loaded["value"].as_str().unwrap(), "PersistentSet"),
        "size=2"
    );
    assert!(!is_lazy(loaded), "{loaded}");
    let elements: Vec<String> = client
        .variables(reference(loaded))
        .into_iter()
        .map(|(_, v, _)| v)
        .collect();
    assert_eq!(elements, ["\"a\"", "\"b\""]);

    // 加载过的代理显示成它代理的实体
    let ready = raw_var(&locals, "ready");
    assert_eq!(after_id(ready["value"].as_str().unwrap(), "Lazy$Thing"), "");
    assert_eq!(
        value_of(&client.variables(reference(ready)), "name").1,
        "\"t7\""
    );

    // 没加载的是 lazy 变量
    let pending = raw_var(&locals, "pending").clone();
    assert_eq!(
        after_id(pending["value"].as_str().unwrap(), "PersistentSet"),
        "not initialized"
    );
    assert!(is_lazy(&pending), "{pending}");
    let waiting = raw_var(&locals, "waiting").clone();
    assert_eq!(
        after_id(waiting["value"].as_str().unwrap(), "Lazy$ThingProxy"),
        "not initialized, id=8"
    );
    assert!(is_lazy(&waiting), "{waiting}");
    let closed = raw_var(&locals, "closed").clone();
    let broken = raw_var(&locals, "broken").clone();
    assert!(is_lazy(&closed) && is_lazy(&broken));

    // 会话已经关闭（Hibernate 清掉了 session）：加载只会失败，所以不提供，展开显示字段
    let detached = raw_var(&locals, "detached").clone();
    assert_eq!(
        after_id(detached["value"].as_str().unwrap(), "PersistentSet"),
        "not initialized, no session"
    );
    assert!(!is_lazy(&detached), "{detached}");
    let fields = client.variables(reference(&detached));
    assert_eq!(value_of(&fields, "initialized").1, "false");
    let gone = raw_var(&locals, "gone").clone();
    assert_eq!(
        after_id(gone["value"].as_str().unwrap(), "Lazy$ThingProxy"),
        "not initialized, id=10, no session"
    );
    assert!(!is_lazy(&gone), "{gone}");
    // 开了 hibernate.enable_lazy_load_no_trans：没有会话也能加载
    let no_trans = raw_var(&locals, "noTrans").clone();
    assert_eq!(
        after_id(no_trans["value"].as_str().unwrap(), "PersistentSet"),
        "not initialized"
    );
    assert!(is_lazy(&no_trans), "{no_trans}");

    // 到这里显示和展开都没有加载
    assert_eq!(client.evaluate(frame, "loads"), "2");

    // 悬停不加载，也不是 lazy 变量：显示字段
    let hover = client.request(
        "evaluate",
        json!({"expression": "pending", "frameId": frame, "context": "hover"}),
    );
    assert!(!is_lazy(&hover), "{hover}");
    let fields = client.variables(hover["variablesReference"].as_i64().unwrap());
    assert_eq!(value_of(&fields, "initialized").1, "false");

    // 要值时加载：集合变成普通集合，代理变成实体
    let value = client.variables(reference(&pending));
    assert_eq!(value.len(), 1, "{value:?}");
    assert_eq!(after_id(&value[0].1, "PersistentSet"), "size=3");
    assert_eq!(client.variables(value[0].2).len(), 3);
    assert_eq!(client.evaluate(frame, "loads"), "3");

    let value = client.variables(reference(&waiting));
    assert_eq!(value.len(), 1, "{value:?}");
    after_id(&value[0].1, "Lazy$Thing");
    assert_eq!(value_of(&client.variables(value[0].2), "name").1, "\"t8\"");
    assert_eq!(client.evaluate(frame, "loads"), "4");

    // 加载失败（比如会话已经关闭）：报出 Hibernate 的异常
    for var in [&closed, &broken] {
        let response = client.response("variables", json!({"variablesReference": reference(var)}));
        assert_eq!(response["success"], json!(false), "{response}");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains("LazyInitializationException") && message.contains("no Session"),
            "{message}"
        );
    }
    assert_eq!(client.evaluate(frame, "loads"), "4");

    let value = client.variables(reference(&no_trans));
    assert_eq!(after_id(&value[0].1, "PersistentSet"), "size=1");
    assert_eq!(client.evaluate(frame, "loads"), "5");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("stop 5"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const EVAL_JAVA: &str = r#"package demo;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

public class Eval {
    static class Item {
        private final String name;
        Item(String name) { this.name = name; }
        String getName() { return name; }
    }

    static int boom() { throw new IllegalArgumentException("bad input"); }
    static int spin() { while (true) { } }
    static int sum(int... xs) { int s = 0; for (int x : xs) s += x; return s; }

    public static void main(String[] args) {
        List<String> list = new ArrayList<>(java.util.Arrays.asList("a", "b", "c"));
        Map<String, Integer> map = new HashMap<>();
        map.put("k", 42);
        String key = "k";
        int n = 5;
        int a = 3, b = 4;
        Item[] items = { new Item("alpha"), new Item("xray"), new Item("beta") };
        int found = 0;
        for (Item item : items) {
            found += item.getName().length();
        }
        System.out.println("found=" + found);
    }
}
"#;

fn evaluate_error(client: &mut Client, frame: i64, expression: &str) -> String {
    let response = client.response(
        "evaluate",
        json!({"expression": expression, "frameId": frame, "context": "watch"}),
    );
    assert_eq!(
        response["success"],
        json!(false),
        "{expression}: {response}"
    );
    response["message"].as_str().unwrap().to_owned()
}

/// A superclass field read is based on the frame's lexical class, not
/// the runtime receiver, and never falls back to subclass-only fields.
#[test]
fn evaluate_super_field_reads() {
    let jdk = require_jdk!();
    let dir = temp_dir("super-field-reads");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
interface Marker { int ambiguous = 77; int own = 78; int interfaceOnly = 79; int lazy = Main.touch(); }
class Grand {
    public int inherited = 11;
    public int hidden = 12;
    public static int stat = 13;
    public int ambiguous = 14;
}
class Base extends Grand implements Marker {
    public int hidden = 21;
    int pkg = 22;
    public static int stat = 23;
    protected int protectedValue = 24;
    public int own = 25;
    private int secret = 26;
}
class Child extends Base {
    public int hidden = 31;
    public int childOnly = 32;
    public static int stat = 33;
    void stop() {
        System.out.println(super.hidden + ":" + super.inherited + ":" + super.pkg + ":" +
            super.stat + ":" + super.protectedValue + ":" + super.own + ":" + this.hidden +
            ":" + Child.super.hidden + ":" + super.interfaceOnly); // instance stop
    }
    static void staticStop() { System.out.println("static"); } // static stop
}
class Runtime extends Child { public int hidden = 41; public static int stat = 43; }
public class Main {
    static int calls;
    static int touch() { return ++calls; }
    public static void main(String[] args) { new Runtime().stop(); Child.staticStop(); }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[
            {"line":line_of(text,"// instance stop")}, {"line":line_of(text,"// static stop")}
        ]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    for (expr, expected) in [
        ("super.hidden", "21"),
        ("Child.super.hidden", "21"),
        ("super.inherited", "11"),
        ("super.pkg", "22"),
        ("super.stat", "23"),
        ("super.protectedValue", "24"),
        ("super.own", "25"),
        ("this.hidden", "31"),
        ("int a = super.hidden; a + super.inherited", "32"),
    ] {
        assert_eq!(client.evaluate(frame, expr), expected, "{expr}");
    }
    let hover = client.request(
        "evaluate",
        json!({"expression":"super.hidden", "frameId":frame, "context":"hover"}),
    );
    assert_eq!(hover["result"], json!("21"));
    for expr in [
        "super.childOnly",
        "super.ambiguous",
        "super.secret",
        // Valid Java, but deliberately conservative debugger limitations.
        "super.interfaceOnly",
        // Direct writes still unsupported in expression/fragment contexts.
        "super.hidden = 99",
        "super.hidden++",
        "int a = 0; super.hidden = 99;",
    ] {
        assert!(
            !evaluate_error(&mut client, frame, expr).is_empty(),
            "{expr}"
        );
    }
    let error = evaluate_error(
        &mut client,
        frame,
        "Main.touch(); int a = Child.super.hidden; a",
    );
    assert!(error.contains("super"), "{error}");
    assert_eq!(client.evaluate(frame, "Main.calls"), "0");
    assert_eq!(client.evaluate(frame, "super.hidden"), "21");
    client.request("continue", json!({"threadId":thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    assert!(evaluate_error(&mut client, frame, "super.hidden").contains("static"));
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(
        client.output.contains("21:11:22:23:24:25:31:21:79"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

/// Qualified enclosing-super reads use the actual enclosing object and the
/// lexical superclass, not a hidden field in any runtime subclass.
#[test]
fn evaluate_qualified_super_field_reads() {
    let jdk = require_jdk!();
    let dir = temp_dir("qualified-super-fields");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
class Base { public int hidden = 11; public static int stat = 12; }
class Outer extends Base {
    public int hidden = 21;
    public static int stat = 22;
    class Inner extends Base {
        public int hidden = 31;
        Inner() { super.hidden = 13; }
        class Deep {
            void stop() {
                System.out.println(Outer.super.hidden + ":" + Inner.super.hidden + ":"
                    + Outer.super.stat + ":" + Outer.this.hidden); // outer stop
            }
        }
    }
    static class StaticNested extends Base {
        void stop() { System.out.println(StaticNested.super.hidden); } // static nested
    }
}
class RuntimeOuter extends Outer { public int hidden = 41; }
class RuntimeInner extends Outer.Inner {
    RuntimeInner(Outer outer) { outer.super(); }
    public int hidden = 51;
}
class Foreign extends Base {}
public class Main {
    public static void main(String[] args) {
        Outer outer = new RuntimeOuter();
        Outer.Inner inner = new RuntimeInner(outer);
        inner.new Deep().stop();
        new Outer.StaticNested().stop();
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,
        "classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[
            {"line":line_of(text,"System.out.println(Outer.super.hidden")},
            {"line":line_of(text,"// static nested")}
        ]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    for (expr, expected) in [
        ("Outer.super.hidden", "11"),
        ("Inner.super.hidden", "13"),
        ("demo.Outer.super.stat", "12"),
        ("demo.Outer.Inner.super.hidden", "13"),
    ] {
        assert_eq!(client.evaluate(frame, expr), expected, "{expr}");
    }
    let hover = client.request(
        "evaluate",
        json!({"expression":"Outer.super.hidden","frameId":frame,"context":"hover"}),
    );
    assert_eq!(hover["result"], json!("11"));
    for expr in [
        "Base.super.hidden",
        "RuntimeOuter.super.hidden",
        "Foreign.super.hidden",
        "Outer.super.hidden = 99",
    ] {
        assert!(
            !evaluate_error(&mut client, frame, expr).is_empty(),
            "{expr}"
        );
    }
    client.request("continue", json!({"threadId":thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "StaticNested.super.hidden"), "11");
    assert!(!evaluate_error(&mut client, frame, "Outer.super.hidden").is_empty());
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("11:13:12:21"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn evaluate_typed_null_unboxing_preserves_operator_order() {
    let jdk = require_jdk!();
    let dir = temp_dir("null-unboxing-order");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace = "";
    static Integer absent = null, other = null, present = 9;
    static Boolean flag = null;
    static int reset() { trace = ""; return 0; }
    static int touch() { trace += "t"; return 3; }
    static int boom() { trace += "b"; throw new IllegalStateException(); }
    static boolean boolTouch() { trace += "f"; return true; }
    static String stringTouch() { trace += "s"; return "x"; }
    public static void main(String[] args) {
        System.out.println("breakpoint"); // stop
        System.out.println("done");
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request("launch", json!({"mainClass":"demo.Main", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}));
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line_of(text,"// stop")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let cases = [
        ("absent - touch()", false, "NullPointerException", ""),
        ("absent * boom()", false, "NullPointerException", ""),
        ("absent / touch()", false, "NullPointerException", ""),
        ("absent % touch()", false, "NullPointerException", ""),
        ("absent << touch()", false, "NullPointerException", ""),
        ("absent < touch()", false, "NullPointerException", ""),
        ("absent & touch()", false, "NullPointerException", ""),
        ("flag | boolTouch()", false, "NullPointerException", ""),
        ("flag && boolTouch()", false, "NullPointerException", ""),
        ("true && flag", false, "NullPointerException", ""),
        ("-absent", false, "NullPointerException", ""),
        ("!flag", false, "NullPointerException", ""),
        ("touch() - absent", false, "NullPointerException", "t"),
        ("1 + absent", false, "NullPointerException", ""),
        ("1 == absent", false, "NullPointerException", ""),
        ("absent == other", true, "true", ""),
        ("absent != null", true, "false", ""),
        ("absent + stringTouch()", true, "\"nullx\"", "s"),
        ("stringTouch() + absent", true, "\"xnull\"", "s"),
        ("present - touch()", true, "6", "t"),
        ("false && boolTouch()", true, "false", ""),
        ("true || flag", true, "true", ""),
        ("boom() - absent", false, "IllegalStateException", "b"),
    ];
    let mut failures = Vec::new();
    for (expr, success, expected, trace) in cases {
        assert_eq!(client.evaluate(frame, "reset()"), "0");
        let response = client.response(
            "evaluate",
            json!({"expression":expr,"frameId":frame,"context":"watch"}),
        );
        let actual = if response["success"] == json!(true) {
            &response["body"]["result"]
        } else {
            &response["message"]
        };
        let observed_trace = client.evaluate(frame, "trace");
        if response["success"] != json!(success)
            || !actual.as_str().is_some_and(|s| {
                if success {
                    s == expected
                } else {
                    s.contains(expected)
                }
            })
            || observed_trace != format!("\"{trace}\"")
        {
            failures.push(format!(
                "{expr}: {response}, trace={observed_trace}; expected {expected}, trace={trace}"
            ));
        }
    }
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn evaluate_variable_arity_overload_specificity() {
    let jdk = require_jdk!();
    let dir = temp_dir("varargs-overload-specificity");
    let source = dir.join("src/demo/Main.java");
    let cases = [
        "numeric()",
        "numeric(1)",
        "numeric(1, 2, 3)",
        "numeric(1L)",
        "numeric(new int[] {1, 2})",
        "numeric(new long[] {1, 2})",
        "prefix(1)",
        "prefix(1, 2)",
        "prefix(1, 2L)",
        "prefix(1, 2, 3)",
        "prefixReverse(1)",
        "prefixReverse(1, 2)",
        "reference()",
        "reference(\"a\")",
        "reference(\"a\", \"b\")",
        "reference(new Object())",
        "phase(1)",
        "phase(1, 2)",
        "new Choice().value",
        "new Choice(1, 2).value",
        "new Choice(1L).value",
        "cold()",
        "initializations",
        "matrix()",
        "matrix(new String[] {\"a\"}, new String[] {\"b\"})",
        "matrix(new Object[] {new Object()})",
        "primitiveArrays()",
        "primitiveArrays(new int[] {1}, new int[] {2})",
    ];
    let declarations = r#"package demo;
public class Main {
    static int calls = 0, initializations = 0;
    static class ColdBase { static { initializations++; } }
    static class ColdDerived extends ColdBase { static { initializations++; } }
    static int cold(ColdBase... x) { calls++; return 130 + x.length; }
    static int cold(ColdDerived... x) { calls++; return 140 + x.length; }
    static int numeric(long... x) { calls++; return 10 + x.length; }
    static int numeric(int... x) { calls++; return 20 + x.length; }
    static int prefix(long... x) { calls++; return 30 + x.length; }
    static int prefix(int n, int... x) { calls++; return 40 + x.length; }
    static int prefixReverse(int n, int... x) { calls++; return 40 + x.length; }
    static int prefixReverse(long... x) { calls++; return 30 + x.length; }
    static int reference(Object... x) { calls++; return 50 + x.length; }
    static int reference(String... x) { calls++; return 60 + x.length; }
    static int matrix(Object[]... x) { calls++; return 150 + x.length; }
    static int matrix(String[]... x) { calls++; return 160 + x.length; }
    static int primitiveArrays(Object... x) { calls++; return 170 + x.length; }
    static int primitiveArrays(int[]... x) { calls++; return 180 + x.length; }
    static int phase(Integer n) { calls++; return 70; }
    static int phase(int... x) { calls++; return 80 + x.length; }
    static int ambiguous(int... x) { calls++; return 90; }
    static int ambiguous(int n, int... x) { calls++; return 91; }
    static int unrelated(String... x) { calls++; return 92; }
    static int unrelated(Integer... x) { calls++; return 93; }
    static class Choice {
        int value;
        Choice(long... x) { calls++; value = 100 + x.length; }
        Choice(int... x) { calls++; value = 110 + x.length; }
    }
    public static void main(String[] args) {
        System.out.println("breakpoint"); // stop
"#;
    let mut text = declarations.to_owned();
    for expression in cases {
        text.push_str(&format!("System.out.println({expression});\n"));
    }
    text.push_str("}\n}\n");
    write(&source, &text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let oracle = Command::new(tool(&jdk, "java"))
        .arg("-cp")
        .arg(&out)
        .arg("demo.Main")
        .output()
        .unwrap();
    assert!(oracle.status.success(), "{:?}", oracle.stderr);
    let oracle = String::from_utf8(oracle.stdout).unwrap();
    let expected: Vec<_> = oracle.lines().skip(1).collect();
    assert_eq!(expected.len(), cases.len());

    let mut client = Client::start();
    client.request("launch", json!({"mainClass":"demo.Main", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}));
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line_of(&text,"// stop")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let mut failures = Vec::new();
    for (expression, expected) in cases.into_iter().zip(expected) {
        let response = client.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"watch"}),
        );
        if response["success"] != json!(true) || response["body"]["result"] != json!(expected) {
            failures.push(format!("{expression}: {response}; javac/JVM: {expected}"));
        }
    }
    let calls = client.evaluate(frame, "calls");
    for expression in ["ambiguous(1)", "ambiguous(1, 2)", "unrelated()"] {
        let response = client.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"watch"}),
        );
        if response["success"] != json!(false)
            || !response["message"]
                .as_str()
                .is_some_and(|s| s.contains("ambiguous"))
            || client.evaluate(frame, "calls") != calls
        {
            failures.push(format!(
                "{expression}: {response}; must not invoke an ambiguous overload"
            ));
        }
    }
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    client.finish();
    // The same ambiguous expressions are rejected by the real compiler.
    for expression in ["ambiguous(1)", "ambiguous(1, 2)", "unrelated()"] {
        let invalid = format!("{declarations}System.out.println({expression});\n}}\n}}\n");
        write(&source, &invalid);
        let result = Command::new(tool(&jdk, "javac"))
            .arg("-d")
            .arg(&out)
            .arg(&source)
            .output()
            .unwrap();
        assert!(!result.status.success(), "javac accepted {expression}");
    }
    std::fs::remove_dir_all(&dir).ok();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Interface members inherited through a lexical superclass are passive
/// reads only when their declaration is unambiguous and initialized.
#[test]
fn evaluate_initialized_super_interface_fields() {
    let jdk = require_jdk!();
    let dir = temp_dir("super-interface-fields");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
interface Root { int shared=Main.mark(41); String literal="root"; int constant=43; }
interface Left extends Root {}
interface Right extends Root {}
interface Hidden extends Root { int shared=Main.mark(72); }
interface Lazy { int lazy=Main.mark(91); int uninitializedConstant=93; }
interface A { int ambiguous=1; int competing=2; int classWins=3; }
interface B { int ambiguous=4; }
class Grand { public int competing=55; }
class Base extends Grand implements Left,Right,Lazy,A,B { public int classWins=57; }
class Child extends Base {
    void stop(){
        System.out.println("log point"); // log
        System.out.println("child="+super.shared+":"+super.classWins+":"+super.constant+":"+super.literal); // child stop
    }
}
class RuntimeChild extends Child { public static int shared=999; public int childOnly=17; }
class HBase implements Hidden {}
class HChild extends HBase {
    void stop(){ System.out.println("hidden="+super.shared+":"+super.literal); } // hidden stop
}
public class Main {
    static int calls;
    static int mark(int value){ calls++; return value; }
    static int touch(){return ++calls;}
    public static void main(String[] args){
        System.out.println("initialized="+Root.shared+":"+Hidden.shared+":"+calls);
        new RuntimeChild().stop(); new HChild().stop();
        System.out.println("calls="+calls);
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let invalid = dir.join("src/demo/Invalid.java");
    write(
        &invalid,
        r#"package demo;
class Invalid extends Base {
    int a(){return super.ambiguous;}
    int b(){return super.competing;}
    void c(){super.shared = Main.touch();}
}
"#,
    );
    let rejected = Command::new(tool(&jdk, "javac"))
        .arg("-cp")
        .arg(&out)
        .arg("-d")
        .arg(&out)
        .arg(&invalid)
        .output()
        .unwrap();
    assert!(
        !rejected.status.success(),
        "javac accepted invalid super fields"
    );
    let errors = String::from_utf8_lossy(&rejected.stderr);
    for name in ["ambiguous", "competing", "shared"] {
        assert!(errors.contains(name), "{name}: {errors}");
    }
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request("setBreakpoints",json!({"source":{"path":source},"breakpoints":[
        {"line":line_of(text,"// log"),"logMessage":"read={super.shared} final={super.shared = Main.touch()}"},
        {"line":line_of(text,"// child stop")},
        {"line":line_of(text,"// hidden stop")}
    ]}));
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    for (expr, expected) in [
        ("super.shared", "41"),
        ("Child.super.shared", "41"),
        ("super.classWins", "57"),
        ("super.constant", "43"),
        ("super.literal", "\"root\""),
    ] {
        assert_eq!(client.evaluate(frame, expr), expected, "{expr}");
        let result = client.request(
            "evaluate",
            json!({"frameId":frame,"expression":expr,"context":"hover"}),
        );
        assert_eq!(result["result"], json!(expected), "{expr}");
    }
    for expr in [
        "super.ambiguous",
        "super.competing",
        "super.lazy",
        "super.uninitializedConstant",
        "super.childOnly",
    ] {
        assert!(
            !evaluate_error(&mut client, frame, expr).is_empty(),
            "{expr}"
        );
        let result = client.response(
            "evaluate",
            json!({"frameId":frame,"expression":expr,"context":"hover"}),
        );
        assert_eq!(result["success"], json!(false), "{expr}: {result}");
    }
    assert_eq!(client.evaluate(frame, "Main.calls"), "2");
    client.request("continue", json!({"threadId":thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "super.shared"), "72");
    assert_eq!(client.evaluate(frame, "super.literal"), "\"root\"");
    assert_eq!(client.evaluate(frame, "Main.calls"), "2");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    for expected in [
        "initialized=41:72:2",
        "read=41",
        "Cannot assign a value to the final field `shared`",
        "child=41:57:43:root",
        "hidden=72:root",
        "calls=2",
    ] {
        assert!(
            client.output.contains(expected),
            "{expected}: {}",
            client.output
        );
    }
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn evaluate_method_calls_operators_and_conditions() {
    let jdk = require_jdk!();
    let dir = temp_dir("evaluate");
    let source = dir.join("src/demo/Eval.java");
    write(&source, EVAL_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Eval",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": 29, "condition": "item.getName().startsWith(\"x\")"},
            {"line": 31},
        ]}),
    );
    client.request("configurationDone", json!({}));

    // 条件里调用方法：只在 xray 那一次停
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 29);
    assert_eq!(client.evaluate(frame, "item.getName()"), "\"xray\"");

    // 方法调用、静态方法、运算符
    assert_eq!(client.evaluate(frame, "list.size()"), "3");
    assert_eq!(client.evaluate(frame, "map.get(key)"), "42");
    assert_eq!(client.evaluate(frame, "String.valueOf(n)"), "\"5\"");
    assert_eq!(client.evaluate(frame, "a + b * 2"), "11");
    assert_eq!(client.evaluate(frame, "map.get(\"k\") + 1"), "43");
    assert_eq!(client.evaluate(frame, "sum(1, 2, 3)"), "6");
    assert_eq!(client.evaluate(frame, "Math.max(a, b)"), "4");
    assert_eq!(
        client.evaluate(frame, "\"n=\" + n + list"),
        "\"n=5[a, b, c]\""
    );
    assert_eq!(
        client.evaluate(frame, "n > 3 ? \"big\" : \"small\""),
        "\"big\""
    );
    assert_eq!(client.evaluate(frame, "(true ? 3 : 2.0) / 2"), "1.5");
    assert_eq!(
        client.evaluate(frame, "(n > 3 ? 1 : 2L) << 32"),
        "4294967296"
    );
    assert_eq!(client.evaluate(frame, "items[0].getName().length()"), "5");
    assert_eq!(
        client.evaluate(frame, "list.get(0) instanceof String"),
        "true"
    );
    assert_eq!(client.evaluate(frame, "(long) n << 40"), "5497558138880");
    assert_eq!(client.evaluate(frame, "7 / 2.0"), "3.5");
    assert_eq!(
        client.evaluate(frame, "new StringBuilder(\"ab\").reverse().toString()"),
        "\"ba\""
    );
    assert_eq!(client.evaluate(frame, "(new int[] {1, 2, 3}).length"), "3");
    assert_eq!(
        client.evaluate(frame, "!list.isEmpty() || list.get(9) == null"),
        "true"
    );
    assert!(evaluate_error(&mut client, frame, "n / 0").contains("ArithmeticException"));

    // 方法抛出异常：报错，会话照常
    let error = evaluate_error(&mut client, frame, "boom()");
    assert!(
        error.contains("IllegalArgumentException") && error.contains("bad input"),
        "{error}"
    );
    assert_eq!(client.evaluate(frame, "list.size()"), "3");

    // 死循环：超时后中止，会话照常
    let error = evaluate_error(&mut client, frame, "spin()");
    assert!(error.contains("timed out"), "{error}");
    if error.contains("could not be aborted") {
        // 有的 JDK（例如 11）的 JDWP 把 ThreadReference.Stop 推迟到断点事件处理完才投递，
        // 打断不了在事件里调用的方法，线程只能留在死循环里
        client.finish();
        std::fs::remove_dir_all(&dir).ok();
        return;
    }
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 29);
    assert_eq!(client.evaluate(frame, "n"), "5");
    assert_eq!(client.evaluate(frame, "list.size()"), "3");

    // 悬停不调用方法
    let hover = client.response(
        "evaluate",
        json!({"expression": "list.size()", "frameId": frame, "context": "hover"}),
    );
    assert_eq!(hover["success"], json!(false), "{hover}");

    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 31);
    assert_eq!(client.evaluate(frame, "found"), "13");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("found=13"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const STRING_IDENTITY_JAVA: &str = r#"package demo;
public class StringIdentity {
    public static void main(String[] args) {
        String a = new String("equal");
        String b = new String("equal");
        String alias = a;
        String literal = "equal";
        String sameLiteral = "equal";
        Object oa = a;
        Object ob = b;
        String absent = null;
        System.out.println("stop");
        System.out.println(a == b);
        System.out.println(a != b);
        System.out.println(a == alias);
        System.out.println(literal == sameLiteral);
        System.out.println(oa == ob);
        System.out.println(a == null);
        System.out.println(absent == null);
        System.out.println(a.equals(b));
    }
}
"#;

/// Java == and != compare the identity of live String objects, even if their
/// contents are equal. Synthetic debugger literals retain their current
/// convenience behavior (they do not yet have a VM object identity).
#[test]
fn evaluate_live_string_reference_identity() {
    let jdk = require_jdk!();
    let dir = temp_dir("string-reference-identity");
    let source = dir.join("src/demo/StringIdentity.java");
    write(&source, STRING_IDENTITY_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = STRING_IDENTITY_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.StringIdentity",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    for (expression, expected) in [
        ("a == b", "false"),
        ("a != b", "true"),
        ("a == alias", "true"),
        ("literal == sameLiteral", "true"),
        ("oa == ob", "false"),
        ("a == null", "false"),
        ("absent == null", "true"),
        ("a.equals(b)", "true"),
        ("a == new String(\"equal\")", "false"),
        ("\"equal\" == \"equal\"", "true"),
    ] {
        assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const FIELDS_JAVA: &str = r#"package demo;

public class Fields {
    static class Base {
        int x = 1;
        static int S = 10;
        int seen() { return x; }
    }

    static class Derived extends Base {
        int x = 2;
        static int S = 20;
        int runtimeOnly = 78;
    }

    public static void main(String[] args) {
        Derived derived = new Derived();
        Base base = derived;
        System.out.println("stop");
        base.seen();
    }
}
"#;

#[test]
fn primitive_casts_require_compatible_boxed_reference_type() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "primitive_reference_cast");
    for expression in [
        "(String) 1",
        "(Long) 1",
        "(Byte) 1",
        "(Boolean) 1",
        "(Integer) true",
        "(int[]) 1",
    ] {
        let error = evaluate_error(&mut client, frame, expression);
        assert!(error.contains("cannot be cast"), "{expression}: {error}");
    }
    for (expression, expected) in [
        ("((Integer) 1).intValue()", "1"),
        ("((Long) 1L).longValue()", "1"),
        ("((Number) 1).intValue()", "1"),
        ("((Object) 1) instanceof Integer", "true"),
        ("((java.io.Serializable) true) instanceof Boolean", "true"),
        ("((Comparable) 1) instanceof Integer", "true"),
        ("(String) null == null", "true"),
        ("(int) 1L", "1"),
    ] {
        assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
    }
    let error = evaluate_error(&mut client, frame, "(String) (Object) Integer.valueOf(1)");
    assert!(error.contains("ClassCastException"), "{error}");
    finish_fragments(client, &dir, thread);
}

/// 字段不按运行时类型分派：隐藏字段由表达式的静态类型决定，静态字段不读接收者。
#[test]
fn evaluate_fields_use_the_static_type() {
    let jdk = require_jdk!();
    let dir = temp_dir("fields");
    let source = dir.join("src/demo/Fields.java");
    write(&source, FIELDS_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Fields",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 20}, {"line": 7}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 20);

    assert_eq!(client.evaluate(frame, "derived.x"), "2");
    assert_eq!(client.evaluate(frame, "base.x"), "1");
    assert_eq!(client.evaluate(frame, "((Base) derived).x"), "1");
    assert_eq!(client.evaluate(frame, "((Derived) base).x"), "2");
    assert_eq!(client.evaluate(frame, "derived.S"), "20");
    assert_eq!(client.evaluate(frame, "base.S"), "10");
    // 静态字段不读接收者，null 也行
    assert_eq!(client.evaluate(frame, "((Base) null).S"), "10");
    // 实例字段通过 null 仍然是 NullPointerException
    assert!(evaluate_error(&mut client, frame, "((Base) null).x").contains("NullPointerException"));

    // 父类方法里，简单名字 `x` 和 `this.x` 都是 `Base.x`，`this` 的运行时类型是 Derived 也一样
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 7);
    assert_eq!(client.evaluate(frame, "x"), "1");
    assert_eq!(client.evaluate(frame, "this.x"), "1");
    assert_eq!(client.evaluate(frame, "S"), "10");
    // 词法上找不到的名字才退回运行时类型：子类才有的字段在监视里照样读得到
    assert_eq!(client.evaluate(frame, "runtimeOnly"), "78");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Receiver casts select the declaration before JVM virtual dispatch.
#[test]
fn evaluate_explicit_receiver_cast_selects_methods_like_java() {
    let jdk = require_jdk!();
    let dir = temp_dir("receiver-cast");
    let source = dir.join("src/demo/ReceiverCast.java");
    let out = dir.join("out");
    let expressions = [
        "((Base) child).pick(\"x\")",
        "((Base) child).pick((String) \"x\")",
        "((Child) child).pick(\"x\")",
        "child.pick(\"x\")",
        "((Base) child).hidden()",
        "((Child) child).hidden()",
        "Base.hidden()",
        "Child.hidden()",
        "((Base) null).hidden()",
        "((Base) next()).hidden()",
        "calls",
        "((Contract) child).pick(\"x\")",
        "((Contract) child).run()",
        "((Base) child).run()",
        "((Child) child).run()",
        "((Contract) child).hashCode()",
        "((Object) child).hashCode()",
        "((Object) text).hashCode()",
        "((Object) \"abc\").hashCode()",
        "((CharSequence) text).length()",
        "((CharSequence) \"abc\").length()",
        "((String) text).length()",
        "((Base) (Child) child).hidden()",
        "((java.lang.Object) child).equals(child)",
        "((Contract) child).equals(child)",
        "((Object) strings).hashCode() == strings.hashCode()",
        "((Object[]) strings).hashCode() == strings.hashCode()",
        "((Cloneable) strings).hashCode() == strings.hashCode()",
        "Contract.staticOnly()",
        "Child.staticOnly()",
    ];
    // Use fixed hashCode values for user classes; compare array identity
    // hashes within a single expression, not between JVMs.
    let mut program = r#"package demo;
public class ReceiverCast {
    static int calls;
    interface Contract {
        int pick(Object value);
        default int run() { return 40; }
        static int staticOnly() { return 50; }
    }
    static class Base implements Contract {
        public int pick(Object value) { return 1; }
        public int run() { return 41; }
        public int hashCode() { return 77; }
        static int hidden() { return 10; }
    }
    static class Child extends Base {
        public int pick(Object value) { return 2; }
        public int pick(String value) { return 3; }
        public int run() { return 42; }
        public int hashCode() { return 78; }
        static int hidden() { return 20; }
        static int staticOnly() { calls++; return 60; }
        int childOnly() { calls++; return 70; }
    }
    static Child next() { calls++; return new Child(); }
    public static void main(String[] args) {
        Child child = new Child();
        String text = "abc";
        String[] strings = {text};
        System.out.println("stop");
"#
    .to_owned();
    let line = program.lines().count();
    for expr in expressions {
        program.push_str(&format!("        System.out.println({expr});\n"));
    }
    program.push_str("    }\n}\n");
    write(&source, &program);
    javac(&jdk, &out, &[&source]);
    let oracle = Command::new(java(&jdk))
        .args(["-cp", out.to_str().unwrap(), "demo.ReceiverCast"])
        .output()
        .unwrap();
    assert!(oracle.status.success());
    let stdout = String::from_utf8(oracle.stdout).unwrap();
    let expected: Vec<_> = stdout.lines().skip(1).collect();
    assert_eq!(expected.len(), expressions.len());

    let invalid = [
        "((Base) child).childOnly()",
        "((Contract) child).staticOnly()",
        "((Object) text).length()",
        "((Object) \"abc\").length()",
    ];
    let invalid_source = dir.join("invalid/demo/ReceiverCast.java");
    let invalid_statements = invalid
        .iter()
        .map(|expr| format!("System.out.println({expr});"))
        .collect::<Vec<_>>()
        .join("\n");
    write(
        &invalid_source,
        &program.replace("System.out.println(\"stop\");", &invalid_statements),
    );
    std::fs::create_dir_all(dir.join("invalid-out")).unwrap();
    let result = Command::new(tool(&jdk, "javac"))
        .args(["-encoding", "UTF-8", "-XDrawDiagnostics"])
        .arg("-d")
        .arg(dir.join("invalid-out"))
        .arg(&invalid_source)
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success()
            && errors
                .lines()
                .filter(|line| line.contains("compiler.err."))
                .count()
                == invalid.len(),
        "{errors}"
    );

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.ReceiverCast", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({
            "source": {"path": source}, "breakpoints": [{"line": line}]
        }),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let mut mismatches = Vec::new();
    for (expression, expected) in expressions.into_iter().zip(expected) {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        let actual = response["body"]["result"].as_str().unwrap_or("<error>");
        if actual != expected {
            mismatches.push(format!(
                "{expression}: JVM {expected}, DAP {actual} ({})",
                response["message"]
            ));
        }
    }
    for expr in invalid {
        let response = client.response(
            "evaluate",
            json!({"expression": expr, "frameId": frame, "context": "watch"}),
        );
        if response["success"] != json!(false) {
            mismatches.push(format!("javac rejected {expr}, DAP accepted it"));
        }
    }
    // One call to next() and one valid Child.staticOnly() above.
    if client.evaluate(frame, "calls") != "2" {
        mismatches.push("invalid method executed, or receiver was evaluated twice".to_owned());
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

const LOADER_JAVA: &str = r#"package demo;

import java.io.File;
import java.net.URL;
import java.net.URLClassLoader;
import java.util.ArrayList;
import java.util.List;

public class Loader {
    public static void main(String[] args) throws Exception {
        URL[] urls = {new File(args[0]).toURI().toURL()};
        // 两份 Plugin 先都载入，再依次调用
        List<Class<?>> plugins = new ArrayList<>();
        for (int value : new int[] {101, 202}) {
            Class<?> plugin = new URLClassLoader(urls).loadClass("separate.Plugin");
            plugin.getField("S").setInt(null, value);
            plugins.add(plugin);
        }
        for (Class<?> plugin : plugins) {
            plugin.getMethod("stop").invoke(plugin.getDeclaredConstructor().newInstance());
        }
    }
}
"#;

const PLUGIN_JAVA: &str = r#"package separate;
public class Plugin {
    public static int S;
    public void stop() {
        Plugin p = this;
        System.out.println(p.S);
    }
}
"#;

const CONDITIONAL_PROMOTION_JAVA: &str = r#"package demo;
public class ConditionalPromotion {
    static int calls;
    static double unchosen() { calls++; return 4.0; }
    public static void main(String[] args) {
        int i=3; long l=2L; double d=2.0; boolean yes=true; float f=2.0f;
        System.out.println("stop");
        System.out.println((yes ? i : d) / 2);
        System.out.println((yes ? 1 : l) << 32);
        System.out.println((yes ? i : (double)unchosen()) / 2);
        System.out.println(calls);
    }
}
"#;

#[test]
fn evaluate_conditional_uses_known_primitive_types_without_evaluating_other_branch() {
    let jdk = require_jdk!();
    let dir = temp_dir("conditional-primitive-promotion");
    let source = dir.join("src/demo/ConditionalPromotion.java");
    write(&source, CONDITIONAL_PROMOTION_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = CONDITIONAL_PROMOTION_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.ConditionalPromotion", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    for (expression, expected) in [
        ("(yes ? i : d) / 2", "1.5"),
        ("(yes ? 1 : l) << 32", "4294967296"),
        ("(yes ? -1 : d) / 2", "-0.5"),
        ("(yes ? i : (double)unchosen()) / 2", "1.5"),
        ("calls", "0"),
        ("(yes ? i : f) / 2", "1.5"),
        ("(false ? i : d) / 2", "1.0"),
        ("(yes ? i : (d)) / 2", "1.5"),
    ] {
        assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn evaluate_narrow_primitive_conditionals_match_javac_without_running_other_branch() {
    let jdk = require_jdk!();
    let dir = temp_dir("conditional-narrow-promotion");
    let source = dir.join("src/demo/NarrowConditional.java");
    let out = dir.join("out");
    let expressions = [
        "pick(yes ? b : s)",
        "pick(false ? b : s)",
        "pick(yes ? c : s)",
        "pick(false ? c : s)",
        "pick(yes ? b : c)",
        r#"("x" + (yes ? c : s)).length()"#,
        "pick(false ? c : 66)",
        "pick(yes ? c : 70000)",
        "pick(false ? b : -128)",
        "pick(yes ? b : 128)",
        "pick(false ? s : 0x7fff)",
        "pick(yes ? s : 32768)",
        "pick(false ? c : 0)",
        "pick(yes ? c : -1)",
        "pick(yes ? c : (long)0)",
        "pick(yes ? 'A' : 2.0)",
        "pick(yes ? +b : d)",
        "pick(yes ? c : (short)touch())",
        "calls",
        "pick(false ? c : (short)touch())",
        "calls",
        "pick(yes ? b : (int)touch())",
        "calls",
        "pick(false ? b : (int)touch())",
        "calls",
        "pick(false ? c : (int)66L)",
        "pick(false ? b : (2 + 3))",
        "pick(yes ? s : (1 << 16))",
        "pick(false ? (byte)3 : (byte)4)",
        "pick(yes ? s : c)",
        "pick(yes ? i : d)",
        "pick(false ? c : (short)3)",
    ];
    let mut program = r#"package demo;
public class NarrowConditional {
    static int calls;
    static int touch() { calls++; return 9; }
    static int pick(byte x) { return 1000000 + x; }
    static int pick(short x) { return 2000000 + x; }
    static int pick(char x) { return 3000000 + (int)x; }
    static int pick(int x) { return 4000000 + x; }
    static int pick(long x) { return 5000000 + (int)x; }
    static int pick(float x) { return 6000000 + (int)(10*x); }
    static int pick(double x) { return 7000000 + (int)(10*x); }
    public static void main(String[] args) {
        byte b = 5; short s = 7; char c = 'A';
        int i = 3; double d = 2.0; boolean yes = true;
        System.out.println("stop"); // stop
"#
    .to_owned();
    let line = line_of(&program, "// stop");
    for expression in expressions {
        program.push_str(&format!("System.out.println({expression});\n"));
    }
    program.push_str("}\n}\n");
    write(&source, &program);
    javac(&jdk, &out, &[&source]);
    let oracle = Command::new(java(&jdk))
        .args(["-cp", out.to_str().unwrap(), "demo.NarrowConditional"])
        .output()
        .unwrap();
    assert!(oracle.status.success(), "{:?}", oracle.stderr);
    let stdout = String::from_utf8(oracle.stdout).unwrap();
    let expected: Vec<_> = stdout.lines().skip(1).collect();
    assert_eq!(expected.len(), expressions.len());

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.NarrowConditional", "projectRoot": dir,
               "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let mut failures = Vec::new();
    for (expression, expected) in expressions.into_iter().zip(expected) {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        if response["success"] != json!(true) || response["body"]["result"] != json!(expected) {
            failures.push(format!("{expression}: {response}; javac/JVM: {expected}"));
        }
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// UTC instants, durations and periods retain their exact canonical text
/// and remain expandable without executing any debuggee code.
#[test]
fn instant_duration_period_have_passive_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("temporal-values");
    let source = dir.join("src/demo/TemporalValues.java");
    let fixture = r#"package demo;
import java.time.*;
public class TemporalValues {
    static int calls;
    static class Imposter {
        long seconds = 0;
        int nanos = 1;
        @Override public String toString() { calls++; return "fake"; }
    }
    Instant epoch = Instant.EPOCH;
    Instant beforeEpoch = Instant.ofEpochSecond(-1, 1);
    Instant milli = Instant.ofEpochSecond(0,123000000);
    Instant micro = Instant.ofEpochSecond(0,123400000);
    Instant leap = Instant.ofEpochSecond(951782400,123456700);
    Instant minInstant = Instant.MIN;
    Instant maxInstant = Instant.MAX;
    Duration zero = Duration.ZERO;
    Duration hour = Duration.ofHours(1);
    Duration positive = Duration.ofSeconds(3661, 100);
    Duration negative = Duration.ofSeconds(-3601, 500000000);
    Duration minuteCarry = Duration.ofSeconds(-3600, 500000000);
    Duration negativeFraction = Duration.ofSeconds(-1, 500000000);
    Duration minDuration = Duration.ofSeconds(Long.MIN_VALUE, 1);
    Duration maxDuration = Duration.ofSeconds(Long.MAX_VALUE, 999999999);
    Period zeroPeriod = Period.ZERO;
    Period mixed = Period.of(-1, 12, -3);
    Period extreme = Period.of(Integer.MIN_VALUE, Integer.MAX_VALUE, -1);
    java.util.Date date = new java.util.Date(1000);
    Imposter fake = new Imposter();
    Instant missing = null;
    Integer boxed = 42;
    String text = "abc";
    public static void main(String[] args) {
        TemporalValues row = new TemporalValues();
        System.out.println("calls=" + calls); // BREAK
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = fixture
        .lines()
        .position(|s| s.contains("// BREAK"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.TemporalValues", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let locals = client.locals(frame);
    let fields = client.variables(value_of(&locals, "row").2);
    for (field, class, expected, raw_field) in [
        ("epoch", "Instant", "1970-01-01T00:00:00Z", "seconds"),
        (
            "beforeEpoch",
            "Instant",
            "1969-12-31T23:59:59.000000001Z",
            "seconds",
        ),
        ("milli", "Instant", "1970-01-01T00:00:00.123Z", "nanos"),
        ("micro", "Instant", "1970-01-01T00:00:00.123400Z", "nanos"),
        (
            "leap",
            "Instant",
            "2000-02-29T00:00:00.123456700Z",
            "seconds",
        ),
        (
            "minInstant",
            "Instant",
            "-1000000000-01-01T00:00:00Z",
            "seconds",
        ),
        (
            "maxInstant",
            "Instant",
            "+1000000000-12-31T23:59:59.999999999Z",
            "seconds",
        ),
        ("zero", "Duration", "PT0S", "seconds"),
        ("hour", "Duration", "PT1H", "seconds"),
        ("positive", "Duration", "PT1H1M1.0000001S", "nanos"),
        ("negative", "Duration", "PT-1H-0.5S", "seconds"),
        ("minuteCarry", "Duration", "PT-59M-59.5S", "seconds"),
        ("negativeFraction", "Duration", "PT-0.5S", "seconds"),
        (
            "minDuration",
            "Duration",
            "PT-2562047788015215H-30M-7.999999999S",
            "seconds",
        ),
        (
            "maxDuration",
            "Duration",
            "PT2562047788015215H30M7.999999999S",
            "seconds",
        ),
        ("zeroPeriod", "Period", "P0D", "years"),
        ("mixed", "Period", "P-1Y12M-3D", "months"),
        ("extreme", "Period", "P-2147483648Y2147483647M-1D", "days"),
        ("fake", "TemporalValues$Imposter", "", "seconds"),
    ] {
        let (_, label, reference) = value_of(&fields, field);
        assert_eq!(after_id(label, class), expected, "{field}");
        assert!(*reference > 0, "{field}");
        value_of(&client.variables(*reference), raw_field);
        for context in ["watch", "hover"] {
            let evaluated = client.request(
                "evaluate",
                json!({"expression":format!("row.{field}"), "frameId":frame, "context":context}),
            );
            assert_eq!(
                after_id(evaluated["result"].as_str().unwrap(), class),
                expected,
                "{field} {context}"
            );
            let reference = evaluated["variablesReference"].as_i64().unwrap();
            assert!(reference > 0, "{field} {context}");
            value_of(&client.variables(reference), raw_field);
        }
    }
    // java.util.Date is a separate mutable legacy layout; its raw fields
    // must remain available, independently of any future summary.
    let date = value_of(&fields, "date");
    assert!(date.2 > 0);
    value_of(&client.variables(date.2), "fastTime");
    assert_eq!(value_of(&fields, "missing").1, "null");
    assert_eq!(value_of(&fields, "boxed").1, "42");
    assert_eq!(value_of(&fields, "text").1, "\"abc\"");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Legacy Date exposes the UTC instant only from a reliable cached timestamp;
/// reading a dirty cache must neither normalize it nor show stale fastTime.
#[test]
fn legacy_date_has_passive_utc_summary() {
    let jdk = require_jdk!();
    let dir = temp_dir("legacy-date");
    let source = dir.join("src/demo/LegacyDates.java");
    let fixture = r#"package demo;
import java.util.*;
public class LegacyDates {
    static int calls;
    static class EvilDate extends java.util.Date {
        EvilDate(){ super(42L); }
        @Override public long getTime(){ calls++; return super.getTime(); }
        @Override public String toString(){ calls++; return "unexpected"; }
    }
    Date epoch = new Date(0);
    Date negative = new Date(-1);
    Date positive = new Date(1001);
    Date low = new Date(Long.MIN_VALUE);
    Date high = new Date(Long.MAX_VALUE);
    Date normalGregorian = new Date(951782400000L);
    Date normalJulian = new Date(-12219292900000L);
    Date dirtyYear = new Date(1000);
    Date dirtyMonth = new Date(1000);
    Date dirtyMinute = new Date(1000);
    Date restored = new Date(1000);
    Date replaced = new Date(1000);
    Date fake = new EvilDate();
    java.sql.Date sql = new java.sql.Date(1000);
    Date missing = null;
    Integer boxed = 42;
    String text = "abc";
    public static void main(String[] args) {
        TimeZone.setDefault(TimeZone.getTimeZone("GMT+05:30"));
        LegacyDates row = new LegacyDates();
        row.normalGregorian.getYear();
        row.normalJulian.getYear();
        row.dirtyYear.getYear(); row.dirtyYear.setYear(124);
        row.dirtyMonth.getYear(); row.dirtyMonth.setMonth(1);
        row.dirtyMinute.getYear(); row.dirtyMinute.setMinutes(45);
        row.restored.getYear(); row.restored.setYear(124); row.restored.getTime();
        row.replaced.getYear(); row.replaced.setYear(124); row.replaced.setTime(-1001);
        calls=0;
        System.out.println("calls="+calls); // BREAK
        System.out.println("dirtyYear="+row.dirtyYear.getTime());
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = fixture
        .lines()
        .position(|s| s.contains("// BREAK"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.LegacyDates", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let locals = client.locals(frame);
    let fields = client.variables(value_of(&locals, "row").2);
    for (field, class, expected) in [
        ("epoch", "Date", "1970-01-01T00:00:00Z"),
        ("negative", "Date", "1969-12-31T23:59:59.999Z"),
        ("positive", "Date", "1970-01-01T00:00:01.001Z"),
        ("low", "Date", "-292275055-05-16T16:47:04.192Z"),
        ("high", "Date", "+292278994-08-17T07:12:55.807Z"),
        ("normalGregorian", "Date", "2000-02-29T00:00:00Z"),
        ("normalJulian", "Date", "1582-10-14T23:58:20Z"),
        ("dirtyYear", "Date", ""),
        ("dirtyMonth", "Date", ""),
        ("dirtyMinute", "Date", ""),
        ("restored", "Date", "2024-01-01T00:00:01Z"),
        ("replaced", "Date", "1969-12-31T23:59:58.999Z"),
        ("fake", "LegacyDates$EvilDate", ""),
        ("sql", "Date", ""),
    ] {
        let (_, label, reference) = value_of(&fields, field);
        assert_eq!(after_id(label, class), expected, "{field}");
        assert!(*reference > 0, "{field}");
        value_of(&client.variables(*reference), "fastTime");
        for context in ["watch", "hover"] {
            let evaluated = client.request(
                "evaluate",
                json!({"expression":format!("row.{field}"), "frameId":frame, "context":context}),
            );
            assert_eq!(
                after_id(evaluated["result"].as_str().unwrap(), class),
                expected,
                "{field} {context}"
            );
            let reference = evaluated["variablesReference"].as_i64().unwrap();
            assert!(reference > 0, "{field}");
            value_of(&client.variables(reference), "fastTime");
        }
    }
    // A deprecated setter can leave fastTime stale. Every automatic view
    // must leave both the dirty flag and the stored milliseconds unchanged.
    for field in ["dirtyYear", "dirtyMonth", "dirtyMinute"] {
        let raw = client.variables(value_of(&fields, field).2);
        assert_eq!(value_of(&raw, "fastTime").1, "1000", "{field}");
        let cache = client.variables(value_of(&raw, "cdate").2);
        assert_eq!(value_of(&cache, "normalized").1, "false", "{field}");
    }
    for field in ["normalGregorian", "normalJulian", "restored"] {
        let raw = client.variables(value_of(&fields, field).2);
        let cache = client.variables(value_of(&raw, "cdate").2);
        assert_eq!(value_of(&cache, "normalized").1, "true", "{field}");
    }
    for field in ["epoch", "replaced"] {
        let raw = client.variables(value_of(&fields, field).2);
        assert_eq!(value_of(&raw, "cdate").1, "null", "{field}");
    }
    assert_eq!(value_of(&fields, "missing").1, "null");
    assert_eq!(value_of(&fields, "boxed").1, "42");
    assert_eq!(value_of(&fields, "text").1, "\"abc\"");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    assert!(
        client.output.contains("dirtyYear=1704067201000"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 同名的类由两个 ClassLoader 各载入一份：静态字段要读当前对象自己那份，不是 JVM 里同名的第一个。
#[test]
fn evaluate_static_fields_with_the_same_class_in_two_class_loaders() {
    let jdk = require_jdk!();
    let dir = temp_dir("loaders");
    let loader = dir.join("src/demo/Loader.java");
    let plugin = dir.join("src/separate/Plugin.java");
    write(&loader, LOADER_JAVA);
    write(&plugin, PLUGIN_JAVA);
    let out = dir.join("out");
    // Plugin 不在启动类路径上，只由 Loader 里的两个 URLClassLoader 载入
    let plugins = dir.join("plugins");
    javac(&jdk, &out, &[&loader]);
    javac(&jdk, &plugins, &[&plugin]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Loader",
            "projectRoot": dir,
            "classPaths": [out],
            "args": [plugins],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": plugin}, "breakpoints": [{"line": 6}]}),
    );
    client.request("configurationDone", json!({}));
    for expected in ["101", "202"] {
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, line, _) = client.top_frame(thread);
        assert_eq!(line, 6);
        for expression in ["p.S", "this.S", "S"] {
            assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
        }
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const NULL_LOADER_JAVA: &str = r#"package demo;

import java.io.File;
import java.net.URL;
import java.net.URLClassLoader;
import java.util.ArrayList;
import java.util.List;

public class NullLoader {
    public static void main(String[] args) throws Exception {
        URL plugins = new File(args[0]).toURI().toURL();
        URL callers = new File(args[1]).toURI().toURL();
        // 两个父 ClassLoader 各定义一份 separate.Plugin，Caller 由它们各自的子 ClassLoader 载入
        List<Class<?>> loaded = new ArrayList<>();
        for (int value : new int[] {101, 202}) {
            URLClassLoader parent = new URLClassLoader(new URL[] {plugins});
            parent.loadClass("separate.Plugin").getField("S").setInt(null, value);
            loaded.add(new URLClassLoader(new URL[] {callers}, parent).loadClass("caller.Caller"));
        }
        for (Class<?> caller : loaded) {
            caller.getMethod("stop").invoke(caller.getDeclaredConstructor().newInstance());
        }
    }
}
"#;

const CALLER_JAVA: &str = r#"package caller;

import separate.Plugin;

public class Caller {
    public void stop() {
        Plugin p = null;
        Plugin q = new Plugin();
        System.out.println(q.S);
    }
}
"#;

/// 接收者是 null、同名的类有两份时，不能读到另一份的静态字段：认不出是哪一份就报错。
#[test]
fn evaluate_static_field_through_null_with_two_classes_of_the_same_name() {
    let jdk = require_jdk!();
    let dir = temp_dir("null-loaders");
    let main = dir.join("src/demo/NullLoader.java");
    let plugin = dir.join("src/separate/Plugin.java");
    let caller = dir.join("src/caller/Caller.java");
    write(&main, NULL_LOADER_JAVA);
    write(&plugin, PLUGIN_JAVA);
    write(&caller, CALLER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&main]);
    // Plugin 和 Caller 一起编译，再拆到两个目录里：启动类路径上都没有它们
    let all = dir.join("all");
    javac(&jdk, &all, &[&plugin, &caller]);
    let (plugins, callers) = (dir.join("plugins"), dir.join("callers"));
    for (from, to, file) in [
        ("separate", &plugins, "Plugin.class"),
        ("caller", &callers, "Caller.class"),
    ] {
        std::fs::create_dir_all(to.join(from)).unwrap();
        std::fs::copy(all.join(from).join(file), to.join(from).join(file)).unwrap();
    }

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.NullLoader",
            "projectRoot": dir,
            "classPaths": [out],
            "args": [plugins, callers],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": caller}, "breakpoints": [{"line": 9}]}),
    );
    client.request("configurationDone", json!({}));
    for expected in ["101", "202"] {
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, line, _) = client.top_frame(thread);
        assert_eq!(line, 9);
        // 非 null 的接收者认得出是哪一份
        assert_eq!(client.evaluate(frame, "q.S"), expected);
        // null 的认不出：报错可以，值必须不是另一份的
        let response = client.response(
            "evaluate",
            json!({"expression": "p.S", "frameId": frame, "context": "watch"}),
        );
        if response["success"] == json!(true) {
            assert_eq!(response["body"]["result"], json!(expected), "{response}");
        }
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const LAZY_JAVA: &str = r#"package demo;

public class Lazy {
    static boolean inited = false;

    static class Target {
        static int S = 17;
        int x = 3;

        static {
            Lazy.inited = true;
        }
    }

    public static void main(String[] args) {
        Target target = null;
        System.out.println("stop");
    }
}
"#;

/// 读 null 接收者的字段不能为了认出它的类型去载入、初始化还没载入的类：Java 里 `target.x` 只抛
/// NPE，不会运行静态初始化器。
#[test]
fn evaluate_field_through_null_does_not_initialize_the_class() {
    let jdk = require_jdk!();
    let dir = temp_dir("lazy");
    let source = dir.join("src/demo/Lazy.java");
    write(&source, LAZY_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Lazy",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 17}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 17);
    assert_eq!(client.evaluate(frame, "inited"), "false");
    for expression in ["target.x", "target.S"] {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        assert_eq!(
            response["success"],
            json!(false),
            "{expression}: {response}"
        );
        assert_eq!(client.evaluate(frame, "inited"), "false", "{expression}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn direct_array_creation_does_not_initialize_component_classes() {
    let jdk = require_jdk!();
    let dir = temp_dir("passive-array-components");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace = "";
    static WarmArray[] existing = new WarmArray[1];
    static int length() { trace += "l"; return 2; }
    static int boom() { trace += "b"; throw new IllegalStateException(); }
    public static void main(String[] args) {
        System.out.println("breakpoint"); // stop
    }
}
class WarmArray { static { Main.trace += "w"; } static int value = 5; }
class Cold { static { Main.trace += "c"; } static int value = 1; }
class Multi { static { Main.trace += "m"; } static int value = 2; }
class Partial { static { Main.trace += "p"; } }
class Init { static { Main.trace += "i"; } }
class Negative { static { Main.trace += "n"; } }
class Throwing { static { Main.trace += "t"; } }
class Active { static { Main.trace += "a"; } int value = 3; }
class ColdInit { static { Main.trace += "z"; } }
class Nested { static class Element { static { Main.trace += "e"; } } }
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request("launch", json!({"mainClass":"demo.Main", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}));
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line_of(text,"// stop")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let cases = [
        ("new WarmArray[0].length", true, "0", ""),
        ("new WarmArray[1].length", true, "1", ""),
        ("new Cold[length()].length", true, "2", "l"),
        ("new Multi[2][3][4][0].length", true, "2", "l"),
        ("(new Multi[2][3][4][0])[1][2][3].length", true, "0", "l"),
        ("(new Multi[2][3][4][0])[1][2].length", true, "4", "l"),
        ("new Partial[2][].length", true, "2", "l"),
        ("(new Partial[2][])[0] == null", true, "true", "l"),
        ("(new Partial[4][3][])[1][2] == null", true, "true", "l"),
        ("new Init[] { null, null }.length", true, "2", "l"),
        (
            "(new Init[][] { { null }, {}, { null, null }})[2].length",
            true,
            "2",
            "l",
        ),
        (
            "Init[][][].class.getName()",
            true,
            "\"[[[Ldemo.Init;\"",
            "l",
        ),
        (
            "new Negative[-1][length()]",
            false,
            "NegativeArraySizeException",
            "ll",
        ),
        (
            "new Throwing[boom()]",
            false,
            "IllegalStateException",
            "llb",
        ),
        ("new Nested.Element[0].length", true, "0", "llb"),
        ("new Active[0].length", true, "0", "llb"),
        ("new Active().value", true, "3", "llba"),
        ("Cold.value", true, "1", "llbac"),
        ("Multi.value", true, "2", "llbacm"),
        ("new int[2][3].length", true, "2", "llbacm"),
        ("(new int[8][3])[7].length", true, "3", "llbacm"),
        (
            "new ColdInit[] { new ColdInit() }.length",
            true,
            "1",
            "llbacmz",
        ),
    ];
    let mut failures = Vec::new();
    for (expression, success, expected, trace) in cases {
        let response = client.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"watch"}),
        );
        let actual = if response["success"] == json!(true) {
            &response["body"]["result"]
        } else {
            &response["message"]
        };
        let observed_trace = client.evaluate(frame, "trace");
        if response["success"] != json!(success)
            || !actual.as_str().is_some_and(|s| {
                if success {
                    s == expected
                } else {
                    s.contains(expected)
                }
            })
            || observed_trace != format!("\"{trace}\"")
        {
            failures.push(format!("{expression}: {response}, trace={observed_trace}; expected {expected}, trace={trace}"));
        }
    }
    for expression in ["new int[][length()]", "new int[length()] {1}", "new int[]"] {
        let response = client.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"watch"}),
        );
        if response["success"] != json!(false) || client.evaluate(frame, "trace") != "\"llbacmz\"" {
            failures.push(format!(
                "{expression}: {response}; malformed dimensions must not evaluate length()"
            ));
        }
    }
    assert_eq!(client.evaluate(frame, "WarmArray.value"), "5");
    for _ in 0..3 {
        assert_eq!(client.evaluate(frame, "new WarmArray[1].length"), "1");
        assert_eq!(client.evaluate(frame, "trace"), "\"llbacmzw\"");
    }
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn passive_reference_type_operations_do_not_initialize_classes() {
    let jdk = require_jdk!();
    let dir = temp_dir("passive-reference-types");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace = "";
    static Object nil = null, wrong = "x";
    static int arg() { trace += "r"; return 7; }
    public static void main(String[] args) {
        System.out.println("breakpoint"); // stop
        System.out.println("done");
    }
}
class Literal { static int value = init(); static int init() { Main.trace += "l"; return 1; } }
class Cast { static int value = init(); static int init() { Main.trace += "c"; return 2; } }
class Check { static int value = init(); static int init() { Main.trace += "i"; return 3; } }
class Qualified { static int value = init(); static int init() { Main.trace += "q"; return 4; } }
class BadCast { static int value = init(); static int init() { Main.trace += "b"; return 5; } }
class Active { static int value = init(); static int init() { Main.trace += "a"; return 6; } }
class Construct { static { Main.trace += "n"; } int value; Construct(int v) { Main.trace += "k"; value = v; } }
class Call { static { Main.trace += "s"; } static int invoke(int v) { Main.trace += "m"; return v; } }
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request("launch", json!({"mainClass":"demo.Main", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}));
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line_of(text,"// stop")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let cases = [
        ("Literal.class.getName()", true, "\"demo.Literal\"", ""),
        ("((Cast) nil) == null", true, "true", ""),
        ("wrong instanceof Check", true, "false", ""),
        (
            "demo.Qualified.class.getName()",
            true,
            "\"demo.Qualified\"",
            "",
        ),
        ("(BadCast) wrong", false, "ClassCastException", ""),
        ("Literal.value", true, "1", "l"),
        ("Cast.value", true, "2", "lc"),
        ("Check.value", true, "3", "lci"),
        ("Qualified.value", true, "4", "lciq"),
        ("BadCast.value", true, "5", "lciqb"),
        ("Active.value", true, "6", "lciqba"),
        (
            "Construct.class.getName()",
            true,
            "\"demo.Construct\"",
            "lciqba",
        ),
        ("new Construct(arg()).value", true, "7", "lciqbanrk"),
        ("Call.class.getName()", true, "\"demo.Call\"", "lciqbanrk"),
        ("Call.invoke(arg())", true, "7", "lciqbanrkrsm"),
    ];
    let mut failures = Vec::new();
    for (expression, success, expected, trace) in cases {
        let response = client.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"watch"}),
        );
        let actual = if response["success"] == json!(true) {
            &response["body"]["result"]
        } else {
            &response["message"]
        };
        let observed_trace = client.evaluate(frame, "trace");
        if response["success"] != json!(success)
            || !actual.as_str().is_some_and(|s| {
                if success {
                    s == expected
                } else {
                    s.contains(expected)
                }
            })
            || observed_trace != format!("\"{trace}\"")
        {
            failures.push(format!("{expression}: {response}, trace={observed_trace}; expected {expected}, trace={trace}"));
        }
    }
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn create_jar(jdk: &Path, jar: &Path, dir: &Path) {
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    let status = Command::new(tool(jdk, "jar"))
        .arg("cf")
        .arg(jar)
        .arg("-C")
        .arg(dir)
        .arg(".")
        .status()
        .expect("无法运行 jar");
    assert!(status.success(), "jar 失败");
}

const ORDER_JAVA: &str = r#"package com.example.orders;

public class Order {
    public final String id;

    public Order(String id) { this.id = id; }

    public static Order create(String id) {
        return new Order(id);
    }
}
"#;

const ORDER_BOOK_JAVA: &str = r#"package com.example.orders;

import java.util.ArrayList;
import java.util.List;

public class OrderBook {
    private final List<Order> orders = new ArrayList<>();

    public void place(String id) {
        Order order = Order.create(id);
        orders.add(order);
        System.out.println("placed " + order.id);
    }
}
"#;

const EXTERNAL_APP_JAVA: &str = r#"package com.example;

import com.example.orders.OrderBook;

public class App {
    public static void main(String[] args) {
        OrderBook book = new OrderBook();
        book.place("A-1");
        System.out.println("done");
    }
}
"#;

/// 两个工程声明了同一个类（#739）：栈帧的源码按运行的字节码的行号表挑，不按源码根的先后。
#[test]
fn frame_source_matches_the_running_copy_of_a_duplicated_class() {
    let jdk = require_jdk!();
    let dir = temp_dir("duplicate-class");
    let world = "package com.example;\n\npublic class DemoMain {\n    public static void main(String[] args) {\n        System.out.println(\"World\");\n    }\n}\n";
    let hello = "package com.example;\n\npublic class DemoMain {\n    public static void main(String[] args) {\n        System.out.println(\"Hello\");\n        System.out.println(\"World\");\n    }\n}\n";
    let app = dir.join("app/src/main/java");
    let docs = dir.join("_docs/test/src/main/java");
    let app_file = app.join("com/example/DemoMain.java");
    let docs_file = docs.join("com/example/DemoMain.java");
    write(&app_file, world);
    write(&docs_file, hello);
    let app_out = dir.join("app/target/classes");
    let docs_out = dir.join("_docs/test/target/classes");
    javac(&jdk, &app_out, &[&app_file]);
    javac(&jdk, &docs_out, &[&docs_file]);

    // 运行哪一份，另一份的源码根都排在前面（报告里的布局：在 `app` 的文件里设断点，栈帧却是
    // `_docs/test` 的文件）
    for (out, first, second, expected) in [
        (&app_out, &docs, &app, &app_file),
        (&docs_out, &app, &docs, &docs_file),
    ] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "com.example.DemoMain",
                "projectRoot": dir,
                "classPaths": [out],
                "sourcePaths": [first, second],
                "javaExec": java(&jdk),
            }),
        );
        client.wait_event("initialized");
        // 两份源码的第 5 行都有代码：断点设在哪份，字节码里都有这一行
        client.request(
            "setBreakpoints",
            json!({"source": {"path": expected}, "breakpoints": [{"line": 5}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        let (_, name, _, path) = client.top_frame(thread);
        assert_eq!(name, "com.example.DemoMain.main");
        assert_eq!(Path::new(&path), expected.as_path());
        client.finish();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 外部 jar 里的类：断点所在的外部源文件直接作为栈帧来源；没有断点的库类从 jar 旁边的
/// `-sources.jar` 取源码（`sourceReference`）。
#[test]
fn external_jar_frames_use_breakpoint_source_and_sibling_sources_jar() {
    let jdk = require_jdk!();
    let dir = temp_dir("external-sources");
    let app_root = dir.join("app");
    let app_source = app_root.join("src/main/java/com/example/App.java");
    write(&app_source, EXTERNAL_APP_JAVA);
    let lib_src = dir.join("orders-src");
    let order = lib_src.join("com/example/orders/Order.java");
    let order_book = lib_src.join("com/example/orders/OrderBook.java");
    write(&order, ORDER_JAVA);
    write(&order_book, ORDER_BOOK_JAVA);
    let lib_classes = dir.join("orders-classes");
    javac(&jdk, &lib_classes, &[&order, &order_book]);
    let lib = dir.join("lib");
    create_jar(&jdk, &lib.join("orders.jar"), &lib_classes);
    create_jar(&jdk, &lib.join("orders-sources.jar"), &lib_src);
    let app_out = app_root.join("target/classes");
    std::fs::create_dir_all(&app_out).unwrap();
    let status = Command::new(tool(&jdk, "javac"))
        .args(["-encoding", "UTF-8", "-g", "-cp"])
        .arg(lib.join("orders.jar"))
        .arg("-d")
        .arg(&app_out)
        .arg(&app_source)
        .status()
        .expect("无法运行 javac");
    assert!(status.success(), "javac 失败");

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "com.example.App",
            "projectRoot": app_root,
            "classPaths": [app_out, lib.join("orders.jar")],
            "sourcePaths": [app_root.join("src/main/java")],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": order_book}, "breakpoints": [{"line": 10}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");

    // 断点所在的源码根之外的文件：栈帧直接给设置断点时用的路径
    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 2}));
    let frames = body["stackFrames"].as_array().unwrap();
    let top = &frames[0];
    assert_eq!(top["name"], json!("com.example.orders.OrderBook.place"));
    assert_eq!(top["line"], json!(10));
    assert_eq!(top["source"]["path"], json!(order_book));
    assert_eq!(frames[1]["name"], json!("com.example.App.main"));
    assert!(
        Path::new(frames[1]["source"]["path"].as_str().unwrap())
            .ends_with("src/main/java/com/example/App.java"),
        "{}",
        frames[1]
    );

    // 步入没有设置断点的库类：从 jar 旁边的 `-sources.jar` 取源码
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let top = &body["stackFrames"][0];
    assert_eq!(top["name"], json!("com.example.orders.Order.create"));
    assert_eq!(top["line"], json!(9));
    assert_eq!(top["source"]["name"], json!("Order.java"));
    assert!(
        top["source"]["sourceReference"].as_i64().unwrap() > 0,
        "{top}"
    );
    let reference = top["source"]["sourceReference"].clone();
    let content = client.request("source", json!({"sourceReference": reference}));
    assert!(
        content["content"].as_str().unwrap().contains("class Order"),
        "{content}"
    );

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("placed A-1"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 没有源码包的库类：栈帧给出反编译的源码，行号是方法声明所在的行；会话期间有了
/// `-sources.jar` 之后改用它。
#[test]
fn library_frames_without_sources_are_decompiled() {
    check_library_frames_without_sources("decompiled-frames", false);
}

/// 类路径太长时客户端只传一个清单里列着类路径的 jar。
#[test]
fn library_frames_are_decompiled_with_a_class_path_jar() {
    check_library_frames_without_sources("class-path-jar-frames", true);
}

fn check_library_frames_without_sources(name: &str, class_path_jar: bool) {
    let jdk = require_jdk!();
    let dir = temp_dir(name);
    let app_source = dir.join("app/com/example/App.java");
    write(&app_source, EXTERNAL_APP_JAVA);
    let lib_src = dir.join("orders-src");
    let order = lib_src.join("com/example/orders/Order.java");
    let order_book = lib_src.join("com/example/orders/OrderBook.java");
    write(&order, ORDER_JAVA);
    write(&order_book, ORDER_BOOK_JAVA);
    let lib_classes = dir.join("orders-classes");
    javac(&jdk, &lib_classes, &[&order, &order_book]);
    let lib = dir.join("lib");
    create_jar(&jdk, &lib.join("orders.jar"), &lib_classes);
    let app_out = dir.join("app-classes");
    std::fs::create_dir_all(&app_out).unwrap();
    let status = Command::new(tool(&jdk, "javac"))
        .args(["-encoding", "UTF-8", "-g", "-cp"])
        .arg(lib.join("orders.jar"))
        .arg("-d")
        .arg(&app_out)
        .arg(&app_source)
        .status()
        .expect("无法运行 javac");
    assert!(status.success(), "javac 失败");

    let class_paths = if class_path_jar {
        let manifest = dir.join("manifest.txt");
        write(&manifest, "Class-Path: ../app-classes/ ../lib/orders.jar\n");
        let jar = dir.join("temp/classpath.jar");
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        let status = Command::new(tool(&jdk, "jar"))
            .arg("cfm")
            .arg(&jar)
            .arg(&manifest)
            .status()
            .expect("无法运行 jar");
        assert!(status.success(), "jar 失败");
        vec![jar]
    } else {
        vec![app_out, lib.join("orders.jar")]
    };

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "com.example.App",
            "projectRoot": dir.join("app"),
            "classPaths": class_paths,
            "sourcePaths": [dir.join("app")],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": order_book}, "breakpoints": [{"line": 10}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");

    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let top = &body["stackFrames"][0];
    assert_eq!(top["name"], json!("com.example.orders.Order.create"));
    assert_eq!(top["source"]["name"], json!("Order.java"));
    assert!(
        top["source"]["origin"]
            .as_str()
            .unwrap()
            .contains("orders.jar"),
        "{top}"
    );
    let decompiled = top["source"]["sourceReference"].clone();
    let content = client.request("source", json!({"sourceReference": decompiled}));
    let content = content["content"].as_str().unwrap();
    let line = top["line"].as_u64().unwrap() as usize;
    assert!(
        content.lines().nth(line - 1).unwrap().contains(" create("),
        "{line}: {content}"
    );

    // 源码包下载好了
    create_jar(&jdk, &lib.join("orders-sources.jar"), &lib_src);
    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let top = &body["stackFrames"][0];
    assert_eq!(top["line"], json!(9));
    assert_eq!(top["source"]["origin"], json!("orders-sources.jar"));
    let reference = top["source"]["sourceReference"].clone();
    let content = client.request("source", json!({"sourceReference": reference}));
    assert_eq!(content["content"], json!(ORDER_JAVA));
    // 已经打开的反编译文本仍然取得到
    let content = client.request("source", json!({"sourceReference": decompiled}));
    assert!(content["content"].as_str().unwrap().contains("class Order"));

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_maven_project_without_class_paths() {
    let jdk = require_jdk!();
    let dir = temp_dir("maven");
    write(
        &dir.join("pom.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>demo</groupId>
  <artifactId>app</artifactId>
  <version>1.0</version>
</project>
"#,
    );
    let source = dir.join("src/main/java/demo/App.java");
    write(
        &source,
        r#"package demo;

public class App {
    public static void main(String[] args) {
        String greeting = "hi from maven";
        System.out.println(greeting);
    }
}
"#,
    );
    javac(&jdk, &dir.join("target/classes"), &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.App", "projectRoot": dir, "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 6}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, name, line, path) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.App.main", 6));
    // 平台的分隔符，和编辑器里打开的路径逐字一致
    let expected = project_model::canonicalize(&dir)
        .unwrap()
        .join("src")
        .join("main")
        .join("java")
        .join("demo")
        .join("App.java");
    assert_eq!(path, expected.to_string_lossy(), "{path}");
    let locals = client.locals(frame);
    assert_eq!(value_of(&locals, "greeting").1, "\"hi from maven\"");
    client.request("continue", json!({"threadId": thread}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(0));
    client.wait_event("terminated");
    assert!(client.output.contains("hi from maven"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_with_a_class_path_longer_than_the_command_line_allows() {
    let jdk = require_jdk!();
    let dir = temp_dir("long-cp");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;

public class Main {
    public static void main(String[] args) {
        String[] entries = System.getProperty("java.class.path").split(java.io.File.pathSeparator);
        System.out.println("class path entries: " + entries.length);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    // 带空格的路径，合起来超过 Windows 整条命令行的 32767 个字符
    let mut class_paths = vec![out.to_string_lossy().into_owned()];
    class_paths.extend((0..1000).map(|i| {
        dir.join(format!("lib with space {i}.jar"))
            .to_string_lossy()
            .into_owned()
    }));

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": class_paths, "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(0), "{}", client.output);
    client.wait_event("terminated");
    // JDK 9 起类路径在参数文件里，`java.class.path` 还是那 1001 项；更早的 JDK 用只有清单的
    // jar，`java.class.path` 只有这个 jar。两种情况主类都只能从长类路径里的 `out/` 找到
    assert!(
        client.output.contains("class path entries: 1001")
            || client.output.contains("class path entries: 1\n"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// `console: integratedTerminal`：客户端用 `runInTerminal` 启动 JVM，程序读得到终端里的输入。
#[test]
fn launch_in_the_client_terminal_reads_standard_input() {
    let jdk = require_jdk!();
    let dir = temp_dir("run-in-terminal");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;

public class Main {
    public static void main(String[] args) throws Exception {
        System.out.print("> ");
        String line = new java.io.BufferedReader(new java.io.InputStreamReader(System.in)).readLine();
        System.out.println("read: " + line);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start_with(None, true);
    let launch = client.send(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk), "console": "integratedTerminal"}),
    );
    let request = loop {
        let message = client.next();
        if message["type"] == "request" {
            break message;
        }
        client.backlog.push(message);
    };
    assert_eq!(request["command"], json!("runInTerminal"));
    let arguments = &request["arguments"];
    assert_eq!(arguments["kind"], json!("integrated"));
    assert_eq!(arguments["title"], json!("Main"));
    let argv: Vec<String> = arguments["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect();
    let mut program = Command::new(&argv[0]);
    program
        .args(&argv[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    if let Some(cwd) = arguments["cwd"].as_str() {
        program.current_dir(cwd);
    }
    let mut program = program.spawn().unwrap();
    use std::io::Write as _;
    program.stdin.take().unwrap().write_all(b"typed\n").unwrap();

    let response = loop {
        let message = client.next();
        if message["type"] == "response" && message["request_seq"] == json!(launch) {
            break message;
        }
        client.backlog.push(message);
    };
    assert_eq!(response["success"], json!(true), "{response}");
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    let output = program.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("> read: typed"), "{stdout}");
    assert!(
        !client.output.contains("read: typed"),
        "the program's output stays in the terminal: {}",
        client.output
    );
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_without_compiled_output_reports_an_error() {
    let _jdk = require_jdk!();
    let dir = temp_dir("uncompiled");
    write(
        &dir.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion><groupId>d</groupId><artifactId>x</artifactId><version>1</version></project>",
    );
    write(
        &dir.join("src/main/java/demo/X.java"),
        "package demo; class X { public static void main(String[] a) {} }",
    );
    let mut client = Client::start();
    let response = client.response("launch", json!({"mainClass": "demo.X", "projectRoot": dir}));
    assert_eq!(response["success"], json!(false));
    assert!(
        response["message"]
            .as_str()
            .unwrap()
            .contains(&format!("target{}classes", std::path::MAIN_SEPARATOR)),
        "{response}"
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_missing_main_class_exits() {
    let jdk = require_jdk!();
    let dir = temp_dir("missing");
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Missing", "projectRoot": dir, "classPaths": [dir], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(1));
    client.wait_event("terminated");
    assert!(client.output.contains("demo.Missing"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn attach_to_running_jvm() {
    let jdk = require_jdk!();
    let dir = temp_dir("attach");
    let source = dir.join("src/demo/Loop.java");
    write(
        &source,
        r#"package demo;

public class Loop {
    public static void main(String[] args) throws Exception {
        for (int n = 0; n < 2; n++) {
            Thread.sleep(10);
            System.out.println("tick " + n);
        }
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut child = Command::new(tool(&jdk, "java"))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("-cp")
        .arg(&out)
        .arg("demo.Loop")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // JVM 先打印 `Listening for transport dt_socket at address: <端口>`
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let port: u16 = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("无法从 `{line}` 读出端口"));

    let mut client = Client::start();
    client.request(
        "attach",
        json!({"hostName": "127.0.0.1", "port": port, "projectRoot": dir}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 7, "hitCondition": "2"}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, name, line, path) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Loop.main", 7));
    assert!(Path::new(&path).ends_with("demo/Loop.java"), "{path}");
    // 命中次数条件：第 2 次才停
    assert_eq!(client.evaluate(frame, "n"), "1");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    let status = child.wait().unwrap();
    assert!(status.success());
    // 读完剩下的输出，确认程序跑完了
    let rest: Vec<String> = stdout.lines().map_while(Result::ok).collect();
    assert!(rest.iter().any(|l| l == "tick 1"), "{rest:?}");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn top_frame_actions_return_or_throw_in_the_suspended_thread() {
    let jdk = require_jdk!();
    let dir = temp_dir("frame-actions");
    let source = dir.join("src/Exit.java");
    write(
        &source,
        r#"public class Exit {
    static String trace = "";
    static int work(int n) {
        try {
            trace += "body";
            return -1;
        } finally { trace += "finally"; }
    }
    static CharSequence text() {
        return "original";
    }
    static void finish() {
        trace += "end";
    }
    static int one() {
        return 1;
    }
    public static void main(String[] args) {
        int result = work(7);
        CharSequence s = text();
        finish();
        try { trace += ":" + one(); }
        catch (IllegalStateException e) { trace += ":" + e.getMessage(); }
        System.out.println(result + ":" + s + ":" + trace);
    }
}"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "Exit", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": 5}, {"line": 10, "suspendPolicy": "thread"}, {"line": 13}, {"line": 16}
        ]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let stack = client.request("stackTrace", json!({"threadId": thread}));
    let top = &stack["stackFrames"][0];
    let caller = &stack["stackFrames"][1];
    assert_eq!(top["forceReturnType"], "int");
    let can_throw = jdk_version(&jdk) >= 17;
    assert_eq!(
        top.get("canThrowException"),
        can_throw.then_some(&Value::Bool(true))
    );
    assert!(caller["forceReturnType"].is_null() && caller["canThrowException"].is_null());
    for (command, frame, expression) in [
        ("forceReturn", caller, "0"),
        ("throwException", caller, "new Error()"),
        ("forceReturn", top, "n +"),
        ("forceReturn", top, "true"),
        ("throwException", top, "null"),
        ("throwException", top, "\"wrong\""),
    ] {
        let reply = client.response(
            command,
            json!({"frameId": frame["id"], "expression": expression}),
        );
        assert_eq!(reply["success"], false, "{reply}");
    }
    let args = json!({"frameId": top["id"], "expression": "n * 6"});
    assert_eq!(
        client.request("forceReturn", args.clone())["allThreadsContinued"],
        true
    );

    client.wait_stopped("breakpoint");
    assert_eq!(client.response("forceReturn", args)["success"], false);
    let (frame, _, _, _) = client.top_frame(thread);
    assert_eq!(
        client.response(
            "forceReturn",
            json!({"frameId": frame, "expression": "new Object()"})
        )["success"],
        false
    );
    let returned = client.request(
        "forceReturn",
        json!({"frameId": frame, "expression": "\"ok\""}),
    );
    assert_eq!(returned["allThreadsContinued"], false);

    client.wait_stopped("breakpoint");
    let stack = client.request("stackTrace", json!({"threadId": thread}));
    let top = &stack["stackFrames"][0];
    assert_eq!(top["forceReturnType"], "void");
    assert_eq!(
        client.response(
            "forceReturn",
            json!({"frameId": top["id"], "expression": "1"})
        )["success"],
        false
    );
    client.request(
        "forceReturn",
        json!({"frameId": top["id"], "expression": null}),
    );

    client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let reply = client.response(
        "throwException",
        json!({"frameId": frame, "expression": "new IllegalStateException(\"boom\")"}),
    );
    if can_throw {
        assert_eq!(reply["success"], true, "{reply}");
        client.wait_output("42:ok::boom");
    } else {
        assert_eq!(reply["success"], false, "{reply}");
        assert!(reply["message"].as_str().unwrap().contains("17"), "{reply}");
        client.request("continue", json!({"threadId": thread}));
        client.wait_output("42:ok::1");
    }
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn top_frame_actions_leave_a_collected_return_value_untouched() {
    let jdk = require_jdk!();
    let dir = temp_dir("collected-return");
    let source = dir.join("src/Collected.java");
    write(
        &source,
        r#"public class Collected {
    static Object value() {
        return "original";
    }
    public static void main(String[] args) {
        System.out.println(value());
    }
}"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let (child, port) = spawn_suspended(&jdk, &out, "Collected");
    let proxy = JdwpProxy::start(port);
    let mut client = Client::start();
    client.request(
        "attach",
        json!({"hostName": "127.0.0.1", "port": proxy.port, "projectRoot": dir}),
    );
    client.wait_event("initialized");
    client.request("setBreakpoints", json!({"source": {"path": source}, "breakpoints": [{"line": 3, "suspendPolicy": "thread"}]}));
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    proxy.reject_pins.store(true, Ordering::SeqCst);
    let reply = client.response(
        "forceReturn",
        json!({"frameId": frame, "expression": "\"new value\""}),
    );
    if reply["success"] == false {
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    client.finish();
    let output = child.wait_with_output().unwrap();
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "original");
    std::fs::remove_dir_all(&dir).ok();
}

/// `restartFrame`：弹出栈帧后停在方法开头，参数不变；线程最底下的帧不能重新开始。
#[test]
fn restart_frame_stops_at_the_start_of_the_method() {
    let jdk = require_jdk!();
    let dir = temp_dir("restart-frame");
    let source = dir.join("src/demo/Restart.java");
    write(
        &source,
        "package demo;\n\npublic class Restart {\n    public static void main(String[] args) {\n        System.out.println(\"result \" + work(5));\n    }\n\n    static int work(int n) {\n        int a = n + 1;\n        int b = a * 2;\n        return b;\n    }\n}\n",
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    assert_eq!(client.caps["supportsRestartFrame"], json!(true));
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Restart",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 10}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let body = client.request("stackTrace", json!({"threadId": thread}));
    let frames = body["stackFrames"].as_array().unwrap().clone();
    assert_eq!(frames[0]["name"], json!("demo.Restart.work"));
    assert_eq!(frames[0]["line"], json!(10));
    assert_eq!(frames[0]["canRestart"], json!(true), "{}", frames[0]);
    // `main` 是线程最底下的帧
    let bottom = frames.last().unwrap();
    assert_eq!(bottom["name"], json!("demo.Restart.main"));
    assert_eq!(bottom["canRestart"], json!(false), "{bottom}");
    let refused = client.response("restartFrame", json!({"frameId": bottom["id"]}));
    assert_eq!(refused["success"], json!(false), "{refused}");

    client.request("restartFrame", json!({"frameId": frames[0]["id"]}));
    let thread = client.wait_stopped("restart");
    let (frame, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Restart.work", 9));
    assert_eq!(client.evaluate(frame, "n"), "5");

    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_output("result 12");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

fn hot_source(body: &str, extra: &str) -> String {
    format!(
        r#"package demo;

public class Hot {{
    public static void main(String[] args) throws Exception {{
        for (int n = 0; n < 3000; n++) {{
            System.out.println(value(n));
            Thread.sleep(20);
        }}
    }}

    static String value(int n) {{
        return {body};
    }}
{extra}}}
"#
    )
}

#[test]
fn function_breakpoint_survives_class_redefinition() {
    let jdk = require_jdk!();
    let dir = temp_dir("function-hotswap");
    let source = dir.join("src/demo/Hot.java");
    write(&source, &hot_source(r#""old " + n"#, ""));
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Hot","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    let set = client.request(
        "setFunctionBreakpoints",
        json!({"breakpoints":[{"name":"demo.Hot.value(int)"}]}),
    );
    let id = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("configurationDone", json!({}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["hitBreakpointIds"], json!([id]));
    let thread = stop["threadId"].as_i64().unwrap();
    assert_eq!(client.top_frame(thread).1, "demo.Hot.value");
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["verified"], json!(true));
    std::thread::sleep(Duration::from_millis(50));
    write(&source, &hot_source(r#""new " + n"#, ""));
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    assert_eq!(
        result["classes"][0]["status"],
        json!("redefined"),
        "{result}"
    );
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["id"], json!(id));
    assert_eq!(changed["breakpoint"]["verified"], json!(true));
    client.request("continue", json!({"threadId":thread}));
    let stop = client.wait_event("stopped");
    assert_eq!(stop["hitBreakpointIds"], json!([id]));
    let thread = stop["threadId"].as_i64().unwrap();
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Hot.value");
    let n: i64 = client.evaluate(frame, "n").parse().unwrap();
    assert!(n >= 1, "{n}");
    client.request("setFunctionBreakpoints", json!({"breakpoints":[]}));
    client.request("continue", json!({"threadId":thread}));
    client.wait_output(&format!("new {n}"));
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 旧方法的局部变量读不到时，监视和赋值不能悄悄换成同名的字段。
#[test]
fn obsolete_frame_does_not_read_a_field_for_a_local() {
    let jdk = require_jdk!();
    let dir = temp_dir("hotswap-shadow");
    let source = dir.join("src/Item.java");
    let text = r#"public class Item {
    int price = 1;
    static int rate = 3;
    int total(int price) {
        return price * rate;
    }
    int twice(int value) {
        return value * 2;
    }
    public static void main(String[] args) {
        Item item = new Item();
        System.out.println(item.total(10) + ":" + item.price);
    }
}"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "Item", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 5}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "price"), "10");

    std::thread::sleep(Duration::from_millis(50));
    write(&source, &text.replace("price * rate", "price * rate + 1"));
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    assert_eq!(result["classes"][0]["status"], "redefined", "{result}");
    let (frame, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "Item <obsolete>");
    for expression in [
        "price",
        "price = 77",
        "twice(price)",
        "java.util.Arrays.asList(1).stream().map(x -> x + price).count()",
    ] {
        let reply = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "repl"}),
        );
        assert_eq!(reply["success"], false, "{expression}: {reply}");
        let message = reply["message"].as_str().unwrap();
        assert!(message.contains("this.price"), "{expression}: {message}");
    }
    assert_eq!(client.evaluate(frame, "this.price"), "1");
    assert_eq!(client.evaluate(frame, "Item.rate"), "3");
    assert_eq!(client.evaluate(frame, "twice(4)"), "8");
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let reply = client.response(
        "setVariable",
        json!({
            "variablesReference": scopes["scopes"][0]["variablesReference"],
            "name": "price", "value": "9",
        }),
    );
    let message = reply["message"].as_str().unwrap();
    assert!(message.contains("obsolete"), "{message}");
    client.request("continue", json!({"threadId": thread}));
    client.wait_output("30:1");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn redefine_changed_classes() {
    let jdk = require_jdk!();
    let dir = temp_dir("hotswap");
    let source = dir.join("src/demo/Hot.java");
    write(&source, &hot_source(r#""old " + (n + 1)"#, ""));
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Hot",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 12}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (old, name, _, _) = client.top_frame(thread);
    assert_eq!(name, "demo.Hot.value");
    let scopes = client.request("scopes", json!({"frameId":old}));
    let reference = scopes["scopes"][0]["variablesReference"].as_i64().unwrap();
    // 断点在类加载时生效的事件已经发过了
    client.wait_event("breakpoint");

    // 只改方法体：替换成功，断点在新版本上继续命中
    std::thread::sleep(Duration::from_millis(50));
    write(&source, &hot_source(r#""new " + n"#, ""));
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    let classes = result["classes"].as_array().unwrap();
    assert_eq!(classes.len(), 1, "{result}");
    assert_eq!(classes[0]["name"], json!("demo.Hot"));
    assert_eq!(classes[0]["status"], json!("redefined"), "{result}");
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["verified"], json!(true), "{changed}");
    assert_eq!(changed["breakpoint"]["line"], json!(12), "{changed}");

    // 当前调用还在旧方法里。替换后重新展开它的栈和局部变量，再单步返回调用方。
    let stack = client.request("stackTrace", json!({"threadId": thread}));
    let top = &stack["stackFrames"][0];
    let locals = client.locals(top["id"].as_i64().unwrap());
    assert!(locals[0].1.contains("obsolete"), "{locals:?}");
    assert_eq!(client.variables(reference), locals);
    assert_eq!(client.locals(old), locals);
    assert_eq!(top["name"], "demo.Hot <obsolete>");
    assert_eq!(top["line"], 0);
    assert!(top.get("source").is_none());
    assert_eq!(stack["stackFrames"][1]["name"], "demo.Hot.main");
    client.request("stepOut", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    assert_eq!(client.top_frame(thread).1, "demo.Hot.main");

    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Hot.value", 12));
    let n: i64 = client.evaluate(frame, "n").parse().unwrap();
    assert!(n >= 1, "{n}");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_output(&format!("new {n}"));

    // 没有变化时什么也不做
    let result = client.request("redefineClasses", json!({}));
    assert_eq!(result["classes"], json!([]), "{result}");

    // 增加方法：JVM 拒绝，给出原因，会话继续
    std::thread::sleep(Duration::from_millis(50));
    write(
        &source,
        &hot_source(
            r#""newer " + n"#,
            "\n    static int extra() {\n        return 1;\n    }\n",
        ),
    );
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    let classes = result["classes"].as_array().unwrap();
    assert_eq!(classes.len(), 1, "{result}");
    assert_eq!(classes[0]["status"], json!("failed"), "{result}");
    let message = classes[0]["message"].as_str().unwrap();
    assert!(message.contains("A method was added"), "{message}");
    client.wait_output("Hot swap of demo.Hot failed");
    let threads = client.request("threads", json!({}));
    assert!(!threads["threads"].as_array().unwrap().is_empty());
    let before = client.output.len();
    client.wait_output(&format!("new {}", n + 20));
    assert!(
        !client.output[before..].contains("newer"),
        "{}",
        client.output
    );

    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const GREET_JAVA: &str = r#"package demo;

public class Greet {
    public static void main(String[] args) {
        int n = args.length;
        System.out.println("n=" + n);
    }



    // 这几行没有代码
}
"#;

/// 文本里有没有中文（汉字和全角标点）。
fn has_chinese(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
            || ('\u{3000}'..='\u{303f}').contains(&c)
            || ('\u{ff00}'..='\u{ffef}').contains(&c)
    })
}

/// 声明 `locale` 跑一次会话，返回适配器的几条文案：`[表达式的语法错误, 找不到的名字,
/// 没有代码的行上的断点, 不支持的请求]`，以及会话里收到的全部消息。
fn localized_messages(jdk: &Path, locale: &str) -> ([String; 4], Vec<Value>) {
    let dir = temp_dir(&format!("locale-{locale}"));
    let source = dir.join("src/demo/Greet.java");
    write(&source, GREET_JAVA);
    let out = dir.join("out");
    javac(jdk, &out, &[&source]);

    let mut client = Client::start_with_locale(Some(locale));
    let unsupported = client.response("bogusRequest", json!({}));
    assert_eq!(unsupported["success"], json!(false), "{unsupported}");
    let unsupported = unsupported["message"].as_str().unwrap().to_owned();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Greet",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(jdk),
        }),
    );
    client.wait_event("initialized");
    let breakpoints =
        json!({"source": {"path": source}, "breakpoints": [{"line": 5}, {"line": 10}]});
    client.request("setBreakpoints", breakpoints.clone());
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 5);

    // 类已经加载，第 10 行还是没有代码
    let set = client.request("setBreakpoints", breakpoints);
    assert_eq!(set["breakpoints"][0]["verified"], json!(true), "{set}");
    assert_eq!(set["breakpoints"][1]["verified"], json!(false), "{set}");
    let blank_line = set["breakpoints"][1]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    let syntax = evaluate_error(&mut client, frame, "args.wait(");
    let unknown = evaluate_error(&mut client, frame, "nothing");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("n=0"), "{}", client.output);
    let transcript = client.transcript.clone();
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    ([syntax, unknown, blank_line, unsupported], transcript)
}

#[test]
fn messages_follow_english_locale() {
    let jdk = require_jdk!();
    let ([syntax, unknown, blank_line, unsupported], transcript) = localized_messages(&jdk, "en");
    assert_eq!(
        syntax,
        "Syntax error in the expression: Expected an expression"
    );
    assert_eq!(unknown, "Cannot find name `nothing`");
    assert_eq!(
        blank_line,
        "The class is not loaded yet, or this line has no executable code"
    );
    assert_eq!(unsupported, "Unsupported request `bogusRequest`");
    for message in &transcript {
        assert!(!has_chinese(&message.to_string()), "{message}");
    }
}

#[test]
fn messages_follow_chinese_locale() {
    let jdk = require_jdk!();
    let ([syntax, unknown, blank_line, unsupported], _) = localized_messages(&jdk, "zh-CN");
    assert_eq!(syntax, "表达式有语法错误：此处应为表达式");
    assert_eq!(unknown, "找不到名字 `nothing`");
    assert_eq!(blank_line, "类还没有加载，或者这一行没有可执行的代码");
    assert_eq!(unsupported, "不支持的请求 `bogusRequest`");
}

const NARROWING_ASSIGNMENT_JAVA: &str = r#"package demo;
public class NarrowingAssignment {
    public static void main(String[] args) {
        byte b = 0;
        short s = 0;
        char c = 'a';
        int variable = 1;
        System.out.println("stop");
        System.out.println(b + ":" + s + ":" + c + ":" + variable);
    }
}
"#;

#[test]
fn set_variable_allows_in_range_integral_constant_expressions() {
    let jdk = require_jdk!();
    let dir = temp_dir("set-variable-constant-narrowing");
    let source = dir.join("src/demo/NarrowingAssignment.java");
    write(&source, NARROWING_ASSIGNMENT_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = NARROWING_ASSIGNMENT_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.NarrowingAssignment", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let reference = &scopes["scopes"][0]["variablesReference"];
    for (name, expression, expected) in [
        ("b", "1 + 2", "3"),
        ("s", "1000 + 2", "1002"),
        ("c", "65 + 1", "66"),
    ] {
        let response = client.response(
            "setVariable",
            json!({
                "variablesReference": reference, "name": name, "value": expression,
            }),
        );
        assert_eq!(
            response["success"],
            json!(true),
            "{name} = {expression}: {response}"
        );
        assert_eq!(client.evaluate(frame, &format!("(int) {name}")), expected);
    }
    for (name, expression) in [
        ("b", "128 + 0"),
        ("b", "variable + 1"),
        ("s", "1L + 2L"),
        ("c", "-1 + 0"),
    ] {
        let response = client.response(
            "setVariable",
            json!({
                "variablesReference": reference, "name": name, "value": expression,
            }),
        );
        assert_eq!(
            response["success"],
            json!(false),
            "{name} = {expression}: {response}"
        );
    }
    assert_eq!(client.evaluate(frame, "(int) b"), "3");
    assert_eq!(client.evaluate(frame, "(int) s"), "1002");
    assert_eq!(client.evaluate(frame, "(int) c"), "66");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const COMPLETE_JAVA: &str = r#"package demo;

import java.util.ArrayList;
import java.util.List;

public class Complete {
    static int calls = 0;
    private int count = 3;

    static class Box {
        String label = "box";
        Box self() { calls++; return this; }
    }

    Box box() { calls++; return new Box(); }

    public static void main(String[] args) {
        ArrayList<String> arrayList = new ArrayList<>();
        List<String> list = arrayList;
        Complete c = new Complete();
        Box box = new Box();
        list.add("a");
        System.out.println(list.size() + c.count + box.label);
        int later = 1;
        System.out.println("later=" + later);
    }
}
"#;

fn target<'a>(targets: &'a [Value], label: &str) -> &'a Value {
    targets
        .iter()
        .find(|t| t["label"] == label)
        .unwrap_or_else(|| panic!("没有补全项 {label}: {targets:#?}"))
}

fn has_target(targets: &[Value], label: &str) -> bool {
    targets.iter().any(|t| t["label"] == label)
}

#[test]
fn completions_in_debug_console() {
    let jdk = require_jdk!();
    let dir = temp_dir("completions");
    let source = dir.join("src/demo/Complete.java");
    write(&source, COMPLETE_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Complete",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 23}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 23);

    // 局部变量：只有当前行之前声明的
    let targets = client.complete(frame, "ar");
    let args = target(&targets, "args");
    assert_eq!(args["type"], json!("variable"));
    assert_eq!(args["detail"], json!("String[]"));
    let array_list = target(&targets, "arrayList");
    assert_eq!(array_list["type"], json!("variable"));
    assert_eq!(array_list["detail"], json!("ArrayList"));
    assert_eq!(targets[0]["label"], json!("args"), "{targets:#?}");
    let targets = client.complete(frame, "l");
    assert!(has_target(&targets, "list"), "{targets:#?}");
    assert!(!has_target(&targets, "later"), "{targets:#?}");
    // 静态字段、方法、import 的类型、成员类、java.lang 的类型、关键字
    let targets = client.complete(frame, "");
    assert_eq!(target(&targets, "calls")["type"], json!("field"));
    assert_eq!(target(&targets, "main")["type"], json!("method"));
    assert_eq!(
        target(&targets, "ArrayList")["detail"],
        json!("java.util.ArrayList")
    );
    assert_eq!(target(&targets, "Box")["type"], json!("class"));
    assert_eq!(target(&targets, "String")["type"], json!("class"));
    assert_eq!(target(&targets, "null")["type"], json!("keyword"));
    assert!(!has_target(&targets, "this"), "静态方法里没有 this");

    // 值的运行时类型的成员
    let targets = client.complete(frame, "list.");
    for method in ["add", "size", "isEmpty", "hashCode"] {
        assert_eq!(
            target(&targets, method)["type"],
            json!("method"),
            "{method}"
        );
    }
    assert_eq!(target(&targets, "size")["text"], json!("size()"));
    assert_eq!(target(&targets, "add")["text"], json!("add("));
    assert!(!has_target(&targets, "elementData"), "别的包的非公开字段");
    let targets = client.complete(frame, "args.");
    assert_eq!(target(&targets, "length")["detail"], json!("int"));
    let targets = client.complete(frame, "c.");
    assert_eq!(target(&targets, "count")["type"], json!("field"));
    assert_eq!(target(&targets, "box")["type"], json!("method"));
    let targets = client.complete(frame, "list.size() + c.co");
    assert_eq!(targets[0]["label"], json!("count"), "{targets:#?}");

    // 类型名：静态成员和成员类；包名：子包和类型
    let targets = client.complete(frame, "System.");
    assert_eq!(target(&targets, "out")["type"], json!("field"));
    assert_eq!(
        target(&targets, "currentTimeMillis")["type"],
        json!("method")
    );
    assert!(!has_target(&targets, "getClass"), "不列实例方法");
    let targets = client.complete(frame, "Complete.");
    assert!(has_target(&targets, "calls") && has_target(&targets, "Box"));
    let targets = client.complete(frame, "java.util.");
    assert_eq!(target(&targets, "ArrayList")["type"], json!("class"));
    assert_eq!(target(&targets, "concurrent")["type"], json!("module"));

    // 要调用方法才算得出来的接收者：用返回类型，不真的调用
    let targets = client.complete(frame, "c.box().");
    assert!(has_target(&targets, "label") && has_target(&targets, "self"));
    let targets = client.complete(frame, "c.box().self().la");
    assert_eq!(targets[0]["label"], json!("label"), "{targets:#?}");

    // 多行文本；不带 frameId 时用停下的线程
    let targets = client.complete_with(json!({
        "frameId": frame, "text": "1 +\nlist.si", "line": 2, "column": 8,
    }));
    assert!(has_target(&targets, "size"), "{targets:#?}");
    let targets = client.complete_with(json!({"text": "ar", "column": 3}));
    assert!(has_target(&targets, "args"), "{targets:#?}");

    // 目标 JVM 没有变化：还停在原处，方法没有被调用过
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 23);
    assert_eq!(client.evaluate(frame, "calls"), "0");
    assert_eq!(client.evaluate(frame, "list.size()"), "1");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    // 程序没有停下：空列表，不报错
    assert!(client.complete(frame, "ar").is_empty());
    assert!(client.output.contains("later=1"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const STEP_FILTER_TARGET_JAVA: &str = r#"package demo;

public class Target {
    public static int work(int x) {
        int doubled = x * 2;
        return doubled + 1;
    }
}
"#;

const STEP_FILTER_HELPER_JAVA: &str = r#"package demo.filtered;

import demo.Target;

public class Helper {
    public static int forward(int x) {
        return Target.work(x + 1);
    }

    public static int id(int x) {
        return x;
    }
}
"#;

const STEP_FILTER_MAIN_JAVA: &str = r#"package demo;

import demo.filtered.Helper;

public class StepFilterMain {
    public static void main(String[] args) {
        int a = Helper.forward(5);
        System.out.println("result=" + a);
    }
}
"#;

#[test]
fn step_filters_skip_matching_classes() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/StepFilterMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, STEP_FILTER_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    // 不带 stepFilters 时，步入会先停在 Helper.forward
    let run_launch = |filters: Option<Value>| -> (String, i64) {
        let mut launch_args = json!({
            "mainClass": "demo.StepFilterMain",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        });
        if let Some(filters) = filters {
            launch_args["stepFilters"] = filters;
        }
        let mut client = Client::start();
        client.request("launch", launch_args);
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        assert_eq!(client.top_frame(thread).1, "demo.StepFilterMain.main");
        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let (_, name, line, _) = client.top_frame(thread);
        client.request("continue", json!({"threadId": thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("result=13"), "{}", client.output);
        client.finish();
        (name, line)
    };

    assert_eq!(
        run_launch(None),
        ("demo.filtered.Helper.forward".to_owned(), 7)
    );
    assert_eq!(
        run_launch(Some(json!(["demo.filtered.*"]))),
        ("demo.Target.work".to_owned(), 5)
    );
    assert_eq!(
        run_launch(Some(json!(["demo.filtered.Helper"]))),
        ("demo.Target.work".to_owned(), 5)
    );

    // attach 时同样生效（测试前导 `*`）
    let mut child = Command::new(tool(&jdk, "java"))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("-cp")
        .arg(&out)
        .arg("demo.StepFilterMain")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let port: u16 = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("无法从 `{line}` 读出端口"));

    let mut client = Client::start();
    client.request(
        "attach",
        json!({
            "hostName": "127.0.0.1",
            "port": port,
            "projectRoot": dir,
            "stepFilters": ["*Helper"],
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Target.work", 5));
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(child.wait().unwrap().success());
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 以挂起方式启动等待调试器连接的 JVM，返回进程和它监听的端口。
fn spawn_suspended(jdk: &Path, out: &Path, main_class: &str) -> (std::process::Child, u16) {
    let mut child = Command::new(tool(jdk, "java"))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("-cp")
        .arg(out)
        .arg(main_class)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("无法从 `{line}` 读出端口"));
    (child, port)
}

/// 过滤的类里有条件不成立的断点或日志点、表达式调用了没被过滤的方法：求值时那个方法里的单步事件
/// 用掉了单步请求的计数，调用结束后要把单步重新装上，不能让这次步入丢掉、程序一直跑下去。
#[test]
fn step_filters_survive_conditions_that_call_methods() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters-eval");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/StepFilterMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, STEP_FILTER_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    let condition = json!({"line": 7, "condition": "demo.Target.work(0) < 0"});
    let logpoint = json!({"line": 7, "logMessage": "w={demo.Target.work(0)}"});
    for attach in [false, true] {
        for (breakpoint, skip_synthetics) in
            [(&condition, false), (&logpoint, false), (&condition, true)]
        {
            let case = format!("attach={attach} skipSynthetics={skip_synthetics} {breakpoint}");
            let mut client = Client::start();
            let child = if attach {
                let (child, port) = spawn_suspended(&jdk, &out, "demo.StepFilterMain");
                client.request(
                    "attach",
                    json!({
                        "hostName": "127.0.0.1",
                        "port": port,
                        "projectRoot": dir,
                        "stepFilters": ["demo.filtered.*"],
                        "skipSynthetics": skip_synthetics,
                    }),
                );
                Some(child)
            } else {
                client.request(
                    "launch",
                    json!({
                        "mainClass": "demo.StepFilterMain",
                        "projectRoot": dir,
                        "classPaths": [out],
                        "javaExec": java(&jdk),
                        "stepFilters": ["demo.filtered.*"],
                        "skipSynthetics": skip_synthetics,
                    }),
                );
                None
            };
            client.wait_event("initialized");
            client.request(
                "setBreakpoints",
                json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
            );
            client.request(
                "setBreakpoints",
                json!({"source": {"path": helper}, "breakpoints": [breakpoint]}),
            );
            client.request("configurationDone", json!({}));
            let thread = client.wait_stopped("breakpoint");
            // 起点取自客户端问到的调用栈；之后在监视里调用方法（线程恢复过一次）也不影响
            let (frame, ..) = client.top_frame(thread);
            client.request(
                "evaluate",
                json!({"expression": "demo.Target.work(0)", "frameId": frame}),
            );
            client.request("stepIn", json!({"threadId": thread}));
            let thread = client.wait_stopped("step");
            let (_, name, line, _) = client.top_frame(thread);
            assert_eq!((name.as_str(), line), ("demo.Target.work", 5), "{case}");
            client.request("continue", json!({"threadId": thread}));
            client.wait_event("terminated");
            if breakpoint.get("logMessage").is_some() {
                assert!(client.output.contains("w=1"), "{case}: {}", client.output);
            }
            match child {
                Some(mut child) => assert!(child.wait().unwrap().success(), "{case}"),
                None => assert!(
                    client.output.contains("result=13"),
                    "{case}: {}",
                    client.output
                ),
            }
            client.finish();
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

const STEP_FILTER_SAME_LINE_JAVA: &str = r#"package demo;

import demo.filtered.Helper;

public class SameLineMain {
    public static void main(String[] args) {
        int a = Helper.id(5) + Target.work(1);
        System.out.println("result=" + a);
    }
}
"#;

/// 同一行先调用过滤的类、再调用别的方法：求值用掉计数后重新安装的单步从过滤的方法里开始，
/// 返回这一行时不能多停一次，要直接进入后面的方法。
#[test]
fn step_filters_resume_past_the_starting_line() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters-same-line");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/SameLineMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, STEP_FILTER_SAME_LINE_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    for breakpoint in [
        json!({"line": 11, "condition": "demo.Target.work(0) < 0"}),
        json!({"line": 11, "logMessage": "w={demo.Target.work(0)}"}),
    ] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "demo.SameLineMain",
                "projectRoot": dir,
                "classPaths": [out],
                "javaExec": java(&jdk),
                "stepFilters": ["demo.filtered.*"],
            }),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
        );
        client.request(
            "setBreakpoints",
            json!({"source": {"path": helper}, "breakpoints": [breakpoint]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        client.top_frame(thread);
        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let (_, name, line, _) = client.top_frame(thread);
        assert_eq!(
            (name.as_str(), line),
            ("demo.Target.work", 5),
            "{breakpoint}"
        );
        client.request("continue", json!({"threadId": thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("result=8"), "{}", client.output);
        client.finish();
    }
    std::fs::remove_dir_all(&dir).ok();
}

const STEP_FILTER_RETRY_JAVA: &str = r#"package demo.filtered;

import demo.RetryMain;

public class Retry {
    public static int run(int i) {
        if (i == 0) {
            throw new IllegalStateException();
        }
        return 1;
    }

    public static int twice() {
        int calls = 0;
        for (int i = 0; i < 2; i++) {
            try {
                calls += RetryMain.work(i);
            } catch (IllegalStateException e) {
                calls += 10;
            }
        }
        return calls;
    }
}
"#;

const STEP_FILTER_RETRY_MAIN_JAVA: &str = r#"package demo;

import demo.filtered.Retry;

public class RetryMain {
    public static int work(int i) {
        return Retry.run(i);
    }

    public static void main(String[] args) {
        System.out.println("calls=" + Retry.twice());
    }
}
"#;

/// 发起单步的那次调用抛异常退出、同一个方法又被调用了一次：栈深、方法、行号都和起点一样，
/// 但这是新的调用，重新安装的单步要停在这里。
#[test]
fn step_filters_stop_when_the_starting_method_is_entered_again() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters-retry");
    let target = dir.join("src/demo/Target.java");
    let retry = dir.join("src/demo/filtered/Retry.java");
    let main = dir.join("src/demo/RetryMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&retry, STEP_FILTER_RETRY_JAVA);
    write(&main, STEP_FILTER_RETRY_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &retry, &main]);

    for breakpoint in [
        json!({"line": 7, "condition": "demo.Target.work(0) < 0"}),
        json!({"line": 7, "logMessage": "w={demo.Target.work(0)}"}),
    ] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "demo.RetryMain",
                "projectRoot": dir,
                "classPaths": [out],
                "javaExec": java(&jdk),
                "stepFilters": ["demo.filtered.*"],
            }),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
        );
        client.request(
            "setBreakpoints",
            json!({"source": {"path": retry}, "breakpoints": [breakpoint]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        let (frame, ..) = client.top_frame(thread);
        assert_eq!(client.evaluate(frame, "i"), "0");
        // 去掉这个断点，第二次调用只能靠单步停下
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": []}),
        );
        client.top_frame(thread);
        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let (frame, name, line, _) = client.top_frame(thread);
        assert_eq!(
            (name.as_str(), line),
            ("demo.RetryMain.work", 7),
            "{breakpoint}"
        );
        assert_eq!(client.evaluate(frame, "i"), "1", "{breakpoint}");
        client.request("continue", json!({"threadId": thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("calls=11"), "{}", client.output);
        client.finish();
    }
    std::fs::remove_dir_all(&dir).ok();
}

const VIRTUAL_STEP_MAIN_JAVA: &str = r#"package demo;

import demo.filtered.Helper;

public class VirtualStepMain {
    public static void main(String[] args) throws Exception {
        Thread thread = Thread.ofVirtual().start(VirtualStepMain::run);
        thread.join();
    }

    static void run() {
        int a = Helper.forward(5);
        System.out.println("result=" + a);
    }
}
"#;

/// JDK 的特性版本号（8、11、17、21 …）。
fn jdk_version(home: &Path) -> u32 {
    project_model::discover_jdk(Some(home)).map_or(0, |jdk| jdk.version)
}

/// 虚拟线程上的单步：正常的步入照常停在目标、调用栈读得出来；过滤的类里条件断点调用方法
/// 用掉了单步计数时，单步丢失，也不能再报一个读不到调用栈的停止（#250）。
#[test]
fn stepping_on_virtual_threads_stays_readable() {
    let jdk = require_jdk!();
    if jdk_version(&jdk) < 21 {
        eprintln!("JDK 不支持虚拟线程，跳过");
        return;
    }
    let dir = temp_dir("virtual-step");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/VirtualStepMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, VIRTUAL_STEP_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    // `condition`：过滤的类里那个断点的条件，None 时那里不断
    let run = |condition: Option<&str>| {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "demo.VirtualStepMain",
                "projectRoot": dir,
                "classPaths": [out],
                "javaExec": java(&jdk),
                "stepFilters": ["demo.filtered.*"],
            }),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 12}]}),
        );
        let helper_breakpoints = match condition {
            Some(condition) => json!([{"line": 7, "condition": condition}]),
            None => json!([]),
        };
        client.request(
            "setBreakpoints",
            json!({"source": {"path": helper}, "breakpoints": helper_breakpoints}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        client.request("stepIn", json!({"threadId": thread}));

        let mut stops = Vec::new();
        loop {
            let message = client.next();
            match message["event"].as_str() {
                Some("terminated") => break,
                Some("stopped") => {
                    let thread = message["body"]["threadId"].as_i64().unwrap();
                    // 读不到调用栈时就是 #250 的现象：带上全部消息，偶发失败时好定位
                    let stack = client.response("stackTrace", json!({"threadId": thread}));
                    assert_eq!(
                        stack["success"],
                        json!(true),
                        "condition: {condition:?}\n{:#?}",
                        client.transcript
                    );
                    let (_, name, line, _) = client.top_frame(thread);
                    stops.push((name, line));
                    client.request("continue", json!({"threadId": thread}));
                }
                _ => {}
            }
        }
        assert!(client.output.contains("result=13"), "{}", client.output);
        client.finish();
        stops
    };

    // 没有条件断点：步入停在没被过滤的 Target.work
    assert_eq!(run(None), vec![("demo.Target.work".to_owned(), 5)]);
    // 条件断点在过滤的类里、表达式调用了方法：虚拟线程上的单步会丢，可能不再停下，也可能停在
    // 一个能读栈的位置；关键是不能再报读不到调用栈的 stopped（top_frame 读失败会让测试失败）
    run(Some("demo.Target.work(0) < 0"));
    std::fs::remove_dir_all(&dir).ok();
}

const NUMERIC_ASSIGNMENT_JAVA: &str = r#"package demo;
public class NumericAssignments {
    public static void main(String[] args) {
        int i = 0; long l = 0L; byte b = 0; short s = 0;
        float f = 0.0f; double d = 0.0;
        System.out.println("stop");
        System.out.println(i + ":" + l + ":" + b + ":" + s + ":" + f + ":" + d);
    }
}
"#;

#[test]
fn set_variable_respects_explicit_numeric_literal_types_and_radix() {
    let jdk = require_jdk!();
    let dir = temp_dir("numeric-assignment-literal-types");
    let source = dir.join("src/demo/NumericAssignments.java");
    write(&source, NUMERIC_ASSIGNMENT_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = NUMERIC_ASSIGNMENT_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.NumericAssignments", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let reference = &scopes["scopes"][0]["variablesReference"];
    let mut mismatches = Vec::new();
    for (name, input, check, expected) in [
        ("d", "16777217f", "(long) d", "16777216"),
        ("l", "012L", "l", "10"),
        ("i", "010", "i", "8"),
        ("b", "017", "(int) b", "15"),
        ("s", "-020", "(int) s", "-16"),
        ("f", "16777217L", "(long) f", "16777216"),
        ("d", "1.25D", "d == 1.25", "true"),
        ("f", "1.5", "f == 1.5f", "true"),
        ("l", "-42L", "l", "-42"),
        ("i", "42", "i", "42"),
    ] {
        let response = client.response(
            "setVariable",
            json!({"variablesReference": reference, "name": name, "value": input}),
        );
        let accepted = response["success"] == json!(true);
        let value = client.evaluate(frame, check);
        if !accepted || value != expected {
            mismatches.push(format!(
                "{name} = {input}: accepted={accepted}, value={value}, expected={expected}"
            ));
        }
    }
    for (name, input) in [
        ("i", "1L"),
        ("i", "1f"),
        ("b", "1L"),
        ("f", "1d"),
        ("l", "1f"),
        ("l", "1LL"),
        ("d", "1ff"),
        ("i", "08"),
    ] {
        let before = client.evaluate(frame, name);
        let response = client.response(
            "setVariable",
            json!({"variablesReference": reference, "name": name, "value": input}),
        );
        let after = client.evaluate(frame, name);
        if response["success"] != json!(false) || before != after {
            mismatches.push(format!("{name} = {input}: expected rejection and unchanged value, response={response}, {before} -> {after}"));
        }
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

const BRIDGE_MAIN_JAVA: &str = r#"package demo;

public class BridgeMain {
    static class Base<T> {
        T apply(T value) {
            return value;
        }
    }

    static class Sub extends Base<String> {
        @Override
        String apply(String value) {
            String upper = value.toUpperCase();
            return upper;
        }
    }

    public static void main(String[] args) {
        Base<String> box = new Sub();
        String out = box.apply("hello");
        System.out.println("out=" + out);
    }
}
"#;

#[test]
fn skip_synthetics_controls_stepping_into_bridge_methods() {
    let jdk = require_jdk!();
    let dir = temp_dir("skip-synthetics");
    let source = dir.join("src/demo/BridgeMain.java");
    write(&source, BRIDGE_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let run = |skip_synthetics: Option<bool>| {
        let mut launch_args = json!({
            "mainClass": "demo.BridgeMain",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        });
        if let Some(flag) = skip_synthetics {
            launch_args["skipSynthetics"] = json!(flag);
        }
        let mut client = Client::start();
        client.request("launch", launch_args);
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": source}, "breakpoints": [{"line": 20}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        assert_eq!(client.top_frame(thread).1, "demo.BridgeMain.main");

        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let first_step = client.top_frame(thread);

        let after_step_out = if skip_synthetics == Some(true) {
            client.request("stepOut", json!({"threadId": thread}));
            let thread = client.wait_stopped("step");
            let frame = client.top_frame(thread);
            client.request("continue", json!({"threadId": thread}));
            frame
        } else {
            // 默认停在桥接方法上，再步入一次才进入真实重写的方法体
            client.request("stepIn", json!({"threadId": thread}));
            let thread = client.wait_stopped("step");
            let second_step = client.top_frame(thread);
            client.request("continue", json!({"threadId": thread}));
            second_step
        };

        client.wait_event("terminated");
        assert!(client.output.contains("out=HELLO"), "{}", client.output);
        client.finish();
        (
            (first_step.1, first_step.2),
            (after_step_out.1, after_step_out.2),
        )
    };

    // 默认（false）：先停在合成桥接方法（第 10 行），再步入才到真实方法体（第 13 行）
    let (first, second) = run(None);
    assert_eq!(
        (first.0.as_str(), first.1),
        ("demo.BridgeMain$Sub.apply", 10)
    );
    assert_eq!(
        (second.0.as_str(), second.1),
        ("demo.BridgeMain$Sub.apply", 13)
    );

    // skipSynthetics: true：一步跳过桥接方法直达第 13 行；步出也跳过桥接方法回到 main
    let (first, out_frame) = run(Some(true));
    assert_eq!(
        (first.0.as_str(), first.1),
        ("demo.BridgeMain$Sub.apply", 13)
    );
    assert_eq!(
        (out_frame.0.as_str(), out_frame.1),
        ("demo.BridgeMain.main", 20)
    );

    std::fs::remove_dir_all(&dir).ok();
}

const DECIMAL_FLOAT_JAVA: &str = r#"package demo;
public class DecimalFloat {
    public static void main(String[] args) {
        System.out.println("stop");
    }
}
"#;

#[test]
fn evaluate_decimal_float_literal_rounding_matches_java() {
    let jdk = require_jdk!();
    let dir = temp_dir("decimal-float-literal-rounding");
    let source = dir.join("src/demo/DecimalFloat.java");
    write(&source, DECIMAL_FLOAT_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = DECIMAL_FLOAT_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.DecimalFloat", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    for (literal, expected) in [
        ("0.0000000000000000000000000000007888609522407858383032497650065453138415190207967948966059580347397565718296432058257444171768827119559271132676059323785011656582355499267578125f", "226492417"),
        ("0.00000095367448693650658242401936552085714637222682468591095084065045739407651126384735107421875f", "897581057"),
        ("1.000000059604644775390651469779601696885595885078146238811314105987548828125f", "1065353217"),
        ("1.000000178813934326171848530220398303114404114921853761188685894012451171875f", "1065353217"),
        ("1267650675786093127411060178944.0f", "1904214017"),
        ("0.0f", "0"),
    ] {
        let expression = format!("Float.floatToRawIntBits({literal})");
        assert_eq!(client.evaluate(frame, &expression), expected, "{literal}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const LAMBDA_MAIN_JAVA: &str = r#"package demo;

import java.util.function.IntUnaryOperator;

public class LambdaMain {
    public static void main(String[] args) {
        IntUnaryOperator op = x -> {
            int a = x + 1;
            int b = a * 2;
            return b;
        };
        int result = op.applyAsInt(5);
        System.out.println("result=" + result);
    }
}
"#;

#[test]
fn skip_synthetics_steps_within_lambda_body_from_breakpoint() {
    let jdk = require_jdk!();
    let dir = temp_dir("skip-synthetics-lambda");
    let source = dir.join("src/demo/LambdaMain.java");
    write(&source, LAMBDA_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.LambdaMain",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
            "skipSynthetics": true,
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 8}]}),
    );
    client.request("configurationDone", json!({}));

    let thread = client.wait_stopped("breakpoint");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!(line, 8);
    assert!(name.starts_with("demo.LambdaMain.lambda$"), "{name}");

    // 单步起点已经在合成的 lambda 方法里：Next 必须停在 lambda 里的下一行
    client.request("next", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, next_name, next_line, _) = client.top_frame(thread);
    assert_eq!((next_name.as_str(), next_line), (name.as_str(), 9));

    client.request("next", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, third_name, third_line, _) = client.top_frame(thread);
    assert_eq!((third_name.as_str(), third_line), (name.as_str(), 10));

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("result=12"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn step_filters_reject_invalid_patterns() {
    let mut client = Client::start();
    for bad in ["a*b", "*a*", "", "**", "demo.**"] {
        let response = client.response(
            "launch",
            json!({
                "mainClass": "demo.Main",
                "stepFilters": [bad],
            }),
        );
        assert_eq!(response["success"], json!(false), "{bad}: {response}");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains("stepFilters") && message.contains(&format!("`{bad}`")),
            "{bad}: {message}"
        );

        let response = client.response(
            "attach",
            json!({
                "port": 5005,
                "stepFilters": [bad],
            }),
        );
        assert_eq!(response["success"], json!(false), "{bad}: {response}");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains("stepFilters") && message.contains(&format!("`{bad}`")),
            "{bad}: {message}"
        );
    }
    client.finish();
}

/// JDWP 包头长度：`length:u32 id:u32 flags:u8 commandSet:u8 command:u8`
const JDWP_HEADER_LEN: usize = 11;

/// 转发 JDWP 的本地代理：适配器连它，它连目标 JVM。可以扣住目标发来的复合事件包，
/// 由测试决定什么时候按顺序放行，用来复现“事件在 continue 之后才送到适配器”的时序。
struct JdwpProxy {
    reject_pins: Arc<AtomicBool>,
    port: u16,
    hold: Arc<AtomicBool>,
    /// 每扣住一个包发一条：是不是异常事件
    arrivals: Receiver<bool>,
    /// 放行全部扣住的包
    releases: Sender<()>,
    /// 适配器装上、还没有清掉的异常事件请求数
    exception_requests: Arc<AtomicI64>,
}

impl JdwpProxy {
    fn start(jvm_port: u16) -> JdwpProxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = Arc::new(AtomicBool::new(false));
        let (arrivals_tx, arrivals) = crossbeam_channel::unbounded();
        let (releases, releases_rx) = crossbeam_channel::unbounded();
        let hold_flag = Arc::clone(&hold);
        let reject_pins = Arc::new(AtomicBool::new(false));
        let reject = reject_pins.clone();
        let exception_requests = Arc::new(AtomicI64::new(0));
        let requests = Arc::clone(&exception_requests);
        std::thread::spawn(move || {
            let Ok((adapter, _)) = listener.accept() else {
                return;
            };
            let Ok(jvm) = TcpStream::connect(("127.0.0.1", jvm_port)) else {
                return;
            };
            let (Ok(adapter_read), Ok(jvm_write)) = (adapter.try_clone(), jvm.try_clone()) else {
                return;
            };
            // 适配器 → JVM 原样转发，顺便数异常事件请求
            std::thread::spawn(move || {
                let mut from = BufReader::new(adapter_read);
                let mut to = jvm_write;
                let mut handshake = [0u8; 14];
                if from.read_exact(&mut handshake).is_err() || to.write_all(&handshake).is_err() {
                    return;
                }
                while let Ok(packet) = read_jdwp_packet(&mut from) {
                    // 模拟 DisableCollection 到达前对象已被回收（INVALID_OBJECT）。
                    if packet[9..11] == [9, 7] && reject.load(Ordering::SeqCst) {
                        let mut reply = [0, 0, 0, 11, 0, 0, 0, 0, 0x80, 0, 20];
                        reply[4..8].copy_from_slice(&packet[4..8]);
                        if from.get_mut().write_all(&reply).is_err() {
                            return;
                        }
                        continue;
                    }
                    // EventRequest（命令集 15）的 Set（1）和 Clear（2），内容都以事件种类开头；异常是 4
                    match (packet[9], packet[10], packet.get(JDWP_HEADER_LEN)) {
                        (15, 1, Some(&4)) => requests.fetch_add(1, Ordering::SeqCst),
                        (15, 2, Some(&4)) => requests.fetch_sub(1, Ordering::SeqCst),
                        _ => 0,
                    };
                    if to.write_all(&packet).is_err() {
                        return;
                    }
                }
                let _ = to.shutdown(std::net::Shutdown::Write);
            });
            forward_events(jvm, adapter, hold_flag, arrivals_tx, releases_rx);
        });
        JdwpProxy {
            reject_pins,
            port,
            hold,
            arrivals,
            releases,
            exception_requests,
        }
    }

    fn hold(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    /// 等下一个被扣住的异常事件包。
    fn wait_exception(&self) {
        while let Ok(exception) = self.arrivals.recv_timeout(TIMEOUT) {
            if exception {
                return;
            }
        }
        panic!("没有等到被扣住的异常事件");
    }

    fn release_all(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.releases.send(()).unwrap();
    }
}

fn read_jdwp_packet(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut header = [0u8; JDWP_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(JDWP_HEADER_LEN..=64 * 1024 * 1024).contains(&len) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JDWP 包长度不对",
        ));
    }
    let mut packet = vec![0; len];
    packet[..JDWP_HEADER_LEN].copy_from_slice(&header);
    reader.read_exact(&mut packet[JDWP_HEADER_LEN..])?;
    Ok(packet)
}

/// 目标发来的复合事件（`Event.Composite`，命令集 64、命令 100）。
fn is_event_composite(packet: &[u8]) -> bool {
    packet[8] & 0x80 == 0 && packet[9] == 64 && packet[10] == 100
}

/// 复合事件里的第一个事件是异常。测试用的事件集每个只有一种事件。
fn is_exception_composite(packet: &[u8]) -> bool {
    // suspendPolicy u8、事件数 i32，然后是第一个事件的 kind
    packet.get(JDWP_HEADER_LEN + 5) == Some(&4)
}

fn forward_events(
    jvm: TcpStream,
    mut adapter: TcpStream,
    hold: Arc<AtomicBool>,
    arrivals: Sender<bool>,
    releases: Receiver<()>,
) {
    let mut reader = BufReader::new(jvm);
    // 握手不是 JDWP 包：原样转给适配器
    let mut handshake = [0u8; 14];
    if reader.read_exact(&mut handshake).is_err() || adapter.write_all(&handshake).is_err() {
        return;
    }
    let (packets_tx, packets) = crossbeam_channel::unbounded();
    std::thread::spawn(move || {
        while let Ok(packet) = read_jdwp_packet(&mut reader) {
            if packets_tx.send(packet).is_err() {
                break;
            }
        }
    });
    let mut held: VecDeque<Vec<u8>> = VecDeque::new();
    'forward: loop {
        crossbeam_channel::select! {
            recv(packets) -> packet => {
                let Ok(packet) = packet else { break 'forward };
                if is_event_composite(&packet) && (hold.load(Ordering::SeqCst) || !held.is_empty()) {
                    arrivals.send(is_exception_composite(&packet)).ok();
                    held.push_back(packet);
                } else if adapter.write_all(&packet).is_err() {
                    break 'forward;
                }
            }
            recv(releases) -> release => {
                if release.is_err() {
                    break 'forward;
                }
                while let Some(packet) = held.pop_front() {
                    if adapter.write_all(&packet).is_err() {
                        break 'forward;
                    }
                }
            }
        }
    }
    // JVM 那边的连接断了：让适配器也读到 EOF，否则它不知道目标已经退出
    let _ = adapter.shutdown(std::net::Shutdown::Both);
}

const FLOAT_STRING_JAVA: &str = r#"package demo;
public class FloatString {
    public static void main(String[] args) {
        System.out.println("stop");
    }
}
"#;

#[test]
fn evaluate_scientific_float_string_concatenation_matches_java() {
    let jdk = require_jdk!();
    let dir = temp_dir("scientific-float-strings");
    let source = dir.join("src/demo/FloatString.java");
    write(&source, FLOAT_STRING_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = FLOAT_STRING_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.FloatString", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    for (expression, expected) in [
        (r#""" + 1.4e-45f"#, r#""1.4E-45""#),
        (r#""" + 4.9e-324"#, r#""4.9E-324""#),
        (r#""" + -1.4e-45f"#, r#""-1.4E-45""#),
        (r#""" + 1e7f"#, r#""1.0E7""#),
        (r#""" + 1.5f"#, r#""1.5""#),
    ] {
        assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const EXCEPTION_FILTER_JAVA: &str = r#"package demo;

public class ExceptionFilter {
    static class NoiseException extends RuntimeException {
        NoiseException(String msg) { super(msg); }
    }

    static class CustomBaseException extends RuntimeException {
        CustomBaseException(String msg) { super(msg); }
    }

    static class CustomSubException extends CustomBaseException {
        CustomSubException(String msg) { super(msg); }
    }

    static class UnhandledTargetException extends RuntimeException {
        UnhandledTargetException(String msg) { super(msg); }
    }

    public static void main(String[] args) {
        try {
            throw new NoiseException("ignore-1");
        } catch (NoiseException ignored) {}

        try {
            throw new CustomSubException("caught-sub");
        } catch (CustomBaseException ignored) {}

        try {
            throw new CustomBaseException("after-replace");
        } catch (CustomBaseException ignored) {}

        try {
            throw new UnhandledTargetException("caught-target");
        } catch (UnhandledTargetException ignored) {}

        throw new UnhandledTargetException("uncaught-target");
    }
}
"#;

#[test]
fn exception_options_filter_by_class_and_defer_unloaded() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-options");
    let source = dir.join("src/demo/ExceptionFilter.java");
    write(&source, EXCEPTION_FILTER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    assert_eq!(client.caps["supportsExceptionOptions"], json!(true));

    client.request(
        "launch",
        json!({
            "mainClass": "demo.ExceptionFilter",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");

    // 类还没加载：通过 ClassPrepare 推迟装上，先报告 pending
    let set = client.request(
        "setExceptionBreakpoints",
        json!({
            "filters": [],
            "exceptionOptions": [
                {
                    "path": [{ "names": ["demo.ExceptionFilter$CustomBaseException"] }],
                    "breakMode": "always",
                }
            ],
        }),
    );
    let bps = set["breakpoints"].as_array().unwrap();
    assert_eq!(bps.len(), 1, "{set}");
    assert_eq!(bps[0]["verified"], json!(false), "{set}");
    assert_eq!(bps[0]["reason"], json!("pending"), "{set}");
    let base_bp_id = bps[0]["id"].as_i64().unwrap();
    client.request("configurationDone", json!({}));

    // NoiseException 被跳过；CustomBaseException 准备就绪后断点生效
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["id"], json!(base_bp_id), "{changed}");
    assert_eq!(changed["breakpoint"]["verified"], json!(true), "{changed}");

    // 子类 CustomSubException 被捕获抛出时按 breakMode=always 停下
    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(
        info["exceptionId"],
        json!("demo.ExceptionFilter$CustomSubException")
    );
    assert_eq!(info["description"], json!("caught-sub"));
    assert_eq!(info["breakMode"], json!("always"));

    // CustomBaseException 已经加载：再次设置立即 verified: true
    let already_loaded = client.request(
        "setExceptionBreakpoints",
        json!({
            "filters": [],
            "exceptionOptions": [
                {
                    "path": [{ "names": ["demo.ExceptionFilter$CustomBaseException"] }],
                    "breakMode": "always",
                }
            ],
        }),
    );
    assert_eq!(
        already_loaded["breakpoints"][0]["verified"],
        json!(true),
        "{already_loaded}"
    );

    // 替换掉先前的 exceptionOptions：清掉旧的 JDWP 请求，改成 CustomBaseException=never
    // 和 UnhandledTargetException=unhandled
    let replaced = client.request(
        "setExceptionBreakpoints",
        json!({
            "filters": [],
            "exceptionOptions": [
                {
                    "path": [{ "names": ["demo.ExceptionFilter$CustomBaseException"] }],
                    "breakMode": "never",
                },
                {
                    "path": [{ "names": ["demo.ExceptionFilter$UnhandledTargetException"] }],
                    "breakMode": "unhandled",
                },
            ],
        }),
    );
    let bps = replaced["breakpoints"].as_array().unwrap();
    assert_eq!(bps.len(), 2, "{replaced}");
    assert_eq!(bps[0]["verified"], json!(true), "{replaced}");
    assert_eq!(bps[1]["verified"], json!(false), "{replaced}");
    let target_bp_id = bps[1]["id"].as_i64().unwrap();

    client.request("continue", json!({"threadId": thread}));

    // after-replace（已替换）和 caught-target（unhandled 模式）都不停，只在 uncaught-target 停
    let changed = client.wait_event("breakpoint");
    assert_eq!(
        changed["breakpoint"]["id"],
        json!(target_bp_id),
        "{changed}"
    );
    assert_eq!(changed["breakpoint"]["verified"], json!(true), "{changed}");

    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(
        info["exceptionId"],
        json!("demo.ExceptionFilter$UnhandledTargetException")
    );
    assert_eq!(info["description"], json!("uncaught-target"));
    assert_eq!(info["breakMode"], json!("unhandled"));

    client.request("continue", json!({"threadId": thread}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(1));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const EXCEPTION_APP_JAVA: &str = r#"package demo.app;

import demo.app.inner.Service;
import demo.lib.Library;

public class ExceptionApp {
    static class Nested {
        static void fail() { throw new IllegalStateException("nested"); }
    }

    static void caught(Runnable body) {
        try {
            body.run();
        } catch (RuntimeException ignored) {}
    }

    static void round() throws Exception {
        caught(Library::fail);
        caught(() -> { throw new IllegalStateException("app"); });
        caught(Service::fail);
        caught(Nested::fail);
        Thread worker = new Thread(() -> { throw new IllegalStateException("uncaught"); });
        worker.setUncaughtExceptionHandler((thread, error) -> {});
        worker.start();
        worker.join();
    }

    public static void main(String[] args) throws Exception {
        round();
    }
}
"#;

/// 运行 `ExceptionApp`，返回每次停下的异常消息。
fn exception_app_stops(
    client: &mut Client,
    jdk: &Path,
    dir: &Path,
    out: &Path,
    options: Value,
) -> Vec<String> {
    client.request(
        "launch",
        json!({
            "mainClass": "demo.app.ExceptionApp",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setExceptionBreakpoints",
        json!({ "filters": [], "exceptionOptions": options }),
    );
    client.request("configurationDone", json!({}));
    let mut stops = Vec::new();
    loop {
        let event = client.wait_any_event(&["stopped", "terminated"]);
        if event["event"] == json!("terminated") {
            return stops;
        }
        let thread = event["body"]["threadId"].as_i64().unwrap();
        let info = client.request("exceptionInfo", json!({ "threadId": thread }));
        stops.push(info["description"].as_str().unwrap().to_owned());
        client.request("continue", json!({ "threadId": thread }));
    }
}

fn compile_exception_app(jdk: &Path, name: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(name);
    let app = dir.join("src/demo/app/ExceptionApp.java");
    let service = dir.join("src/demo/app/inner/Service.java");
    let library = dir.join("src/demo/lib/Library.java");
    write(&app, EXCEPTION_APP_JAVA);
    write(
        &service,
        "package demo.app.inner; public class Service { public static void fail() { throw new IllegalStateException(\"inner\"); } }",
    );
    write(
        &library,
        "package demo.lib; public class Library { public static void fail() { throw new IllegalStateException(\"lib\"); } }",
    );
    let out = dir.join("out");
    javac(jdk, &out, &[&app, &service, &library]);
    (dir, out)
}

#[test]
fn exception_options_filter_by_throwing_class() {
    let jdk = require_jdk!();
    let (dir, out) = compile_exception_app(&jdk, "exception-class-filters");
    let ise = json!([{ "names": ["java.lang.IllegalStateException"] }]);
    for (options, expected) in [
        // 没带新字段：全部停
        (
            json!([{ "path": ise, "breakMode": "always" }]),
            vec!["lib", "app", "inner", "nested", "uncaught"],
        ),
        // 重叠的模式同一次抛出只停一次
        (
            json!([{ "path": ise, "breakMode": "always", "classFilters": ["demo.app.*", "demo.app.inner.*"] }]),
            vec!["app", "inner", "nested", "uncaught"],
        ),
        // 所有异常
        (
            json!([{ "breakMode": "always", "classFilters": ["demo.app.*", "demo.app.inner.*"] }]),
            vec!["app", "inner", "nested", "uncaught"],
        ),
        // 完整类名不含嵌套类，嵌套类用 $
        (
            json!([{ "path": ise, "breakMode": "always", "classFilters": ["demo.app.ExceptionApp"] }]),
            vec!["app", "uncaught"],
        ),
        (
            json!([{ "path": ise, "breakMode": "always", "classFilters": ["demo.app.ExceptionApp$Nested", "*Library"] }]),
            vec!["lib", "nested"],
        ),
        (
            json!([{ "path": ise, "breakMode": "always", "classFilters": ["demo.*"], "classExclusionFilters": ["*.Service", "demo.lib.*"] }]),
            vec!["app", "nested", "uncaught"],
        ),
        (
            json!([{ "path": ise, "breakMode": "caught", "classFilters": ["demo.app.*"] }]),
            vec!["app", "inner", "nested"],
        ),
        // 同一个异常类另有没过滤的断点：照常停，每次抛出仍只停一次
        (
            json!([
                { "path": ise, "breakMode": "always", "classFilters": ["demo.app.*"] },
                { "path": ise, "breakMode": "always" },
            ]),
            vec!["lib", "app", "inner", "nested", "uncaught"],
        ),
    ] {
        let mut client = Client::start();
        assert_eq!(client.caps["supportsExtendedExceptionOptions"], json!(true));
        let stops = exception_app_stops(&mut client, &jdk, &dir, &out, options.clone());
        assert_eq!(stops, expected, "{options}");
        client.finish();
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn replaced_class_filters_leave_no_event_requests() {
    let jdk = require_jdk!();
    let (dir, out) = compile_exception_app(&jdk, "exception-class-filters-replace");
    let (mut child, port) = spawn_suspended(&jdk, &out, "demo.app.ExceptionApp");
    let proxy = JdwpProxy::start(port);
    let mut client = Client::start();
    client.request(
        "attach",
        json!({ "hostName": "127.0.0.1", "port": proxy.port, "projectRoot": dir }),
    );
    client.wait_event("initialized");
    let set = |client: &mut Client, options: Value| {
        client.request(
            "setExceptionBreakpoints",
            json!({ "filters": [], "exceptionOptions": options }),
        );
        proxy.exception_requests.load(Ordering::SeqCst)
    };
    let option = |mode: &str, include: &[&str]| {
        json!([{
            "path": [{ "names": ["java.lang.RuntimeException"] }],
            "breakMode": mode,
            "classFilters": include,
            "classExclusionFilters": ["demo.lib.*"],
        }])
    };
    // 异常类先加载好：设置断点时就装上请求
    set(&mut client, option("always", &["demo.app.*"]));
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("exception");
    for _ in 0..5 {
        assert_eq!(
            set(
                &mut client,
                option("always", &["demo.app.*", "demo.*", "*Service"])
            ),
            3
        );
        assert_eq!(
            set(&mut client, option("caught", &["demo.app.*", "demo.*"])),
            2
        );
        assert_eq!(set(&mut client, option("always", &[])), 1);
        assert_eq!(set(&mut client, option("never", &["demo.app.*"])), 0);
        // 无效的模式让请求失败，原来的设置不变
        assert_eq!(set(&mut client, option("always", &["demo.app.*"])), 1);
        let failed = client.response(
            "setExceptionBreakpoints",
            json!({ "filters": [], "exceptionOptions": option("always", &["demo.*.Service"]) }),
        );
        assert_eq!(failed["success"], json!(false), "{failed}");
        assert_eq!(proxy.exception_requests.load(Ordering::SeqCst), 1);
        assert_eq!(set(&mut client, json!([])), 0);
    }
    client.request("continue", json!({ "threadId": thread }));
    let event = client.wait_any_event(&["stopped", "terminated"]);
    assert_eq!(event["event"], json!("terminated"), "{event}");
    child.kill().ok();
    child.wait().ok();
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn resending_unchanged_exception_filters_keeps_stopping() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-filters-resend");
    let source = dir.join("src/demo/ExceptionFilter.java");
    write(&source, EXCEPTION_FILTER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.ExceptionFilter",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    client.request("configurationDone", json!({}));

    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("ignore-1"), "{info}");
    // 过滤器没变：留着原来的请求，之后照样停，而且只停一次
    let set = client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    assert_eq!(set["breakpoints"], json!([{ "verified": true }]), "{set}");
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("caught-sub"), "{info}");

    // 过滤器改了：换掉请求，之后不再停
    client.request("setExceptionBreakpoints", json!({ "filters": [] }));
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn changing_exception_filters_follows_the_new_filters() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-filters-change");
    let source = dir.join("src/demo/ExceptionFilter.java");
    write(&source, EXCEPTION_FILTER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.ExceptionFilter",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    client.request("configurationDone", json!({}));

    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("ignore-1"), "{info}");
    // 过滤器改了：换掉请求，被捕获的异常不再停，只停未捕获的那个
    let set = client.request(
        "setExceptionBreakpoints",
        json!({ "filters": ["uncaught"] }),
    );
    assert_eq!(set["breakpoints"], json!([{ "verified": true }]), "{set}");
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("uncaught-target"), "{info}");
    assert_eq!(info["breakMode"], json!("unhandled"), "{info}");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const EXCEPTION_RACE_JAVA: &str = r#"package demo;

public class ExceptionRace {
    static class First extends RuntimeException {
        First(String msg) { super(msg); }
    }

    static class Second extends RuntimeException {
        Second(String msg) { super(msg); }
    }

    public static void main(String[] args) {
        try {
            throw new First("first");
        } catch (First ignored) {}
        try {
            throw new Second("second");
        } catch (Second ignored) {}
        System.out.println("done");
    }
}
"#;

/// 换掉的异常请求已经发出的事件，在 `continue` 取消了它的挂起之后才送到适配器：线程这时可能
/// 被之后的异常 B 挂起，不能再把 A 按 B 的位置报出来（#180）。
#[test]
fn replaced_exception_event_does_not_stop_at_a_later_exception() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-race");
    let source = dir.join("src/demo/ExceptionRace.java");
    write(&source, EXCEPTION_RACE_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let (mut child, port) = spawn_suspended(&jdk, &out, "demo.ExceptionRace");
    let proxy = JdwpProxy::start(port);
    let mut client = Client::start();
    client.request(
        "attach",
        json!({
            "hostName": "127.0.0.1",
            "port": proxy.port,
            "projectRoot": dir,
        }),
    );
    client.wait_event("initialized");
    client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    proxy.hold();
    client.request("configurationDone", json!({}));

    // 第一个异常 A 的事件扣在代理里，还没有报给客户端
    proxy.wait_exception();
    // 换过滤器：A 的请求被换掉
    client.request(
        "setExceptionBreakpoints",
        json!({ "filters": ["caught", "uncaught"] }),
    );
    let threads = client.request("threads", json!({}));
    let thread = threads["threads"][0]["id"].as_i64().unwrap();
    // 继续运行：A 的挂起被这次恢复抵掉，之后抛出第二个异常 B，B 又挂起线程
    client.request("continue", json!({ "threadId": thread }));
    proxy.wait_exception();
    // 先放 A、再放 B
    proxy.release_all();

    // 只报 B：A 的挂起已经不在了
    let body = client.wait_event("stopped");
    assert_eq!(body["reason"], json!("exception"), "{body}");
    // 第一个 stopped 必须是 B 自己的：不能是 A 的事件带着 B 的位置
    assert!(
        body["description"]
            .as_str()
            .unwrap_or_default()
            .contains("Second"),
        "{body}"
    );
    let thread = body["threadId"].as_i64().unwrap();
    let info = client.request("exceptionInfo", json!({ "threadId": thread }));
    assert_eq!(info["description"], json!("second"), "{info}");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.ExceptionRace.main", 17));
    client.request("continue", json!({ "threadId": thread }));
    client.wait_event("terminated");
    child.kill().ok();
    child.wait().ok();
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const UTF16_LITERAL_JAVA: &str = r#"package demo;
public class LiteralUnits {
    public static void main(String[] args) {
        String text = "old";
        System.out.println("stop");
        System.out.println(text.length());
    }
}
"#;

#[test]
fn evaluate_and_set_java_utf16_literals() {
    let jdk = require_jdk!();
    let dir = temp_dir("java-utf16-literals");
    let source = dir.join("src/demo/LiteralUnits.java");
    write(&source, UTF16_LITERAL_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = UTF16_LITERAL_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.LiteralUnits", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let reference = &scopes["scopes"][0]["variablesReference"];
    let set = client.response(
        "setVariable",
        json!({
            "variablesReference": reference, "name": "text", "value": r#""\uD83D\uDE00""#,
        }),
    );
    assert_eq!(set["success"], json!(true), "{set}");
    assert_eq!(client.evaluate(frame, "text.length()"), "2");
    assert_eq!(client.evaluate(frame, "text.codePointAt(0)"), "128512");
    for (expression, expected) in [
        (r"(int) '\uD800'", "55296"),
        (r"(int) '\uDC00'", "56320"),
        (r#""\uD83D\uDE00".length()"#, "2"),
        (r#""\uD83D\uDE00".codePointAt(0)"#, "128512"),
    ] {
        assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
    }
    // The assignment shortcut must decode ordinary escapes the same way.
    for (input, expected) in [
        (r#""\141\n\u0041""#, [97, 10, 65]),
        (r#""\b\f\s""#, [8, 12, 32]),
        (r#""abc""#, [97, 98, 99]),
    ] {
        let set = client.response(
            "setVariable",
            json!({"variablesReference": reference, "name": "text", "value": input}),
        );
        assert_eq!(set["success"], json!(true), "{set}");
        assert_eq!(client.evaluate(frame, "text.length()"), "3");
        for (index, unit) in expected.into_iter().enumerate() {
            assert_eq!(
                client.evaluate(frame, &format!("(int) text.charAt({index})")),
                unit.to_string()
            );
        }
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const THREADS_JAVA: &str = r#"package demo;
public class Threads {
    static volatile int ticks;
    public static void main(String[] args) throws Exception {
        Thread worker = new Thread(() -> {
            while (true) {
                ticks++;
                System.out.println("tick " + ticks);
                try { Thread.sleep(20); } catch (InterruptedException e) { return; }
            }
        });
        worker.setDaemon(true);
        worker.start();
        int seen = ticks;
        int later = seen + 1;
        System.out.println("done " + later);
    }
}
"#;

impl Client {
    /// 等程序再输出 `count` 行 `tick`：别的线程在运行。
    fn wait_ticks(&mut self, count: usize) {
        let target = self.output.matches("tick ").count() + count;
        while self.output.matches("tick ").count() < target {
            let message = self.next();
            if message["event"] != "output" {
                self.backlog.push(message);
            }
        }
    }
}

#[test]
fn suspend_policy_thread_stops_only_the_hit_thread() {
    let jdk = require_jdk!();
    let dir = temp_dir("suspend-policy");
    let source = dir.join("src/demo/Threads.java");
    write(&source, THREADS_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Threads",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": 14, "suspendPolicy": "thread"},
            {"line": 16},
        ]}),
    );
    client.request("configurationDone", json!({}));

    // 只挂起命中的线程：worker 线程接着输出
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("breakpoint"));
    assert_eq!(stopped["allThreadsStopped"], json!(false), "{stopped}");
    let main = stopped["threadId"].as_i64().unwrap();
    let (frame, _, line, _) = client.top_frame(main);
    assert_eq!(line, 14);
    client.wait_ticks(3);
    assert_eq!(client.evaluate(frame, "args.length"), "0");

    // 从单独挂起的线程单步：停下时也只挂起它
    client.request("next", json!({"threadId": main}));
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("step"));
    assert_eq!(stopped["allThreadsStopped"], json!(false), "{stopped}");
    assert_eq!(client.top_frame(main).2, 15);
    client.wait_ticks(3);

    // 继续运行只恢复这个线程；默认策略的断点挂起全部线程
    let resumed = client.request("continue", json!({"threadId": main}));
    assert_eq!(resumed["allThreadsContinued"], json!(false));
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("breakpoint"));
    assert_eq!(stopped["allThreadsStopped"], json!(true), "{stopped}");
    assert_eq!(client.top_frame(main).2, 16);

    let resumed = client.request("continue", json!({"threadId": main}));
    assert_eq!(resumed["allThreadsContinued"], json!(true));
    client.wait_output("done ");
    client.wait_event("terminated");
    client.finish();
}

const FRAGMENT_JAVA: &str = r#"package demo;

import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

public class Main {
    static int calls = 0;
    static int field = 7;
    static Object[] slot = { new int[] {42}, new int[] {43} };
    static int[] row = {1, 2, 3};
    int own = 1;

    static int twice(int n) { return n * 2; }
    static int touch() { return ++calls; }
    static boolean yes() { calls++; return true; }
    static void nothing() { }
    static int boom() { throw new IllegalStateException("bad fragment"); }
    static int stubborn(long millis) {
        long end = System.nanoTime() + millis * 1_000_000L;
        while (true) {
            try {
                while (System.nanoTime() < end) { }
                return 37;
            } catch (RuntimeException e) { }
        }
    }
    static int spin() { int i = 0; while (true) { i++; } }
    static int first(Object array) { return ((int[]) array)[0]; }

    static void dropAndCollect() throws Exception {
        slot[0] = null;
        collect();
    }

    static int[] dropLast() throws Exception {
        slot[1] = null;
        collect();
        return new int[] {0};
    }

    static void dropRow() throws Exception {
        row = null;
        collect();
    }

    static void collect() throws Exception {
        WeakReference<Object> probe = new WeakReference<>(new Object());
        while (probe.get() != null) {
            System.gc();
            Thread.sleep(10);
        }
        System.gc();
    }

    public static void main(String[] args) {
        int count = 3;
        int[] nums = {1, 2, 3};
        List<Integer> list = new ArrayList<>(Arrays.asList(4, 5, 6));
        String text = "frame";
        Main self = new Main();
        System.out.println(count + nums.length); // breakpoint
        System.out.println("next line");
        System.out.println("last line");
    }
}

class Unused {
    static { Main.calls++; }
}

class Late {
    static int value = Main.twice(3) + 1;
}

class Later extends Late {
    static int value = Main.twice(3) + 1;
}
"#;

fn line_of(source: &str, text: &str) -> usize {
    1 + source.lines().position(|l| l.contains(text)).unwrap()
}

/// 启动 `FRAGMENT_JAVA`，停在断点那一行：`(客户端, 目录, 线程, 栈帧)`。
fn stopped_for_fragments(jdk: &Path, name: &str) -> (Client, PathBuf, i64, i64) {
    stopped_with(jdk, name, "all")
}

/// `suspend` 是断点的 `suspendPolicy`。
fn stopped_with(jdk: &Path, name: &str, suspend: &str) -> (Client, PathBuf, i64, i64) {
    let dir = temp_dir(name);
    let source = dir.join("src/demo/Main.java");
    write(&source, FRAGMENT_JAVA);
    let out = dir.join("out");
    javac(jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Main",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(jdk),
            "vmArgs": "-Xmx64m",
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(FRAGMENT_JAVA, "// breakpoint"), "suspendPolicy": suspend},
        ]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    (client, dir, thread, frame)
}

fn finish_fragments(mut client: Client, dir: &Path, thread: i64) {
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("last line"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn evaluate_fragments() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments");
    for (fragment, expected) in [
        ("int a = 1;\nif (a > 0) {\n    a++;\n}\na", "2"),
        ("int a = 1; a + 1", "2"),
        ("int a = 1; twice(a)", "2"),
        ("int s = 0; for (int n : nums) { s += n; } s", "6"),
        ("int i = 0; while (i < 3) { i++; } i", "3"),
        ("int a = 1; return a;", "1"),
        ("{}", "void"),
        ("{{}}", "void"),
        ("int s = 0; for (var v : list) { v++; s += v; } s", "18"),
        ("Object[] o = new String[] {\"a\"}; o.length", "1"),
        ("var a = (Object) \"s\"; a = 1; a", "1"),
        ("String s = null; s += 1; s", "\"null1\""),
        // 字符串拼接：左边先转换
        (
            "Object v = new StringBuilder(\"x\"); \
             v += ((StringBuilder) v).append(\"a\").toString(); v",
            "\"xxa\"",
        ),
        // 声明不初始化类，用到时才初始化
        (
            "Unused[] a = {}; a = new Unused[1]; Object o = (Unused) null; \
             boolean b = o instanceof Unused; var c = Unused.class; calls",
            "0",
        ),
        ("Late l = null; Late.value", "7"),
        ("Later l = null; 1", "1"),
        // 片段加载的类，之后的单个表达式也读得到初始化之后的值
        ("Later.value", "7"),
        ("Unused u = null; calls", "0"),
        ("Unused u = null; u = new Unused(); calls", "1"),
        ("if (count > 0) { twice(count); }", "6"),
        (
            "StringBuilder sb = new StringBuilder(); sb.append(count); sb.toString()",
            "\"3\"",
        ),
        // 结果：最后一条语句的值，没有值时和 void 方法一样
        ("int a = 1; a;", "1"),
        ("int a = 1; a // comment", "1"),
        ("twice(1); { twice(2); }", "4"),
        ("if (count < 0) { twice(count); } else twice(5);", "10"),
        ("int a = 1;", "void"),
        ("if (count < 0) { twice(count); }", "void"),
        ("return;", "void"),
        ("nothing();", "void"),
        ("for (int n : nums) { if (n == 2) return n * 10; } 0", "20"),
        // 作用域：遮蔽栈帧里的变量，离开块之后又看得到
        ("{ int count = 40; count++; } count", "3"),
        ("int count = 40; count += 2; count", "42"),
        ("int s = 0; for (int i = 0; i < 2; i++) { int t = i; s += t; } for (int i = 5; i < 6; i++) s += i; s", "6"),
        // 循环
        ("int s = 0; for (int i = 0, j = 10; i < j; i++, j--) s += j - i; s", "30"),
        ("int s = 0; for (int i = 0; ; i++) { if (i % 2 == 0) continue; if (i > 6) break; s += i; } s", "9"),
        ("int i = 9; do { i++; } while (i < 5); i", "10"),
        ("int i = 0; do { if (++i == 2) continue; if (i == 4) break; } while (i < 9); i", "4"),
        ("int s = 0; for (int n : list) s += n; s", "15"),
        ("long s = 0; for (final long n : nums) { s += n; } s", "6"),
        ("int c = 0; for (int i = 0; i < 3; i++) { for (int j = 0; j < 3; j++) { if (j == 1) break; c++; } } c", "3"),
        // 赋值的转换
        ("byte b = 5; b += 300; b", "49"),
        ("byte b = 127; b++; b", "-128"),
        ("char c = 'a'; c++; c", "'b'"),
        ("char c = 65; c", "'A'"),
        ("final int k = 5; byte b = k; b", "5"),
        ("short s = (short) 70000; s", "4464"),
        ("int i = 7; i /= 2; i", "3"),
        ("int i = 3; i *= 1.5; i", "4"),
        ("int i = 1; i <<= 33L; i", "2"),
        ("int i = -8; i >>>= 28; i", "15"),
        ("long l = Integer.MAX_VALUE; l += 1; l", "2147483648"),
        ("double d = 1; d / 2", "0.5"),
        ("float f = 1; f += 0.5; f", "1.5"),
        ("boolean b = true; b &= false; b", "false"),
        ("Integer i = 5; i++; i += 2; i", "8"),
        ("long l = list.get(0); l", "4"),
        ("String s = null; s += 1; s += 'x'; s", "\"null1x\""),
        ("Object o = 5; o instanceof Integer", "true"),
        ("Byte b = 5; b", "5"),
        ("byte[] b = {1, 2}; b[1]", "2"),
        ("int a[] = {4, 5}, n = 1; a[n]", "5"),
        ("int[][] m = {{1}, {2, 3}}; m[1][1]", "3"),
        ("var v = list.get(1); v + 1", "6"),
        (
            "java.util.Map<String, Integer> m = new java.util.HashMap<>(); m.put(\"k\", 5); int s = 0; \
             for (java.util.Map.Entry<String, Integer> e : m.entrySet()) { s += e.getValue() + e.getKey().length(); } s",
            "6",
        ),
        // 求值顺序和表达式的值
        ("int i = 5; i++ + ++i", "12"),
        ("int i = 5; i += i++; i", "10"),
        ("int a, b; a = b = 4; a + b", "8"),
        ("int i = 0; (i)++; i", "1"),
        ("int i = 0; boolean b = i > 0 && i++ > 0 || true; i", "0"),
        ("final int a; a = 3; a", "3"),
        // 自己的初始化表达式里可以给自己赋值
        ("int a = (a = 2) * 3; a", "6"),
    ] {
        assert_eq!(client.evaluate(frame, fragment), expected, "{fragment}");
    }

    // 栈帧里的变量、字段、数组都没有变
    assert_eq!(client.evaluate(frame, "count"), "3");
    assert_eq!(client.evaluate(frame, "nums[0]"), "1");
    // 片段的变量只在这一次求值里有效
    assert!(evaluate_error(&mut client, frame, "sb").contains("Cannot find name `sb`"));
    let field = client.request(
        "evaluate",
        json!({"expression": "int[] r = {1, 2}; r", "frameId": frame, "context": "repl"}),
    );
    let elements = client.variables(field["variablesReference"].as_i64().unwrap());
    assert_eq!(value_of(&elements, "[1]").1, "2");
    finish_fragments(client, &dir, thread);
}

/// 不支持的语法、给别的变量赋值：什么都不执行就拒绝，错误里指名是什么。
#[test]
fn unsupported_fragments_are_rejected_before_running() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_rejected");
    for (rest, expected) in [
        ("count = 1;", "Assignment to `count`"),
        ("count++;", "Assignment to `count`"),
        ("--count;", "Assignment to `count`"),
        ("count += 1;", "Assignment to `count`"),
        ("field = 1;", "Assignment to `field`"),
        ("Main.field = 1;", "Assignment to `Main.field`"),
        ("self.own++;", "Assignment to `self.own`"),
        ("nums[0] = 9;", "Assignment to `nums[0]`"),
        ("int[] a = {1}; a[0] = 9;", "Assignment to `a[0]`"),
        ("{ int a = 1; } a = 2;", "Assignment to `a`"),
        ("twice(count = 4);", "Assignment to `count`"),
        (
            "if (count > 9) { while (yes()) { count = 1; } }",
            "Assignment to `count`",
        ),
        ("final int k = 1; k++;", "final variable `k`"),
        ("for (final int n : nums) n++;", "final variable `n`"),
        ("Object o = new Object() { };", "anonymous classes"),
        ("switch (count) { case 3: touch(); }", "`switch`"),
        ("int x = switch (count) { default -> 1; };", "`switch`"),
        ("try { touch(); } finally { }", "`try`"),
        ("synchronized (list) { touch(); }", "`synchronized`"),
        ("throw new RuntimeException();", "`throw`"),
        ("assert yes();", "`assert`"),
        ("outer: while (true) { break outer; }", "labels"),
        ("while (true) { break outer; }", "labels"),
        ("class Local { }", "local type declarations"),
        ("record Pair(int a) { }", "local type declarations"),
        ("@interface Note { }", "local type declarations"),
        ("{ @interface Note { } }", "local type declarations"),
        ("int _ = 1;", "unnamed variables"),
        ("count + 1; count", "`count + 1` is not a statement"),
        ("while (yes()) count + 1;", "`count + 1` is not a statement"),
        ("for (count; yes(); ) { }", "`count` is not a statement"),
        ("if (list instanceof List l) touch();", "pattern variables"),
        ("self.new Inner();", "outer.new Inner()"),
        ("var a = 1, b = 2;", "`var`"),
        ("var count = count + 1;", "`var`"),
        ("break;", "`break` outside of a loop"),
        ("if (yes()) continue;", "`continue` outside of a loop"),
        ("if (yes()) int a = 1;", "declaration is not allowed here"),
        ("int a = 1; { int a = 2; }", "`a` is already declared"),
        (
            "for (int i = 0; i < 1; i++) { int i = 2; }",
            "`i` is already declared",
        ),
        ("var v;", "`var`"),
        ("int a = 99999999999;", "99999999999"),
        ("int a = ;", "Syntax error in the code fragment"),
        ("int a = 1", "Expected `;`"),
        ("} void other() { touch();", "Unexpected `}`"),
    ] {
        let fragment = format!("touch(); {rest}");
        let error = evaluate_error(&mut client, frame, &fragment);
        assert!(error.contains(expected), "{fragment}: {error}");
        assert_eq!(client.evaluate(frame, "calls"), "0", "{fragment}");
    }
    assert_eq!(client.evaluate(frame, "touch(); calls"), "1");
    finish_fragments(client, &dir, thread);
}

/// Legal partially sized arrays have a nonempty sized prefix and an
/// unallocated trailing suffix. Fragment preflight must match single
/// expression evaluation without weakening malformed-shape rejection.
#[test]
fn partially_sized_arrays_in_fragments() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "partial_array_fragments");
    for (fragment, expected) in [
        (
            "int[][] a = new int[2][]; a.length == 2 && a[0] == null && a[1] == null",
            "true",
        ),
        (
            "int[][][] a = new int[2][3][]; a.length == 2 && a[0].length == 3 && a[1][2] == null",
            "true",
        ),
        // Small recursive and multi-child reflection allocation paths.
        (
            "var a = new int[1][2][]; a[0].length == 2 && a[0][1] == null",
            "true",
        ),
        ("int[][][] a = new int[0][4][]; a.length", "0"),
        ("int[][][] a = new int[2][0][]; a[1].length", "0"),
        (
            "Unused[][][] a = new Unused[2][3][]; a[1].length == 3 && a[1][0] == null && calls == 0",
            "true",
        ),
        ("int[][] a = new int[][] {{1}, {2}}; a[1][0]", "2"),
        ("(new int[2][]).length", "2"),
    ] {
        assert_eq!(client.evaluate(frame, fragment), expected, "{fragment}");
    }
    assert_eq!(client.evaluate(frame, "calls"), "0");
    // Even if there is an earlier method call, malformed array shape must
    // be rejected during preflight before performing any side effect.
    for malformed in [
        "touch(); int[][] a = new int[][];",
        "touch(); int[][] a = new int[][touch()];",
        "touch(); int[][] a = new int[touch()][] {{1}};",
    ] {
        let error = evaluate_error(&mut client, frame, malformed);
        assert!(!error.is_empty(), "{malformed}");
        assert_eq!(client.evaluate(frame, "calls"), "0", "{malformed}");
    }
    let error = evaluate_error(
        &mut client,
        frame,
        "int[][][] a = new int[-1][touch()][]; touch();",
    );
    assert!(error.contains("NegativeArraySizeException"), "{error}");
    assert_eq!(client.evaluate(frame, "calls"), "1");
    let error = evaluate_error(
        &mut client,
        frame,
        "int[][][] a = new int[-1][boom()][]; touch();",
    );
    assert!(error.contains("IllegalStateException"), "{error}");
    assert_eq!(client.evaluate(frame, "calls"), "1");
    assert_eq!(
        client.evaluate(
            frame,
            "int[][][] a = new int[touch()][touch()][]; a[0].length"
        ),
        "3"
    );
    assert_eq!(client.evaluate(frame, "calls"), "3");
    finish_fragments(client, &dir, thread);
}

/// 执行到一半出错就停下：后面的语句不执行，之前调用的方法不撤销，会话照常。
#[test]
fn negative_array_dimensions_still_evaluate_later_expressions() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "array_dimension_order");
    let before: i32 = client.evaluate(frame, "calls").parse().unwrap();
    let error = evaluate_error(&mut client, frame, "new int[-1][touch()]");
    assert!(error.contains("NegativeArraySizeException"), "{error}");
    assert_eq!(client.evaluate(frame, "calls"), (before + 1).to_string());
    let error = evaluate_error(&mut client, frame, "new int[-1][boom()]");
    assert!(
        error.contains("IllegalStateException") && error.contains("bad fragment"),
        "{error}"
    );
    assert_eq!(client.evaluate(frame, "calls"), (before + 1).to_string());

    let error = evaluate_error(&mut client, frame, "new int[touch()][-1][touch()]");
    assert!(error.contains("NegativeArraySizeException"), "{error}");
    assert_eq!(client.evaluate(frame, "calls"), (before + 3).to_string());
    assert_eq!(client.evaluate(frame, "(new int[0][touch()]).length"), "0");
    assert_eq!(client.evaluate(frame, "calls"), (before + 4).to_string());
    finish_fragments(client, &dir, thread);
}

#[test]
fn failing_fragments_stop_and_report() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_failing");
    for (rest, expected) in [
        ("boom(); touch();", "IllegalStateException: bad fragment"),
        ("for (int n : nums) { boom(); } touch();", "bad fragment"),
        ("int a = 1 / 0; touch();", "ArithmeticException"),
        (
            "int count; count++; touch();",
            "`count` might not have been initialized",
        ),
        (
            "int count = count + 1; touch();",
            "`count` might not have been initialized",
        ),
        (
            "final int a; a = 1; a = touch();",
            "`a` might already have been assigned",
        ),
        ("Integer i = null; i += touch();", "NullPointerException"),
        ("Boolean b = null; b &= yes();", "NullPointerException"),
        (
            "int i = 1; Integer n = null; i += n; touch();",
            "NullPointerException",
        ),
        ("Integer i = null; i++; touch();", "NullPointerException"),
        ("Boolean b = null; if (b) touch();", "NullPointerException"),
        (
            "byte b = count; touch();",
            "int cannot be converted to byte",
        ),
        ("byte b = 128; touch();", "int cannot be converted to byte"),
        ("int i = 1.0; touch();", "double cannot be converted to int"),
        (
            "float f = 1.0; touch();",
            "double cannot be converted to float",
        ),
        ("int i = 1L; touch();", "long cannot be converted to int"),
        (
            "Long l = 1; touch();",
            "int cannot be converted to java.lang.Long",
        ),
        (
            "Byte b = 1; b += 1; touch();",
            "int cannot be converted to java.lang.Byte",
        ),
        ("int i = null; touch();", "NullPointerException"),
        ("int i = nothing(); touch();", "void method"),
        (
            "String s = list; touch();",
            "java.util.ArrayList cannot be converted to java.lang.String",
        ),
        (
            "int i = \"1\"; touch();",
            "java.lang.String cannot be converted to int",
        ),
        (
            "int[] a = {1.5}; touch();",
            "double cannot be converted to int",
        ),
        ("boolean b = true; b++; touch();", "`++`"),
        ("if (count) { } touch();", "not a boolean"),
        (
            "for (int n : count) { } touch();",
            "neither an array nor an Iterable",
        ),
        (
            "int[] a = null; for (int n : a) { } touch();",
            "NullPointerException",
        ),
    ] {
        let before: i32 = client.evaluate(frame, "calls").parse().unwrap();
        let fragment = format!("touch(); {rest}");
        let error = evaluate_error(&mut client, frame, &fragment);
        assert!(error.contains(expected), "{fragment}: {error}");
        let after: i32 = client.evaluate(frame, "calls").parse().unwrap();
        assert_eq!(after, before + 1, "{fragment}");
    }
    finish_fragments(client, &dir, thread);
}

/// 片段用完的对象可以回收，断点挂起全部线程时也一样；结果和之前的结果还能展开。
#[test]
fn fragments_release_their_objects() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_memory");
    let result = |client: &mut Client, fragment: &str| {
        client.request(
            "evaluate",
            json!({"expression": fragment, "frameId": frame}),
        )["variablesReference"]
            .clone()
    };
    let before = result(&mut client, "new int[] {7}");
    for (fragment, expected) in [
        (
            "byte[] b = null; for (int i = 0; i < 12; i++) { b = new byte[8 << 20]; } b.length",
            "8388608",
        ),
        (
            "int n = 0; for (; n < 96; n += new byte[8 << 20].length >> 20) ; n",
            "96",
        ),
    ] {
        assert_eq!(client.evaluate(frame, fragment), expected, "{fragment}");
    }
    for _ in 0..15 {
        let fragment = "byte[] b = new byte[8 << 20]; return 1;";
        assert_eq!(client.evaluate(frame, fragment), "1");
        let error = evaluate_error(&mut client, frame, "byte[] b = new byte[8 << 20]; 1 / 0");
        assert!(error.contains("ArithmeticException"), "{error}");
    }
    let after = result(&mut client, "int[] a = {8}; a");
    for (reference, expected) in [(before, "7"), (after, "8")] {
        let variables = client.request("variables", json!({"variablesReference": reference}));
        assert_eq!(variables["variables"][0]["value"], json!(expected));
    }
    finish_fragments(client, &dir, thread);
}

/// 只由片段的变量引用着的对象，在之后的方法调用里不会被回收。断点只挂起一个线程：
/// 挂起全部线程时，JDK 16 起的 JDWP 自己就不回收调试器见过的对象。
#[test]
fn fragment_locals_survive_garbage_collection() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_with(&jdk, "fragments_gc", "thread");
    // 不再用到的对象可以回收，循环不会占满内存
    assert_eq!(
        client.evaluate(
            frame,
            "Object a = new int[1]; WeakReference w = new WeakReference(a); a = null; collect(); \
             w.get() == null"
        ),
        "true"
    );
    // 正在遍历的数组也一样
    assert_eq!(
        client.evaluate(
            frame,
            "int s = 0; for (int n : row) { dropRow(); s += n; } s"
        ),
        "6"
    );
    assert_eq!(
        client.evaluate(
            frame,
            "Object kept = slot[0]; dropAndCollect(); first(kept)"
        ),
        "42"
    );
    assert_eq!(client.evaluate(frame, "slot[0] == null"), "true");
    // 还没放进数组的元素也一样
    assert_eq!(
        client.evaluate(frame, "Object[] a = {slot[1], dropLast()}; first(a[0])"),
        "43"
    );
    assert_eq!(
        client.evaluate(
            frame,
            "String s = \"a\" + count; int[] a = {7}; StringBuilder sb = new StringBuilder(s); \
             dropAndCollect(); sb.append(s).append(first(a)); sb.toString()"
        ),
        "\"a3a37\""
    );
    finish_fragments(client, &dir, thread);
}

/// 整个片段共用一个时限；超时之后会话照常求值、单步、继续运行。
#[test]
fn fragments_have_one_time_limit() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_time");
    for fragment in [
        // 本地方法打断不了，会自己返回：中止用的异常不能留到程序继续运行时才抛出。
        // 放在最先：求值途中发生过别的事件，JDWP 就不再推迟异常；而且打断会留下中断状态，
        // 之后的 `sleep` 会马上抛出异常，所以后面都用不受中断影响的 `stubborn`
        "while (true) { Thread.sleep(700); }",
        // 时限过了才返回，不能当作成功
        "return stubborn(5500);",
        // 最后一条语句里的时间也算
        "int a = 1, b = stubborn(4900), c = stubborn(200);",
        "while (true) {}",
        "for (;;) ;",
        "do { } while (true);",
        "int i = 0; while (true) { i++; }",
        // 每次调用都没有超时，加起来超时
        "for (int i = 0; i < 100; i++) { stubborn(400); }",
    ] {
        let start = Instant::now();
        let error = evaluate_error(&mut client, frame, fragment);
        assert!(
            error.contains("The code fragment timed out"),
            "{fragment}: {error}"
        );
        let elapsed = start.elapsed();
        assert!(
            (Duration::from_secs(4)..Duration::from_secs(9)).contains(&elapsed),
            "{fragment}: {elapsed:?}"
        );
        assert_eq!(client.evaluate(frame, "twice(count)"), "6", "{fragment}");
    }

    client.request("next", json!({"threadId": thread}));
    assert_eq!(client.wait_stopped("step"), thread);
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line as usize, line_of(FRAGMENT_JAVA, "next line"));
    assert_eq!(client.evaluate(frame, "int a = 1; twice(a)"), "2");

    // 时限到的时候正在调用方法：打断它
    let start = Instant::now();
    let error = evaluate_error(&mut client, frame, "stubborn(4500); spin(); touch();");
    assert!(error.contains("The code fragment timed out"), "{error}");
    // 从片段开始算的 5 秒，不是从 `spin()` 开始
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(9), "{elapsed:?}");
    let (frame, ..) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "calls"), "0");
    client.request("next", json!({"threadId": thread}));
    assert_eq!(client.wait_stopped("step"), thread);
    finish_fragments(client, &dir, thread);
}

/// 等没能打断的调用返回：在那之前线程还在运行，不能求值。
fn wait_until_evaluated(client: &mut Client, frame: i64, expression: &str, expected: &str) {
    let start = Instant::now();
    loop {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "repl"}),
        );
        if response["success"] == json!(true) {
            assert_eq!(response["body"]["result"], json!(expected));
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{response}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 没能打断的调用后来返回了：又能求值和单步，中止用的异常也不会抛进程序。
#[test]
fn session_recovers_when_an_unabortable_call_returns() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_stuck");
    let error = evaluate_error(&mut client, frame, "int a = 1; stubborn(12000);");
    assert!(error.contains("could not be aborted"), "{error}");
    wait_until_evaluated(&mut client, frame, "int a = 1; twice(a)", "2");
    client.request("next", json!({"threadId": thread}));
    assert_eq!(client.wait_stopped("step"), thread);
    finish_fragments(client, &dir, thread);
}

/// 两个线程上的调用都没能打断：各自返回之后都要收尾，中止用的异常不会抛进程序。
#[test]
fn calls_stuck_on_two_threads_are_both_cleaned_up() {
    let jdk = require_jdk!();
    let dir = temp_dir("fragments_two_threads");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;

public class Main {
    static void pause(int millis) throws Exception { Thread.sleep(millis); }

    static void work() {
        int count = 3;
        System.out.println("done " + count); // breakpoint
    }

    public static void main(String[] args) throws Exception {
        Thread child = new Thread(Main::work);
        child.start();
        work();
        // 打断求值会留下中断状态，不清除的话 `join` 会抛出异常
        Thread.interrupted();
        child.join();
        System.out.println("last line");
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(text, "// breakpoint"), "suspendPolicy": "thread"},
        ]}),
    );
    client.request("configurationDone", json!({}));
    let threads = [
        client.wait_stopped("breakpoint"),
        client.wait_stopped("breakpoint"),
    ];
    // 中止用的异常不是程序抛出的，异常断点不停在它上面
    client.request(
        "setExceptionBreakpoints",
        json!({"filters": ["caught", "uncaught"]}),
    );
    let frames = threads.map(|thread| client.top_frame(thread).0);
    for frame in frames {
        let error = evaluate_error(&mut client, frame, "pause(9500);");
        assert!(error.contains("timed out"), "{error}");
    }
    for frame in frames {
        wait_until_evaluated(&mut client, frame, "Math.abs(count)", "3");
    }
    for thread in threads {
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    assert!(client.output.contains("last line"), "{}", client.output);
    let stops = client.transcript.iter().filter(|m| m["event"] == "stopped");
    assert_eq!(stops.count(), 2, "{:#?}", client.transcript);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 单个表达式、悬停、条件断点和修改变量都不当作片段；日志断点的 `{表达式}` 例外，赋值也允许。
#[test]
fn only_evaluate_requests_run_fragments() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_scope");
    // 单个表达式的结果和报错都和以前一样
    for (expression, expected) in [
        (
            "count = 1",
            "Assignment is not supported (change variables in the Variables view)",
        ),
        ("count++", "Increment and decrement are not supported"),
        ("() -> 1", "Compilation failed: "),
        (
            "switch (count) { default -> 1; }",
            "Switch expressions are not supported",
        ),
        ("count +", "Syntax error in the expression: "),
        ("twice(count", "Syntax error in the expression: "),
        ("count nums", "Syntax error in the expression: "),
        ("count // comment", ""),
        ("", "The expression is empty"),
    ] {
        let error = evaluate_error(&mut client, frame, expression);
        assert!(error.starts_with(expected), "{expression}: {error}");
    }
    assert_eq!(client.evaluate(frame, "list instanceof List l"), "true");
    // 单个表达式的时限仍然是一次调用的
    let error = evaluate_error(&mut client, frame, "spin()");
    assert!(error.contains("The method call timed out"), "{error}");
    assert!(error.contains("was aborted"), "{error}");
    let (frame, ..) = client.top_frame(thread);

    let fragment = "int a = 1; a + 1";
    let hover = client.response(
        "evaluate",
        json!({"expression": fragment, "frameId": frame, "context": "hover"}),
    );
    let message = hover["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Syntax error in the expression: "),
        "{hover}"
    );
    // 片段只加载、没有初始化的类：悬停不能初始化它，也不显示字段的默认值
    let hover_late = json!({"expression": "Late.value", "frameId": frame, "context": "hover"});
    assert_eq!(client.evaluate(frame, "Late l = null; 1"), "1");
    let hover = client.response("evaluate", hover_late.clone());
    assert_eq!(
        hover["message"],
        json!("The class is not initialized yet"),
        "{hover}"
    );
    assert_eq!(client.evaluate(frame, "Late.value"), "7");
    let hover = client.request("evaluate", hover_late);
    assert_eq!(hover["result"], json!("7"));
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let set = client.response(
        "setVariable",
        json!({
            "variablesReference": scopes["scopes"][0]["variablesReference"],
            "name": "count",
            "value": fragment,
        }),
    );
    assert_eq!(set["success"], json!(false), "{set}");

    let source = dir.join("src/demo/Main.java");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(FRAGMENT_JAVA, "next line"), "logMessage": "log {int a = 1; a + 1}"},
            {"line": line_of(FRAGMENT_JAVA, "last line"), "condition": "int a = 1; a > 0"},
        ]}),
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_output("log <Syntax error in the expression: ");
    client.wait_output("Failed to evaluate the breakpoint condition");
    let thread = client.wait_stopped("breakpoint");
    finish_fragments(client, &dir, thread);
}

/// 多个日志断点的改值表达式（IDEA 的 Evaluate and log）每个都要生效（openidea#14108）。
#[test]
fn logpoint_assignments_all_apply() {
    let jdk = require_jdk!();
    let dir = temp_dir("logpoint-assign");
    let source = dir.join("src/demo/Main.java");
    write(&source, FRAGMENT_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Main",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(FRAGMENT_JAVA, "// breakpoint"), "logMessage": "{field = 9} first={field}"},
            {"line": line_of(FRAGMENT_JAVA, "next line"), "logMessage": "{count = 5} second={count}"},
            {"line": line_of(FRAGMENT_JAVA, "last line"), "logMessage": "{slot[0][0] = 7} third={slot[0][0]}"},
        ]}),
    );
    client.request("configurationDone", json!({}));
    // 日志断点不停：程序跑完，三个改值表达式各输出一次
    client.wait_output("9 first=9");
    client.wait_output("5 second=5");
    client.wait_output("7 third=7");
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 日志断点里的赋值：目标只求值一次、先于右边求值，装箱和常量收窄与 Java 一样，
/// 同名字段写的是代码里看得见的那个，final 字段不能写。
// Class preparation for a static assignment is passive. The RHS executes
// (and converts) before the declaring class is initialized by the write.
#[test]
fn logpoint_static_assignment_initializes_declaring_class_after_rhs() {
    let jdk = require_jdk!();
    let dir = temp_dir("static-assignment-init-order");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace="";
    static int rhs(){trace+="R";return 7;}
    static int boom(){trace+="B";throw new IllegalStateException();}
    static int init(String s){trace+=s;return 1;}
    static int broken(){trace+="X";throw new IllegalStateException();}
    static class Late { static int value=init("L"); }
    static class FinalLate { static final int value=init("F"); }
    static class Never { static int value=init("N"); }
    static class Broken { static int value=broken(); }
    static class Base { static int value=init("A"); }
    static class Sub extends Base { static int other=init("S"); }
    static class Prepared { static int value=init("P"); }
    static class Narrow { static byte value=(byte)init("Q"); }
    static Sub absent=null;
    public static void main(String[] args){
        Prepared.class.getDeclaredFields();
        Sub.class.getDeclaredFields();
        trace="";
        System.out.println("case lazy"); // lazy
        System.out.println("lazy="+trace+":"+Late.value);
        trace="";
        System.out.println("case final"); // final
        System.out.println("final="+trace);
        trace="";
        System.out.println("case failing RHS"); // rhs-boom
        System.out.println("rhs-boom="+trace);
        trace="";
        System.out.println("case initializer failure"); // init-boom
        System.out.println("init-boom="+trace);
        trace="";
        System.out.println("case inherited static"); // inherited
        System.out.println("inherited="+trace+":"+Base.value);
        trace="";
        System.out.println("case previously loaded class"); // prepared
        System.out.println("prepared="+trace+":"+Prepared.value);
        trace="";
        System.out.println("case conversion failure"); // conversion
        System.out.println("conversion="+trace);
        trace="";
        System.out.println("case constant narrowing"); // narrow
        System.out.println("narrow="+trace+":"+Narrow.value);
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    let cases = [
        ("// lazy", "{Late.value = rhs()}"),
        ("// final", "{FinalLate.value = rhs()}"),
        ("// rhs-boom", "{Never.value = boom()}"),
        ("// init-boom", "{Broken.value = rhs()}"),
        ("// inherited", "{absent.value = rhs()}"),
        ("// prepared", "{Prepared.value = rhs()}"),
        ("// conversion", "{Narrow.value = rhs()}"),
        ("// narrow", "{Narrow.value = 1 + 2}"),
    ];
    let breakpoints: Vec<_> = cases
        .into_iter()
        .map(|(marker, message)| json!({"line":line_of(text,marker),"logMessage":message}))
        .collect();
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":breakpoints}),
    );
    client.request("configurationDone", json!({}));
    client.wait_event("terminated");
    let output = client.output.replace("\r\n", "\n");
    for expected in [
        "lazy=RL:7\n",
        "final=\n",
        "rhs-boom=B\n",
        "init-boom=RX\n",
        "inherited=RA:7\n",
        "prepared=RP:7\n",
        "conversion=R\n",
        "narrow=Q:3\n",
        "Cannot assign a value to the final field `value`",
        "IllegalStateException",
        "ExceptionInInitializerError",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// A logpoint's simple super-field assignment selects the lexical superclass,
/// not a field hidden by the current or runtime class.
#[test]
fn logpoint_super_field_assignments() {
    let jdk = require_jdk!();
    let dir = temp_dir("logpoint-super-fields");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
interface Marker { int ambiguous = 90; int interfaceOnly = 91; int lazy = Main.touch(); }
class Grand extends foreign.Root {
    public int inherited = 11;
    public int ambiguous = 12;
}
class Base<T> extends Grand implements Marker {
    public int hidden = 21;
    public static int stat = 22;
    int pkg = 23;
    protected byte small = 24;
    private int secret = 25;
    public final int fixed = 26;
    public String label = "before";
    public static Object any = "before";
    public T typed;
}
class Child extends Base<String> {
    public int hidden = 31;
    public static int stat = 32;
    public int childOnly = 33;
    void stop() {
        System.out.println("fields=" + super.hidden + ":" + super.stat + ":" + super.pkg
            + ":" + super.small + ":" + super.inherited + ":" + hidden + ":" + stat
            + ":" + super.fixed + ":" + Main.calls + ":" + super.label
            + ":" + super.any + ":" + super.typed + ":" + ((Runtime)this).hidden); // instance
    }
    static void staticStop() { System.out.println("static=" + Main.calls); } // static
}
class Runtime extends Child { public int hidden = 71; }
public class Main {
    static int calls;
    static int touch() { return ++calls + 40; }
    public static void main(String[] args) { new Runtime().stop(); Child.staticStop(); }
}
"#;
    write(&source, text);
    let root = dir.join("src/foreign/Root.java");
    write(
        &root,
        "package foreign; public class Root { int foreign = 81; }",
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source, &root]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    // The output statement spans several lines, so use the first executable
    // line rather than the line with the marker at its end.
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[
            {"line":line_of(text,"System.out.println(\"fields="), "logMessage":
             "writes={super.hidden = Main.touch()}:{super.stat = 52}:{super.pkg = 53}:{super.small = 127}:{super.inherited = 55} refs={super.label = \"done\"}:{super.any = null} invalid={super.small = 128}:{super.label = 99}:{super.typed = Main.touch()}:{super.fixed = Main.touch()}:{super.secret = Main.touch()}:{super.foreign = Main.touch()}:{super.childOnly = Main.touch()}:{super.ambiguous = Main.touch()}:{super.interfaceOnly = Main.touch()}:{Child.super.hidden = Main.touch()}"},
            {"line":line_of(text,"// static"), "logMessage":"static-error={super.stat = Main.touch()}"}
        ]}),
    );
    client.request("configurationDone", json!({}));
    client.wait_event("terminated");
    let output = client.output.replace("\r\n", "\n");
    for expected in [
        "writes=41:52:53:127:55",
        "fields=41:52:53:127:55:31:32:26:1:done:null:null:71",
        "Incompatible types: int cannot be converted to byte",
        "Incompatible types: int cannot be converted to java.lang.String",
        "Generic super field assignment is not supported",
        "Cannot assign a value to the final field `fixed`",
        "Private super field access is not supported",
        "Package-private super field is not accessible",
        "Superclass has no field `childOnly`",
        "Super field lookup with an interface candidate is not supported",
        "Qualified super field assignment is not supported",
        "There is no super in a static method",
        "static=1",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

// The explicit debugger console can assign a single value, but watches,
// hover, and multi-statement fragments retain their previous restrictions.
#[test]
fn repl_simple_assignments_follow_jvm_order_and_preserve_readonly_contexts() {
    let jdk = require_jdk!();
    let dir = temp_dir("repl-assignment");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static int field;
    static final int FIXED = 9;
    static String trace="";
    static Main self=new Main();
    int own;
    final int immutable=9;
    static Main receiver(){trace+="L";return self;}
    static int index(){trace+="I";return 0;}
    static int rhs(){trace+="R";return 7;}
    static Object obj(){trace+="O";return new Object();}
    static void touch(){trace+="T";}
    public static void main(String[] args){
        int count=3; byte narrow=0; int[] nums={1}; int[] nil=null; Object[] cov=new String[1];
        System.out.println("stop"); // breakpoint
        System.out.println(count+":"+field+":"+self.own+":"+nums[0]+":"+narrow+":"+self.immutable+":"+cov[0]);
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":line_of(text,"// breakpoint")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let repl = |c: &mut Client, expression: &str| {
        c.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"repl"}),
        )
    };
    let ok = |c: &mut Client, expression: &str, expected: &str| {
        let response = repl(c, expression);
        assert_eq!(response["success"], json!(true), "{expression}: {response}");
        assert_eq!(
            response["body"]["result"],
            json!(expected),
            "{expression}: {response}"
        );
    };
    let err = |c: &mut Client, expression: &str, expected: &str| {
        let response = repl(c, expression);
        assert_eq!(
            response["success"],
            json!(false),
            "{expression}: {response}"
        );
        assert!(
            response["message"]
                .as_str()
                .unwrap_or_default()
                .contains(expected),
            "{expression}: {response}"
        );
    };
    ok(&mut client, "count = 5", "5");
    ok(&mut client, "((count = 6))", "6");
    ok(&mut client, "count = 5;", "5");
    ok(&mut client, "Main.field = 4", "4");
    ok(&mut client, "receiver().own = rhs()", "7");
    assert_eq!(client.evaluate(frame, "trace"), "\"LR\"");
    ok(&mut client, "trace = \"\"", "\"\"");
    ok(&mut client, "nums[index()] = rhs()", "7");
    assert_eq!(client.evaluate(frame, "trace"), "\"IR\"");
    ok(&mut client, "trace = \"\"", "\"\"");
    err(&mut client, "nil[index()] = rhs()", "NullPointerException");
    assert_eq!(client.evaluate(frame, "trace"), "\"IR\"");
    ok(&mut client, "trace = \"\"", "\"\"");
    err(
        &mut client,
        "nums[9] = rhs()",
        "ArrayIndexOutOfBoundsException",
    );
    assert_eq!(client.evaluate(frame, "trace"), "\"R\"");
    ok(&mut client, "trace = \"\"", "\"\"");
    err(&mut client, "cov[index()] = obj()", "ArrayStoreException");
    assert_eq!(client.evaluate(frame, "trace"), "\"IO\"");
    assert_eq!(client.evaluate(frame, "cov[0]"), "null");
    ok(&mut client, "narrow = 1 + 2", "3");
    for expression in ["narrow = count", "narrow = 128", "field = \"bad\""] {
        let response = repl(&mut client, expression);
        assert_eq!(
            response["success"],
            json!(false),
            "{expression}: {response}"
        );
    }
    assert_eq!(client.evaluate(frame, "narrow"), "3");
    assert_eq!(client.evaluate(frame, "field"), "4");
    ok(&mut client, "trace = \"\"", "\"\"");
    err(&mut client, "self.immutable = rhs()", "final field");
    err(&mut client, "Main.FIXED = rhs()", "final field");
    assert_eq!(client.evaluate(frame, "trace"), "\"\"");
    for expression in [
        "nums[index()] = (count = 99)",
        "nums[(count = 99)] = rhs()",
        "receiver().own += rhs()",
        "receiver().own++",
        "receiver().own = (new Object() {}).hashCode()",
        "touch(); field = 9;",
        "touch(); count = 9;",
    ] {
        let response = repl(&mut client, expression);
        assert_eq!(
            response["success"],
            json!(false),
            "{expression}: {response}"
        );
        assert_eq!(
            client.evaluate(frame, "trace"),
            "\"\"",
            "{expression} ran before rejection"
        );
        assert_eq!(client.evaluate(frame, "count"), "5");
        assert_eq!(client.evaluate(frame, "field"), "4");
    }
    for context in ["watch", "hover", "clipboard"] {
        let response = client.response(
            "evaluate",
            json!({"expression":"nums[index()] = rhs()","frameId":frame,"context":context}),
        );
        assert_eq!(response["success"], json!(false), "{context}: {response}");
        assert_eq!(client.evaluate(frame, "trace"), "\"\"");
    }
    let response = client.response(
        "evaluate",
        json!({"expression":"count = 6","frameId":frame}),
    );
    assert_eq!(response["success"], json!(false));
    assert_eq!(client.evaluate(frame, "count"), "5");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(
        client.output.contains("5:4:7:7:3:9:null"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Compound writes in the explicit REPL are restricted to primitive
/// frame locals and use Java promotion, narrowing, and evaluation order.
#[test]
fn repl_primitive_compound_assignments_follow_jvm_semantics() {
    let jdk = require_jdk!();
    let dir = temp_dir("repl-primitive-compound");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace = "";
    static int field = 3;
    int own = 9;
    static Main self = new Main();
    static Main receiver(){ trace += "L"; return self; }
    static int index(){ trace += "I"; return 0; }
    static int rhs(){ trace += "R"; return 7; }
    static int zero(){ trace += "Z"; return 0; }
    static Integer absent(){ trace += "N"; return null; }
    static int boom(){ trace += "B"; throw new IllegalStateException("boom"); }
    static Boolean yes(){ trace += "Y"; return true; }
    static void touch(){ trace += "T"; }
    public static void main(String[] args) {
        int i = Integer.MAX_VALUE; byte b = 127; short s = 32767; char c = 65535;
        long l = 1; float f = 1; double d = 5; boolean flag = true; int n = 5;
        String str = null; Integer boxed = 2, missing = null; Object broad = boxed;
        int[] nums = {1};
        System.out.println("stop"); // breakpoint
        System.out.println(i+":"+b+":"+s+":"+(int)c+":"+l+":"+f+":"+d+":"+flag+":"+n+":"+trace+
            ":"+str+":"+boxed+":"+field+":"+self.own+":"+nums[0]);
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":line_of(text,"// breakpoint")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    let repl = |client: &mut Client, expression: &str| {
        client.response(
            "evaluate",
            json!({"expression":expression,"frameId":frame,"context":"repl"}),
        )
    };
    let ok = |client: &mut Client, expression: &str, expected: &str| {
        let result = repl(client, expression);
        assert_eq!(result["success"], json!(true), "{expression}: {result}");
        assert_eq!(
            result["body"]["result"],
            json!(expected),
            "{expression}: {result}"
        );
    };
    let err = |client: &mut Client, expression: &str, expected: &str| {
        let result = repl(client, expression);
        assert_eq!(result["success"], json!(false), "{expression}: {result}");
        assert!(
            result["message"]
                .as_str()
                .unwrap_or_default()
                .contains(expected),
            "{expression}: {result}"
        );
    };
    for (expr, expected) in [
        ("i += 1", "-2147483648"),
        ("i >>>= 1;", "1073741824"),
        ("((i ^= 0x40000000))", "0"),
        ("b += 1", "-128"),
        ("b *= 2.5", "-64"),
        ("b += Double.POSITIVE_INFINITY", "-1"),
        ("s += 1", "-32768"),
        ("s >>= 1", "-16384"),
        ("c += 66", "'A'"),
        ("l <<= 65L", "2"),
        ("l |= 8", "10"),
        ("l -= 3", "7"),
        ("f += 0.5D", "1.5"),
        ("f *= 2", "3.0"),
        ("d %= 2", "1.0"),
        ("d += 1.25", "2.25"),
        ("flag &= false", "false"),
        ("flag |= true", "true"),
        ("flag ^= yes()", "false"),
    ] {
        ok(&mut client, expr, expected);
    }
    let result = repl(&mut client, "f /= 0.0F");
    assert_eq!(result["success"], json!(true), "{result}");
    assert_eq!(client.evaluate(frame, "Float.isInfinite(f)"), "true");
    assert_eq!(client.evaluate(frame, "trace"), "\"Y\"");
    ok(&mut client, "trace = \"\"", "\"\"");
    err(&mut client, "n /= zero()", "ArithmeticException");
    assert_eq!(client.evaluate(frame, "n"), "5");
    assert_eq!(client.evaluate(frame, "trace"), "\"Z\"");
    err(&mut client, "n += absent()", "NullPointerException");
    assert_eq!(client.evaluate(frame, "n"), "5");
    assert_eq!(client.evaluate(frame, "trace"), "\"ZN\"");
    err(&mut client, "n += missing", "NullPointerException");
    err(&mut client, "n += boom()", "IllegalStateException");
    assert_eq!(client.evaluate(frame, "n"), "5");
    assert_eq!(client.evaluate(frame, "trace"), "\"ZNB\"");
    ok(&mut client, "n += rhs()", "12");
    ok(&mut client, "(n) += boxed", "14");
    ok(&mut client, "n += (flag ? 1 : 2L)", "16");
    ok(&mut client, "n = 14", "14");
    assert_eq!(client.evaluate(frame, "trace"), "\"ZNBR\"");

    for expr in ["n += broad", "n += \"s\"", "flag += 1", "f &= 2"] {
        let result = repl(&mut client, expr);
        assert_eq!(result["success"], json!(false), "{expr}: {result}");
    }
    // Unsupported locations and nested writes must reject before invoking
    // either the receiver or RHS. Existing fragment locals remain writable.
    for expr in [
        "str += rhs()",
        "boxed += rhs()",
        "field += rhs()",
        "receiver().own += rhs()",
        "nums[index()] += rhs()",
        "n += (n = rhs())",
        "n += ++n",
        "flag += rhs()",
        "f &= rhs()",
        "n += (true ? rhs() : 1)",
        "touch(); n += rhs();",
    ] {
        let result = repl(&mut client, expr);
        assert_eq!(result["success"], json!(false), "{expr}: {result}");
        assert_eq!(client.evaluate(frame, "trace"), "\"ZNBR\"", "{expr}");
        assert_eq!(client.evaluate(frame, "n"), "14");
    }
    for context in [Some("watch"), Some("hover"), Some("clipboard"), None] {
        let mut args = json!({"expression":"n += rhs()", "frameId":frame});
        if let Some(context) = context {
            args["context"] = json!(context);
        }
        let result = client.response("evaluate", args);
        assert_eq!(result["success"], json!(false), "{context:?}: {result}");
        assert_eq!(client.evaluate(frame, "trace"), "\"ZNBR\"");
    }
    assert_eq!(client.evaluate(frame, "int a = 1; a += 2; a"), "3");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(
        client
            .output
            .contains("0:-1:-16384:65:7:Infinity:2.25:false:14:ZNBR:null:2:3:9:1"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

// Stacked validation only: the explicit REPL entry point must use the same
// corrected passive/static assignment path as the existing logpoint writer.
#[test]
fn repl_static_assignment_uses_corrected_initialization_order() {
    let jdk = require_jdk!();
    let dir = temp_dir("repl-static-init-order");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace="";
    static int rhs(){trace+="R";return 7;}
    static int init(String s){trace+=s;return 1;}
    static class Late { static int value=init("L"); }
    static class FinalLate { static final int value=init("F"); }
    public static void main(String[] args){
        System.out.println("stop"); // breakpoint
        System.out.println(Late.value + ":" + trace);
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Main","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":line_of(text,"// breakpoint")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let response = client.response(
        "evaluate",
        json!({"expression":"FinalLate.value = rhs()","frameId":frame,"context":"repl"}),
    );
    assert_eq!(response["success"], json!(false));
    assert!(
        response["message"]
            .as_str()
            .unwrap_or_default()
            .contains("final field"),
        "{response}"
    );
    assert_eq!(client.evaluate(frame, "trace"), "\"\"");
    let response = client.request(
        "evaluate",
        json!({"expression":"Late.value = rhs()","frameId":frame,"context":"repl"}),
    );
    assert_eq!(response["result"], json!("7"));
    assert_eq!(client.evaluate(frame, "trace"), "\"RL\"");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("7:RL"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn logpoint_assignments_follow_java_rules() {
    let jdk = require_jdk!();
    let dir = temp_dir("logpoint-assign-rules");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;

public class Main {
    static int calls = 0;
    static int[] row = {1, 2, 3};
    static byte small = 1;
    static final Object FIXED = new Object();
    int own = 1;

    static int next() { return calls++; }

    void show() {
        System.out.println("own is " + own); // field
    }

    public static void main(String[] args) {
        Integer boxed = 1;
        Object any = "text";
        long wide = 1;
        System.out.println("start"); // locals
        System.out.println(boxed + " " + any + " " + wide + " " + small); // elements
        System.out.println(row[0] + " " + row[1] + " " + row[2] + " calls " + calls);
        Sub sub = new Sub();
        sub.show();
        System.out.println("sub is " + sub.own);
    }
}

class Sub extends Main {
    int own = 2;
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(text, "// locals"), "logMessage":
                "{boxed = 500} {any = 600} {(wide = 7)} {small = 5} {small = wide} {FIXED = null} {wide += 1}"},
            {"line": line_of(text, "// elements"), "logMessage": "{row[next()] = next() + 10} {row[9] = 1}"},
            {"line": line_of(text, "// field"), "logMessage": "{own = 9}"},
        ]}),
    );
    client.request("configurationDone", json!({}));
    client.wait_event("terminated");
    // Windows 上 println 输出的是 \r\n
    let output = client.output.replace("\r\n", "\n");
    for expected in [
        "500 600 7 5\n",
        "11 2 3 calls 2\n",
        "own is 9\n",
        "sub is 2\n",
        "Cannot assign a value to the final field `FIXED`",
        "Assignment is not supported",
        "ArrayIndexOutOfBoundsException",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const FLOAT_PROMOTION_JAVA: &str = r#"package demo;
public class FloatPromotion {
    public static void main(String[] args) {
        long midpoint = (1L << 54) + (1L << 30);
        long hi = midpoint + 1;
        long low = midpoint - 1;
        System.out.println("stop");
        System.out.println(hi + 0f);
        System.out.println(low + 0f);
    }
}
"#;

/// Optional summaries must inspect only a proven JDK holder and safe bounded
/// values, never call toString on its content or recursively summarize objects.
#[test]
fn optional_has_passive_expandable_presence_and_value_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("optional-summary");
    let source = dir.join("src/demo/OptionalValues.java");
    let fixture = r#"package demo;
import java.util.Optional;
public class OptionalValues {
    static int calls;
    static class Payload {
        @Override public String toString() { calls++; return "side effect"; }
    }
    static class Mimic {
        Object value = 42;
        @Override public String toString() { calls++; return "wrong"; }
    }
    Optional<?> empty = Optional.empty();
    Optional<?> emptyString = Optional.of("");
    Optional<?> limit = Optional.of(new String(new char[256]).replace('\0', 'x'));
    Optional<?> overLimit = Optional.of(new String(new char[257]).replace('\0', 'x'));
    Optional<?> ascii = Optional.of("a\"b\\c\n");
    Optional<?> latin1 = Optional.of("hé");
    Optional<?> utf16 = Optional.of("A😀中");
    Optional<?> integer = Optional.of(Integer.MIN_VALUE);
    Optional<?> longValue = Optional.of(Long.MAX_VALUE);
    Optional<?> byteValue = Optional.of((byte)-128);
    Optional<?> shortValue = Optional.of((short)-32768);
    Optional<?> floatValue = Optional.of(-0.0f);
    Optional<?> doubleValue = Optional.of(1.25);
    Optional<?> boolValue = Optional.of(true);
    Optional<?> charValue = Optional.of('\n');
    Optional<?> object = Optional.of(new Payload());
    Optional<?> nested = Optional.of(Optional.of(42));
    Optional<?> invalidUtf16 = Optional.of(new String(new char[]{'\uD800'}));
    Optional<?> huge = Optional.of(new String(new char[65536]));
    boolean malformedBackingCreated;
    Optional<?> nullBacking = malformed();
    Optional<?> absent = null;
    Mimic mimic = new Mimic();
    Optional<?> malformed() {
        try {
            String value = new String(new char[]{'x'});
            java.lang.reflect.Field field = String.class.getDeclaredField("value");
            field.setAccessible(true);
            field.set(value, null);
            malformedBackingCreated = true;
            return Optional.of(value);
        } catch (Exception unavailable) {
            return Optional.of(new Payload());
        }
    }
    public static void main(String[] args) {
        OptionalValues row = new OptionalValues();
        System.out.println("calls=" + calls); // BREAK
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let version = jdk_version(&jdk);
    let vm_args = if version >= 9 {
        "--add-opens=java.base/java.lang=ALL-UNNAMED"
    } else {
        ""
    };
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.OptionalValues", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk), "vmArgs":vm_args}),
    );
    client.wait_event("initialized");
    let line = fixture
        .lines()
        .position(|line| line.contains("// BREAK"))
        .unwrap()
        + 1;
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":[{"line":line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let locals = client.locals(frame);
    let fields = client.variables(value_of(&locals, "row").2);
    let raw_limit = format!("\"{}\"", "x".repeat(256));
    let summary_limit = format!("present={raw_limit}");
    for (field, expected, raw) in [
        ("empty", "empty", Some("null")),
        ("emptyString", r#"present="""#, Some(r#""""#)),
        ("limit", summary_limit.as_str(), Some(raw_limit.as_str())),
        ("overLimit", "present", None),
        ("ascii", r#"present="a\"b\\c\n""#, Some(r#""a\"b\\c\n""#)),
        ("latin1", r#"present="hé""#, Some(r#""hé""#)),
        ("utf16", r#"present="A😀中""#, Some(r#""A😀中""#)),
        ("integer", "present=-2147483648", Some("-2147483648")),
        (
            "longValue",
            "present=9223372036854775807",
            Some("9223372036854775807"),
        ),
        ("byteValue", "present=-128", Some("-128")),
        ("shortValue", "present=-32768", Some("-32768")),
        ("floatValue", "present=-0.0", Some("-0.0")),
        ("doubleValue", "present=1.25", Some("1.25")),
        ("boolValue", "present=true", Some("true")),
        ("charValue", "present='\\n'", Some("'\\n'")),
        ("object", "present", None),
        ("nested", "present", None),
        ("invalidUtf16", "present", None),
        ("huge", "present", None),
        ("nullBacking", "present", None),
    ] {
        let (_, label, reference) = value_of(&fields, field);
        assert_eq!(after_id(label, "Optional"), expected, "{field}");
        assert!(*reference > 0, "{field}");
        if let Some(raw) = raw {
            assert_eq!(
                value_of(&client.variables(*reference), "value").1,
                raw,
                "{field}"
            );
        }
        for context in ["watch", "hover"] {
            let evaluated = client.request(
                "evaluate",
                json!({"expression":format!("row.{field}"),"frameId":frame,"context":context}),
            );
            assert_eq!(evaluated["result"], *label, "{field} {context}");
            assert_ne!(evaluated["presentationHint"]["lazy"], true);
            let reference = evaluated["variablesReference"].as_i64().unwrap();
            assert!(reference > 0, "{field} {context}");
            if let Some(raw) = raw {
                assert_eq!(value_of(&client.variables(reference), "value").1, raw);
            }
        }
    }
    let (_, label, reference) = value_of(&fields, "mimic");
    assert_eq!(after_id(label, "OptionalValues$Mimic"), "");
    assert!(*reference > 0);
    assert_eq!(value_of(&client.variables(*reference), "value").1, "42");
    assert_eq!(value_of(&fields, "absent").1, "null");
    // The real JDK 21 oracle can create a malformed String for the negative
    // layout test. Other VMs may forbid reflective writes to final fields.
    if version == 21 {
        assert_eq!(value_of(&fields, "malformedBackingCreated").1, "true");
    }
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Builder summaries read live content, not backing capacity or StringBuffer's
/// cache. Values remain raw-field expandable without invoking anything in Java.
#[test]
fn text_builders_have_passive_bounded_live_content_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("text-builders");
    let source = dir.join("src/demo/Builders.java");
    let fixture = r#"package demo;
public class Builders {
    static int calls;
    static class Mimic {
        byte[] value = {65, 66};
        int count = 2;
        byte coder = 0;
        @Override public String toString() { calls++; return "wrong"; }
    }
    StringBuilder builder = new StringBuilder(65536).append("hé");
    StringBuffer buffer = new StringBuffer(65536).append("A😀中");
    StringBuilder empty = new StringBuilder(65536);
    StringBuffer emptyBuffer = new StringBuffer(65536);
    StringBuilder escaped = new StringBuilder("a\"b\\c\n");
    StringBuffer escapedBuffer = new StringBuffer("a\"b\\c\n");
    StringBuilder limit = new StringBuilder(new String(new char[256]).replace('\0', 'x'));
    StringBuffer overLimit = new StringBuffer(new String(new char[257]).replace('\0', 'x'));
    StringBuilder huge = new StringBuilder(new String(new char[65536]).replace('\0', 'x'));
    StringBuilder malformedSurrogate = new StringBuilder().append('\uD800');
    StringBuffer malformedLow = new StringBuffer().append('\uDC00');
    int malformedCreated;
    StringBuilder negativeCount = corrupt("count", -1);
    StringBuilder pastCapacity = corrupt("count", 100_000);
    StringBuilder nullBacking = corrupt("value", null);
    StringBuilder badCoder = corrupt("coder", (byte)7);
    StringBuilder absent = null;
    Mimic mimic = new Mimic();
    StringBuilder corrupt(String name, Object value) {
        try {
            StringBuilder result = new StringBuilder("bad");
            java.lang.reflect.Field field = StringBuilder.class.getSuperclass().getDeclaredField(name);
            field.setAccessible(true);
            field.set(result, value);
            malformedCreated++;
            return result;
        } catch (Exception unavailable) {
            // Vendors without the layout or reflective access leave the
            // negative control oversized, which must also use the generic label.
            return new StringBuilder(new String(new char[257]));
        }
    }
    public static void main(String[] args) {
        Builders row = new Builders();
        row.buffer.toString(); // populate its optional cached representation
        System.out.println(row.builder + "|" + row.buffer); // BREAK
        row.builder.setLength(0);
        row.builder.append("A😀中");
        row.buffer.setLength(0);
        row.buffer.append("hé");
        System.out.println(row.builder + "|" + row.buffer); // BREAK
        System.out.println("calls=" + calls);
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let version = jdk_version(&jdk);
    let vm_args = if version >= 9 {
        "--add-opens=java.base/java.lang=ALL-UNNAMED"
    } else {
        ""
    };
    let breakpoints: Vec<_> = fixture
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("// BREAK"))
        .map(|(i, _)| json!({"line": i + 1}))
        .collect();
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Builders","projectRoot":dir,"classPaths":[out],"javaExec":java(&jdk),"vmArgs":vm_args}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source},"breakpoints":breakpoints}),
    );
    client.request("configurationDone", json!({}));
    let limit = format!("\"{}\"", "x".repeat(256));
    for ((builder, builder_count), (buffer, buffer_count), oracle) in [
        ((r#""hé""#, "2"), (r#""A😀中""#, "4"), "hé|A😀中"),
        ((r#""A😀中""#, "4"), (r#""hé""#, "2"), "A😀中|hé"),
    ] {
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, _, _) = client.top_frame(thread);
        let locals = client.locals(frame);
        let fields = client.variables(value_of(&locals, "row").2);
        for (field, class, expected, count) in [
            ("builder", "StringBuilder", builder, Some(builder_count)),
            ("buffer", "StringBuffer", buffer, Some(buffer_count)),
            ("empty", "StringBuilder", r#""""#, Some("0")),
            ("emptyBuffer", "StringBuffer", r#""""#, Some("0")),
            ("escaped", "StringBuilder", r#""a\"b\\c\n""#, Some("6")),
            ("escapedBuffer", "StringBuffer", r#""a\"b\\c\n""#, Some("6")),
            ("limit", "StringBuilder", limit.as_str(), Some("256")),
            ("overLimit", "StringBuffer", "", Some("257")),
            ("huge", "StringBuilder", "", Some("65536")),
            ("malformedSurrogate", "StringBuilder", "", Some("1")),
            ("malformedLow", "StringBuffer", "", Some("1")),
            ("negativeCount", "StringBuilder", "", None),
            ("pastCapacity", "StringBuilder", "", None),
            ("nullBacking", "StringBuilder", "", None),
            ("badCoder", "StringBuilder", "", None),
        ] {
            let (_, label, reference) = value_of(&fields, field);
            assert_eq!(after_id(label, class), expected, "{field}");
            assert!(*reference > 0, "{field}");
            if let Some(count) = count {
                let raw = client.variables(*reference);
                assert_eq!(value_of(&raw, "count").1, count, "{field}");
                assert!(value_of(&raw, "value").2 > 0, "{field}");
            }
            for context in ["watch", "hover"] {
                let evaluated = client.request(
                    "evaluate",
                    json!({"expression":format!("row.{field}"),"frameId":frame,"context":context}),
                );
                assert_eq!(evaluated["result"], *label, "{field} {context}");
                assert_ne!(evaluated["presentationHint"]["lazy"], true);
                let reference = evaluated["variablesReference"].as_i64().unwrap();
                assert!(reference > 0, "{field} {context}");
                if let Some(count) = count {
                    let raw = client.variables(reference);
                    assert_eq!(value_of(&raw, "count").1, count);
                    assert!(value_of(&raw, "value").2 > 0);
                }
            }
        }
        let (_, label, reference) = value_of(&fields, "mimic");
        assert_eq!(after_id(label, "Builders$Mimic"), "");
        assert!(*reference > 0);
        assert_eq!(value_of(&fields, "absent").1, "null");
        if version == 21 {
            assert_eq!(value_of(&fields, "malformedCreated").1, "4");
        }
        client.request("continue", json!({"threadId":thread}));
        client.wait_output(oracle);
    }
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn evaluate_long_float_promotion_without_double_rounding() {
    let jdk = require_jdk!();
    let dir = temp_dir("long-float-promotion");
    let source = dir.join("src/demo/FloatPromotion.java");
    write(&source, FLOAT_PROMOTION_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = FLOAT_PROMOTION_JAVA
        .lines()
        .position(|line| line.contains("System.out.println(\"stop\")"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.FloatPromotion", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    for (expression, expected) in [
        ("Float.floatToRawIntBits(hi + 0f)", "1518338049"),
        ("Float.floatToRawIntBits(low + 0f)", "1518338048"),
        ("Float.floatToRawIntBits(-hi + 0f)", "-629145599"),
        ("Float.floatToRawIntBits(-low + 0f)", "-629145600"),
        ("hi == (float) hi", "true"),
        ("hi < (float) hi", "false"),
        ("hi > (float) low", "true"),
        ("Float.floatToRawIntBits(hi - (float) hi)", "0"),
    ] {
        assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn simple_assignment_defers_array_and_instance_field_faults_until_rhs() {
    let jdk = require_jdk!();
    let dir = temp_dir("assignment-fault-order");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace = "";
    static int[] nil = null, row = {1};
    static Object[] covariant = new String[1];
    static int[][] nested = {null};
    static int[] saved = row;
    static int shared = 1;
    static Main absent = null;
    int field = 1;
    Main child;
    static int badIndex() { trace += "i"; return 9; }
    static int goodIndex() { trace += "i"; return 0; }
    static int rhs() { trace += "r"; return 2; }
    static int boom() { trace += "b"; throw new IllegalStateException(); }
    static Integer noBox() { trace += "u"; return null; }
    static Object wrong() { trace += "w"; return new Object(); }
    static String right() { trace += "s"; return "ok"; }
    static int replaceRow() { trace += "r"; row = new int[]{5}; return 7; }
    public static void main(String[] args) {
        trace = "";
        System.out.println("case null"); // case-null
        trace = "";
        System.out.println("case bounds"); // case-bounds
        trace = "";
        System.out.println("case null boom"); // case-nboom
        trace = "";
        System.out.println("case bounds boom"); // case-bboom
        trace = "";
        System.out.println("case bounds unbox"); // case-unbox
        trace = "";
        System.out.println("case covariant bounds"); // case-cbounds
        trace = "";
        System.out.println("case covariant store"); // case-cstore
        trace = "";
        System.out.println("case null field"); // case-field
        trace = "";
        System.out.println("case null field boom"); // case-fboom
        trace = "";
        System.out.println("case successful array"); // case-success
        System.out.println("row=" + row[0]);
        trace = "";
        System.out.println("nested intermediate"); // case-nested-intermediate
        trace = "";
        System.out.println("nested final null"); // case-nested-final
        trace = "";
        System.out.println("field intermediate"); // case-field-intermediate
        trace = "";
        System.out.println("static via null"); // case-static
        trace = "";
        System.out.println("covariant success"); // case-cvalid
        trace = "";
        System.out.println("covariant null"); // case-cnull
        trace = "";
        System.out.println("saved receiver"); // case-saved
        System.out.println("saved=" + saved[0] + " row=" + row[0] + " shared=" + shared);
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    let cases = [
        (
            "case-null",
            "nil[badIndex()] = rhs()",
            "NullPointerException",
            "ir",
        ),
        (
            "case-bounds",
            "row[badIndex()] = rhs()",
            "ArrayIndexOutOfBoundsException",
            "ir",
        ),
        (
            "case-nboom",
            "nil[badIndex()] = boom()",
            "IllegalStateException",
            "ib",
        ),
        (
            "case-bboom",
            "row[badIndex()] = boom()",
            "IllegalStateException",
            "ib",
        ),
        (
            "case-unbox",
            "row[badIndex()] = noBox()",
            "NullPointerException",
            "iu",
        ),
        (
            "case-cbounds",
            "covariant[badIndex()] = wrong()",
            "ArrayIndexOutOfBoundsException",
            "iw",
        ),
        (
            "case-cstore",
            "covariant[goodIndex()] = wrong()",
            "ArrayStoreException",
            "iw",
        ),
        (
            "case-field",
            "absent.field = rhs()",
            "NullPointerException",
            "r",
        ),
        (
            "case-fboom",
            "absent.field = boom()",
            "IllegalStateException",
            "b",
        ),
        ("case-success", "row[goodIndex()] = rhs()", "2", "ir"),
        (
            "case-nested-intermediate",
            "nested[badIndex()][goodIndex()] = rhs()",
            "ArrayIndexOutOfBoundsException",
            "i",
        ),
        (
            "case-nested-final",
            "nested[goodIndex()][badIndex()] = rhs()",
            "NullPointerException",
            "iir",
        ),
        (
            "case-field-intermediate",
            "absent.child.field = rhs()",
            "NullPointerException",
            "",
        ),
        ("case-static", "absent.shared = rhs()", "2", "r"),
        (
            "case-cvalid",
            "covariant[goodIndex()] = right()",
            "\"ok\"",
            "is",
        ),
        ("case-cnull", "covariant[goodIndex()] = null", "null", "i"),
        ("case-saved", "row[goodIndex()] = replaceRow()", "7", "ir"),
    ];
    let breakpoints: Vec<_> = cases
        .iter()
        .map(|(label, expression, _, _)| {
            json!({"line": line_of(text, &format!("// {label}")),
               "logMessage": format!("{label}:{{{expression}}} trace={{trace}}")})
        })
        .collect();
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": breakpoints}),
    );
    client.request("configurationDone", json!({}));
    client.wait_event("terminated");
    let output = client.output.replace("\r\n", "\n");
    for (label, _, error, trace) in cases {
        let line = output
            .lines()
            .find(|line| line.starts_with(&format!("{label}:")))
            .unwrap_or_else(|| panic!("Missing {label}: {output}"));
        assert!(
            line.contains(error) && line.ends_with(&format!(" trace=\"{trace}\"")),
            "{label}: {line}\n{output}"
        );
    }
    assert!(output.contains("row=2\n"), "{output}");
    assert!(output.contains("saved=7 row=5 shared=2\n"), "{output}");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn evaluate_null_method_receiver_after_arguments_and_allow_static_calls() {
    let jdk = require_jdk!();
    let dir = temp_dir("null-call-order");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;
public class Main {
    static String trace = "";
    static Main absent = null, live = new Main();
    static Child child = null, liveChild = new Child();
    static int[] absentArray = null;
    static Face absentFace = null, liveFace = new Face() {};
    static int reset() { trace = ""; return 0; }
    static int argument() { trace += "a"; return 4; }
    static Object objectArgument() { trace += "o"; return new Object(); }
    static int boom() { trace += "b"; throw new IllegalStateException(); }
    static Main nullReceiver() { trace += "n"; return null; }
    static Main badReceiver() { trace += "x"; throw new IllegalArgumentException(); }
    int instance(int number) { trace += "m"; return number + 1; }
    static int stat(int number) { trace += "s"; return number + 2; }
    static int pick(int number) { trace += "p"; return number + 3; }
    int pick(String text) { trace += "q"; return text.length(); }
    public static void main(String[] args) {
        System.out.println("breakpoint"); // stop
        System.out.println("done");
    }
}
class Child extends Main {}
interface Face {
    default int method(int n) { Main.trace += "m"; return n + 4; }
    static int forbidden(int n) { Main.trace += "s"; return n; }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request("launch", json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}));
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line_of(text, "// stop")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let cases = [
        (
            "absent.instance(argument())",
            false,
            "NullPointerException",
            "a",
        ),
        (
            "absent.instance(boom())",
            false,
            "IllegalStateException",
            "b",
        ),
        (
            "nullReceiver().instance(argument())",
            false,
            "NullPointerException",
            "na",
        ),
        ("nullReceiver().stat(argument())", true, "6", "nas"),
        ("absent.stat(argument())", true, "6", "as"),
        ("absent.stat(boom())", false, "IllegalStateException", "b"),
        ("child.stat(argument())", true, "6", "as"),
        (
            "child.instance(argument())",
            false,
            "NullPointerException",
            "a",
        ),
        (
            "absentArray.equals(objectArgument())",
            false,
            "NullPointerException",
            "o",
        ),
        ("absent.pick(argument())", true, "7", "ap"),
        (
            "badReceiver().instance(argument())",
            false,
            "IllegalArgumentException",
            "x",
        ),
        ("live.instance(argument())", true, "5", "am"),
        ("liveChild.stat(argument())", true, "6", "as"),
        ("Main.stat(argument())", true, "6", "as"),
        (
            "absentFace.method(argument())",
            false,
            "NullPointerException",
            "a",
        ),
        ("liveFace.method(argument())", true, "8", "am"),
    ];
    let mut failures = Vec::new();
    for (expression, success, expected, trace) in cases {
        assert_eq!(client.evaluate(frame, "reset()"), "0");
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        let actual = if response["success"] == json!(true) {
            &response["body"]["result"]
        } else {
            &response["message"]
        };
        let observed_trace = client.evaluate(frame, "trace");
        if response["success"] != json!(success)
            || !actual.as_str().is_some_and(|s| {
                if success {
                    s == expected
                } else {
                    s.contains(expected)
                }
            })
            || observed_trace != format!("\"{trace}\"")
        {
            failures.push(format!("{expression}: {response}, trace={observed_trace}; expected {expected}, trace={trace}"));
        }
    }
    // Java does not allow a static interface method through an instance
    // expression. Do not invoke it just because a null type now resolves.
    assert_eq!(client.evaluate(frame, "reset()"), "0");
    let response = client.response("evaluate", json!({"expression": "absentFace.forbidden(argument())", "frameId": frame, "context": "watch"}));
    let trace = client.evaluate(frame, "trace");
    if response["success"] != json!(false) || trace.contains('s') {
        failures.push(format!(
            "Static interface method accepted through instance: {response}, trace={trace}"
        ));
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Explicit reference casts determine overload selection even when the JVM
/// value has a more specific runtime class (or is null).
#[test]
fn evaluate_explicit_reference_cast_selects_java_overload() {
    let jdk = require_jdk!();
    let dir = temp_dir("cast-overload");
    let source = dir.join("src/demo/CastOverload.java");
    let out = dir.join("out");
    let expressions = [
        "pick((Object) text)",
        "pick((CharSequence) text)",
        "pick((String) text)",
        "pick(((Object) text))",
        "pick((Object) \"value\")",
        "pick((CharSequence) \"value\")",
        "pick((String) \"value\")",
        "pick((Object) null)",
        "pick((CharSequence) null)",
        "pick((String) null)",
        "pick(text)",
        "pick(\"value\")",
        "pick(null)",
        "number((Number) integer)",
        "number((Object) integer)",
        "number((Integer) integer)",
        "number((int) integer)",
        "number(integer)",
        "array((Object) strings)",
        "array((Object[]) strings)",
        "array((Cloneable) strings)",
        "array((String[]) strings)",
        "array((Object[]) null)",
        "array((Cloneable) null)",
        "array(strings)",
        "new Choice((Object) text).kind",
        "new Choice((CharSequence) \"value\").kind",
        "new Choice((Object) null).kind",
        "new Choice(text).kind",
        "pick((Object) (CharSequence) text)",
        "pick((CharSequence) (Object) text)",
        "number((Number) null)",
        "number((Integer) null)",
        "number((Object) 7)",
        "array((int[][][]) null)",
        "join((Object) strings)",
        "join((Object[]) strings)",
        "join((Object[]) null)",
        "join((Object) null)",
        "join(strings)",
        "new Choice((CharSequence) null).kind",
        "pick((Object) next())",
        "calls",
    ];
    let mut program = r#"package demo;
public class CastOverload {
    static int calls;
    static String next() { calls++; return "value"; }
    static int pick(Object x) { return 1; }
    static int pick(CharSequence x) { return 2; }
    static int pick(String x) { return 3; }
    static int number(Object x) { return 4; }
    static int number(Number x) { return 5; }
    static int number(Integer x) { return 6; }
    static int number(int x) { return 7; }
    static int array(Object x) { return 8; }
    static int array(Cloneable x) { return 9; }
    static int array(Object[] x) { return 10; }
    static int array(String[] x) { return 11; }
    static int join(Object... items) { return items == null ? -1 : items.length; }
    static int exclusive(String value) { calls++; return 99; }
    static class Choice {
        int kind;
        Choice(Object x) { kind = 12; }
        Choice(CharSequence x) { kind = 13; }
        Choice(String x) { kind = 14; }
    }
    public static void main(String[] args) {
        String text = "value";
        Integer integer = 7;
        String[] strings = {text, "other"};
        System.out.println("stop");
"#
    .to_owned();
    let line = program.lines().count();
    for expr in expressions {
        program.push_str(&format!("        System.out.println({expr});\n"));
    }
    program.push_str("    }\n}\n");
    write(&source, &program);
    javac(&jdk, &out, &[&source]);
    let oracle = Command::new(java(&jdk))
        .args(["-cp", out.to_str().unwrap(), "demo.CastOverload"])
        .output()
        .unwrap();
    assert!(oracle.status.success());
    let stdout = String::from_utf8(oracle.stdout).unwrap();
    let expected: Vec<_> = stdout.lines().skip(1).collect();
    assert_eq!(expected.len(), expressions.len());

    let invalid = [
        "exclusive((Object) text)",
        "exclusive((Object) null)",
        "exclusive((CharSequence) \"value\")",
    ];
    let invalid_source = dir.join("invalid/demo/CastOverload.java");
    std::fs::create_dir_all(dir.join("invalid-out")).unwrap();
    for expr in invalid {
        let invalid_program = program.replace(
            "System.out.println(\"stop\");",
            &format!("System.out.println({expr});"),
        );
        write(&invalid_source, &invalid_program);
        let result = Command::new(tool(&jdk, "javac"))
            .args(["-encoding", "UTF-8", "-XDrawDiagnostics"])
            .arg("-d")
            .arg(dir.join("invalid-out"))
            .arg(&invalid_source)
            .output()
            .unwrap();
        assert!(
            !result.status.success()
                && String::from_utf8_lossy(&result.stderr)
                    .contains("compiler.err.cant.apply.symbol"),
            "unexpected javac result for {expr}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.CastOverload", "projectRoot": dir,
            "classPaths": [out], "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({
            "source": {"path": source}, "breakpoints": [{"line": line}]
        }),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let mut mismatches = Vec::new();
    for (expression, expected) in expressions.into_iter().zip(expected) {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        let actual = response["body"]["result"].as_str().unwrap_or("<error>");
        if actual != expected {
            mismatches.push(format!(
                "{expression}: JVM {expected}, DAP {actual} ({})",
                response["message"]
            ));
        }
    }
    // A cast to an incompatible reference type cannot silently invoke a
    // runtime-only overload. The method must not run for rejected calls.
    for expr in invalid {
        let response = client.response(
            "evaluate",
            json!({"expression": expr, "frameId": frame, "context": "watch"}),
        );
        if response["success"] != json!(false) {
            mismatches.push(format!("javac rejected {expr}, DAP accepted it"));
        }
    }
    if client.evaluate(frame, "calls") != "1" {
        mismatches.push("a rejected call executed, or an argument was evaluated twice".to_owned());
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A qualified interface-super invocation selects the lexical direct
/// superinterface's default, not the superclass or the runtime override.
#[test]
fn evaluate_direct_interface_super_default_dispatch() {
    let jdk = require_jdk!();
    let dir = temp_dir("interface-super");
    let source = dir.join("src/demo/QualifiedSuper.java");
    let out = dir.join("out");
    let valid = [
        "Direct.super.pick((Object) \"x\")",
        "Direct.super.pick(\"x\")",
        "QualifiedSuper.Direct.super.pick(\"x\")",
        "Direct.super.inherited()",
        "Direct.super.shadow()",
        "Direct.super.required((Object) \"x\")",
        "Direct.super.staticPick((Object) \"x\")",
        "super.pick(\"x\")",
        "pick(\"x\")",
        "this.pick(\"x\")",
    ];
    let invalid = [
        "Ancestor.super.inherited()",
        "Other.super.pick(\"x\")",
        "Outside.super.secret()",
        "Direct.super.stat()",
        "Direct.super.staticPick(\"x\")",
        "Direct.super.required()",
        "Direct.super.ambiguous(null)",
    ];
    let mut program = r#"package demo;
public class QualifiedSuper {
    static int calls;
    interface Ancestor {
        default int inherited() { return 15; }
        default int shadow() { return 16; }
    }
    interface MoreSpecific extends Ancestor {
        default int shadow() { return 17; }
    }
    interface Direct extends Ancestor, MoreSpecific {
        default int pick(Object x) { return 11; }
        default int pick(String x) { return 12; }
        default int required(Object x) { return 19; }
        int required();
        private int secret() { calls++; return 98; }
        static int stat() { calls++; return 99; }
        static int staticPick(String x) { calls++; return 93; }
        default int staticPick(Object x) { return 13; }
        default int ambiguous(String x) { calls++; return 96; }
        default int ambiguous(Integer x) { calls++; return 97; }
    }
    interface Other { default int pick(String x) { calls++; return 95; } }
    static class Base {
        public int pick(Object x) { return 21; }
        public int inherited() { return 25; }
        public int shadow() { return 26; }
        public int required() { calls++; return 27; }
        public int secret() { calls++; return 28; }
        public static int stat() { calls++; return 29; }
        public int staticPick(Object x) { calls++; return 24; }
        public int ambiguous(Object x) { calls++; return 30; }
    }
    static class Lexical extends Base implements Direct, Outside {
        public int pick(Object x) { return 31; }
        public int pick(String x) { return 32; }
        public int inherited() { return 35; }
        public int shadow() { return 36; }
        public int required() { return 37; }
        void stop() {
            System.out.println("stop");
"#
    .to_owned();
    let line = program.lines().count();
    for expression in valid {
        program.push_str(&format!("            System.out.println({expression});\n"));
    }
    program.push_str(
        r#"
        }
    }
    static class Leaf extends Lexical {
        public int pick(Object x) { return 41; }
        public int pick(String x) { return 42; }
    }
    public static void main(String[] args) { new Leaf().stop(); }
}
interface Outside { private int secret() { QualifiedSuper.calls++; return 94; } }
"#,
    );
    write(&source, &program);
    javac(&jdk, &out, &[&source]);
    let oracle = Command::new(java(&jdk))
        .args(["-cp", out.to_str().unwrap(), "demo.QualifiedSuper"])
        .output()
        .unwrap();
    assert!(oracle.status.success(), "{:?}", oracle.stderr);
    let stdout = String::from_utf8(oracle.stdout).unwrap();
    let expected: Vec<_> = stdout.lines().skip(1).collect();
    assert_eq!(
        expected,
        ["11", "12", "12", "15", "17", "19", "13", "21", "42", "42"]
    );

    let invalid_source = dir.join("invalid/demo/QualifiedSuper.java");
    write(
        &invalid_source,
        &program.replace(
            "System.out.println(\"stop\");",
            &invalid
                .iter()
                .map(|expr| format!("System.out.println({expr});"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    );
    let invalid_out = dir.join("invalid-out");
    std::fs::create_dir_all(&invalid_out).unwrap();
    let result = Command::new(tool(&jdk, "javac"))
        .args(["-encoding", "UTF-8", "-XDrawDiagnostics", "-d"])
        .arg(&invalid_out)
        .arg(&invalid_source)
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success(),
        "javac accepted invalid interface-super"
    );
    assert_eq!(
        errors
            .lines()
            .filter(|line| line.contains("compiler.err."))
            .count(),
        invalid.len(),
        "{errors}"
    );

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.QualifiedSuper", "projectRoot": dir, "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({
            "source": {"path": source}, "breakpoints": [{"line": line}],
        }),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let mut mismatches = Vec::new();
    for (expression, expected) in valid.into_iter().zip(expected) {
        let response = client.response(
            "evaluate",
            json!({
                "expression": expression, "frameId": frame, "context": "watch",
            }),
        );
        if response["body"]["result"].as_str() != Some(expected) {
            mismatches.push(format!("{expression}: JVM {expected}, DAP {response}"));
        }
    }
    for expression in invalid {
        let response = client.response(
            "evaluate",
            json!({
                "expression": expression, "frameId": frame, "context": "watch",
            }),
        );
        if response["success"] != json!(false) {
            mismatches.push(format!(
                "javac rejected {expression}, DAP accepted it: {response}"
            ));
        }
    }
    if client.evaluate(frame, "calls") != "0" {
        mismatches.push("an invalid interface-super expression invoked user code".to_owned());
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// ISO date/time values share passive, expandable summaries across all DAP views.
#[test]
fn local_date_time_values_have_passive_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("local-date-time");
    let source = dir.join("src/demo/Times.java");
    let fixture = r#"package demo;
import java.time.*;
public class Times {
    static int calls;
    static class Imposter {
        int year = 2024;
        short month = 2, day = 29;
        @Override public String toString() { calls++; return "2024-02-29"; }
    }
    LocalDate leap = LocalDate.of(2024, 2, 29);
    LocalDate ancient = LocalDate.of(-1, 12, 31);
    LocalDate zero = LocalDate.of(0, 2, 29);
    LocalDate future = LocalDate.of(10000, 1, 1);
    LocalDate low = LocalDate.MIN;
    LocalDate high = LocalDate.MAX;
    LocalTime midnight = LocalTime.MIDNIGHT;
    LocalTime minute = LocalTime.of(3, 7);
    LocalTime second = LocalTime.of(3, 7, 8);
    LocalTime millis = LocalTime.of(3, 7, 0, 123000000);
    LocalTime micros = LocalTime.of(3, 7, 8, 123400000);
    LocalTime nanos = LocalTime.of(3, 7, 8, 123456700);
    LocalTime latest = LocalTime.MAX;
    LocalDateTime combined = LocalDateTime.of(ancient, nanos);
    LocalDateTime boundary = LocalDateTime.MAX;
    Imposter fake = new Imposter();
    LocalDate missing = null;
    Integer boxed = 42;
    String text = "abc";
    public static void main(String[] args) {
        Times row = new Times();
        System.out.println("calls=" + calls); // BREAK
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = fixture
        .lines()
        .position(|s| s.contains("// BREAK"))
        .unwrap()
        + 1;
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass":"demo.Times", "projectRoot":dir, "classPaths":[out], "javaExec":java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source":{"path":source}, "breakpoints":[{"line":line}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, _, _) = client.top_frame(thread);
    let locals = client.locals(frame);
    let fields = client.variables(value_of(&locals, "row").2);
    for (field, class, expected, raw_field) in [
        ("leap", "LocalDate", "2024-02-29", "year"),
        ("ancient", "LocalDate", "-0001-12-31", "year"),
        ("zero", "LocalDate", "0000-02-29", "year"),
        ("future", "LocalDate", "+10000-01-01", "year"),
        ("low", "LocalDate", "-999999999-01-01", "year"),
        ("high", "LocalDate", "+999999999-12-31", "year"),
        ("midnight", "LocalTime", "00:00", "hour"),
        ("minute", "LocalTime", "03:07", "hour"),
        ("second", "LocalTime", "03:07:08", "hour"),
        ("millis", "LocalTime", "03:07:00.123", "hour"),
        ("micros", "LocalTime", "03:07:08.123400", "hour"),
        ("nanos", "LocalTime", "03:07:08.123456700", "hour"),
        ("latest", "LocalTime", "23:59:59.999999999", "hour"),
        (
            "combined",
            "LocalDateTime",
            "-0001-12-31T03:07:08.123456700",
            "date",
        ),
        (
            "boundary",
            "LocalDateTime",
            "+999999999-12-31T23:59:59.999999999",
            "date",
        ),
        ("fake", "Times$Imposter", "", "year"),
    ] {
        let (_, label, reference) = value_of(&fields, field);
        assert_eq!(after_id(label, class), expected, "{field}");
        assert!(*reference > 0, "{field}");
        value_of(&client.variables(*reference), raw_field);
        for context in ["watch", "hover"] {
            let evaluated = client.request(
                "evaluate",
                json!({"expression":format!("row.{field}"), "frameId":frame, "context":context}),
            );
            assert_eq!(
                after_id(evaluated["result"].as_str().unwrap(), class),
                expected,
                "{field} {context}"
            );
            let reference = evaluated["variablesReference"].as_i64().unwrap();
            assert!(reference > 0, "{field} {context}");
            value_of(&client.variables(reference), raw_field);
        }
    }
    let combined = client.variables(value_of(&fields, "combined").2);
    assert_eq!(
        after_id(&value_of(&combined, "date").1, "LocalDate"),
        "-0001-12-31"
    );
    assert_eq!(
        after_id(&value_of(&combined, "time").1, "LocalTime"),
        "03:07:08.123456700"
    );
    assert_eq!(value_of(&fields, "missing").1, "null");
    assert_eq!(value_of(&fields, "boxed").1, "42");
    assert_eq!(value_of(&fields, "text").1, "\"abc\"");
    client.request("continue", json!({"threadId":thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("calls=0"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// Offset and zoned timestamps use the held local time, offset and zone ID;
/// passive inspection must not query time-zone rules or arbitrary toString().
#[test]
fn offset_zoned_date_times_have_passive_summaries() {
    let jdk = require_jdk!();
    let dir = temp_dir("offset-zoned-date-time");
    let source = dir.join("src/demo/ZonedTimes.java");
    let fixture = r#"package demo;
import java.time.*;
import java.time.zone.*;
import java.util.*;
public class ZonedTimes {
    static int calls;
    static class Provider extends ZoneRulesProvider {
        static final String ID;
        static {
            char[] chars = new char[2048];
            Arrays.fill(chars,'X'); chars[0]='A'; ID = new String(chars);
        }
        protected Set<String> provideZoneIds(){ return Collections.singleton(ID); }
        protected ZoneRules provideRules(String id,boolean forCaching){ calls++; return ZoneRules.of(ZoneOffset.UTC); }
        protected NavigableMap<String,ZoneRules> provideVersions(String id){
            NavigableMap<String,ZoneRules> m=new TreeMap<>();
            m.put("test",provideRules(id,true)); return m;
        }
    }
    static class Imposter {
        LocalDateTime dateTime = LocalDateTime.MIN;
        ZoneOffset offset = ZoneOffset.UTC;
        @Override public String toString(){ calls++; return "fake"; }
    }
    LocalDateTime local = LocalDateTime.of(2024,2,29,12,34,56,123000000);
    OffsetDateTime utc = OffsetDateTime.of(local, ZoneOffset.UTC);
    OffsetDateTime east = OffsetDateTime.of(local, ZoneOffset.ofHoursMinutes(5,30));
    OffsetDateTime westSeconds = OffsetDateTime.of(local, ZoneOffset.ofTotalSeconds(-1));
    OffsetDateTime low = OffsetDateTime.of(LocalDateTime.MIN,ZoneOffset.MAX);
    OffsetDateTime high = OffsetDateTime.of(LocalDateTime.MAX,ZoneOffset.MIN);
    ZonedDateTime utcRegion = ZonedDateTime.of(local,ZoneId.of("UTC"));
    ZonedDateTime gmtRegion = ZonedDateTime.of(local,ZoneId.of("GMT+05:30"));
    ZonedDateTime fixed = ZonedDateTime.of(local, ZoneOffset.ofTotalSeconds(1));
    ZonedDateTime distinct = ZonedDateTime.ofStrict(local, ZoneOffset.ofTotalSeconds(1),ZoneOffset.ofTotalSeconds(1));
    ZonedDateTime gap = ZonedDateTime.of(LocalDateTime.of(2024,3,10,2,30),ZoneId.of("America/New_York"));
    ZonedDateTime early = ZonedDateTime.of(LocalDateTime.of(2024,11,3,1,30),ZoneId.of("America/New_York"));
    ZonedDateTime late = early.withLaterOffsetAtOverlap();
    ZonedDateTime huge = ZonedDateTime.of(local,ZoneId.of(Provider.ID));
    Imposter fake = new Imposter();
    OffsetDateTime missing = null;
    public static void main(String[] args) {
        ZoneRulesProvider.registerProvider(new Provider());
        ZonedTimes row = new ZonedTimes();
        calls = 0;
        System.out.println("calls=" + calls); // BREAK
    }
}
"#;
    write(&source, fixture);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let line = fixture
        .lines()
        .position(|s| s.contains("// BREAK"))
        .unwrap()
        + 1;
    // Exercise both compact byte strings and UTF-16 backing arrays on JDK9+.
    // The ignore flag makes this fixture backward compatible with JDK8.
    for vm_args in ["", "-XX:+IgnoreUnrecognizedVMOptions -XX:-CompactStrings"] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({"mainClass":"demo.ZonedTimes", "projectRoot":dir, "classPaths":[out],
                "javaExec":java(&jdk), "vmArgs":vm_args}),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source":{"path":source}, "breakpoints":[{"line":line}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, _, _) = client.top_frame(thread);
        let locals = client.locals(frame);
        let fields = client.variables(value_of(&locals, "row").2);
        for (field, class, expected) in [
            ("utc", "OffsetDateTime", "2024-02-29T12:34:56.123Z"),
            ("east", "OffsetDateTime", "2024-02-29T12:34:56.123+05:30"),
            (
                "westSeconds",
                "OffsetDateTime",
                "2024-02-29T12:34:56.123-00:00:01",
            ),
            ("low", "OffsetDateTime", "-999999999-01-01T00:00+18:00"),
            (
                "high",
                "OffsetDateTime",
                "+999999999-12-31T23:59:59.999999999-18:00",
            ),
            (
                "utcRegion",
                "ZonedDateTime",
                "2024-02-29T12:34:56.123Z[UTC]",
            ),
            (
                "gmtRegion",
                "ZonedDateTime",
                "2024-02-29T12:34:56.123+05:30[GMT+05:30]",
            ),
            ("fixed", "ZonedDateTime", "2024-02-29T12:34:56.123+00:00:01"),
            (
                "distinct",
                "ZonedDateTime",
                "2024-02-29T12:34:56.123+00:00:01[+00:00:01]",
            ),
            (
                "gap",
                "ZonedDateTime",
                "2024-03-10T03:30-04:00[America/New_York]",
            ),
            (
                "early",
                "ZonedDateTime",
                "2024-11-03T01:30-04:00[America/New_York]",
            ),
            (
                "late",
                "ZonedDateTime",
                "2024-11-03T01:30-05:00[America/New_York]",
            ),
            ("huge", "ZonedDateTime", ""),
            ("fake", "ZonedTimes$Imposter", ""),
        ] {
            let (_, label, reference) = value_of(&fields, field);
            assert_eq!(after_id(label, class), expected, "{field} {vm_args}");
            assert!(*reference > 0, "{field}");
            value_of(&client.variables(*reference), "dateTime");
            for context in ["watch", "hover"] {
                let evaluated = client.request(
                    "evaluate",
                    json!({"expression":format!("row.{field}"), "frameId":frame, "context":context}),
                );
                assert_eq!(
                    after_id(evaluated["result"].as_str().unwrap(), class),
                    expected,
                    "{field} {context}"
                );
                let reference = evaluated["variablesReference"].as_i64().unwrap();
                assert!(reference > 0, "{field} {context}");
                value_of(&client.variables(reference), "dateTime");
            }
        }
        let utc = client.variables(value_of(&fields, "utc").2);
        assert_eq!(
            after_id(&value_of(&utc, "dateTime").1, "LocalDateTime"),
            "2024-02-29T12:34:56.123"
        );
        assert_eq!(value_of(&fields, "missing").1, "null");
        client.request("continue", json!({"threadId":thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("calls=0"), "{}", client.output);
        client.finish();
    }
    std::fs::remove_dir_all(&dir).ok();
}

const LAMBDA_JAVA: &str = r#"package demo;

import java.util.*;
import java.util.function.*;
import static java.util.stream.Collectors.joining;

public class Shop<T> {
    private final List<Item> items = new ArrayList<>();
    private int limit = 2;
    static int calls;
    T extra;

    private boolean big(Item item) { return item.count > limit; }
    private static String tag(String text) { return "<" + text + ">"; }
    String scopeMethod() { return "scope"; }
    static void touch() { calls++; }
    static int spin() { while (true) { } }

    private static class Item {
        private final String name;
        private int count;
        Item(String name, int count) { this.name = name; this.count = count; }
        private String label() { return name + count; }
    }

    public static class Open {
        public final int size;
        public Open(int size) { this.size = size; }
        public int size() { return size; }
    }

    class Counter {
        int base = 10;
        void run(int step) {
            System.out.println(step + limit); // inner
        }
    }

    void sell(Map<String, List<Integer>> orders, String prefix) {
        List<Open> open = Arrays.asList(new Open(1), new Open(5));
        List<T> extras = new ArrayList<>();
        int[] numbers = {3, 1, 2};
        System.out.println(prefix); // method
        Runnable later = () -> {
            System.out.println(prefix + limit); // lambda
        };
        later.run();
        new Counter().run(4);
    }

    public static void main(String[] args) {
        Shop<String> shop = new Shop<>();
        shop.items.add(new Item("pen", 1));
        shop.items.add(new Item("ink", 5));
        Map<String, List<Integer>> orders = new TreeMap<>();
        orders.put("a", Arrays.asList(1, 2));
        orders.put("b", Arrays.asList(3));
        shop.sell(orders, "p");
        System.out.println("done"); // static
        System.out.println("last line");
    }
}
"#;

/// `evaluate` 请求（监视）的结果。
fn watch(client: &mut Client, frame: i64, expression: &str) -> String {
    let response = client.response(
        "evaluate",
        json!({"expression": expression, "frameId": frame, "context": "watch"}),
    );
    match response["body"]["result"].as_str() {
        Some(result) if response["success"] == json!(true) => result.to_owned(),
        _ => format!(
            "error: {}",
            response["message"].as_str().unwrap_or_default()
        ),
    }
}

fn stop_at_lambda_test(jdk: &Path, name: &str) -> (Client, PathBuf, i64) {
    let dir = temp_dir(name);
    let source = dir.join("src/demo/Shop.java");
    write(&source, LAMBDA_JAVA);
    let out = dir.join("out");
    javac(jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Shop",
            "projectRoot": dir,
            "sourcePaths": [dir.join("src")],
            "classPaths": [out],
            "javaExec": java(jdk),
        }),
    );
    client.wait_event("initialized");
    let lines: Vec<Value> = ["// method", "// lambda", "// inner", "// static"]
        .iter()
        .map(|mark| json!({"line": line_of(LAMBDA_JAVA, mark)}))
        .collect();
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": lines}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    (client, dir, thread)
}

#[test]
fn lambdas_and_method_references_are_compiled() {
    let jdk = require_jdk!();
    let nestmates = jdk_version(&jdk) >= 15;
    let (mut client, dir, thread) = stop_at_lambda_test(&jdk, "lambda_evaluate");
    let (frame, ..) = client.top_frame(thread);
    for (expression, expected) in [
        // 局部变量带着泛型
        ("orders.values().stream().mapToInt(v -> v.size()).sum()", "3"),
        ("orders.entrySet().stream().map(e -> e.getKey() + e.getValue().get(0)).collect(joining(\",\"))", "\"a1,b3\""),
        ("open.stream().filter(o -> o.size > 2).count()", "1"),
        ("open.stream().mapToInt(Open::size).max().getAsInt()", "5"),
        ("Arrays.stream(numbers).map(n -> n * 2).sum()", "12"),
        ("extras.stream().filter(e -> e != null).count()", "0"),
        // 接收者是变量或 this 的方法引用
        ("Function<String, String> f = prefix::concat; f.apply(\"q\")", "\"pq\""),
        ("Supplier<String> s = this::scopeMethod; s.get()", "\"scope\""),
        // 片段里的名字遮蔽外面的
        ("int total = 0; for (int n : numbers) total += n; int sum = total; Supplier<Integer> s = () -> sum; return s.get();", "6"),
        ("Function<Integer, Integer> f = limit -> limit + 1; f.apply(1)", "2"),
        // 最后调用的是 void 方法，或者没有值
        ("Runnable r = Shop::touch; r.run();", "void"),
        ("calls", "1"),
        ("Runnable r = () -> touch(); r.run(); calls", "2"),
        ("Supplier<Object> s = () -> null; s.get()", "null"),
        // 捕获几个值、lambda 里的 lambda、构造器和可变参数方法的引用、还要实现别的接口
        ("long wide = 5; double half = 0.5; LongFunction<Object> f = v -> v + wide + half + prefix; f.apply(1)", "\"6.5p\""),
        ("Function<Integer, Function<Integer, Integer>> f = a -> b -> a * b + numbers[0]; f.apply(2).apply(5)", "13"),
        ("Function<Integer, Open> f = Open::new; f.apply(7).size", "7"),
        ("Function<Object[], List<Object>> f = Arrays::asList; f.apply(new Object[]{1, 2}).size()", "2"),
        // 继承来的方法：引用里的类和捕获的变量的类型不一样
        ("ArrayList<Integer> l = new ArrayList<>(); Supplier<String> s = l::toString; s.get()", "\"[]\""),
        ("Runnable r = (Runnable & java.io.Serializable) () -> touch(); r instanceof java.io.Serializable", "true"),
    ] {
        assert_eq!(watch(&mut client, frame, expression), expected, "{expression}");
    }
    let private = [
        (
            "items.stream().filter(i -> big(i)).map(i -> tag(i.label())).collect(joining())",
            "\"<ink5>\"",
        ),
        (
            "items.stream().map(Item::label).collect(joining(\"-\"))",
            "\"pen1-ink5\"",
        ),
        ("Supplier<Integer> s = () -> this.limit; s.get()", "2"),
    ];
    for (expression, expected) in private {
        let result = watch(&mut client, frame, expression);
        if nestmates {
            assert_eq!(result, expected, "{expression}");
        } else {
            assert!(result.contains("private"), "{expression}: {result}");
        }
    }
    for (expression, expected) in [
        ("open.stream().map(o -> o.missing).count()", "Compilation failed: cannot find symbol: variable missing"),
        ("Runnable r = () -> { }; prefix = \"x\"; r.run();", "Compilation failed: final parameter prefix may not be assigned"),
        ("open.stream().map(o -> { throw new IllegalStateException(\"no\"); }).count() + open.stream().mapToInt(o -> { throw new IllegalStateException(\"no\"); }).sum()", "Threw exception java.lang.IllegalStateException: no"),
        ("Supplier<Integer> s = () -> spin(); s.get()", "timed out"),
        ("Comparator<String> c = new Comparator<String>() { public int compare(String a, String b) { return 0; } }; Runnable r = () -> { };", "anonymous classes"),
    ] {
        let (frame, ..) = client.top_frame(thread);
        let result = watch(&mut client, frame, expression);
        assert!(result.starts_with("error: ") && result.contains(expected), "{expression}: {result}");
    }
    // 悬停不执行
    let (frame, ..) = client.top_frame(thread);
    let hover = client.response(
        "evaluate",
        json!({"expression": "open.stream().map(o -> o.size)", "frameId": frame, "context": "hover"}),
    );
    assert_eq!(hover["success"], json!(false), "{hover}");

    client.request("continue", json!({"threadId": thread}));
    client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    assert_eq!(
        watch(
            &mut client,
            frame,
            "Supplier<String> s = () -> prefix + scopeMethod(); s.get()"
        ),
        "\"pscope\""
    );

    client.request("continue", json!({"threadId": thread}));
    client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    for expression in [
        "Supplier<String> s = () -> base + step + scopeMethod(); s.get()",
        "Supplier<String> s = () -> this.base + step + Shop.this.scopeMethod(); s.get()",
    ] {
        assert_eq!(
            watch(&mut client, frame, expression),
            "\"14scope\"",
            "{expression}"
        );
    }

    client.request("continue", json!({"threadId": thread}));
    client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    // issue #953：片段里的 lambda 调用另一个 lambda
    let fragment = "Function<String, String> convert = (input) -> {\n    if (input == null) return \"\";\n    else return \"hello \" + input;\n};\nRunnable run = () -> {\n    String welcome = convert.apply(\"alice\");\n    System.out.println(welcome);\n};\nSystem.out.println(shop.scopeMethod());\nrun.run()";
    assert_eq!(watch(&mut client, frame, fragment), "void");
    let result = watch(
        &mut client,
        frame,
        "Supplier<Object> s = () -> this; s.get()",
    );
    assert!(result.contains("`this` is not available here"), "{result}");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    // Windows 上 println 输出的是 \r\n
    let output = client.output.replace("\r\n", "\n");
    assert!(output.contains("scope\nhello alice"), "{output}");
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

/// 和 Spring Boot 的可执行 jar 一样：类路径上只有启动器，程序的类由它自己的类加载器加载。
/// 编译时用工程模型里的输出目录。
#[test]
fn lambdas_work_in_classes_of_a_custom_class_loader() {
    let jdk = require_jdk!();
    let dir = temp_dir("lambda_loader");
    write(
        &dir.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion><groupId>demo</groupId><artifactId>app</artifactId><version>1</version></project>",
    );
    let app = dir.join("src/main/java/demo/App.java");
    let app_text = r#"package demo;

import java.util.*;

public class App {
    private static class Base { }
    static class Service extends Base {
        final List<String> names = new ArrayList<>(Arrays.asList("b", "a"));
        void handle() {
            System.out.println(names); // breakpoint
        }
    }

    public static void main(String[] args) {
        new Service() { }.handle();
    }
}
"#;
    write(&app, app_text);
    let launcher = dir.join("launcher/Launcher.java");
    write(
        &launcher,
        r#"import java.net.*;
import java.nio.file.*;

public class Launcher {
    public static void main(String[] args) throws Exception {
        URL[] urls = { Paths.get(args[0]).toUri().toURL() };
        ClassLoader loader = new URLClassLoader(urls, Launcher.class.getClassLoader());
        loader.loadClass("demo.App").getMethod("main", String[].class).invoke(null, (Object) args);
    }
}
"#,
    );
    let classes = dir.join("target/classes");
    javac(&jdk, &classes, &[&app]);
    let out = dir.join("launcher/out");
    javac(&jdk, &out, &[&launcher]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "Launcher",
            "projectRoot": dir,
            "classPaths": [out],
            "args": [classes],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": app}, "breakpoints": [{"line": line_of(app_text, "// breakpoint")}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    assert_eq!(
        watch(
            &mut client,
            frame,
            "names.stream().map(n -> n + n).sorted().findFirst().get()"
        ),
        "\"aa\""
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}
