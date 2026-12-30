//! The import doesn't wait for `mvn`: it is published with what the local repository has, and `mvn`
//! runs afterwards. The Maven here is a script that waits until the test lets it go on.

// The fake Maven is a shell script.
#![cfg(unix)]

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

use serde_json::{json, Value};

/// `dependency:resolve` installs what is in `remote`; every run fails, as with a missing sibling.
const MVN: &str = r#"#!/bin/sh
echo "$$ $*" >> "$FAKE_MAVEN/runs"
while [ ! -f "$FAKE_MAVEN/go" ]; do sleep 0.02; done
case "$*" in
  *dependency:resolve*) cp -R "$FAKE_MAVEN/remote/." "$FAKE_MAVEN/m2" ;;
esac
exit 1
"#;

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The class file of `public class <name> {}`.
fn class_file(name: &str) -> Vec<u8> {
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52, 0, 5];
    for (index, name) in [(2, name), (4, "java/lang/Object")] {
        bytes.extend([7, 0, index, 1]);
        bytes.extend((name.len() as u16).to_be_bytes());
        bytes.extend(name.as_bytes());
    }
    bytes.extend([0, 0x21, 0, 1, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

/// A jar with the classes `lib.<Class>`.
fn write_jar(path: &Path, classes: &[&str]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    for class in classes {
        jar.start_file(format!("lib/{class}.class"), options)
            .unwrap();
        jar.write_all(&class_file(&format!("lib/{class}"))).unwrap();
    }
    jar.finish().unwrap();
}

fn pom(artifact: &str, dependencies: &[&str]) -> String {
    let dependencies: String = dependencies
        .iter()
        .map(|name| format!("<dependency><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version></dependency>"))
        .collect();
    format!("<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version><dependencies>{dependencies}</dependencies></project>")
}

struct Workspace {
    dir: PathBuf,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Workspace {
    /// `files` are in the opened folder; `remote` lists what Maven can download, each artifact with
    /// the class `lib.<Class>`.
    fn new(name: &str, files: &[(&str, &str)], remote: &[(&str, &str)]) -> Workspace {
        let dir = std::env::temp_dir().join(format!("ja-bg-maven-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("m2")).unwrap();
        std::fs::create_dir_all(dir.join("remote")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let mvn = dir.join("maven/bin/mvn");
        write(&mvn, MVN);
        std::fs::set_permissions(&mvn, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (path, text) in files {
            write(&dir.join("project").join(path), text);
        }
        for (artifact, class) in remote {
            let base = dir.join(format!("remote/g/{artifact}/1/{artifact}-1"));
            write(&base.with_extension("pom"), pom(artifact, &[]));
            write_jar(&base.with_extension("jar"), &[class]);
        }
        Workspace { dir }
    }

    fn file(&self, path: &str) -> PathBuf {
        self.dir.join("project").join(path)
    }

    /// Lets the waiting Maven run, and the later ones, finish.
    fn finish_maven(&self) {
        write(&self.dir.join("go"), "");
    }

    /// The process id and the arguments of each Maven run so far.
    fn runs(&self) -> Vec<(i32, String)> {
        let text = std::fs::read_to_string(self.dir.join("runs")).unwrap_or_default();
        text.lines()
            .map(|line| {
                let (pid, args) = line.split_once(' ').unwrap();
                (pid.parse().unwrap(), args.to_owned())
            })
            .collect()
    }

    fn wrapper(&self, script: &str) {
        write(&self.file("mvnw"), script);
    }

    fn wait_for_run(&self) -> i32 {
        eventually(|| self.runs().first().map(|(pid, _)| *pid))
    }
}

fn eventually<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_until_gone(pid: i32) {
    eventually(|| (unsafe { libc::kill(pid, 0) } != 0).then_some(()));
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

struct Server {
    process: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: i64,
    /// Progress tokens with `begin` or `end`, and the messages shown, in order
    log: Vec<String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    fn start(ws: &Workspace) -> Server {
        Server::start_with(ws, Some(&ws.dir.join("maven")))
    }

    /// Without `maven`, the project's wrapper or the `mvn` on `PATH` is used.
    fn start_with(ws: &Workspace, maven: Option<&Path>) -> Server {
        let path = std::env::var_os("PATH").unwrap();
        let path = std::iter::once(ws.dir.join("maven/bin")).chain(std::env::split_paths(&path));
        let home = ws.dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut process = Command::new(env!("CARGO_BIN_EXE_java-analyzer"))
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("FAKE_MAVEN", &ws.dir)
            .env("PATH", std::env::join_paths(path).unwrap())
            .env_remove("MAVEN_HOME")
            .env_remove("M2_HOME")
            .env_remove("MAVEN_OPTS")
            .env_remove("MAVEN_ARGS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Server {
            stdin: process.stdin.take().unwrap(),
            stdout: BufReader::new(process.stdout.take().unwrap()),
            process,
            id: 0,
            log: Vec::new(),
        };
        let id = server.request(
            "initialize",
            json!({
                "capabilities": {
                    "window": {"workDoneProgress": true},
                    "textDocument": {"diagnostic": {}},
                    "workspace": {
                        "diagnostics": {"refreshSupport": true},
                        "didChangeWatchedFiles": {"dynamicRegistration": true},
                    },
                },
                "rootUri": uri(&ws.dir.join("project")),
                "initializationOptions": {
                    "downloadSources": false,
                    "maven": {"home": maven, "localRepository": ws.dir.join("m2")},
                },
            }),
        );
        server.response(id);
        server.notify("initialized", json!({}));
        server
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> i64 {
        self.id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}));
        self.id
    }

    /// The next message from the server; its requests are answered with `null`.
    fn read(&mut self) -> Value {
        let mut length = 0;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "server exited");
            match line.trim().split_once(": ") {
                Some(("Content-Length", value)) => length = value.parse().unwrap(),
                Some(_) => {}
                None => break,
            }
        }
        let mut body = vec![0; length];
        self.stdout.read_exact(&mut body).unwrap();
        let message: Value = serde_json::from_slice(&body).unwrap();
        if message.get("method").is_some() && message.get("id").is_some() {
            self.send(json!({"jsonrpc": "2.0", "id": message["id"], "result": null}));
        }
        let params = &message["params"];
        if message["method"] == "$/progress" {
            let token = params["token"].as_str().unwrap();
            let token = token.trim_start_matches("java-analyzer/");
            let kind = params["value"]["kind"].as_str().unwrap();
            self.log.push(format!("{token} {kind}"));
        } else if message["method"] == "window/showMessage" {
            self.log
                .push(params["message"].as_str().unwrap().to_owned());
        }
        message
    }

    fn response(&mut self, id: i64) -> Value {
        loop {
            let message = self.read();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    /// Reads until `entry` is in the log for the `count`th time.
    fn wait_for(&mut self, entry: &str, count: usize) {
        while self.count(entry) < count {
            self.read();
        }
    }

    fn count(&self, entry: &str) -> usize {
        self.log.iter().filter(|e| *e == entry).count()
    }

    fn open(&mut self, path: &Path) {
        let text = std::fs::read_to_string(path).unwrap();
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri(path), "languageId": "java", "version": 1, "text": text}}),
        );
    }

    /// The names from `lib` that `path` reports as unresolved.
    fn unresolved(&mut self, path: &Path) -> Vec<String> {
        loop {
            let params = json!({"textDocument": {"uri": uri(path)}});
            let id = self.request("textDocument/diagnostic", params);
            let response = self.response(id);
            // Cancelled by a change that arrived meanwhile
            if response["error"]["code"] == -32801 {
                continue;
            }
            let items = response["result"]["items"].as_array().unwrap();
            let unresolved = items.iter().filter(|d| d["code"] == "unresolved-import");
            let messages = unresolved.map(|d| d["message"].as_str().unwrap());
            return messages
                .filter_map(|m| Some(m.split_once("`lib.")?.1.split('`').next()?.to_owned()))
                .collect();
        }
    }

    fn change_pom(&mut self, ws: &Workspace, text: &str) {
        write(&ws.file("pom.xml"), text);
        let changed = json!([{"uri": uri(&ws.file("pom.xml")), "type": 2}]);
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes": changed}),
        );
    }

    fn request_class_path(&mut self, path: &Path) -> i64 {
        self.request(
            "java-analyzer/projectClasspath",
            json!({"uri": uri(path), "scope": "test"}),
        )
    }

    fn class_path(&mut self, id: i64) -> String {
        self.response(id)["result"]["classPaths"].to_string()
    }

    fn exit(mut self) {
        let id = self.request("shutdown", Value::Null);
        self.response(id);
        self.notify("exit", Value::Null);
        self.process.wait().unwrap();
    }
}

const USES: &str = "package app;\n\nimport lib.Missing;\nimport lib.Thing;\n\nclass Uses {}\n";

#[test]
fn a_downloaded_dependency_reaches_the_class_path() {
    let app = pom("app", &["thing", "gone"]);
    let files = [
        ("pom.xml", app.as_str()),
        ("src/main/java/app/Uses.java", USES),
    ];
    let ws = Workspace::new("download", &files, &[("thing", "Thing")]);
    let uses = ws.file("src/main/java/app/Uses.java");
    let mut server = Server::start(&ws);
    server.wait_for("load end", 1);
    ws.wait_for_run();
    server.wait_for("maven begin", 1);
    assert_eq!(server.count("maven end"), 0);

    // Both imports may come from the missing artifact
    server.open(&uses);
    assert_eq!(server.unresolved(&uses), [""; 0]);
    let class_path = server.request_class_path(&uses);
    ws.finish_maven();
    let class_path = server.class_path(class_path);
    assert!(class_path.contains("thing-1.jar"), "{class_path}");
    assert_eq!(server.count("load end"), 2, "{:?}", server.log);
    assert_eq!(server.unresolved(&uses), ["Missing"]);
    // One download, then the class path of the project
    assert_eq!(ws.runs().len(), 2, "{:?}", ws.runs());
    // What is still missing and the failed run are each reported once
    let progress = ["load ", "maven ", "index "];
    let shown = server.log.iter();
    let shown = shown.filter(|entry| !progress.iter().any(|token| entry.starts_with(token)));
    let shown: Vec<&String> = shown
        .filter(|m| m.contains("g:gone:1") || m.contains("mvn"))
        .collect();
    assert_eq!(shown.len(), 2, "{shown:?}");
    server.exit();
}

#[test]
fn a_run_that_adds_nothing_does_not_import_again() {
    let (core, app) = (
        pom("core-lib", &[]),
        pom("server-app", &["core-lib", "gone"]),
    );
    let files = [
        ("core-lib/pom.xml", core.as_str()),
        (
            "core-lib/src/main/java/lib/Core.java",
            "package lib;\n\npublic class Core {}\n",
        ),
        ("server-app/pom.xml", app.as_str()),
        (
            "server-app/src/main/java/app/Uses.java",
            "package app;\n\nimport lib.Core;\nimport lib.Missing;\n\nclass Uses {}\n",
        ),
    ];
    let ws = Workspace::new("nothing", &files, &[]);
    let uses = ws.file("server-app/src/main/java/app/Uses.java");
    let mut server = Server::start(&ws);
    server.wait_for("load end", 1);
    server.wait_for("maven begin", 1);
    server.open(&uses);
    assert_eq!(server.unresolved(&uses), [""; 0]);
    ws.finish_maven();
    server.wait_for("maven end", 1);
    assert_eq!(server.unresolved(&uses), ["Missing"]);
    assert_eq!(server.count("load begin"), 1, "{:?}", server.log);
    let missing = server.log.iter().filter(|m| m.contains("g:gone:1"));
    assert_eq!(missing.count(), 1, "{:?}", server.log);
    let runs = ws.runs().len();

    // The result is kept for the next import
    write(&ws.file("server-app/pom.xml"), app + "\n");
    let changed = json!([{"uri": uri(&ws.file("server-app/pom.xml")), "type": 2}]);
    server.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": changed}),
    );
    server.wait_for("load end", 2);
    assert_eq!(server.unresolved(&uses), ["Missing"]);
    assert_eq!(server.count("maven begin"), 1, "{:?}", server.log);
    assert_eq!(ws.runs().len(), runs);
    server.exit();
}

#[test]
fn a_newer_import_replaces_the_running_maven() {
    let before = pom("app", &["thing"]);
    let files = [
        ("pom.xml", before.as_str()),
        ("src/main/java/app/Uses.java", USES),
    ];
    let remote = [("thing", "Thing"), ("other", "Other")];
    let ws = Workspace::new("replaced", &files, &remote);
    let uses = ws.file("src/main/java/app/Uses.java");
    let mut server = Server::start(&ws);
    server.wait_for("maven begin", 1);
    let first = ws.wait_for_run();

    write(&ws.file("pom.xml"), pom("app", &["other"]));
    let changed = json!([{"uri": uri(&ws.file("pom.xml")), "type": 2}]);
    server.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": changed}),
    );
    server.wait_for("load end", 2);
    server.wait_for("maven begin", 2);
    assert_eq!(server.count("maven end"), 1, "{:?}", server.log);
    wait_until_gone(first);
    let class_path = server.request_class_path(&uses);
    ws.finish_maven();
    let class_path = server.class_path(class_path);
    assert!(class_path.contains("other-1.jar"), "{class_path}");
    assert!(!class_path.contains("thing-1.jar"), "{class_path}");
    assert_eq!(server.count("maven end"), 2, "{:?}", server.log);
    assert_eq!(server.count("load end"), 3, "{:?}", server.log);
    server.exit();
}

/// Only the changed project is resolved again, and the other one still waits for Maven.
#[test]
fn another_project_changes_while_maven_runs() {
    let (other, app) = (pom("other", &[]), pom("app", &["thing", "gone"]));
    let files = [
        ("other/pom.xml", other.as_str()),
        ("app/pom.xml", app.as_str()),
        ("app/src/main/java/app/Uses.java", USES),
    ];
    let ws = Workspace::new("another", &files, &[("thing", "Thing")]);
    let uses = ws.file("app/src/main/java/app/Uses.java");
    let mut server = Server::start(&ws);
    server.wait_for("maven begin", 1);
    let first = ws.wait_for_run();

    write(&ws.file("other/pom.xml"), other + "\n");
    let changed = json!([{"uri": uri(&ws.file("other/pom.xml")), "type": 2}]);
    server.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": changed}),
    );
    server.wait_for("load end", 2);
    server.wait_for("maven begin", 2);
    wait_until_gone(first);
    server.open(&uses);
    assert_eq!(server.unresolved(&uses), [""; 0]);
    let class_path = server.request_class_path(&uses);
    ws.finish_maven();
    let class_path = server.class_path(class_path);
    assert!(class_path.contains("thing-1.jar"), "{class_path}");
    assert_eq!(server.count("load end"), 3, "{:?}", server.log);
    assert_eq!(server.unresolved(&uses), ["Missing"]);
    server.exit();
}

#[test]
fn exiting_stops_the_running_maven() {
    let app = pom("app", &["thing"]);
    let ws = Workspace::new("exit", &[("pom.xml", app.as_str())], &[]);
    let mut server = Server::start(&ws);
    server.wait_for("load end", 1);
    let run = ws.wait_for_run();
    server.exit();
    wait_until_gone(run);
}

/// `mvn -v` answers at once: that is how the server tells which Maven can run.
fn answering_version(ws: &Workspace) {
    let answer = "#!/bin/sh\n[ \"$1\" = -v ] && exit 0\n";
    write(
        &ws.dir.join("maven/bin/mvn"),
        MVN.replacen("#!/bin/sh\n", answer, 1),
    );
}

/// A wrapper checked out with CRLF line endings.
const BROKEN_WRAPPER: &str = "#!/bin/sh\r\nexit 1\r\n";

#[test]
fn a_broken_wrapper_is_replaced_in_the_background() {
    let app = pom("app", &["thing", "gone"]);
    let files = [
        ("pom.xml", app.as_str()),
        ("src/main/java/app/Uses.java", USES),
    ];
    let ws = Workspace::new("broken-wrapper", &files, &[("thing", "Thing")]);
    answering_version(&ws);
    ws.wrapper(BROKEN_WRAPPER);
    write(
        &ws.dir.join("home/.m2/settings.xml"),
        "<settings><profiles><profile><id>nexus</id><properties><a>b</a></properties></profile></profiles><activeProfiles><activeProfile>nexus</activeProfile></activeProfiles></settings>",
    );
    write(&ws.dir.join("maven/conf/settings.xml"), "<settings/>");
    let uses = ws.file("src/main/java/app/Uses.java");
    let mut server = Server::start_with(&ws, None);
    server.wait_for("load end", 1);
    ws.wait_for_run();
    server.wait_for("maven begin", 1);
    assert_eq!(server.count("maven end"), 0);
    let class_path = server.request_class_path(&uses);
    ws.finish_maven();
    let class_path = server.class_path(class_path);
    assert!(class_path.contains("thing-1.jar"), "{class_path}");
    assert_eq!(server.count("maven begin"), 1, "{:?}", server.log);
    assert_eq!(server.count("load end"), 2, "{:?}", server.log);
    assert_eq!(ws.runs().len(), 2, "{:?}", ws.runs());
    let missing = server.log.iter().filter(|m| m.contains("g:gone:1"));
    assert_eq!(missing.count(), 1, "{:?}", server.log);
    server.exit();
}

#[test]
fn the_replacement_of_a_broken_wrapper_is_stopped() {
    let app = pom("app", &["thing"]);
    let ws = Workspace::new("stop-replacement", &[("pom.xml", app.as_str())], &[]);
    answering_version(&ws);
    ws.wrapper(BROKEN_WRAPPER);
    let mut server = Server::start_with(&ws, None);
    server.wait_for("maven begin", 1);
    let first = ws.wait_for_run();
    server.change_pom(&ws, &pom("app", &["other"]));
    server.wait_for("maven begin", 2);
    wait_until_gone(first);
    let second = eventually(|| ws.runs().get(1).map(|(pid, _)| *pid));
    server.exit();
    wait_until_gone(second);
}

/// A wrapper stopped while it is being tried is not a broken one.
#[test]
fn a_stopped_wrapper_is_still_used() {
    let app = pom("app", &["thing"]);
    let ws = Workspace::new("stopped-wrapper", &[("pom.xml", app.as_str())], &[]);
    answering_version(&ws);
    ws.wrapper(
        r#"#!/bin/sh
echo "$$ wrapper $*" >> "$FAKE_MAVEN/runs"
[ "$1" = -v ] || exit 1
while [ ! -f "$FAKE_MAVEN/go" ]; do sleep 0.02; done
"#,
    );
    let mut server = Server::start_with(&ws, None);
    server.wait_for("maven begin", 1);
    let trial = eventually(|| ws.runs().get(1).cloned());
    assert_eq!(trial.1, "wrapper -v");
    server.change_pom(&ws, &format!("{app}\n"));
    server.wait_for("maven begin", 2);
    wait_until_gone(trial.0);
    ws.finish_maven();
    server.wait_for("maven end", 2);
    let runs = ws.runs();
    assert!(runs.len() > 3, "{runs:?}");
    // The artifact is not remembered as one that cannot be downloaded
    assert!(runs[2].1.contains("dependency:resolve"), "{runs:?}");
    assert!(
        runs.iter().all(|(_, args)| args.starts_with("wrapper ")),
        "{runs:?}"
    );
    // Only the second run is reported, and that before this answer
    let id = server.request_class_path(&ws.file("pom.xml"));
    server.response(id);
    let missing = server.log.iter().filter(|m| m.contains("g:thing:1"));
    assert_eq!(missing.count(), 1, "{:?}", server.log);
    server.exit();
}

#[test]
fn two_mavens_that_cannot_run_are_reported_once() {
    let app = pom("app", &["thing"]);
    let ws = Workspace::new("both-broken", &[("pom.xml", app.as_str())], &[]);
    write(&ws.dir.join("maven/bin/mvn"), "#!/bin/sh\nexit 1\n");
    ws.wrapper(BROKEN_WRAPPER);
    let mut server = Server::start_with(&ws, None);
    server.wait_for("maven end", 1);
    assert_eq!(server.count("load end"), 1, "{:?}", server.log);
    // Everything about that run has been sent before this answer
    let id = server.request_class_path(&ws.file("pom.xml"));
    server.response(id);
    for text in ["g:thing:1", "mvn"] {
        let shown = server.log.iter().filter(|m| m.contains(text));
        assert_eq!(shown.count(), 1, "{:?}", server.log);
    }
    server.exit();
}

/// One-shot commands need the complete result.
#[test]
fn the_class_path_command_waits_for_maven() {
    let app = pom("app", &["thing"]);
    let ws = Workspace::new(
        "command",
        &[("pom.xml", app.as_str())],
        &[("thing", "Thing")],
    );
    ws.finish_maven();
    write(
        &ws.file("java-analyzer.toml"),
        format!(
            "[maven]\nhome = {:?}\nlocal_repository = {:?}\n",
            ws.dir.join("maven"),
            ws.dir.join("m2")
        ),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_java-analyzer"))
        .arg("classpath")
        .arg(ws.dir.join("project"))
        .env("FAKE_MAVEN", &ws.dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("thing-1.jar"), "{text}");
}

/// The jar of a module has a part of a library in it that Maven downloads only now. The users of the
/// jar see that part, not the whole library.
#[test]
fn packaged_library_arrives_later() {
    let packer = pom("packer", &["dep"]).replace(
        "</version></dependency>",
        "</version><optional>true</optional></dependency>",
    );
    let root = pom("root", &[]).replace(
        "<dependencies>",
        "<packaging>pom</packaging><modules><module>packer</module><module>app</module></modules><dependencies>",
    );
    let user = "import lib.Original;\nimport lib.Extra;\nimport lib.Moved;\nimport lib.Missing;\nclass Use {}\n";
    let ws = Workspace::new(
        "packaged",
        &[
            ("pom.xml", &root),
            ("packer/pom.xml", &packer),
            ("packer/src/main/java/Own.java", "class Own {}"),
            ("app/pom.xml", &pom("app", &["packer"])),
            ("app/src/main/java/Use.java", user),
        ],
        &[("dep", "Original")],
    );
    write_jar(
        &ws.dir.join("remote/g/dep/1/dep-1.jar"),
        &["Original", "Extra"],
    );
    write_jar(
        &ws.file("packer/target/packer-1.jar"),
        &["Original", "Moved"],
    );
    let mut server = Server::start(&ws);
    ws.wait_for_run();
    let user = ws.file("app/src/main/java/Use.java");
    server.open(&user);
    ws.finish_maven();
    server.wait_for("load end", 2);
    assert_eq!(server.unresolved(&user), ["Extra", "Missing"]);
    server.exit();
}
