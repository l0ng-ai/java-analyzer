//! `--shared` 的 daemon 里每个窗口只看得到自己的工程：两个窗口一起开，结果和各开一个进程时一样。

use super::*;

const CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";
const JAR_CONFIG: &str =
    "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/deps.jar\"]\n";

fn daemon() -> SharedDaemon {
    SharedDaemon::start_detached(Duration::from_secs(2))
}

fn project(files: &[(String, String)]) -> TempProject {
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&**p, &**t)).collect();
    TempProject::new(&files)
}

fn file(path: impl Into<String>, text: impl Into<String>) -> (String, String) {
    (path.into(), text.into())
}

/// `count` 个文件，每个在自己的包里声明一个公开类 `name`（`{n}` 换成序号）。
fn crowd(root: &str, count: usize, name: &str) -> Vec<(String, String)> {
    (0..count)
        .map(|n| {
            let name = name.replace("{n}", &format!("{n:04}"));
            file(
                format!("{root}/src/crowd/p{n}/{name}.java"),
                format!("package crowd.p{n};\n\npublic class {name} {{\n}}\n"),
            )
        })
        .collect()
}

/// 等这个窗口的根导入完：`projectClasspath` 在导入期间推迟回答。
fn wait_imported(client: &mut Client, root: &Path) {
    let uri = Url::from_file_path(root).unwrap();
    let id = client.send_request("java-analyzer/projectClasspath", json!({ "uri": uri }));
    client.wait_response(&id);
}

fn connect(daemon: &SharedDaemon, root: &Path) -> Client {
    let mut client = daemon.connect(root);
    wait_imported(&mut client, root);
    client
}

/// `workspace/symbol` 的结果：名字和文件。
fn symbols(client: &mut Client, query: &str) -> Vec<(String, String)> {
    let found = client.request_raw("workspace/symbol", json!({ "query": query }));
    let found = found.as_array().cloned().unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    found
        .iter()
        .map(|symbol| (text(&symbol["name"]), text(&symbol["location"]["uri"])))
        .collect()
}

/// 名字里有 `query` 的结果（模糊检索还会给出 JDK 里不相干的类），按名字排序。
fn names(client: &mut Client, query: &str) -> Vec<String> {
    let query_lower = query.to_lowercase();
    let mut names: Vec<String> = symbols(client, query)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name.to_lowercase().contains(&query_lower))
        .collect();
    names.sort();
    names
}

/// `text` 里 `needle` 之后的补全。
fn completions(client: &mut Client, url: &Url, text: &str, needle: &str) -> Vec<String> {
    let result = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(text, needle, 0, needle.len() as u32),
        }),
    );
    let items = result["items"].as_array().cloned().unwrap_or_default();
    let label = |item: &Value| item["label"].as_str().unwrap().to_owned();
    items.iter().map(label).collect()
}

fn change_folders(client: &Client, added: &[&Path], removed: &[&Path]) {
    let folders = |paths: &[&Path]| -> Vec<Value> {
        let folder =
            |path: &&Path| json!({ "uri": Url::from_file_path(path).unwrap(), "name": "" });
        paths.iter().map(folder).collect()
    };
    client.notify_raw(
        "workspace/didChangeWorkspaceFolders",
        json!({ "event": { "added": folders(added), "removed": folders(removed) } }),
    );
}

fn close(client: &Client, url: &Url) {
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": url } }),
    );
}

/// 两个窗口各自收到自己打开的文件的诊断。同一个文件可以同时在两个窗口打开。
#[test]
fn pushed_diagnostics_follow_open_documents() {
    let text = "package app; class A { Missing value; }";
    let project = TempProject::new(&[
        ("one/java-analyzer.toml", CONFIG),
        ("one/src/app/A.java", text),
        ("two/java-analyzer.toml", CONFIG),
        (
            "two/src/app/B.java",
            "package app; class B { Other value; }",
        ),
    ]);
    let daemon = daemon();
    let mut one = connect(&daemon, &project.path("one"));
    let a = project.url("one/src/app/A.java");
    let b = project.url("two/src/app/B.java");
    let publish = "textDocument/publishDiagnostics";
    one.open(&a, text);
    one.wait_notification(publish, |p| p["uri"] == json!(a));

    let mut two = connect(&daemon, &project.path("two"));
    two.open(&b, "package app; class B { Other value; }");
    two.wait_notification(publish, |p| p["uri"] == json!(b));
    wait_imported(&mut one, &project.path("one"));
    for (client, own) in [(&one, &a), (&two, &b)] {
        for n in &client.notifications {
            if n.method == publish {
                assert_eq!(n.params["uri"], json!(own));
            }
        }
    }

    // 文本没有变化，新打开它的窗口也要收到一份。
    two.open(&a, text);
    two.wait_notification(publish, |p| p["uri"] == json!(a));
    close(&two, &a);
    two.wait_notification(publish, |p| p["uri"] == json!(a) && p["version"].is_null());
    drop((one, two));
    daemon.join();
}

/// 另一个窗口里排在前面的类、端点超过一次返回的上限时，不能把自己的挤掉。
#[test]
fn symbols_and_endpoints_are_not_crowded_out() {
    let endpoints: String = (0..200)
        .map(|n| format!("    @GetMapping(\"/api/{n}\")\n    void e{n}() {{}}\n"))
        .collect();
    let mut files = crowd("other", 200, "Wotsit");
    files.extend([
        file("other/java-analyzer.toml", CONFIG),
        file(
            "other/src/web/Other.java",
            format!("package web;\n\n@RestController\nclass Other {{\n{endpoints}}}\n"),
        ),
        file("own/java-analyzer.toml", CONFIG),
        file(
            "own/src/own/WotsitOwn.java",
            "package own;\n\npublic class WotsitOwn {\n    void wotsitMember() {}\n}\n",
        ),
        file(
            "own/src/web/Own.java",
            "package web;\n\n@RestController\nclass Own {\n    @GetMapping(\"/api/own/orders\")\n    void own() {}\n}\n",
        ),
    ]);
    let project = project(&files);
    let daemon = daemon();
    let mut other = connect(&daemon, &project.path("other"));
    let mut own = connect(&daemon, &project.path("own"));

    assert_eq!(names(&mut own, "Wotsit"), ["WotsitOwn"]);
    assert_eq!(names(&mut own, "wotsit"), ["WotsitOwn", "wotsitMember"]);
    assert_eq!(names(&mut own, "/api"), ["GET /api/own/orders"]);
    let others = names(&mut other, "Wotsit");
    assert_eq!(others.len(), 128);
    assert!(others.iter().all(|name| name == "Wotsit"), "{others:?}");
    drop((other, own));
    daemon.join();
}

/// 未导入的类型和静态成员的补全：300 个对 1 个。
#[test]
fn completion_is_not_crowded_out() {
    let main = "package own;\n\nclass Main {\n    Object a = Crowd;\n    Object b = crowdSt;\n}\n";
    let mut files = crowd("other", 300, "Crowd{n}");
    for (_, text) in &mut files {
        *text = text.replace(
            "{\n}",
            "{\n    public static int crowdStatic() { return 1; }\n}",
        );
    }
    files.extend([
        file("other/java-analyzer.toml", CONFIG),
        file("own/java-analyzer.toml", CONFIG),
        file("own/src/own/Main.java", main),
        file(
            "own/src/lib/CrowdOwnLonger.java",
            "package lib;\n\npublic class CrowdOwnLonger {\n    public static int crowdStaticOwn() { return 1; }\n}\n",
        ),
    ]);
    let project = project(&files);
    let daemon = daemon();
    let other = connect(&daemon, &project.path("other"));
    let mut own = connect(&daemon, &project.path("own"));
    let url = project.url("own/src/own/Main.java");
    own.open(&url, main);

    let types = completions(&mut own, &url, main, "= Crowd");
    assert_eq!(types, ["CrowdOwnLonger"]);
    let members = completions(&mut own, &url, main, "= crowdSt");
    assert!(
        members
            .iter()
            .any(|label| label.starts_with("crowdStaticOwn")),
        "{members:?}"
    );
    drop((other, own));
    daemon.join();
}

/// 自动计算整个工程诊断的文件数上限只算自己的文件，也只报自己的。
#[test]
fn workspace_diagnostics_count_own_files() {
    let mut files = crowd("other", 3001, "Bulk{n}");
    let broken = "package own;\n\nclass Broken {\n    int x = ;\n}\n";
    files.extend([
        file("other/java-analyzer.toml", CONFIG),
        file("own/java-analyzer.toml", CONFIG),
        file("own/src/own/Broken.java", broken),
        file("third/java-analyzer.toml", CONFIG),
        file("third/src/own/Broken.java", broken),
    ]);
    let project = project(&files);
    let daemon = daemon();
    let third = connect(&daemon, &project.path("third"));
    let mut own = connect(&daemon, &project.path("own"));
    let reported = |client: &mut Client| -> Vec<Value> {
        let report = client.request_raw("workspace/diagnostic", json!({ "previousResultIds": [] }));
        let items = report["items"].as_array().cloned().unwrap_or_default();
        items.iter().map(|item| item["uri"].clone()).collect()
    };
    let expected = [json!(project.url("own/src/own/Broken.java"))];
    assert_eq!(reported(&mut own), expected);
    let mut other = connect(&daemon, &project.path("other"));
    assert_eq!(reported(&mut own), expected);
    assert!(reported(&mut other).is_empty());
    drop((other, own, third));
    daemon.join();
}

/// 同一个工程的两份检出：同名的类各自只看到自己那份。
#[test]
fn two_checkouts_with_the_same_classes() {
    let same = "package app;\n\npublic class SameName {\n    void sameMember() {}\n}\n";
    let project = project(&[
        file("one/java-analyzer.toml", CONFIG),
        file("one/src/app/SameName.java", same),
        file("two/java-analyzer.toml", CONFIG),
        file("two/src/app/SameName.java", same),
    ]);
    let daemon = daemon();
    let mut one = connect(&daemon, &project.path("one"));
    let mut two = connect(&daemon, &project.path("two"));
    for (client, root) in [(&mut one, "one"), (&mut two, "two")] {
        let url = project.url(&format!("{root}/src/app/SameName.java"));
        for name in ["SameName", "sameMember"] {
            assert_eq!(symbols(client, name), [(name.to_owned(), url.to_string())]);
        }
    }
    drop((one, two));
    daemon.join();
}

/// 只有另一个窗口依赖的 jar 不列；两边的 jar 里有同名的类时各自给自己的那份。
#[test]
fn library_classes_follow_the_dependencies_of_the_window() {
    let main = "package own;\n\nclass Main {\n    Object a = Needle;\n}\n";
    let twin = "package both;\n\npublic class Twin {}\n";
    let masked = "package both;\n\npublic class Masked {}\n";
    let project = project(&[
        file("other/java-analyzer.toml", JAR_CONFIG),
        file("other/src/both/Twin.java", twin),
        file("other/src/both/Masked.java", masked),
        file("own/java-analyzer.toml", JAR_CONFIG),
        file("own/src/both/Twin.java", twin),
        file("own/src/own/Main.java", main),
    ]);
    let both = ["both/Shared", "both/Twin"].map(str::to_owned);
    let mut other_classes: Vec<String> = (0..300).map(|n| format!("p{n}/Needle")).collect();
    other_classes.extend(both.clone());
    let mut own_classes = vec!["dep/NeedleOwn".to_owned(), "both/Masked".to_owned()];
    own_classes.extend(both);
    for (root, classes) in [("other", &other_classes), ("own", &own_classes)] {
        let entries: Vec<(String, Vec<u8>)> = classes
            .iter()
            .map(|name| (format!("{name}.class"), class_bytes(name)))
            .collect();
        let entries: Vec<(&str, Vec<u8>)> =
            entries.iter().map(|(n, b)| (&**n, b.clone())).collect();
        write_jar(&project.path(&format!("{root}/lib/deps.jar")), &entries);
    }
    let daemon = daemon();
    let mut other = connect(&daemon, &project.path("other"));
    let mut own = connect(&daemon, &project.path("own"));
    let url = project.url("own/src/own/Main.java");
    own.open(&url, main);

    let needles = names(&mut own, "Needle");
    assert_eq!(needles, ["NeedleOwn"]);
    assert_eq!(completions(&mut own, &url, main, "= Needle"), ["NeedleOwn"]);
    let found = |client: &mut Client, query: &str| -> Vec<String> {
        let mut found = symbols(client, query);
        found.retain(|(name, _)| name == query);
        found.into_iter().map(|(_, uri)| uri).collect()
    };
    let shared = [&mut other, &mut own].map(|client| found(client, "Shared"));
    assert_eq!(shared.each_ref().map(Vec::len), [1, 1], "{shared:?}");
    assert_ne!(shared[0], shared[1], "两个窗口打开的是同一个 jar 里的类");
    // 自己的源码和 jar 里都有：和单独打开时一样，两条都指向源码
    for (client, root) in [(&mut other, "other"), (&mut own, "own")] {
        let source = project
            .url(&format!("{root}/src/both/Twin.java"))
            .to_string();
        assert_eq!(found(client, "Twin"), [source.clone(), source]);
    }
    // 源码只在别的窗口里：自己的是 jar 里那一份
    let masked = found(&mut own, "Masked");
    assert_eq!(masked.len(), 1, "{masked:?}");
    assert!(!masked[0].contains("/src/both/"), "{masked:?}");
    drop((other, own));
    daemon.join();
}

/// 没有 import 的静态成员只来自自己的文件 import 过的类：别的窗口 import 过的不算。
#[test]
fn static_members_come_from_the_imports_of_the_window() {
    let own_main = "package own;\n\nclass Main {\n    Object a = newFixedThreadP;\n}\n";
    let other_main = "package app;\n\nimport java.util.concurrent.Executors;\n\nclass A {\n    Object a = newFixedThreadP;\n    Object b = Executors.class;\n}\n";
    let project = project(&[
        file("other/java-analyzer.toml", CONFIG),
        file("other/src/app/A.java", other_main),
        file("own/java-analyzer.toml", CONFIG),
        file("own/src/own/Main.java", own_main),
    ]);
    let daemon = daemon();
    let mut other = connect(&daemon, &project.path("other"));
    let mut own = connect(&daemon, &project.path("own"));
    let other_url = project.url("other/src/app/A.java");
    let own_url = project.url("own/src/own/Main.java");
    other.open(&other_url, other_main);
    own.open(&own_url, own_main);
    let cursor = "= newFixedThreadP";
    assert!(!completions(&mut other, &other_url, other_main, cursor).is_empty());
    assert_eq!(completions(&mut own, &own_url, own_main, cursor), [""; 0]);
    drop((other, own));
    daemon.join();
}

/// 两个窗口的 jar 里有同名的类 `api/C{n}`：每份各有一个静态方法，名字由 `method(窗口, n)` 给。返回
/// `own` 里在 `cursor` 处的补全。`own` 后打开，主副本是 `other` 的那份。
fn static_completions_with_two_versions(
    count: usize,
    method: impl Fn(&str, usize) -> String,
    prefix: &str,
) -> Vec<String> {
    let imports: String = (0..count).map(|n| format!("import api.C{n};\n")).collect();
    let main = format!("package own;\n\n{imports}\nclass Main {{\n    Object a = {prefix};\n}}\n");
    let project = project(&[
        file("other/java-analyzer.toml", JAR_CONFIG),
        file("other/src/own/Main.java", &*main),
        file("own/java-analyzer.toml", JAR_CONFIG),
        file("own/src/own/Main.java", &*main),
    ]);
    for root in ["other", "own"] {
        let classes: Vec<(String, Vec<u8>)> = (0..count)
            .map(|n| {
                let name = format!("api/C{n}");
                let method = method(root, n);
                let method = Some((&*method, "()V", 0x0009));
                let bytes = class_bytes_full(&name, 0x0021, "java/lang/Object", &[], method);
                (format!("{name}.class"), bytes)
            })
            .collect();
        let classes: Vec<(&str, Vec<u8>)> =
            classes.iter().map(|(n, b)| (&**n, b.clone())).collect();
        write_jar(&project.path(&format!("{root}/lib/deps.jar")), &classes);
    }
    let daemon = daemon();
    let other = connect(&daemon, &project.path("other"));
    let mut own = connect(&daemon, &project.path("own"));
    let url = project.url("own/src/own/Main.java");
    own.open(&url, &main);
    let found = completions(&mut own, &url, &main, &format!("= {prefix}"));
    drop((other, own));
    daemon.join();
    found
}

/// 别的窗口的 jar 版本更新、多出来的静态成员不占名额。
#[test]
fn static_members_of_another_version_take_no_places() {
    let method = |root: &str, n: usize| match (root, n) {
        ("own", 0) => "zqNewOwnMember".to_owned(),
        ("own", _) => "unrelated".to_owned(),
        _ => "zqNewA".to_owned(),
    };
    let found = static_completions_with_two_versions(30, method, "zqNew");
    assert_eq!(found, ["zqNewOwnMember"]);
}

/// 只有自己的 jar 版本才有的静态成员也列得出来。
#[test]
fn static_members_only_in_the_own_version_are_offered() {
    let method = |root: &str, _: usize| format!("zq{root}Only");
    let found = static_completions_with_two_versions(1, method, "zqownO");
    assert_eq!(found, ["zqownOnly"]);
}

/// 同一个目录开两个窗口都看得到；后来的窗口不触发导入，第一个请求就要有结果。
#[test]
fn same_folder_in_two_windows() {
    let project = project(&[
        file("same/java-analyzer.toml", CONFIG),
        file(
            "same/src/app/InSame.java",
            "package app;\n\nclass InSame {}\n",
        ),
        file("other/java-analyzer.toml", CONFIG),
        file(
            "other/src/app/InOther.java",
            "package app;\n\nclass InOther {}\n",
        ),
    ]);
    let daemon = daemon();
    let other = connect(&daemon, &project.path("other"));
    let mut first = connect(&daemon, &project.path("same"));
    let mut second = daemon.connect(&project.path("same"));
    for client in [&mut second, &mut first] {
        assert_eq!(names(client, "InSame"), ["InSame"]);
        assert_eq!(names(client, "InOther"), [""; 0]);
    }
    drop((first, other));
    wait_for_client_count(&daemon, 1);
    assert_eq!(names(&mut second, "InSame"), ["InSame"]);
    drop(second);
    daemon.join();
}

/// 一个根在另一个根里：外层的导入不带进来的模块，外层看不到；内层看不到外层的。
#[test]
fn nested_root_belongs_to_its_own_window() {
    let project = project(&[
        file("outer/java-analyzer.toml", CONFIG),
        file(
            "outer/src/app/InOuter.java",
            "package app;\n\nclass InOuter {}\n",
        ),
        file("outer/tools/inner/java-analyzer.toml", CONFIG),
        file(
            "outer/tools/inner/src/app/InInner.java",
            "package app;\n\nclass InInner {}\n",
        ),
    ]);
    let daemon = daemon();
    let mut outer = connect(&daemon, &project.path("outer"));
    let mut inner = connect(&daemon, &project.path("outer/tools/inner"));
    assert_eq!(names(&mut outer, "InOuter"), ["InOuter"]);
    assert_eq!(names(&mut outer, "InInner"), [""; 0]);
    assert_eq!(names(&mut inner, "InInner"), ["InInner"]);
    assert_eq!(names(&mut inner, "InOuter"), [""; 0]);
    drop((outer, inner));
    daemon.join();
}

/// 工程聚合到根外面的模块（`../lib`）只属于聚合它的窗口。
#[test]
fn module_aggregated_from_outside_belongs_to_the_importing_window() {
    let project = project(&[
        file(
            "app/java-analyzer.toml",
            "[[module]]\nname = \"app\"\nsources = [\"src\"]\n\n[[module]]\nname = \"lib\"\nroot = \"../lib\"\nsources = [\"src\"]\n",
        ),
        file("app/src/app/InApp.java", "package app;\n\nclass InApp {}\n"),
        file("lib/src/lib/InLib.java", "package lib;\n\nclass InLib {}\n"),
        file("other/java-analyzer.toml", CONFIG),
        file("other/src/app/InOther.java", "package app;\n\nclass InOther {}\n"),
    ]);
    let daemon = daemon();
    let mut app = connect(&daemon, &project.path("app"));
    let mut other = connect(&daemon, &project.path("other"));
    assert_eq!(names(&mut app, "InLib"), ["InLib"]);
    assert_eq!(names(&mut other, "InLib"), [""; 0]);
    drop((app, other));
    daemon.join();
}

/// 一个窗口的几个根合在一起看；移除、加入、离线在处理那个消息时就生效，不等重新导入。
#[test]
fn scope_follows_the_roots_of_the_window() {
    let config = |root: &str| file(format!("{root}/java-analyzer.toml"), CONFIG);
    let class = |root: &str, name: &str| {
        file(
            format!("{root}/src/app/{name}.java"),
            format!("package app;\n\nclass {name} {{}}\n"),
        )
    };
    let project = project(&[
        config("a"),
        class("a", "ProbeAlpha"),
        config("b"),
        class("b", "ProbeBeta"),
        config("c"),
        class("c", "ProbeGamma"),
    ]);
    let [a, b, c] = ["a", "b", "c"].map(|root| project.path(root));
    let daemon = daemon();
    let mut first = connect(&daemon, &a);
    let mut second = connect(&daemon, &c);
    change_folders(&first, &[&b], &[]);
    wait_imported(&mut first, &b);
    assert_eq!(names(&mut first, "Probe"), ["ProbeAlpha", "ProbeBeta"]);
    assert_eq!(names(&mut second, "Probe"), ["ProbeGamma"]);

    // 加入一个别的窗口已经导入的根，再移除：都不需要重新导入
    change_folders(&second, &[&a], &[]);
    assert_eq!(names(&mut second, "Probe"), ["ProbeAlpha", "ProbeGamma"]);
    change_folders(&second, &[], &[&a]);
    assert_eq!(names(&mut second, "Probe"), ["ProbeGamma"]);

    // 离线的窗口空出来的编号给新窗口用，不能带着原来的内容
    drop(second);
    wait_for_client_count(&daemon, 1);
    let mut third = daemon.connect(&b);
    assert_eq!(names(&mut third, "Probe"), ["ProbeBeta"]);
    assert_eq!(names(&mut first, "Probe"), ["ProbeAlpha", "ProbeBeta"]);
    drop((first, third));
    daemon.join();
}

/// 不属于任何模块的文件：根目录包含它的窗口和开着它的窗口看得到。
#[test]
fn loose_files_belong_to_their_root_and_to_the_windows_that_opened_them() {
    let loose = "class LooseInRoot {}\n";
    let stray = "class StrayOutside {\n    InOwn own;\n    InOther other;\n}\n";
    let project = project(&[
        file("own/java-analyzer.toml", CONFIG),
        file(
            "own/src/app/InOwn.java",
            "package app;\n\npublic class InOwn {}\n",
        ),
        file("own/scratch/LooseInRoot.java", loose),
        file("other/java-analyzer.toml", CONFIG),
        file(
            "other/src/app/InOther.java",
            "package app;\n\npublic class InOther {}\n",
        ),
        file("outside/StrayOutside.java", stray),
    ]);
    let daemon = daemon();
    let mut own = connect(&daemon, &project.path("own"));
    let mut other = connect(&daemon, &project.path("other"));
    let loose_url = project.url("own/scratch/LooseInRoot.java");
    let stray_url = project.url("outside/StrayOutside.java");

    own.open(&loose_url, loose);
    own.open(&stray_url, stray);
    assert_eq!(names(&mut own, "LooseInRoot"), ["LooseInRoot"]);
    assert_eq!(names(&mut own, "StrayOutside"), ["StrayOutside"]);
    assert_eq!(names(&mut other, "LooseInRoot"), [""; 0]);
    assert_eq!(names(&mut other, "StrayOutside"), [""; 0]);

    // 导入修复也只提供自己的类
    let titles = |client: &mut Client, needle: &str| -> Vec<String> {
        let at = position_of(stray, needle, 0, 1);
        let actions = client.request_raw(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": stray_url },
                "range": { "start": at, "end": at },
                "context": { "diagnostics": [] },
            }),
        );
        let titles = actions.as_array().unwrap().iter();
        let titles = titles.filter_map(|action| action["title"].as_str());
        titles
            .filter(|title| title.starts_with("Import "))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(titles(&mut own, "InOwn"), ["Import app.InOwn"]);
    assert_eq!(titles(&mut own, "InOther"), [""; 0]);

    other.open(&loose_url, loose);
    assert_eq!(names(&mut other, "LooseInRoot"), ["LooseInRoot"]);
    close(&other, &loose_url);
    assert_eq!(names(&mut other, "LooseInRoot"), [""; 0]);
    assert_eq!(names(&mut own, "LooseInRoot"), ["LooseInRoot"]);
    // 没有窗口开着它：根目录包含它的窗口还看得到
    close(&own, &stray_url);
    assert_eq!(names(&mut own, "StrayOutside"), [""; 0]);
    other.open(&loose_url, loose);
    // 两个连接之间没有先后：先等 `other` 的打开处理完
    assert_eq!(names(&mut other, "LooseInRoot"), ["LooseInRoot"]);
    close(&own, &loose_url);
    assert_eq!(names(&mut own, "LooseInRoot"), ["LooseInRoot"]);
    drop((own, other));
    daemon.join();
}

/// 没有命令行 Maven 时按 pom 自己解析。
fn maven(daemon: &SharedDaemon, root: &Path) -> Client {
    let options = json!({ "maven": { "useCli": false } });
    daemon.connect_with(root, json!({}), options, None)
}

/// `group` 里的一个模块，依赖同组的 `dependencies`；`parent` 是 pom 里继承的部分。
fn pom(group: &str, parent: &str, artifact: &str, dependencies: &[&str]) -> String {
    let dependencies: String = dependencies
        .iter()
        .map(|artifact| {
            format!(
                "<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version></dependency>"
            )
        })
        .collect();
    format!(
        "<project><modelVersion>4.0.0</modelVersion>{parent}<groupId>{group}</groupId>\
         <artifactId>{artifact}</artifactId><version>1</version>\
         <dependencies>{dependencies}</dependencies></project>"
    )
}

/// 只打开一个模块的窗口要补进兄弟模块，即使这个模块早就由打开了几个根的窗口导入过：根的并集没变
/// 也要再导入。`before`、`after` 是窗口先后打开的根。
fn siblings_after(before: &[&str], after: &[&str], wait: bool) -> Vec<String> {
    let parent = "<parent><groupId>ja.sib</groupId><artifactId>parent</artifactId><version>1</version></parent>";
    let project = project(&[
        file("app/pom.xml", pom("ja.sib", parent, "app", &[])),
        file("lib/pom.xml", pom("ja.sib", parent, "lib", &[])),
        file("util/pom.xml", pom("ja.sib", parent, "util", &[])),
        file(
            "util/src/main/java/util/UtilSibling.java",
            "package util;\n\npublic class UtilSibling {}\n",
        ),
    ]);
    let [app, lib] = ["app", "lib"].map(|root| project.path(root));
    let path = |root: &&str| project.path(root);
    let daemon = daemon();
    let mut both = maven(&daemon, &app);
    change_folders(&both, &[&lib], &[]);
    if wait {
        wait_imported(&mut both, &lib);
    }
    let mut own = maven(&daemon, &path(&before[0]));
    let differ = |a: &[&str], b: &[&str]| -> Vec<PathBuf> {
        a.iter()
            .filter(|root| !b.contains(root))
            .map(path)
            .collect()
    };
    let added = differ(before, &before[..1]);
    change_folders(&own, &added.iter().map(|p| &**p).collect::<Vec<_>>(), &[]);
    let removed = differ(before, after);
    if !removed.is_empty() {
        // 先导入完，移除时根的并集不变
        wait_imported(&mut own, &path(&before[0]));
        change_folders(&own, &[], &removed.iter().map(|p| &**p).collect::<Vec<_>>());
    }
    wait_imported(&mut own, &path(&after[0]));
    let found = names(&mut own, "UtilSibling");
    drop((both, own));
    daemon.join();
    found
}

#[test]
fn a_single_module_opened_after_several_roots_gets_its_siblings() {
    assert_eq!(siblings_after(&["app"], &["app"], true), ["UtilSibling"]);
}

#[test]
fn a_single_module_opened_during_the_import_gets_its_siblings() {
    assert_eq!(siblings_after(&["app"], &["app"], false), ["UtilSibling"]);
}

#[test]
fn a_window_left_with_one_module_gets_its_siblings() {
    let found = siblings_after(&["app", "lib"], &["app"], true);
    assert_eq!(found, ["UtilSibling"]);
}

/// 两份检出里同名的契约接口路由不同：实现类只有自己那份接口的路由。
#[test]
fn routes_are_combined_within_the_window() {
    let files = ["one", "two"].map(|root| {
        [
            file(format!("{root}/java-analyzer.toml"), CONFIG),
            file(
                format!("{root}/src/api/OrdersApi.java"),
                format!("package api;\n\npublic interface OrdersApi {{\n    @GetMapping(\"/{root}/orders\")\n    String list();\n}}\n"),
            ),
            file(
                format!("{root}/src/web/OrdersController.java"),
                "package web;\n\nimport api.OrdersApi;\n\n@RestController\npublic class OrdersController implements OrdersApi {\n    public String list() { return \"\"; }\n}\n",
            ),
        ]
    });
    let project = project(&files.concat());
    let daemon = daemon();
    let mut one = connect(&daemon, &project.path("one"));
    let mut two = connect(&daemon, &project.path("two"));
    for (client, root) in [(&mut one, "one"), (&mut two, "two")] {
        assert_eq!(names(client, "/orders"), [format!("GET /{root}/orders")]);
    }
    drop((one, two));
    daemon.join();
}

/// 名字里有 `queries` 之一的符号、`needles` 处的补全和导入修复、整个工程的诊断。
fn listed(
    client: &mut Client,
    queries: &[&str],
    open: Option<(&Url, &str)>,
    needles: &[&str],
) -> Vec<Vec<String>> {
    let mut res: Vec<Vec<String>> = queries.iter().map(|query| names(client, query)).collect();
    let (url, text) = open.unzip();
    for needle in needles {
        let (url, text) = (url.unwrap(), text.unwrap());
        res.push(completions(client, url, text, needle));
        let at = position_of(text, needle, 0, 1);
        let actions = client.request_raw(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": url },
                "range": { "start": at, "end": at },
                "context": { "diagnostics": [] },
            }),
        );
        let titles = actions.as_array().unwrap().iter();
        let titles = titles.filter_map(|action| action["title"].as_str());
        res.push(titles.map(str::to_owned).collect());
    }
    let report = client.request_raw("workspace/diagnostic", json!({ "previousResultIds": [] }));
    let items = report["items"].as_array().unwrap().iter();
    res.push(items.map(|item| item["uri"].to_string()).collect());
    res.iter_mut().for_each(|part| part.sort());
    res
}

/// `roots` 不加 `--shared` 单独打开时 `probe` 的结果。
fn alone<T>(roots: &[&Path], probe: impl Fn(&mut Client) -> T) -> T {
    let options = json!({ "maven": { "useCli": false } });
    let mut client = Client::start_with_options(roots[0], json!({}), options);
    open_rest(&mut client, roots);
    let res = probe(&mut client);
    client.shutdown();
    res
}

fn open_rest(client: &mut Client, roots: &[&Path]) {
    if roots.len() > 1 {
        change_folders(client, &roots[1..], &[]);
    }
    wait_imported(client, roots[roots.len() - 1]);
}

/// 打开 `roots` 的窗口，等它导入完。
fn maven_roots(daemon: &SharedDaemon, roots: &[&Path]) -> Client {
    let mut client = maven(daemon, roots[0]);
    open_rest(&mut client, roots);
    client
}

const WEB: &str =
    "package web;\n\nclass Web {\n    Object a = QLink;\n    QJarItem b;\n    QLinkCore c;\n}\n";

/// 依赖的模块在别的窗口里打开着：这个窗口列出来的是自己的 jar，没有安装时什么都没有，和单独打开时
/// 一样。那个窗口离线、重新加入，根的并集不变，也还是这样。
#[test]
fn modules_open_in_another_window_do_not_replace_the_jar() {
    for installed in [true, false] {
        let mut web_pom = pom("ja.jar", "", "web", &["core"]);
        if installed {
            web_pom = web_pom.replace(
                "</version></dependency>",
                "</version><scope>system</scope><systemPath>${project.basedir}/lib/core.jar</systemPath></dependency>",
            );
        }
        let project = project(&[
            file("web/pom.xml", web_pom),
            file("web/src/main/java/web/Web.java", WEB),
            file("core/pom.xml", pom("ja.jar", "", "core", &[])),
            file(
                "core/src/main/java/core/QLinkCore.java",
                "package core;\n\npublic class QLinkCore {\n    int x = ;\n}\n",
            ),
            file(
                "core/src/main/java/core/QLinkBoth.java",
                "package core;\n\npublic class QLinkBoth {}\n",
            ),
        ]);
        let [web, core] = ["web", "core"].map(|root| project.path(root));
        let classes = ["core/QJarItem", "core/QLinkBoth"]
            .map(|name| (format!("{name}.class"), class_bytes(name)));
        let classes = classes
            .each_ref()
            .map(|(path, bytes)| (&**path, bytes.clone()));
        write_jar(&web.join("lib/core.jar"), &classes);
        let url = project.url("web/src/main/java/web/Web.java");
        let probe = |client: &mut Client| {
            client.open(&url, WEB);
            // 只在 jar 里有的类（`QJarItem`）补全不出来：代码里的名字还按合并后的工程解析
            let needles = ["= QLink", "QLinkCore"];
            let listed = listed(client, &["QJar", "QLink"], Some((&url, WEB)), &needles);
            close(client, &url);
            listed
        };
        let probe_core = |client: &mut Client| listed(client, &["QJar", "QLink"], None, &[]);
        let expected = alone(&[&web], probe);
        assert_eq!(expected[0].is_empty(), !installed, "{expected:?}");
        let expected_both = alone(&[&web, &core], probe);
        let expected_core = alone(&[&core], probe_core);

        let daemon = daemon();
        let mut both = maven_roots(&daemon, &[&web, &core]);
        let mut own = maven_roots(&daemon, &[&web]);
        let mut other = maven_roots(&daemon, &[&core]);
        assert_eq!(probe(&mut own), expected);
        assert_eq!(probe_core(&mut other), expected_core);
        assert_eq!(probe(&mut both), expected_both);
        drop(both);
        wait_for_client_count(&daemon, 2);
        assert_eq!(probe(&mut own), expected);
        assert_eq!(probe_core(&mut other), expected_core);
        let mut both = maven_roots(&daemon, &[&web, &core]);
        assert_eq!(probe(&mut both), expected_both);
        assert_eq!(probe(&mut own), expected);
        assert_eq!(probe_core(&mut other), expected_core);
        drop((both, own, other));
        daemon.join();
    }
}

/// 装好的 jar 里有、同版本的模块里没有的类：自己的窗口里别处有源码才不报，别的窗口里的不算。
#[test]
fn sources_in_another_window_do_not_hide_a_deleted_class() {
    const USE: &str = "package web;\n\nimport core.Gone;\n\nclass Use {\n    Gone f;\n    Object o = core.Gone.class;\n}\n";
    let gone = "package core;\n\npublic class Gone {}\n";
    let web_pom = pom("ja.gone", "", "web", &["core"]).replace(
        "</version></dependency>",
        "</version><scope>system</scope><systemPath>${project.basedir}/lib/core.jar</systemPath></dependency>",
    );
    let project = project(&[
        file("web/pom.xml", web_pom),
        file("web/src/main/java/web/Use.java", USE),
        file("core/pom.xml", pom("ja.gone", "", "core", &[])),
        file(
            "core/src/main/java/core/Kept.java",
            "package core;\n\npublic class Kept {}\n",
        ),
        file("other/pom.xml", pom("ja.gone", "", "other", &[])),
        file("other/src/main/java/core/Gone.java", gone),
        file("more/pom.xml", pom("ja.gone", "", "more", &[])),
    ]);
    let [web, core, other, more] = ["web", "core", "other", "more"].map(|root| project.path(root));
    write_jar(
        &web.join("lib/core.jar"),
        &[("core/Gone.class", class_bytes("core/Gone"))],
    );
    let url = project.url("web/src/main/java/web/Use.java");
    let errors = |client: &mut Client| {
        client.open(&url, USE);
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": url } }),
        );
        close(client, &url);
        let items = report["items"].as_array().unwrap();
        items.iter().filter(|item| item["severity"] == 1).count()
    };
    let daemon = daemon();
    let mut own = maven_roots(&daemon, &[&web, &core]);
    let elsewhere = maven_roots(&daemon, &[&other]);
    assert_eq!(errors(&mut own), 2);
    // 另一个窗口也打开着 web：诊断是两个窗口共用的
    let overlapping = maven_roots(&daemon, &[&web, &core, &other, &more]);
    assert_eq!(errors(&mut own), 2);
    drop((own, elsewhere, overlapping));
    daemon.join();
    assert_eq!(alone(&[&web, &core, &other], errors), 0);
}

/// 别的窗口里的依赖模块带着很多测试代码和测试依赖：不能占掉自己的名额。
#[test]
fn tests_of_a_module_in_another_window_take_no_places() {
    let core = pom("ja.tests", "", "core", &["helper"]);
    let mut files = vec![
        file("web/pom.xml", pom("ja.tests", "", "web", &["core"])),
        file(
            "web/src/main/java/web/QWindowCaseZZZ.java",
            "package web;\n\npublic class QWindowCaseZZZ {}\n",
        ),
        file(
            "core/pom.xml",
            core.replace(
                "</version></dependency>",
                "</version><scope>test</scope></dependency>",
            ),
        ),
        file("helper/pom.xml", pom("ja.tests", "", "helper", &[])),
        file(
            "helper/src/main/java/helper/QWindowCaseHelper.java",
            "package helper;\n\npublic class QWindowCaseHelper {}\n",
        ),
    ];
    files.extend((0..140).map(|n| {
        file(
            format!("core/src/test/java/core/QWindowCase{n}.java"),
            format!("package core;\n\npublic class QWindowCase{n} {{}}\n"),
        )
    }));
    let project = project(&files);
    let [web, core, helper] = ["web", "core", "helper"].map(|root| project.path(root));
    let probe = |client: &mut Client| listed(client, &["QWindowCase"], None, &[]);
    let expected = alone(&[&web], probe);
    assert_eq!(expected[0], ["QWindowCaseZZZ"]);
    let daemon = daemon();
    let all = maven_roots(&daemon, &[&web, &core, &helper]);
    let mut own = maven_roots(&daemon, &[&web]);
    assert_eq!(probe(&mut own), expected);
    drop((all, own));
    daemon.join();
}

/// 两份配置写了同一个模块目录，类路径不同：各自列出自己的 jar。
#[test]
fn windows_with_the_same_module_keep_their_own_class_path() {
    let project = project(&[file(
        "shared/src/shared/InShared.java",
        "package shared;\n\nclass InShared {}\n",
    )]);
    let shared = project.path("shared");
    let roots = [("one", "QJarOne"), ("two", "QJarTwo")].map(|(name, class)| {
        let root = project.path(name);
        let jar = root.join("lib.jar");
        let bytes = class_bytes(&format!("p/{class}"));
        write_jar(&jar, &[(&format!("p/{class}.class"), bytes)]);
        let config = format!(
            "[[module]]\nname = \"app\"\nroot = {shared:?}\nsources = [\"src\"]\nclasspath = [{jar:?}]\n"
        );
        std::fs::write(root.join("java-analyzer.toml"), config).unwrap();
        root
    });
    let probe = |client: &mut Client| listed(client, &["QJar", "InShared"], None, &[]);
    let daemon = daemon();
    let mut windows = roots.clone().map(|root| connect(&daemon, &root));
    for (window, root) in windows.iter_mut().zip(&roots) {
        let expected = alone(&[root], probe);
        assert_eq!(expected[0].len(), 1);
        assert_eq!(probe(window), expected);
    }
    drop(windows);
    daemon.join();
}

/// 依赖的模块在别的窗口里打开着，里面有同名的契约接口：它的路由不能算到自己的实现类上。
#[test]
fn routes_of_a_module_in_another_window_are_not_combined() {
    let api = |root: &str| {
        file(
            format!("{root}/src/main/java/{root}/OrdersApi.java"),
            format!("package {root};\n\npublic interface OrdersApi {{\n    @GetMapping(\"/{root}/orders\")\n    String list();\n}}\n"),
        )
    };
    let project = project(&[
        file("web/pom.xml", pom("ja.routes", "", "web", &["core"])),
        api("web"),
        file(
            "web/src/main/java/web/OrdersController.java",
            "package web;\n\n@RestController\npublic class OrdersController implements OrdersApi {\n    public String list() { return \"\"; }\n}\n",
        ),
        file("core/pom.xml", pom("ja.routes", "", "core", &[])),
        api("core"),
    ]);
    let [web, core] = ["web", "core"].map(|root| project.path(root));
    let probe = |client: &mut Client| listed(client, &["/orders"], None, &[]);
    let expected = alone(&[&web], probe);
    assert_eq!(expected[0], ["GET /web/orders"]);
    let daemon = daemon();
    let both = maven_roots(&daemon, &[&web, &core]);
    let mut own = maven_roots(&daemon, &[&web]);
    assert_eq!(probe(&mut own), expected);
    drop((both, own));
    daemon.join();
}

/// 没有兄弟模块、或者兄弟模块都已经导入了：只打开一个工程的窗口接入不重新导入。
#[test]
fn a_single_project_without_missing_siblings_is_not_imported_again() {
    let parent = "<parent><groupId>ja.once</groupId><artifactId>parent</artifactId><version>1</version></parent>";
    let project = project(&[
        file("a/java-analyzer.toml", CONFIG),
        file("a/src/app/InA.java", "package app;\n\nclass InA {}\n"),
        file("b/java-analyzer.toml", CONFIG),
        file("c/pom.xml", pom("ja.once", "", "c", &[])),
        file("app/pom.xml", pom("ja.once", parent, "app", &[])),
        file("lib/pom.xml", pom("ja.once", parent, "lib", &[])),
        file(
            "lib/src/main/java/lib/InLib.java",
            "package lib;\n\nclass InLib {}\n",
        ),
    ]);
    let roots = ["a", "b", "c", "app", "lib"].map(|root| project.path(root));
    let daemon = daemon();
    let capabilities = json!({ "window": { "workDoneProgress": true } });
    let options = json!({ "maven": { "useCli": false } });
    let mut all = daemon.connect_with(&roots[0], capabilities, options, None);
    let rest: Vec<&Path> = roots[1..].iter().map(|root| &**root).collect();
    change_folders(&all, &rest, &[]);
    wait_imported(&mut all, &roots[4]);
    let imports = |client: &mut Client| {
        // 前面的通知都收下来
        names(client, "InA");
        let begun = client.notifications.iter().filter(|n| {
            n.params["token"] == "java-analyzer/load" && n.params["value"]["kind"] == "begin"
        });
        begun.count()
    };
    let before = imports(&mut all);
    assert!(before > 0);
    for (root, query) in [(&roots[0], "InA"), (&roots[2], "InC"), (&roots[3], "InLib")] {
        let probe = |client: &mut Client| listed(client, &[query], None, &[]);
        let mut own = maven_roots(&daemon, &[root]);
        assert_eq!(probe(&mut own), alone(&[root], probe), "{query}");
    }
    assert_eq!(imports(&mut all), before);
    drop(all);
    daemon.join();
}

/// 两个窗口的模块写了同一个源码目录，或者把别的窗口的源码根里面的一个目录单独打开：文件只归一个
/// 模块，两个窗口都要看得到。
#[test]
fn overlapping_source_directories_belong_to_every_window() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"../shared/src\"]\n";
    let project = project(&[
        file("one/java-analyzer.toml", config),
        file("two/java-analyzer.toml", config),
        file(
            "shared/src/pack/InShared.java",
            "package pack;\n\npublic class InShared {\n    int x = ;\n}\n",
        ),
        file(
            "shared/src/rest/InSharedRest.java",
            "package rest;\n\npublic class InSharedRest {}\n",
        ),
        file("other/java-analyzer.toml", CONFIG),
        file(
            "other/src/app/InOther.java",
            "package app;\n\nclass InOther {}\n",
        ),
    ]);
    let probe = |client: &mut Client| {
        let mut listed = listed(client, &["InShared", "InOther"], None, &[]);
        // 同一个文件经过哪个窗口的路径读进来都行
        let uris = listed.last_mut().unwrap();
        uris.iter_mut()
            .for_each(|uri| *uri = uri.rsplit('/').next().unwrap().to_owned());
        listed
    };
    let daemon = daemon();
    let mut windows = Vec::new();
    for root in ["one", "two", "shared/src/pack", "other"] {
        let root = project.path(root);
        windows.push((connect(&daemon, &root), root));
    }
    for (window, root) in &mut windows {
        assert_eq!(probe(window), alone(&[root], probe), "{}", root.display());
    }
    drop(windows);
    daemon.join();
}

/// 结果里每一处的位置，`project` 里的写成相对路径和行号，库里的只留文件名。
fn places(project: &TempProject, found: &Value) -> Vec<String> {
    let base = format!("{}/", project.url("").as_str().trim_end_matches('/'));
    let found = found.as_array().cloned().unwrap_or_default();
    let mut places: Vec<String> = found
        .iter()
        .map(|item| item.get("from").unwrap_or(item))
        .map(|item| {
            let uri = item["uri"].as_str().or(item["targetUri"].as_str()).unwrap();
            let range = ["range", "targetSelectionRange", "selectionRange"]
                .iter()
                .find_map(|key| item.get(*key))
                .unwrap();
            match uri.strip_prefix(&base) {
                Some(path) => format!("{path}:{}", range["start"]["line"]),
                None => format!("library {}", uri.rsplit('/').next().unwrap()),
            }
        })
        .collect();
    places.sort();
    places
}

/// `needle` 处的引用、实现、子类型和调用者。
fn related(
    client: &mut Client,
    project: &TempProject,
    url: &Url,
    text: &str,
    needle: &str,
) -> Vec<Vec<String>> {
    let at = json!({
        "textDocument": { "uri": url },
        "position": position_of(text, needle, 0, 1),
        "context": { "includeDeclaration": false },
    });
    let mut res = Vec::new();
    for method in ["textDocument/references", "textDocument/implementation"] {
        res.push(places(project, &client.request_raw(method, at.clone())));
    }
    for (prepare, method) in [
        (
            "textDocument/prepareTypeHierarchy",
            "typeHierarchy/subtypes",
        ),
        (
            "textDocument/prepareCallHierarchy",
            "callHierarchy/incomingCalls",
        ),
    ] {
        let items = client.request_raw(prepare, at.clone());
        res.push(match items.get(0) {
            Some(item) => places(
                project,
                &client.request_raw(method, json!({ "item": item })),
            ),
            None => Vec::new(),
        });
    }
    res
}

/// JDK 的接口在两个窗口里都有实现和用法：各自只列自己的，和单独打开时一样。
#[test]
fn usages_and_implementations_of_a_jdk_type_stay_in_the_window() {
    let text = |package: &str| {
        format!(
            "package {package};\n\nclass Task implements Runnable {{\n    public void run() {{}}\n\n    void go(Runnable task, java.util.Comparator<String> order) {{\n        task.run();\n        go(new Runnable() {{\n            public void run() {{}}\n        }}, new java.util.Comparator<>() {{\n            public int compare(String a, String b) {{ return 0; }}\n        }});\n    }}\n}}\n\nclass Sub extends Task {{}}\n"
        )
    };
    let files = ["one", "two"].map(|root| {
        [
            file(format!("{root}/java-analyzer.toml"), CONFIG),
            file(format!("{root}/src/{root}/Task.java"), text(root)),
        ]
    });
    let project = project(&files.concat());
    let daemon = daemon();
    let mut one = connect(&daemon, &project.path("one"));
    let mut two = connect(&daemon, &project.path("two"));
    for (window, root) in [(&mut one, "one"), (&mut two, "two")] {
        let url = project.url(&format!("{root}/src/{root}/Task.java"));
        let text = text(root);
        let probe = |client: &mut Client| {
            client.open(&url, &text);
            let needles = [
                "Runnable {",
                "run() {}",
                "run();",
                "Comparator<String>",
                "Task ",
            ];
            needles.map(|needle| related(client, &project, &url, &text, needle))
        };
        let expected = alone(&[&project.path(root)], probe);
        assert!(
            expected[0].iter().take(3).all(|part| !part.is_empty()),
            "{expected:?}"
        );
        assert!(!expected[2][3].is_empty(), "{expected:?}");
        assert_eq!(probe(window), expected);
    }
    drop((one, two));
    daemon.join();
}

/// 两份检出里同名的类：引用、子类型和调用者都落在自己那份里。
#[test]
fn usages_in_two_checkouts_stay_in_their_own() {
    let base = "package app;\n\npublic interface Base {\n    void call();\n}\n";
    let user = "package app;\n\nclass User implements Base {\n    public void call() {}\n\n    void go(Base base) {\n        base.call();\n    }\n}\n";
    let files = ["one", "two"].map(|root| {
        [
            file(format!("{root}/java-analyzer.toml"), CONFIG),
            file(format!("{root}/src/app/Base.java"), base),
            file(format!("{root}/src/app/User.java"), user),
        ]
    });
    let project = project(&files.concat());
    let daemon = daemon();
    let mut one = connect(&daemon, &project.path("one"));
    let mut two = connect(&daemon, &project.path("two"));
    for (window, root) in [(&mut one, "one"), (&mut two, "two")] {
        let url = project.url(&format!("{root}/src/app/Base.java"));
        let probe = |client: &mut Client| {
            client.open(&url, base);
            ["Base {", "call()"].map(|needle| related(client, &project, &url, base, needle))
        };
        let expected = alone(&[&project.path(root)], probe);
        let user = format!("{root}/src/app/User.java:2");
        assert_eq!(expected[0][2], [user], "{expected:?}");
        assert_eq!(probe(window), expected);
    }
    drop((one, two));
    daemon.join();
}

/// 别的窗口里有路径更吻合的控制器：客户端方法还是对到自己工程里的那个，反过来也一样。
#[test]
fn clients_and_servers_are_matched_within_the_window() {
    let client_text = "package web;\n\n@FeignClient(\"orders\")\ninterface OrdersClient {\n    @GetMapping(\"/api/orders/list\")\n    String fetch();\n}\n";
    let server = |path: &str| {
        format!("package web;\n\n@RestController\nclass Orders {{\n    @GetMapping(\"{path}\")\n    String serve() {{ return \"\"; }}\n}}\n")
    };
    let own_server = server("/api/orders/{id}");
    let project = project(&[
        file("other/java-analyzer.toml", CONFIG),
        file("other/src/web/Orders.java", server("/api/orders/list")),
        file("other/src/web/OrdersClient.java", client_text),
        file("own/java-analyzer.toml", CONFIG),
        file("own/src/web/Orders.java", own_server.clone()),
        file("own/src/web/OrdersClient.java", client_text),
    ]);
    let client_url = project.url("own/src/web/OrdersClient.java");
    let server_url = project.url("own/src/web/Orders.java");
    let probe = |client: &mut Client| {
        client.open(&client_url, client_text);
        client.open(&server_url, &own_server);
        let mut res = Vec::new();
        for (url, text, needle) in [
            (&client_url, client_text, "fetch"),
            (&server_url, &*own_server, "serve"),
        ] {
            res.extend(related(client, &project, url, text, needle));
            let at = json!({
                "textDocument": { "uri": url },
                "position": position_of(text, needle, 0, 1),
            });
            res.push(places(
                &project,
                &client.request_raw("textDocument/definition", at.clone()),
            ));
            let hover = client.request_raw("textDocument/hover", at);
            res.push(vec![hover["contents"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_owned()]);
        }
        res
    };
    let expected = alone(&[&project.path("own")], probe);
    assert_eq!(expected[1], ["own/src/web/Orders.java:5"], "{expected:?}");
    let daemon = daemon();
    let other = connect(&daemon, &project.path("other"));
    let mut own = connect(&daemon, &project.path("own"));
    assert_eq!(probe(&mut own), expected);
    drop((other, own));
    daemon.join();
}

const SHAPE: &str = "package core;\n\npublic class Shape {\n    public boolean open;\n\n    public void scale(int factor) {}\n\n    void go() {\n        scale(1);\n        open = true;\n    }\n\n    public static class Kind {}\n\n    public static int area(int unit) { return 1; }\n}\n";

/// `Shape` 在 `core` 里，另一个工程 `user` 用它、继承它。
fn shapes() -> TempProject {
    project(&[
        file("core/pom.xml", pom("ja.shape", "", "core", &[])),
        file("core/src/main/java/core/Shape.java", SHAPE),
        file(
            "core/src/main/java/core/Round.java",
            "package core;\n\npublic class Round extends Shape {}\n",
        ),
        file("user/pom.xml", pom("ja.shape", "", "user", &["core"])),
        file("user/src/main/java/user/Use.java", USE_SHAPE),
    ])
}

const USE_SHAPE: &str = "package user;\n\nimport core.Shape;\n\nclass Use extends Shape {\n    void use(Shape shape) {\n        shape.scale(2);\n        shape.open = false;\n        shape.missing(3);\n        new Shape.Kind();\n        Shape.area(4);\n    }\n}\n";

/// 声明所在的窗口没有打开用它的工程时，重命名和其他重构不改那个工程的文件，和单独打开时一样；
/// 两个工程都打开的窗口照旧一起改。
#[test]
fn refactorings_stay_in_the_window() {
    let project = shapes();
    let url = project.url("core/src/main/java/core/Shape.java");
    let moved = project.url("core/src/main/java/core/part/Shape.java");
    let probe = |client: &mut Client| -> Vec<(&str, String)> {
        client.open(&url, SHAPE);
        let at = |needle: &str, extra: Value| {
            let mut params = json!({
                "textDocument": { "uri": url },
                "position": position_of(SHAPE, needle, 0, 0),
            });
            let extra = extra.as_object().unwrap().clone();
            params.as_object_mut().unwrap().extend(extra);
            params
        };
        let requests = [
            (
                "rename class",
                "textDocument/rename",
                at("Kind", json!({ "newName": "Sort" })),
            ),
            (
                "rename method",
                "textDocument/rename",
                at("scale", json!({ "newName": "grow" })),
            ),
            (
                "rename field",
                "textDocument/rename",
                at("open", json!({ "newName": "shut" })),
            ),
            (
                "change signature",
                "java-analyzer/changeSignature",
                at(
                    "scale",
                    json!({
                        "modifier": "public",
                        "returnType": "void",
                        "methodName": "scale",
                        "parameters": [
                            { "name": "factor", "type": "int" },
                            { "name": "round", "type": "boolean", "defaultValue": "false" },
                        ],
                    }),
                ),
            ),
            (
                "invert boolean",
                "java-analyzer/invertBoolean",
                at("open", json!({ "newName": "closed" })),
            ),
            (
                "push down targets",
                "java-analyzer/pushDownInfo",
                at("Shape", json!({})),
            ),
            (
                "move file",
                "workspace/willRenameFiles",
                json!({ "files": [{ "oldUri": url, "newUri": moved }] }),
            ),
        ];
        let mut found: Vec<(&str, String)> = requests
            .into_iter()
            .map(|(name, method, params)| (name, client.request_raw(method, params).to_string()))
            .collect();
        found.push((
            "remove parameter",
            action_edit(client, &url, SHAPE, "unit", "unit"),
        ));
        found
    };
    let daemon = daemon();
    let [core, user] = ["core", "user"].map(|root| project.path(root));
    let mut both = maven_roots(&daemon, &[&core, &user]);
    let mut own = maven_roots(&daemon, &[&core]);
    let in_user = |text: &str| text.contains("/user/") || text.contains("user.Use");
    for (window, roots, expected) in [
        (&mut own, vec![&*core], false),
        (&mut both, vec![&*core, &*user], true),
    ] {
        let found = probe(window);
        for (name, edit) in &found {
            assert_eq!(in_user(edit), expected, "{name}: {edit}");
            assert!(
                edit.contains("/core/") || edit.contains("Round"),
                "{name}: {edit}"
            );
        }
        assert_eq!(found, alone(&roots, probe));
    }
    drop((both, own));
    daemon.join();
}

/// `needle` 处标题里有 `title` 的代码操作的修改。
fn action_edit(client: &mut Client, url: &Url, text: &str, needle: &str, title: &str) -> String {
    let at = position_of(text, needle, 0, 1);
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": url },
            "range": { "start": at, "end": at },
            "context": { "diagnostics": [] },
        }),
    );
    let actions = actions.as_array().cloned().unwrap_or_default();
    let action = actions
        .iter()
        .find(|action| action["title"].as_str().unwrap().contains(title));
    let Some(action) = action else {
        panic!("no `{title}` in {actions:?}");
    };
    match action.get("edit") {
        Some(edit) => edit.to_string(),
        None => client.request_raw("codeAction/resolve", action.clone())["edit"].to_string(),
    }
}

/// 声明在别的窗口的工程里：这个窗口不能去改它，单独打开时那里根本没有。
#[test]
fn declarations_of_another_window_are_not_changed() {
    let project = shapes();
    let url = project.url("user/src/main/java/user/Use.java");
    let daemon = daemon();
    let core = maven_roots(&daemon, &[&project.path("core")]);
    let mut user = maven_roots(&daemon, &[&project.path("user")]);
    user.open(&url, USE_SHAPE);
    for needle in ["Shape;", "scale(2)", "open = false"] {
        let id = user.send_request(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(USE_SHAPE, needle, 0, 1),
                "newName": "renamed",
            }),
        );
        let response = user.wait_response(&id);
        assert!(response.error.is_some(), "{needle}: {response:?}");
    }
    let at = position_of(USE_SHAPE, "missing", 0, 1);
    let actions = user.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": url },
            "range": { "start": at, "end": at },
            "context": { "diagnostics": [] },
        }),
    );
    assert!(!actions.to_string().contains("/core/"), "{actions}");
    drop((core, user));
    daemon.join();
}
