//! Classes that the build compiled from other languages than Java, in the output directories of the modules.

use super::*;
use crate::global_state::OutputStamps;

/// A public class with a static method that returns an `int`, compiled from `source`
pub(crate) fn class(name: &str, method: &str, source: Option<&str>) -> Vec<u8> {
    match source {
        Some(source) => class_returning(name, method, "I", source),
        None => class_bytes_with_static_method(name, method, "()I"),
    }
}

/// The same with a method that returns `result`, a descriptor.
fn class_returning(name: &str, method: &str, result: &str, source: &str) -> Vec<u8> {
    let mut bytes = class_bytes_with_static_method(name, method, &format!("(){result}"));
    // The entries 7 and 8 go behind the constant pool, and the attribute to the end
    let mut entries = Vec::new();
    for text in ["SourceFile", source] {
        entries.push(1);
        entries.extend((text.len() as u16).to_be_bytes());
        entries.extend(text.as_bytes());
    }
    let pool_end = bytes.len() - 22;
    bytes.splice(pool_end..pool_end, entries);
    bytes[8..10].copy_from_slice(&9u16.to_be_bytes());
    let attributes = bytes.len() - 2;
    bytes.truncate(attributes);
    bytes.extend([0, 1, 0, 7, 0, 0, 0, 2, 0, 8]);
    bytes
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// `lib` has main and test code, `app` depends on its main code and `other` on nothing. Each source
/// set compiles Java and Kotlin. `classes` are the files in the build directories.
fn start(files: &[(&str, &str)], classes: &[(&str, Vec<u8>)]) -> (TempProject, Client) {
    let build = [("settings.gradle", ""), ("build.gradle", "")];
    let project = TempProject::new(&[&build[..], files].concat());
    for (path, bytes) in classes {
        write(&project.path(path), bytes);
    }
    let outputs = |module: &str, set: &str| {
        ["java", "kotlin"].map(|l| project.path(&format!("{module}/build/classes/{l}/{set}")))
    };
    let set = |module: &str, set: &str, class_path: &[PathBuf]| {
        json!({
            "name": set,
            "srcDirs": [project.path(&format!("{module}/src/{set}/java"))],
            "outputDirs": outputs(module, set),
            "classpath": class_path,
        })
    };
    let module = |name: &str, sets: &[Value]| {
        json!({
            "name": name,
            "dir": project.path(name),
            "buildDir": project.path(&format!("{name}/build")),
            "sourceSets": sets,
        })
    };
    let lib = outputs("lib", "main");
    let model = json!([
        module("other", &[set("other", "main", &[])]),
        module("lib", &[set("lib", "main", &[]), set("lib", "test", &lib)]),
        module("app", &[set("app", "main", &lib)]),
    ]);
    let cache_file = project_model::gradle_cache_file(&project.root).unwrap();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();
    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "semanticTokens": { "refreshSupport": true } },
        }),
        json!({ "gradle": { "enabled": false }, "downloadSources": false }),
    );
    for (path, text) in files {
        client.open(&project.url(path), text);
    }
    client.wait_server_request("workspace/semanticTokens/refresh");
    let _ = std::fs::remove_file(&cache_file);
    (project, client)
}

const OWN: &str =
    "package lib;\npublic class Own { public static int good() { return Made.make(); } }\n";
const USE: &str = "package app;\nclass Use { int a = lib.Made.make() + lib.Own.good(); }\n";

#[test]
fn classes_compiled_from_other_languages() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let files = [
        ("lib/src/main/java/lib/Own.java", OWN),
        (
            "lib/src/main/java/lib/NoTests.java",
            "package lib;\nclass NoTests { Checks checks; }\n",
        ),
        (
            "lib/src/test/java/lib/OwnTest.java",
            "package lib;\nclass OwnTest { int a = Checks.make() + Made.make() + Twice.test(); }\n",
        ),
        ("app/src/main/java/app/Use.java", USE),
        (
            "app/src/main/java/app/Old.java",
            "package app;\nclass Old { int a = lib.Own.old(); }\n",
        ),
        (
            "app/src/main/java/app/Unmarked.java",
            "package app;\nclass Unmarked { lib.Unmarked a; }\n",
        ),
        (
            "app/src/main/java/app/Deleted.java",
            "package app;\nclass Deleted { lib.Deleted a; }\n",
        ),
        (
            "app/src/main/java/app/Tests.java",
            "package app;\nclass Tests { lib.Checks a; }\n",
        ),
        (
            "app/src/main/java/app/Later.java",
            "package app;\nclass Later { int a = lib.Made.later(); }\n",
        ),
        (
            "other/src/main/java/other/Unrelated.java",
            "package other;\nclass Unrelated { lib.Made a; }\n",
        ),
    ];
    let kotlin = "lib/build/classes/kotlin/main/lib";
    let tests = "lib/build/classes/kotlin/test/lib";
    let compiled = |dir: &str, name: &str, method: &str, source| {
        let class = class(&format!("lib/{name}"), method, source);
        (format!("{dir}/{name}.class"), class)
    };
    let classes = [
        compiled(kotlin, "Made", "make", Some("Made.kt")),
        compiled(kotlin, "Unmarked", "make", None),
        // An old copy of a class that is now in Java
        compiled(kotlin, "Own", "old", Some("Own.kt")),
        compiled(kotlin, "Twice", "main", Some("Twice.kt")),
        compiled(tests, "Twice", "test", Some("Twice.kt")),
        compiled(tests, "Checks", "make", Some("Checks.kt")),
        compiled(
            "lib/build/classes/java/main/lib",
            "Deleted",
            "make",
            Some("Deleted.java"),
        ),
    ];
    let classes = classes
        .each_ref()
        .map(|(path, class)| (path.as_str(), class.clone()));
    let (project, mut client) = start(&files, &classes);
    let expect = |client: &mut Client, path: &str, codes: &[&str]| {
        wait_error_codes(client, &project.url(path), codes)
    };
    for (path, _) in &files {
        let codes: &[&str] = match path.rsplit('/').next().unwrap() {
            "Own.java" | "OwnTest.java" | "Use.java" => &[],
            "Old.java" | "Later.java" => &["unresolved-method"],
            _ => &["unresolved-type"],
        };
        expect(&mut client, path, codes);
    }
    let made = definition_target(
        &mut client,
        &project.url("app/src/main/java/app/Use.java"),
        USE,
        "Made",
    );
    let made = std::fs::read_to_string(made.to_file_path().unwrap()).unwrap();
    assert!(made.contains("class Made"), "{made}");

    // What the editor sends goes first, also when it is the same directory
    let library = project.path("bridge/lib/Made.class");
    write(&library, &class("lib/Made", "later", Some("Made.kt")));
    let output = project.path("lib/build/classes/kotlin/main");
    for (sent, used, later) in [
        (project.path("bridge"), "unresolved-method", None),
        (output.clone(), "", Some("unresolved-method")),
    ] {
        client.request_raw(
            "java-analyzer/replaceLibraries",
            json!({ "projects": [{
                "uri": Url::from_file_path(project.path("app")).unwrap(),
                "libraries": [{ "path": sent }],
            }] }),
        );
        let used: Vec<&str> = Some(used)
            .filter(|code| !code.is_empty())
            .into_iter()
            .collect();
        expect(&mut client, "app/src/main/java/app/Use.java", &used);
        let later: Vec<&str> = later.into_iter().collect();
        expect(&mut client, "app/src/main/java/app/Later.java", &later);
    }
    // The editor sends the directory again when it changes: it is not checked here
    for name in ["Made", "Added"] {
        let bytes = class(&format!("lib/{name}"), "later", Some("Made.kt"));
        write(&output.join(format!("lib/{name}.class")), &bytes);
    }
    std::thread::sleep(Duration::from_secs(5));
    let later = "app/src/main/java/app/Later.java";
    expect(&mut client, later, &["unresolved-method"]);
    client.shutdown();
}

/// `Result` is in three modules. The one that `Api` returns is the one its own module sees, also from the
/// decompiled class, and also when the containers get other numbers.
#[test]
fn classes_of_other_languages_see_what_their_module_does() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let result = |method: &str| class("dup/Result", method, Some("Result.kt"));
    let api = class_returning("lib/Api", "get", "Ldup/Result;", "Api.kt");
    let user = "package lib;
class User { int a = Api.get().good(); }
";
    let files = [
        ("lib/src/main/java/lib/User.java", user),
        (
            "other/src/main/java/other/Other.java",
            "package other;
class Other { int a = dup.Result.other(); }
",
        ),
        (
            "app/src/main/java/app/App.java",
            "package app;
class App {}
",
        ),
    ];
    let of_other = "other/build/classes/kotlin/main/dup/Result.class";
    let classes = [
        (of_other, result("other")),
        (
            "lib/build/classes/java/main/dup/Result.class",
            result("good"),
        ),
        ("lib/build/classes/kotlin/main/lib/Api.class", api),
        (
            "app/build/classes/kotlin/main/dup/Result.class",
            result("app"),
        ),
    ];
    let (project, mut client) = start(&files, &classes);
    let [lib, other] = [0, 1].map(|file| project.url(files[file].0));
    wait_error_codes(&mut client, &lib, &[]);
    wait_error_codes(&mut client, &other, &[]);
    let api = definition_target(&mut client, &lib, user, "Api");
    let text = std::fs::read_to_string(api.to_file_path().unwrap()).unwrap();
    client.open(&api, &text);
    let expect_good = |client: &mut Client| {
        let result = definition_target(client, &api, &text, "Result");
        let result = std::fs::read_to_string(result.to_file_path().unwrap()).unwrap();
        assert!(result.contains("good"), "{result}");
    };
    expect_good(&mut client);
    std::fs::remove_file(project.path(of_other)).unwrap();
    wait_error_codes(&mut client, &other, &["unresolved-name"]);
    expect_good(&mut client);
    client.shutdown();
}

/// A type that the module of the class does not see is unknown, although its tests and another module have
/// a class with this name.
#[test]
fn types_that_the_module_of_a_class_does_not_see_are_unknown() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let result = |method: &str| class("dup/Result", method, Some("Result.kt"));
    let api = class_returning("lib/Api", "get", "Ldup/Result;", "Api.kt");
    let files = [
        (
            "lib/src/main/java/lib/User.java",
            "package lib;\nclass User { int a = Api.get().missing(); }\n",
        ),
        (
            "lib/src/main/java/lib/Ready.java",
            "package lib;\nclass Ready { int a = Api.none(); }\n",
        ),
    ];
    let kotlin = "build/classes/kotlin";
    let paths = ["lib", "other"].map(|module| {
        let set = if module == "lib" { "test" } else { "main" };
        format!("{module}/{kotlin}/{set}/dup/Result.class")
    });
    let api_path = format!("lib/{kotlin}/main/lib/Api.class");
    let classes = [
        (paths[0].as_str(), result("test")),
        (paths[1].as_str(), result("other")),
        (api_path.as_str(), api),
    ];
    let (project, mut client) = start(&files, &classes);
    wait_error_codes(
        &mut client,
        &project.url(files[1].0),
        &["unresolved-method"],
    );
    wait_error_codes(&mut client, &project.url(files[0].0), &[]);
    client.shutdown();
}

/// The source may be newer than the output, and have a type or a variable that the output does not.
#[test]
fn names_of_other_languages_may_be_of_another_kind() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let text = |name: &str, package: &str| {
        format!("package app;\nimport static {package}.Made.make;\nclass {name} extends {package}.Made {{ make a; Object b = String; }}\n")
    };
    let (kotlin, java) = (text("Kotlin", "lib"), text("Java", "own"));
    let files = [
        ("app/src/main/java/app/Kotlin.java", kotlin.as_str()),
        ("app/src/main/java/app/Java.java", java.as_str()),
        (
            "lib/src/main/java/own/Made.java",
            "package own;\npublic class Made { public static int make() { return 1; } }\n",
        ),
    ];
    let made = class("lib/Made", "make", Some("Made.kt"));
    let classes = [("lib/build/classes/kotlin/main/lib/Made.class", made)];
    let (project, mut client) = start(&files, &classes);
    wait_error_codes(
        &mut client,
        &project.url(files[1].0),
        &["unresolved-type", "unresolved-name"],
    );
    wait_error_codes(&mut client, &project.url(files[0].0), &[]);
    client.shutdown();
}

/// A named module exports the packages of its classes in other languages like the ones in Java.
#[test]
fn modules_export_classes_of_other_languages() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let files = [
        (
            "lib/src/main/java/module-info.java",
            "module lib { exports shown; }
",
        ),
        (
            "app/src/main/java/module-info.java",
            "module app { requires lib; }
",
        ),
        (
            "app/src/main/java/app/Open.java",
            "package app;
class Open { shown.Made a; }
",
        ),
        (
            "app/src/main/java/app/Closed.java",
            "package app;
class Closed { hidden.Made a; }
",
        ),
    ];
    let made = |package: &str| class(&format!("{package}/Made"), "make", Some("Made.kt"));
    let classes = [
        (
            "lib/build/classes/kotlin/main/shown/Made.class",
            made("shown"),
        ),
        (
            "lib/build/classes/kotlin/main/hidden/Made.class",
            made("hidden"),
        ),
    ];
    let (project, mut client) = start(&files, &classes);
    wait_error_codes(&mut client, &project.url(files[2].0), &[]);
    wait_error_codes(
        &mut client,
        &project.url(files[3].0),
        &["inaccessible-member"],
    );
    client.shutdown();
}

/// Without a new import or a client event: the first build, one that writes a class again in place, and a
/// clean one.
#[test]
fn rebuilt_classes_of_other_languages_are_read_again() {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    let files = [
        (
            "lib/src/main/java/lib/Own.java",
            "package lib;\npublic class Own {}\n",
        ),
        (
            "app/src/main/java/app/Use.java",
            "package app;\nclass Use { int a = lib.sub.New.make(); }\n",
        ),
    ];
    let (project, mut client) = start(&files, &[]);
    let url = project.url("app/src/main/java/app/Use.java");
    let mut expect = |codes: &[&str]| wait_error_codes(&mut client, &url, codes);
    expect(&["unresolved-name"]);
    let file = project.path("lib/build/classes/kotlin/main/lib/sub/New.class");
    let complete = class("lib/sub/New", "make", Some("New.kt"));
    let half = &complete[..complete.len() / 2];
    write(&file, half);
    std::thread::sleep(Duration::from_secs(3));
    write(&file, &class("lib/sub/New", "other", Some("New.kt")));
    expect(&["unresolved-method"]);
    write(&file, &complete);
    expect(&[]);
    std::fs::remove_dir_all(project.path("lib/build")).unwrap();
    expect(&["unresolved-name"]);
    write(&file, &complete);
    expect(&[]);
    client.shutdown();
}

/// Only what can change the class path counts: most builds write Java classes.
#[test]
fn builds_of_java_classes_do_not_count() {
    let project = TempProject::new(&[("a", "")]);
    let out = project.path("out");
    let mut stamps = OutputStamps::new(out.clone());
    let write = |name: &str, source: &str, half: bool| {
        let bytes = class(name, "a", Some(source));
        let length = bytes.len() / (1 + half as usize);
        write(&out.join(format!("{name}.class")), &bytes[..length]);
    };
    // A check in the middle of a build, and the one after it
    let mut build = |first: &str, second: &str, source: &str, half: bool| {
        write(first, "A.java", false);
        let during = stamps.update();
        write(second, source, half);
        std::thread::sleep(Duration::from_millis(200));
        let changed = stamps.update() || during;
        assert!(!stamps.update());
        changed
    };
    assert!(!build("p/q/A", "p/q/B", "B.java", false));
    assert!(!build("p/q/C", "p/s/D", "D.java", false));
    assert!(build("p/q/E", "p/r/C", "C.kt", false));
    // In a package that is new, next to one that was there at the check
    assert!(build("t/a/F", "t/b/G", "G.kt", false));
    assert!(build("u/H", "u/I", "I.kt", true));
    std::fs::remove_dir_all(&out).unwrap();
    assert!(!stamps.update());
}
