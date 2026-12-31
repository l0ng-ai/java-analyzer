//! `java-analyzer check` as CI runs it: what it prints, its exit code, and the imports it does not trust.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    time::Duration,
};

use serde_json::{json, Value};

const APP: &str = "src/main/java/app/App.java";
const BROKEN: &str = "package app;\n\nclass App {\n    Missing missing;\n}\n";
const APP_ERROR: &str = "App.java:4:5: error[unresolved-type] ";

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// The class file of `public class <name> {}`.
fn class_file(name: &str) -> Vec<u8> {
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52, 0, 5];
    for (index, name) in [(2, name), (4, "java/lang/Object")] {
        bytes.extend([7, 0, index, 1]);
        bytes.extend((name.len() as u16).to_be_bytes());
        bytes.extend(name.as_bytes());
    }
    let superclass = if name == "java/lang/Object" { 0 } else { 3 };
    bytes.extend([0, 0x21, 0, 1, 0, superclass, 0, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

fn write_jar(path: &Path, classes: &[&str]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut jar = zip::ZipWriter::new(fs::File::create(path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    for class in classes {
        jar.start_file(format!("{class}.class"), options).unwrap();
        jar.write_all(&class_file(class)).unwrap();
    }
    jar.finish().unwrap();
}

/// `project` beside a JDK with a few classes and an empty local repository. Neither Maven nor Gradle can run.
struct Dir(PathBuf);

impl Dir {
    fn new(files: &[(&str, &str)]) -> Dir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "java-analyzer-check-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("project")).unwrap();
        let dir = Dir(dir);
        write(&dir.0.join("jdk/release"), "JAVA_VERSION=\"1.8.0_1\"\n");
        let classes = ["Object", "String", "SuppressWarnings", "Override"];
        let classes = classes.map(|name| format!("java/lang/{name}"));
        write_jar(
            &dir.0.join("jdk/jre/lib/rt.jar"),
            &classes.each_ref().map(String::as_str),
        );
        for (path, text) in files {
            write(&dir.path(path), text);
        }
        dir
    }

    /// A Maven project that uses the empty local repository.
    fn maven(files: &[(&str, &str)]) -> Dir {
        let dir = Dir::new(files);
        let config = "[maven]\nlocal_repository = \"../m2\"\n";
        write(&dir.path("java-analyzer.toml"), config);
        dir
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join("project").join(name)
    }

    /// Puts `g:<artifact>:1` into the local repository.
    fn install(&self, artifact: &str, pom: &str) {
        let base = self.0.join(format!("m2/g/{artifact}/1/{artifact}-1"));
        write(&base.with_extension("pom"), pom);
        write_jar(&base.with_extension("jar"), &["lib/Lib"]);
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_java-analyzer"));
        command
            .current_dir(self.0.join("project"))
            .env("LC_ALL", "C")
            .env("PATH", self.0.join("empty"))
            .env("HOME", self.0.join("home"))
            .env("XDG_CACHE_HOME", self.0.join("home/.cache"))
            .env("JAVA_HOME", self.0.join("jdk"));
        for name in [
            "JA_LOG",
            "MAVEN_HOME",
            "M2_HOME",
            "MAVEN_OPTS",
            "MAVEN_ARGS",
            "GRADLE_HOME",
        ] {
            command.env_remove(name);
        }
        command
    }

    /// Exit code, stdout and stderr of `java-analyzer check <args>` run in the project, with `/` in paths.
    fn check(&self, args: &[&str]) -> (i32, String, String) {
        let output = self.command().arg("check").args(args).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap().replace('\\', "/");
        (
            output.status.code().unwrap(),
            text(output.stdout),
            text(output.stderr),
        )
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `g:<artifact>:1` with `body`.
fn pom(artifact: &str, body: &str) -> String {
    format!("<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{body}</project>")
}

fn dependency(artifact: &str, more: &str) -> String {
    format!("<dependencies><dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>{more}</dependency></dependencies>")
}

const V1: &str = "<version>1</version>";

/// Files with errors, warnings, hints and suppressed warnings.
const MIXED: &[(&str, &str)] = &[
    ("java-analyzer.toml", "[[module]]\nname = \"app\"\nsources = [\"src\"]\n"),
    ("src/b/Second.java", "package b;\n\nimport a.First;\n\nclass Second {\n    /* 中文 */ Missing one; Missing two;\n    int broken( { }\n}\n"),
    ("src/b/Marked.java", "\u{feff}package b; class Marked { Missing missing; }\n"),
    ("src/b/Clean.java", "package b;\n\nclass Clean {\n}\n"),
    ("src/a/First.java", "package a;\n\npublic class First {\n    void run(int x) {\n        x = x;\n    }\n\n    @SuppressWarnings(\"all\")\n    void annotated(int x) {\n        x = x;\n    }\n\n    void commented(int x) {\n        //noinspection all\n        x = x;\n    }\n}\n"),
];

#[test]
fn errors_and_warnings_are_printed_in_order() {
    let dir = Dir::new(MIXED);
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, err.as_str()), (1, ""), "{out}");
    let places: Vec<&str> = out
        .lines()
        .map(|line| line.split_once("] ").unwrap().0)
        .collect();
    let expected = [
        "src/a/First.java:5:9: warning[self-assignment",
        "src/a/First.java:5:13: warning[unused-assignment",
        "src/b/Marked.java:1:1: error[syntax-error",
        "src/b/Marked.java:1:27: error[unresolved-type",
        "src/b/Second.java:6:18: error[unresolved-type",
        "src/b/Second.java:6:31: error[unresolved-type",
        "src/b/Second.java:7:17: error[syntax-error",
        "src/b/Second.java:7:17: error[syntax-error",
    ];
    assert_eq!(places, expected);
    // The path of the project does not matter, only the directory that the command runs in
    let project = dir.path("");
    assert_eq!(dir.check(&[project.to_str().unwrap()]).1, out);
}

#[test]
fn only_errors_fail_the_check() {
    let warning = "class A {\n    void run(int x) {\n        x = x;\n    }\n}\n";
    let dir = Dir::new(&[("src/main/java/A.java", warning)]);
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.starts_with("src/main/java/A.java:3:"), "{out}");
    assert!(out.contains(": warning["), "{out}");

    write(&dir.path("src/main/java/A.java"), "class A {\n}\n");
    assert_eq!(dir.check(&["."]), (0, String::new(), String::new()));
}

#[test]
fn bad_arguments_and_projects_without_java_cannot_be_checked() {
    let dir = Dir::new(&[("sub/A.java", "class A {\n}\n"), ("empty/readme", "")]);
    let bad: [(&[&str], &str); 5] = [
        (&[], "at least one project"),
        (&["--json", "."], "--json"),
        (&["nowhere"], "nowhere"),
        (&["sub/A.java"], "is not a directory"),
        (&["sub", "empty"], "No .java files under"),
    ];
    for (args, expected) in bad {
        let (code, out, err) = dir.check(args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?} {err}");
        assert!(err.contains(expected), "{args:?} {err}");
    }
}

#[test]
fn without_a_usable_jdk_nothing_is_reported() {
    let dir = Dir::new(&[(APP, BROKEN)]);
    assert_eq!(dir.check(&["."]).0, 1);
    write(&dir.0.join("jdk/jre/lib/rt.jar"), "");
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("no usable JDK found"), "{err}");
    // `Object` from a library is not the JDK
    write_jar(&dir.path("lib/object.jar"), &["java/lang/Object"]);
    let config = "[[module]]\nsources = [\"src/main/java\"]\nclasspath = [\"lib/*.jar\"]\n";
    write(&dir.path("java-analyzer.toml"), config);
    assert_eq!(dir.check(&["."]).0, 2);
}

/// Two projects compile the same directory.
#[test]
fn projects_can_share_sources() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"../common\"]\n";
    let dir = Dir::new(&[
        ("a/java-analyzer.toml", config),
        ("b/java-analyzer.toml", config),
        ("common/A.java", "class A {\n}\n"),
    ]);
    let clean = (0, String::new(), String::new());
    assert_eq!(dir.check(&["a", "b"]), clean);

    // Only one of them can be checked: it reports the shared files
    write(&dir.path("common/A.java"), BROKEN);
    let expected = dir.check(&["b"]).1;
    assert!(expected.contains("A.java:4:5: error"), "{expected}");
    let incomplete = format!("{config}classpath = [\"none.jar\"]\n");
    write(&dir.path("a/java-analyzer.toml"), &incomplete);
    let other = config.replace("app", "other");
    write(
        &dir.path("c/java-analyzer.toml"),
        format!("{incomplete}\n{other}dependencies = []\n"),
    );
    for args in [&["a", "b"][..], &["b", "a"], &["c"]] {
        let (code, out, err) = dir.check(args);
        let out = out.replace("c/../", "b/../");
        assert_eq!((code, &out), (2, &expected), "{args:?}: {err}");
        assert!(err.contains("module app ("), "{err}");
    }
    let (code, out, _) = dir.check(&["a"]);
    assert_eq!((code, out.as_str()), (2, ""));
}

#[cfg(unix)]
#[test]
fn dangling_links_are_missing_jars() {
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\nclasspath = [\"lib/*.jar\"]\n";
    let dir = Dir::new(&[(APP, BROKEN), ("java-analyzer.toml", config)]);
    write_jar(&dir.path("lib/good.jar"), &["lib/Lib"]);
    assert_eq!(dir.check(&["."]).0, 1);
    std::os::unix::fs::symlink("missing.jar", dir.path("lib/link.jar")).unwrap();
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("lib/link.jar"), "{err}");
}

/// The order is that of the printed paths: those outside the current directory are absolute.
#[test]
fn printed_paths_are_sorted() {
    let dir = Dir::new(&[("src/A.java", BROKEN), ("../a/src/A.java", BROKEN)]);
    let (_, out, _) = dir.check(&[".", "../a"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "{out}");
    assert!(lines[2].starts_with("src/A.java"), "{out}");
}

/// Every way a module can lack dependencies: the module is named with what it lacks, and its unresolved
/// names are not printed.
#[test]
fn modules_with_missing_dependencies_are_not_checked() {
    let managed = |body: &str| {
        format!(
            "<dependencyManagement>{}</dependencyManagement>{}",
            dependency("bom", body),
            dependency("lib", "")
        )
    };
    let system = "<version>1</version><scope>system</scope><systemPath>${project.basedir}/none.jar</systemPath>";
    let parent =
        "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version></parent>";
    let toml = "java-analyzer.toml";
    let cases: [(&str, &str, String, &str); 14] = [
        ("jar", "pom.xml", pom("app", &dependency("lib", V1)), "g:lib"),
        ("pom", "pom.xml", pom("app", &dependency("lib", "<version>1</version><type>pom</type>")), "g:lib:1 (pom)"),
        ("system", "pom.xml", pom("app", &dependency("lib", system)), "none.jar"),
        ("version", "pom.xml", pom("app", &dependency("lib", "")), "g:lib (no version)"),
        ("bom", "pom.xml", pom("app", &managed("<version>1</version><type>pom</type><scope>import</scope>")), "g:bom:1 (pom)"),
        ("parent", "pom.xml", pom("app", parent), "g:parent:1 (pom)"),
        ("classpath", toml, "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\nclasspath = [\"none/*.jar\"]\n".into(), "none/*.jar"),
        ("module", toml, "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\ndependencies = [\"other\"]\n".into(), "other"),
        (
            "upper case jar",
            toml,
            "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\nclasspath = [\"upper.JAR\"]\n".into(),
            "upper.JAR",
        ),
        (
            "parent of a BOM",
            "pom.xml",
            pom("app", &managed("<version>1</version><type>pom</type><scope>import</scope>").replace("bom", "nested")),
            "g:parent:1 (pom)",
        ),
        (
            "BOM without a version",
            "pom.xml",
            pom("app", &managed("<type>pom</type><scope>import</scope>")),
            "g:bom (no version)",
        ),
        (
            "BOM of a BOM without a version",
            "pom.xml",
            pom("app", &managed("<version>1</version><type>pom</type><scope>import</scope>").replace("bom", "outer")),
            "g:bom (no version)",
        ),
        (
            "unreadable pom",
            "pom.xml",
            pom("app", &dependency("page", "<version>1</version><type>pom</type>")),
            "page-1.pom",
        ),
        ("broken jar", toml, "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\nclasspath = [\"broken.jar\"]\n".into(), "broken.jar"),
    ];
    for (name, file, text, missing) in cases {
        let dir = Dir::maven(&[(APP, BROKEN), ("broken.jar", "PK"), ("upper.JAR", "PK")]);
        dir.install("nested", &pom("nested", parent));
        let import = managed("<type>pom</type><scope>import</scope>");
        dir.install("outer", &pom("outer", &import));
        dir.install("page", "<html></html>");
        write(&dir.path(file), text);
        let (code, out, err) = dir.check(&["."]);
        assert_eq!((code, out.as_str()), (2, ""), "{name}: {err}");
        assert!(err.contains("module app ("), "{name}: {err}");
        assert!(err.contains(missing), "{name}: {err}");
    }
}

/// `Require-Bundle` of an Eclipse plug-in: only bundles that have to be there are missing.
#[test]
fn optional_bundles_do_not_matter() {
    let dir = Dir::maven(&[(APP, BROKEN), ("pom.xml", &pom("app", ""))]);
    let manifest = dir.path("META-INF/MANIFEST.MF");
    write(&manifest, "Require-Bundle: org.a;resolution:=optional\n");
    assert_eq!(dir.check(&["."]).0, 1);
    write(
        &manifest,
        "Require-Bundle: org.a;resolution:=optional,org.b\n",
    );
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("resolved: org.b\n"), "{err}");
}

/// What only a plugin or the packaging uses, such as `protoc`, is not on the class path.
#[test]
fn missing_executables_do_not_matter() {
    for kind in ["exe", "zip", "war", "ear", "rar"] {
        let tool = dependency("tool", &format!("{V1}<type>{kind}</type>"));
        let dir = Dir::maven(&[(APP, BROKEN), ("pom.xml", &pom("app", &tool))]);
        let (code, _, err) = dir.check(&["."]);
        assert_eq!((code, err.as_str()), (1, ""), "{kind}");
    }
}

/// The POM of a library inherits from one that Maven had no chance to download.
#[test]
fn missing_parent_of_a_library_is_reported_when_maven_cannot_run() {
    let dir = Dir::maven(&[
        (APP, BROKEN),
        ("pom.xml", &pom("app", &dependency("lib", V1))),
    ]);
    dir.install("lib", &pom("lib", ""));
    let (code, out, _) = dir.check(&["."]);
    assert_eq!(code, 1);
    assert!(out.contains(APP_ERROR), "{out}");

    let parent =
        "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version></parent>";
    dir.install("lib", &pom("lib", parent));
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("g:parent:1 (pom)"), "{err}");
}

/// A build that could not be imported at all is not checked by guessing its source directories.
#[test]
fn failed_imports_are_not_checked() {
    let cases = [
        ("pom.xml", "<project>", "Cannot parse"),
        ("build.gradle", "", "Gradle"),
        ("java-analyzer.toml", "[[module", "Failed to parse"),
    ];
    for (file, text, expected) in cases {
        let dir = Dir::new(&[(APP, BROKEN), (file, text)]);
        let (code, out, err) = dir.check(&["."]);
        assert_eq!((code, out.as_str()), (2, ""), "{file}: {err}");
        assert!(err.contains("was not imported"), "{file}: {err}");
        assert!(err.contains(expected), "{file}: {err}");
    }
    // The modules that Maven gives are not those of the configuration
    let config = ("java-analyzer.toml", "[[module");
    let dir = Dir::new(&[(APP, BROKEN), ("pom.xml", &pom("app", "")), config]);
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    let dir = Dir::new(&[(APP, BROKEN)]);
    write(&dir.path("java-analyzer.toml"), b"# \xff\xfe\n");
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("java-analyzer.toml was not imported"), "{err}");
}

/// One module lacks a dependency, one has no POM and one a broken POM: the others are still reported.
#[test]
fn other_modules_are_still_reported() {
    let modules = "<packaging>pom</packaging><modules><module>bad</module><module>good</module><module>gone</module><module>torn</module></modules>";
    let bad = format!("bad/{APP}");
    let good = format!("good/{APP}");
    let dir = Dir::maven(&[
        ("pom.xml", &pom("root", modules)),
        ("bad/pom.xml", &pom("bad", &dependency("lib", V1))),
        ("good/pom.xml", &pom("good", "")),
        ("torn/pom.xml", "<project>"),
        (&bad, BROKEN),
        (&good, BROKEN),
    ]);
    let (code, out, err) = dir.check(&["."]);
    assert_eq!(code, 2, "{err}");
    assert!(
        out.starts_with(&format!("good/src/main/java/app/{APP_ERROR}")),
        "{out}"
    );
    assert_eq!(out.lines().count(), 1, "{out}");
    for expected in [
        "module bad (",
        "g:lib",
        "gone was not imported: the POM does not exist",
        "torn/pom.xml was not imported",
    ] {
        assert!(err.contains(expected), "{expected}: {err}");
    }
    assert!(!err.contains("module good"), "{err}");

    // Only the working modules are left: errors decide again
    write(
        &dir.path("pom.xml"),
        pom(
            "root",
            "<packaging>pom</packaging><modules><module>good</module></modules>",
        ),
    );
    let (code, _, err) = dir.check(&["."]);
    assert_eq!((code, err.as_str()), (1, ""));
}

/// Writes `<name>/pom.xml` and a broken class for each module, and the configuration of each directory.
fn write_modules(dir: &Dir, modules: &[(&str, &str)]) {
    let config = "[maven]\nlocal_repository = \"../../m2\"\n";
    let mut names = String::new();
    for (name, body) in modules {
        write(&dir.path(&format!("{name}/pom.xml")), pom(name, body));
        write(&dir.path(&format!("{name}/java-analyzer.toml")), config);
        write(&dir.path(&format!("{name}/{APP}")), BROKEN);
        names += &format!("<module>{name}</module>");
    }
    let root = format!("<packaging>pom</packaging><modules>{names}</modules>");
    write(&dir.path("pom.xml"), pom("root", &root));
}

/// What a module lacks is missing in the modules that use it, unless they do not see it: in one build and
/// across projects.
#[test]
fn modules_that_use_an_incomplete_one_are_not_checked() {
    let lib = dependency("lib", V1);
    let excluded = "<exclusions><exclusion><groupId>g</groupId><artifactId>api</artifactId></exclusion></exclusions>";
    let own = (dependency("lib", V1) + &dependency("api", V1))
        .replace("</dependencies><dependencies>", "");
    let cases = [
        ("used", lib.clone(), dependency("api", ""), false),
        (
            "excluded",
            dependency("lib", &format!("{V1}{excluded}")),
            dependency("api", ""),
            true,
        ),
        (
            "optional",
            lib.clone(),
            dependency("api", "<optional>true</optional>"),
            true,
        ),
        (
            "test",
            lib.clone(),
            dependency("api", "<scope>test</scope>"),
            true,
        ),
        (
            "provided",
            lib.clone(),
            dependency("api", "<scope>provided</scope>"),
            true,
        ),
        ("own", own, dependency("api", ""), true),
    ];
    for (name, app, lib, checked) in &cases {
        for roots in [&["."][..], &["app", "lib"]] {
            let dir = Dir::maven(&[]);
            dir.install("api", &pom("api", ""));
            write_modules(&dir, &[("app", app), ("lib", lib)]);
            let (code, out, err) = dir.check(roots);
            assert_eq!(code, 2, "{name} {roots:?}: {err}");
            assert!(err.contains("module lib ("), "{name} {roots:?}: {err}");
            assert_eq!(
                err.contains("module app ("),
                !checked,
                "{name} {roots:?}: {err}"
            );
            assert_eq!(
                out.contains("app/src/main"),
                *checked,
                "{name} {roots:?}: {out}"
            );
            assert!(!out.contains("lib/src/main"), "{name} {roots:?}: {out}");
        }
    }
    // Over two projects in between
    let dir = Dir::maven(&[]);
    let modules = [
        ("app", lib.as_str()),
        ("lib", &dependency("base", V1)),
        ("base", &dependency("gone", V1)),
    ];
    write_modules(&dir, &modules);
    let (code, out, err) = dir.check(&["app", "lib", "base"]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("module app ("), "{err}");
}

/// Plug-ins see what the plug-ins they require export again, fragments all that their host sees.
#[test]
fn plugins_that_use_an_incomplete_one_are_not_checked() {
    let dir = Dir::maven(&[]);
    write_modules(&dir, &[("app", ""), ("lib", "")]);
    let manifest = |name: &str, more: &str| {
        let text = format!("Bundle-SymbolicName: {name}\n{more}\n");
        write(&dir.path(&format!("{name}/META-INF/MANIFEST.MF")), text);
    };
    for (app, lib, checked) in [
        (
            "Require-Bundle: lib",
            "org.none;visibility:=reexport",
            false,
        ),
        ("Require-Bundle: lib", "org.none", true),
        ("Fragment-Host: lib", "org.none", false),
    ] {
        manifest("app", app);
        manifest("lib", &format!("Require-Bundle: {lib}"));
        let (code, out, err) = dir.check(&["."]);
        assert_eq!(code, 2, "{app} {lib}: {err}");
        assert_eq!(err.contains("module app ("), !checked, "{app} {lib}: {err}");
        assert_eq!(out.contains("app/src/main"), checked, "{app} {lib}: {out}");
        assert!(!out.contains("lib/src/main"), "{app} {lib}: {out}");
    }
}

/// What another project given on the command line provides is not missing.
#[test]
fn projects_are_checked_together() {
    let app = "package app;\n\nclass App {\n    lib.Lib lib;\n}\n";
    let dir = Dir::maven(&[
        ("app/pom.xml", &pom("app", &dependency("lib", V1))),
        ("app/src/main/java/app/App.java", app),
        ("lib/pom.xml", &pom("lib", "")),
        (
            "lib/src/main/java/lib/Lib.java",
            "package lib;\n\npublic class Lib {\n}\n",
        ),
    ]);
    for name in ["app", "lib"] {
        fs::copy(
            dir.path("java-analyzer.toml"),
            dir.path(name).join("java-analyzer.toml"),
        )
        .unwrap();
        let config = "[maven]\nlocal_repository = \"../../m2\"\n";
        write(&dir.path(name).join("java-analyzer.toml"), config);
    }
    assert_eq!(dir.check(&["app"]).0, 2);
    assert_eq!(
        dir.check(&["app", "lib"]),
        (0, String::new(), String::new())
    );

    // What the other project lacks is missing here too
    write(
        &dir.path("lib/pom.xml"),
        pom("lib", &dependency("gone", V1)),
    );
    write(&dir.path("app/src/main/java/app/App.java"), BROKEN);
    let (code, out, err) = dir.check(&["app", "lib"]);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("module app ("), "{err}");
}

fn send(stdin: &mut ChildStdin, message: Value) {
    let body = message.to_string();
    write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stdin.flush().unwrap();
}

/// The next message from the server.
fn read(stdout: &mut BufReader<ChildStdout>) -> Value {
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "server exited");
        match line.trim().split_once(": ") {
            Some(("Content-Length", value)) => length = value.parse().unwrap(),
            Some(_) => {}
            None => break,
        }
    }
    let mut body = vec![0; length];
    stdout.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// The lines of `check` are the diagnostics that the language server sends for the same project.
#[test]
fn the_language_server_reports_the_same() {
    let dir = Dir::new(MIXED);
    let mut server = dir
        .command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut stdout = BufReader::new(server.stdout.take().unwrap());
    let (messages, received) = mpsc::channel();
    std::thread::spawn(move || while messages.send(read(&mut stdout)).is_ok() {});
    let root = lsp_types::Url::from_file_path(dir.path("")).unwrap();
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "rootUri": root,
            "locale": "en",
            "capabilities": {
                "general": {"positionEncodings": ["utf-8"]},
                "textDocument": {"diagnostic": {}},
                "workspace": {"diagnostics": {"refreshSupport": true}},
            },
        }}),
    );
    let mut lines = loop {
        let message = received.recv_timeout(Duration::from_secs(120));
        let message = message.expect("the server reports the errors");
        if message["id"] == 1 && message.get("method").is_none() {
            send(
                &mut stdin,
                json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            );
        } else if message.get("method").is_some() && message.get("id").is_some() {
            send(
                &mut stdin,
                json!({"jsonrpc": "2.0", "id": message["id"], "result": null}),
            );
        }
        // The project has been imported
        if message["method"] == "workspace/diagnostic/refresh" {
            let params = json!({"previousResultIds": []});
            send(
                &mut stdin,
                json!({"jsonrpc": "2.0", "id": 2, "method": "workspace/diagnostic", "params": params}),
            );
        }
        if message["id"] != 2 || message.get("method").is_some() {
            continue;
        }
        let mut lines = Vec::new();
        for file in message["result"]["items"].as_array().into_iter().flatten() {
            let path = file["uri"]
                .as_str()
                .unwrap()
                .split("/project/")
                .nth(1)
                .unwrap();
            for item in file["items"].as_array().unwrap() {
                let start = &item["range"]["start"];
                let severity = match item["severity"].as_u64().unwrap() {
                    1 => "error",
                    2 => "warning",
                    other => panic!("{other}"),
                };
                lines.push(format!(
                    "{path}:{}:{}: {severity}[{}] {}",
                    start["line"].as_u64().unwrap() + 1,
                    start["character"].as_u64().unwrap() + 1,
                    item["code"].as_str().unwrap(),
                    item["message"].as_str().unwrap()
                ));
            }
        }
        if !lines.is_empty() {
            break lines;
        }
    };
    let _ = server.kill();
    let _ = server.wait();
    let (code, out, err) = dir.check(&["."]);
    assert_eq!((code, err.as_str()), (1, ""));
    let mut printed: Vec<&str> = out.lines().collect();
    printed.sort();
    lines.sort();
    assert_eq!(printed, lines);
}
