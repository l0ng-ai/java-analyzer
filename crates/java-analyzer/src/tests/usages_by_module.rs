//! Usage counts can leave out the modules that cannot use the method; everything else looks everywhere.

use super::*;

const CORE: &str = "package lib;

public class Core implements Shape, Runnable {
    public Core() {}
    public Core self() { return this; }
    public static Core make() { return new Core(); }
    public int area() { return 1; }
    public void run() {}
    public final int inlined() { return 2; }
    public final int unshared() { return 3; }
    int twice() { return inlined() + unshared(); }
    public int sized(int size) { return size; }
}
";

/// Each module calls what the test asks about; only `free` has nothing to do with `lib.Core`.
const FILES: &[(&str, &str)] = &[
    ("java-analyzer.toml", CONFIG),
    ("core/src/lib/Core.java", CORE),
    ("shape/src/lib/Shape.java", "package lib;\n\npublic interface Shape {\n    int area();\n}\n"),
    ("mid/src/mid/Mid.java", "package mid;\n\npublic class Mid extends lib.Core {}\n"),
    // Two steps away, and it never names the class
    ("far/src/far/Far.java", "package far;\n\nclass Far {\n    int a(mid.Mid m) { return m.self().area(); }\n}\n"),
    // A signature in a jar names the class, which is not on the class path: javac cannot compile this
    ("jarred/src/jarred/Jarred.java", "package jarred;\n\nclass Jarred {\n    int a() { return wrap.Wrap.core().self().area() + wrap.Wrap.core().inlined() + wrap.Wrap.core().sized(1); }\n    Object b() { return wrap.Wrap.core().make(); }\n}\n"),
    // The same, with a copy of the class in another jar
    ("copied/src/copied/Copied.java", "package copied;\n\nclass Copied {\n    int a() { return wrap.Wrap.core().self().area(); }\n}\n"),
    // Depends on the interface only
    ("drawn/src/drawn/Drawn.java", "package drawn;\n\nclass Drawn {\n    int a(lib.Shape s) { return s.area(); }\n}\n"),
    // Compiles the source of the class itself
    ("shared/src/shared/Shared.java", "package shared;\n\nclass Shared {\n    int a() { return wrap.Wrap.core().self().area(); }\n}\n"),
    ("static/src/st/Static.java", "package st;\n\nimport static lib.Core.make;\n\nclass Static {}\n"),
    ("free/src/free/Free.java", "package free;\n\nclass Free {\n    Free self() { return this; }\n    int area() { return self().area(); }\n    void a(Runnable r) { r.run(); }\n}\n"),
];

const CONFIG: &str = r#"
[[module]]
name = "shape"
sources = ["shape/src"]
dependencies = []

[[module]]
name = "drawn"
sources = ["drawn/src"]
dependencies = ["shape"]

[[module]]
name = "core"
sources = ["core/src"]
dependencies = ["shape"]

[[module]]
name = "mid"
sources = ["mid/src"]
dependencies = ["core"]

[[module]]
name = "far"
sources = ["far/src"]
dependencies = ["mid"]

[[module]]
name = "jarred"
sources = ["jarred/src"]
dependencies = []
classpath = ["jars/wrap.jar"]

[[module]]
name = "copied"
sources = ["copied/src"]
dependencies = []
classpath = ["jars/wrap.jar", "jars/core.jar"]

[[module]]
name = "static"
sources = ["static/src"]
dependencies = []

[[module]]
name = "free"
sources = ["free/src"]
dependencies = []

[[module]]
name = "shared"
sources = ["shared/src", "core/src"]
dependencies = ["shape"]
classpath = ["jars/wrap.jar"]
"#;

fn start() -> (TempProject, Client) {
    let project = TempProject::new(FILES);
    let wrap = class_bytes_with_static_method("wrap/Wrap", "core", "()Llib/Core;");
    write_jar(&project.path("jars/wrap.jar"), &[("wrap/Wrap.class", wrap)]);
    write_jar(
        &project.path("jars/core.jar"),
        &[("lib/Core.class", class_bytes("lib/Core"))],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("core/src/lib/Core.java"), CORE);
    let id = client.send_request(
        "java-analyzer/projectClasspath",
        json!({ "uri": Url::from_file_path(&project.root).unwrap() }),
    );
    client.wait_response(&id);
    (project, client)
}

fn at(project: &TempProject, needle: &str) -> Value {
    json!({
        "textDocument": { "uri": project.url("core/src/lib/Core.java") },
        "position": position_of(CORE, needle, 0, 0),
        "context": { "includeDeclaration": false },
    })
}

/// The name of the file of each usage of the method at `needle`, without the unrelated modules.
fn users(project: &TempProject, client: &mut Client, needle: &str) -> Vec<String> {
    let mut params = at(project, needle);
    params["skipUnrelatedModules"] = json!(true);
    let found = client.request_raw("java-analyzer/findUsages", params);
    let usages = found["usages"].as_array().unwrap().iter();
    files_of(usages.map(|usage| &usage["location"]))
}

fn files_of<'a>(locations: impl Iterator<Item = &'a Value>) -> Vec<String> {
    let mut files: Vec<String> = locations
        .map(|location| {
            location["uri"]
                .as_str()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap()
        })
        .map(|file| file.trim_end_matches(".java").to_owned())
        .collect();
    files.sort();
    files
}

/// How the push down dialog names the method `name` of `lib.Core`.
fn method_id(client: &mut Client, project: &TempProject, name: &str) -> Value {
    let info = client.request_raw("java-analyzer/pushDownInfo", at(project, "Core implements"));
    let members = info["members"].as_array().unwrap();
    let is_named = |m: &&Value| m["label"].as_str().unwrap().contains(&format!("{name}("));
    members
        .iter()
        .find(is_named)
        .unwrap_or_else(|| panic!("{info}"))["id"]
        .clone()
}

#[test]
fn usages_come_from_the_modules_that_can_use_the_method() {
    let (project, mut client) = start();
    // Without `Jarred`, see [`ide_db::search::find_usages`]
    assert_eq!(
        users(&project, &mut client, "self()"),
        ["Copied", "Far", "Shared"]
    );
    // Through the interface as well
    assert_eq!(
        users(&project, &mut client, "area()"),
        ["Copied", "Drawn", "Far", "Shared"]
    );
    // An import names the member whatever the module depends on
    assert_eq!(users(&project, &mut client, "make()"), ["Static"]);
    // Anyone can call an overridden method of the JDK
    assert_eq!(users(&project, &mut client, "run()"), ["Free"]);
    // The constructor is a method too
    assert_eq!(users(&project, &mut client, "Core() {}"), ["Core"]);
    client.shutdown();
}

#[test]
fn usages_follow_a_changed_dependency() {
    let (project, mut client) = start();
    assert_eq!(users(&project, &mut client, "inlined()"), ["Core"]);
    let config = CONFIG.replace(
        "sources = [\"jarred/src\"]\ndependencies = []",
        "sources = [\"jarred/src\"]\ndependencies = [\"core\"]",
    );
    let path = project.path("java-analyzer.toml");
    std::fs::write(&path, config).unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": Url::from_file_path(&path).unwrap(), "type": 2 }] }),
    );
    polling()
        .find(|()| users(&project, &mut client, "inlined()") == ["Core", "Jarred"])
        .unwrap();
    client.shutdown();
}

const USER: &str =
    "package user;\n\nclass User {\n    int a() { return wrap.Wrap.core().self().area(); }\n}\n";

/// A project whose module `core` compiles `lib.Core` and whose module `user`, with `settings` in its
/// configuration, only calls it through a method in a jar. `more` are other modules.
fn start_with_user(
    settings: &str,
    more: &str,
    files: &[(&str, &str)],
    prepare: impl FnOnce(&TempProject),
) -> (TempProject, Client) {
    let config = format!(
        "[[module]]\nname = \"core\"\nsources = [\"core/src\"]\ndependencies = []\n\n{more}\n\n[[module]]\nname = \"user\"\ndependencies = []\n{settings}\n"
    );
    let mut all = vec![
        ("java-analyzer.toml", config.as_str()),
        ("core/src/lib/Core.java", CORE),
        ("core/src/lib/Shape.java", FILES[2].1),
        ("user/src/user/User.java", USER),
    ];
    all.extend(files);
    let project = TempProject::new(&all);
    let wrap = class_bytes_with_static_method("wrap/Wrap", "core", "()Llib/Core;");
    write_jar(&project.path("wrap.jar"), &[("wrap/Wrap.class", wrap)]);
    prepare(&project);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("core/src/lib/Core.java"), CORE);
    client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": Url::from_file_path(&project.root).unwrap() }),
    );
    (project, client)
}

#[test]
fn usages_in_a_module_without_a_copy_are_left_out() {
    let settings = "sources = [\"user/src\"]\nclasspath = [\"wrap.jar\"]";
    let (project, mut client) = start_with_user(settings, "", &[], |_| ());
    assert_eq!(users(&project, &mut client, "self()"), [""; 0]);
    client.shutdown();
}

#[test]
fn usages_where_the_source_is_compiled_by_another_path() {
    let check = |dir: &str| {
        let settings = format!("sources = [\"user/src\", \"{dir}\"]\nclasspath = [\"wrap.jar\"]");
        let (project, mut client) = start_with_user(&settings, "", &[], |_project| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                symlink(_project.path("core/src"), _project.path("user/linked")).unwrap();
            }
        });
        assert_eq!(users(&project, &mut client, "self()"), ["User"], "{dir}");
        client.shutdown();
    };
    check("user/../core/src");
    if cfg!(unix) {
        check("user/linked");
    }
}

/// `other` has a source of the class as well, and `user` compiles that one.
#[test]
fn usages_of_a_class_with_several_sources() {
    let (project, mut client) = start_with_user(
        "sources = [\"user/src\", \"other/src\"]\nclasspath = [\"wrap.jar\"]",
        "[[module]]\nname = \"other\"\nsources = [\"other/src\"]\ndependencies = []",
        &[
            ("other/src/lib/Core.java", CORE),
            ("other/src/lib/Shape.java", FILES[2].1),
        ],
        |_| (),
    );
    assert_eq!(users(&project, &mut client, "self()"), ["User"]);
    client.shutdown();
}

#[test]
fn usages_where_only_a_version_directory_has_the_class() {
    let (project, mut client) = start_with_user(
        "sources = [\"user/src\"]\nclasspath = [\"wrap.jar\", \"versions.jar\"]",
        "",
        &[],
        |project| {
            let entry = "META-INF/versions/9/lib/Core.class";
            let manifest = b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n\r\n".to_vec();
            write_jar(
                &project.path("versions.jar"),
                &[
                    ("META-INF/MANIFEST.MF", manifest),
                    (entry, class_bytes("lib/Core")),
                ],
            );
        },
    );
    assert_eq!(users(&project, &mut client, "self()"), ["User"]);
    client.shutdown();
}

/// The workspace has the module of a jar that `user` is built against. The class is no longer in the
/// module, and nobody knows its version. The coordinates are the name of the jar, with colons.
#[cfg(unix)]
#[test]
fn usages_where_a_module_replaces_the_jar_with_the_class() {
    let pom = "<project><groupId>com.acme</groupId><artifactId>old</artifactId><version>${revision}</version></project>";
    let (project, mut client) = start_with_user(
        "sources = [\"user/src\"]\nclasspath = [\"wrap.jar\", \"com.acme:old:1.0.jar\"]",
        "",
        &[
            (
                "old/java-analyzer.toml",
                "[[module]]\nname = \"old\"\nsources = [\"src\"]\n",
            ),
            ("old/pom.xml", pom),
            ("old/src/old/Old.java", "package old;\n\nclass Old {}\n"),
        ],
        |project| {
            write_jar(
                &project.path("com.acme:old:1.0.jar"),
                &[("lib/Core.class", class_bytes("lib/Core"))],
            )
        },
    );
    // Only the modules of different folders replace jars
    client.notify_raw(
        "workspace/didChangeWorkspaceFolders",
        json!({ "event": { "added": [{ "uri": project.url("old"), "name": "old" }], "removed": [] } }),
    );
    let user = project.url("user/src/user/User.java");
    polling()
        .find(|()| {
            std::thread::sleep(Duration::from_millis(50));
            let class_path =
                client.request_raw("java-analyzer/projectClasspath", json!({ "uri": user }));
            !class_path["classPaths"]
                .to_string()
                .contains("com.acme:old")
        })
        .unwrap();
    assert_eq!(users(&project, &mut client, "self()"), ["User"]);
    client.shutdown();
}

/// Of the jars that the build writes, only one with the class counts.
#[test]
fn usages_where_a_repackaged_jar_has_the_class() {
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", ""),
        ("core/src/lib/Core.java", CORE),
        ("core/src/lib/Shape.java", FILES[2].1),
        ("user/src/user/User.java", USER),
        (
            "plain/src/plain/Plain.java",
            &USER
                .replace("package user", "package plain")
                .replace("User", "Plain"),
        ),
        ("wrap/src/own/Own.java", "package own;\n\nclass Own {}\n"),
    ]);
    let wrap = class_bytes_with_static_method("wrap/Wrap", "core", "()Llib/Core;");
    let entry = ("wrap/Wrap.class", wrap);
    write_jar(
        &project.path("wrap/build/plain.jar"),
        std::slice::from_ref(&entry),
    );
    write_jar(
        &project.path("wrap/build/all.jar"),
        &[entry, ("lib/Core.class", class_bytes("lib/Core"))],
    );
    let mut client = start_with_gradle_model(
        &project,
        &[
            ("core", &[]),
            ("wrap", &[]),
            ("user", &["wrap/build/all.jar"]),
            ("plain", &["wrap/build/plain.jar"]),
        ],
    );
    client.open(&project.url("core/src/lib/Core.java"), CORE);
    client.wait_server_request("workspace/semanticTokens/refresh");
    assert_eq!(users(&project, &mut client, "self()"), ["User"]);
    client.shutdown();
}

#[test]
fn usages_in_a_file_outside_every_module() {
    let (project, mut client) = start_with_user("sources = [\"user/src\"]", "", &[], |_| ());
    let loose = USER
        .replace("package user;", "")
        .replace("wrap.Wrap.core()", "new lib.Core()");
    let path = project.path("loose/User.java");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &loose).unwrap();
    client.open(&project.url("loose/User.java"), &loose);
    assert_eq!(users(&project, &mut client, "self()"), ["User"]);
    client.shutdown();
}

/// A client may delete a method that has no usages, so only a request that says so leaves any out.
/// The answers do not come from each other's cache, whichever is asked first.
#[test]
fn usages_are_complete_unless_the_request_says_otherwise() {
    let all = ["Copied", "Far", "Jarred", "Shared"];
    let some = ["Copied", "Far", "Shared"];
    for some_first in [true, false] {
        let (project, mut client) = start();
        if some_first {
            assert_eq!(users(&project, &mut client, "self()"), some);
        }
        let params = at(&project, "self()");
        let found = client.request_raw("textDocument/references", params.clone());
        assert_eq!(files_of(found.as_array().unwrap().iter()), all);
        let found = client.request_raw("java-analyzer/findUsages", params);
        let usages = found["usages"].as_array().unwrap().iter();
        assert_eq!(files_of(usages.map(|usage| &usage["location"])), all);
        assert_eq!(users(&project, &mut client, "self()"), some);
        client.shutdown();
    }
}

/// The number of a lens that opens a list is the length of the list.
#[test]
fn code_lens_with_a_list_counts_every_usage() {
    let lens = |client: &mut Client, project: &TempProject| {
        let url = project.url("core/src/lib/Core.java");
        let params = json!({ "textDocument": { "uri": url } });
        let lenses = client.request_raw("textDocument/codeLens", params);
        let line = &at(project, "self()")["position"]["line"];
        let is_self = |lens: &&Value| {
            lens["range"]["start"]["line"] == *line && lens["data"]["implementations"] != true
        };
        let lens = lenses.as_array().unwrap().iter().find(is_self).unwrap();
        client.request_raw("codeLens/resolve", lens.clone())["command"].take()
    };
    let (project, mut client) = start();
    let shown = lens(&mut client, &project);
    assert!(
        shown["title"].as_str().unwrap().starts_with("3 "),
        "{shown}"
    );
    let config = json!({ "settings": { "codeLens": { "command": "show" } } });
    client.notify_raw("workspace/didChangeConfiguration", config);
    let shown = lens(&mut client, &project);
    assert!(
        shown["title"].as_str().unwrap().starts_with("4 "),
        "{shown}"
    );
    let listed = files_of(shown["arguments"][2].as_array().unwrap().iter());
    assert_eq!(listed, ["Copied", "Far", "Jarred", "Shared"]);
    client.shutdown();
}

/// Missing a call would break it: a refactoring does not go by the modules.
#[test]
fn refactorings_change_the_calls_that_usages_leave_out() {
    let (project, mut client) = start();
    let jarred = project.url("jarred/src/jarred/Jarred.java").to_string();
    let mut check = |what: &str, method: &str, needle: &str, more: Value| {
        let mut params = at(&project, needle);
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        let result = client.request_raw(method, params).to_string();
        assert!(result.contains(&jarred), "{what}: {result}");
    };
    check(
        "rename",
        "textDocument/rename",
        "self()",
        json!({ "newName": "same" }),
    );
    check(
        "change signature",
        "java-analyzer/changeSignature",
        "sized(",
        json!({
            "modifier": "public",
            "returnType": "int",
            "methodName": "sized",
            "parameters": [
                { "name": "size", "type": "int" },
                { "name": "more", "type": "int", "defaultValue": "0" },
            ],
        }),
    );
    check(
        "move",
        "java-analyzer/move",
        "make()",
        json!({
            "kind": "staticMember",
            "destination": { "kind": "class", "id": "mid.Mid" },
        }),
    );
    let items = client.request_raw("textDocument/prepareCallHierarchy", at(&project, "self()"));
    let calls = client.request_raw("callHierarchy/incomingCalls", json!({ "item": items[0] }));
    assert!(calls.to_string().contains(&jarred), "{calls}");

    // Pushing the method down warns about the calls that stay behind
    let mut params = at(&project, "Core implements");
    params["members"] = json!([{ "id": method_id(&mut client, &project, "self") }]);
    let pushed = client.request_raw("java-analyzer/pushDown", params);
    assert!(pushed["problems"].to_string().contains(&jarred), "{pushed}");

    // Inlining deletes the method, so it is only offered when no other file calls it
    let url = project.url("core/src/lib/Core.java");
    let mut inlines = |needle: &str| {
        let actions = code_actions_at(&mut client, &url, CORE, needle);
        actions
            .iter()
            .any(|action| action["kind"] == "refactor.inline")
    };
    assert!(inlines("unshared()"));
    assert!(!inlines("inlined()"));
    client.shutdown();
}
