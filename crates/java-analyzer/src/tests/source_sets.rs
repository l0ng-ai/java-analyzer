//! The Gradle source sets of a module are compiled apart, but are one module.

use super::*;

/// The name of a source set and its class path: the outputs of source sets as `module/set`
type SourceSet<'a> = (&'a str, &'a [&'a str]);

/// Imports `modules`, whose sources are in `module/src/set/java`, and opens every file.
fn start(files: &[(&str, &str)], modules: &[(&str, &[SourceSet])]) -> (TempProject, Client) {
    let build = [("settings.gradle", ""), ("build.gradle", "")];
    let project = TempProject::new(&[&build[..], files].concat());
    let output = |entry: &str| {
        let (module, set) = entry.split_once('/').unwrap();
        project.path(&format!("{module}/build/classes/java/{set}"))
    };
    let model = modules.iter().map(|(module, sets)| {
        let sets = sets.iter().map(|(set, class_path)| {
            json!({
                "name": set,
                "srcDirs": [project.path(&format!("{module}/src/{set}/java"))],
                "outputDirs": [output(&format!("{module}/{set}"))],
                "classpath": class_path.iter().map(|entry| output(entry)).collect::<Vec<_>>(),
            })
        });
        json!({
            "name": module,
            "dir": project.path(module),
            "buildDir": project.path(&format!("{module}/build")),
            "languageLevel": "17",
            "sourceSets": sets.collect::<Vec<_>>(),
        })
    });
    let model = Value::Array(model.collect());
    let cache_file = project_model::gradle_cache_file(&project.root).unwrap();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();
    let mut client = Client::start_with_options(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "semanticTokens": { "refreshSupport": true } },
        }),
        json!({ "gradle": { "enabled": false } }),
    );
    for (path, text) in files {
        client.open(&project.url(path), text);
    }
    client.wait_server_request("workspace/semanticTokens/refresh");
    let _ = std::fs::remove_file(&cache_file);
    (project, client)
}

fn errors(project: &TempProject, client: &mut Client, files: &[(&str, &str)]) -> Vec<String> {
    let mut found = Vec::new();
    for (path, _) in files {
        let params = json!({ "textDocument": { "uri": project.url(path) } });
        let report = client.request_raw("textDocument/diagnostic", params);
        let errors = report["items"].as_array().unwrap().iter();
        let errors = errors.filter(|item| item["severity"] == 1);
        found.extend(errors.map(|error| format!("{path}: {}", error["message"])));
    }
    found
}

/// The files with usages of `method`, which `path` declares. A rename must edit the same ones.
fn users(
    project: &TempProject,
    client: &mut Client,
    files: &[(&str, &str)],
    path: &str,
    method: &str,
) -> Vec<String> {
    let text = files.iter().find(|(name, _)| *name == path).unwrap().1;
    let params = json!({
        "textDocument": { "uri": project.url(path) },
        "position": position_of(text, method, 0, 0),
        "context": { "includeDeclaration": false },
        "newName": "renamed",
    });
    let root = project.url("").to_string();
    let name = |uri: &str| uri.replace(root.trim_end_matches('/'), "")[1..].to_owned();
    let found = client.request_raw("textDocument/references", params.clone());
    let found = found.as_array().unwrap().iter();
    let mut found: Vec<String> = found.map(|l| name(l["uri"].as_str().unwrap())).collect();
    found.sort();
    let edit = client.request_raw("textDocument/rename", params);
    let changes = edit["changes"].as_object().unwrap().keys();
    let mut renamed: Vec<String> = changes.map(|uri| name(uri)).collect();
    renamed.retain(|file| file != path);
    renamed.sort();
    assert_eq!(renamed, found, "{method}");
    found
}

/// Benchmarks that use the tests, and sources for a newer Java
const FILES: &[(&str, &str)] = &[
    // Only main is a module, java.sql is not readable there
    ("app/src/main/java/module-info.java", "module app { exports p; }\n"),
    ("app/src/main/java/p/V.java", "package p;\n\npublic class V {\n    java.sql.Connection a;\n    public static int common() { return 1; }\n}\n"),
    ("app/src/java9/java/p/V.java", "package p;\n\npublic class V {\n    public static int common() { return 9; }\n}\n"),
    ("app/src/test/java/p/Util.java", "package p;\n\npublic class Util {\n    public static int help() { return V.common(); }\n}\n"),
    ("app/src/jmh/java/q/Bench.java", "package q;\n\nimport p.*;\nimport t.*;\n\nclass Bench {\n    int a = V.common() + Util.help() + Only.once();\n    java.sql.Connection b;\n}\n"),
    ("app/src/tools/java/q/Tool.java", "package q;\n\nclass Tool {\n    int a = p.Util.help();\n}\n"),
    ("app/src/test/java/t/Only.java", "package t;\n\npublic class Only {\n    public static int once() { return 1; }\n}\n"),
    // Not on any class path of app
    ("other/src/main/java/p/Util.java", "package p;\n\npublic class Util {}\n"),
];

const MODULE: (&str, &[SourceSet]) = (
    "app",
    &[
        ("main", &[]),
        ("java9", &["app/main"]),
        ("jmh", &["app/main", "app/test"]),
        ("test", &["app/main"]),
        ("tools", &["app/main"]),
    ],
);

#[test]
fn source_sets_are_compiled_apart() {
    let (project, mut client) = start(FILES, &[MODULE, ("other", &[("main", &[])])]);
    // Still errors: the module declaration covers main, and tools does not have the tests on its class path
    let found = errors(&project, &mut client, FILES);
    let files: Vec<&str> = found
        .iter()
        .map(|e| e.split(": ").next().unwrap())
        .collect();
    assert_eq!(files, [FILES[1].0, FILES[5].0], "{found:?}");
    for (path, method, expected) in [
        (FILES[1].0, "common", &[FILES[4].0, FILES[3].0][..]),
        (FILES[3].0, "help", &[FILES[4].0]),
        (FILES[6].0, "once", &[FILES[4].0]),
    ] {
        let found = users(&project, &mut client, FILES, path, method);
        assert_eq!(found, expected, "{method}");
    }
    client.shutdown();
}
