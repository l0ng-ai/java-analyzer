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
    assert_eq!(
        (code, err.as_str()),
        (1, "checked 4 files: 6 errors, 2 warnings\n"),
        "{out}"
    );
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
    assert_eq!(
        (code, err.as_str()),
        (0, "checked 1 files: 0 errors, 2 warnings\n")
    );
    assert!(out.starts_with("src/main/java/A.java:3:"), "{out}");
    assert!(out.contains(": warning["), "{out}");

    write(&dir.path("src/main/java/A.java"), "class A {\n}\n");
    assert_eq!(
        dir.check(&["."]),
        (
            0,
            String::new(),
            "checked 1 files: 0 errors, 0 warnings\n".to_owned()
        )
    );
}

#[test]
fn bad_arguments_and_projects_without_java_cannot_be_checked() {
    let dir = Dir::new(&[("sub/A.java", "class A {\n}\n"), ("empty/readme", "")]);
    let bad: [(&[&str], &str); 5] = [
        (&[], "at least one project"),
        (&["--json", "."], "--json"),
        (&["nowhere"], "nowhere"),
        (&["sub/A.java"], "it is in no project"),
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
    let clean = (
        0,
        String::new(),
        "checked 1 files: 0 errors, 0 warnings\n".to_owned(),
    );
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
        assert!(!err.contains("checked "), "{name}: {err}");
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
        assert_eq!(
            (code, err.as_str()),
            (1, "checked 1 files: 1 errors, 0 warnings\n"),
            "{kind}"
        );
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
    assert_eq!(
        (code, err.as_str()),
        (1, "checked 1 files: 1 errors, 0 warnings\n")
    );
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
        (
            0,
            String::new(),
            "checked 2 files: 0 errors, 0 warnings\n".to_owned()
        )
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

/// The lines of `check` are the diagnostics that the language server sends for the same project, also after
/// its `[rules]` changed.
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
    // The temporary directory of macOS is behind a link. The server watches the real one there, and would
    // load a file in a new source directory from both paths
    let uri = |path: &Path| {
        let real = if cfg!(windows) {
            path.to_path_buf()
        } else {
            path.canonicalize().unwrap()
        };
        lsp_types::Url::from_file_path(real).unwrap()
    };
    let root = uri(&dir.path(""));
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
    let mut warnings = Vec::new();
    let mut reported = |stdin: &mut ChildStdin, expected: &[&str], warning: &str| loop {
        let message = received.recv_timeout(Duration::from_secs(120));
        let message = message.expect("the server reports the errors");
        if message["id"] == 1 && message.get("method").is_none() {
            send(
                stdin,
                json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            );
        } else if message.get("method").is_some() && message.get("id").is_some() {
            send(
                stdin,
                json!({"jsonrpc": "2.0", "id": message["id"], "result": null}),
            );
        }
        if message["method"] == "window/showMessage" {
            warnings.push(message["params"]["message"].as_str().unwrap().to_owned());
        }
        // The project has been imported, or changed before the answer ("content modified")
        let again = message["id"] == 2 && message["error"]["code"] == -32801;
        if again || message["method"] == "workspace/diagnostic/refresh" {
            let params = json!({"previousResultIds": []});
            send(
                stdin,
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
        lines.sort();
        let warned = || warnings.iter().any(|text| text.contains(warning));
        if lines == expected && (warning.is_empty() || warned()) {
            break;
        }
    };
    let config = dir.path("java-analyzer.toml");
    let config_uri = uri(&config);
    for (rules, code, warning) in [
        ("", 1, ""),
        ("self-assignment = \"error\"\nunused-assignment = \"off\"\nunused-import = \"warning\"\n", 1, ""),
        ("unused-assignment = \"error\"\nunused-asignment = \"error\"\n", 2, "unknown code `unused-asignment`"),
        ("unresolved-type = \"off\"\n", 2, "`unresolved-type` in [rules] is always an error"),
    ] {
        write(&config, format!("{}[rules]\n{rules}", MIXED[0].1));
        let (exit, out, err) = dir.check(&["."]);
        assert_eq!(exit, code, "{err}");
        assert!(err.contains(warning), "{err}");
        let mut printed: Vec<&str> = out.lines().collect();
        printed.sort();
        // The first import reads the file by itself
        if !rules.is_empty() {
            send(
                &mut stdin,
                json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {
                    "changes": [{"uri": config_uri, "type": 2}],
                }}),
            );
        }
        reported(&mut stdin, &printed, warning);
    }

    // A source directory that is made after the import follows the rules at once
    let tests = MIXED[0]
        .1
        .replace("[\"src\"]", "[\"src\"]\ntest_sources = [\"test\"]");
    let rules = "[rules]\nself-assignment = \"error\"\nunused-assignment = \"off\"\n";
    write(&config, tests + rules);
    let test = dir.path("test/Test.java");
    for (path, kind) in [(&config, 2), (&test, 1)] {
        if path == &test {
            write(
                path,
                "class Test {\n    void run(int x) {\n        x = x;\n    }\n}\n",
            );
        }
        let out = dir.check(&["."]).1;
        assert_eq!(
            out.contains("test/Test.java:3:9: error[self-assignment]"),
            kind == 1,
            "{out}"
        );
        let mut printed: Vec<&str> = out.lines().collect();
        printed.sort();
        let uri = uri(path);
        send(
            &mut stdin,
            json!({"jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles", "params": {
                "changes": [{"uri": uri, "type": kind}],
            }}),
        );
        if kind == 1 {
            let text = fs::read_to_string(path).unwrap();
            let document = json!({"uri": uri, "languageId": "java", "version": 1, "text": text});
            for (id, method, params) in [
                (
                    None,
                    "textDocument/didOpen",
                    json!({"textDocument": document}),
                ),
                (
                    Some(2),
                    "workspace/diagnostic",
                    json!({"previousResultIds": []}),
                ),
            ] {
                let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
                if let Some(id) = id {
                    message["id"] = json!(id);
                }
                send(&mut stdin, message);
            }
        }
        reported(&mut stdin, &printed, "");
    }
    let _ = server.kill();
    let _ = server.wait();
}

/// A path selects what is reported, the project around it is what is imported.
#[test]
fn only_the_given_paths_are_checked() {
    let modules =
        "<packaging>pom</packaging><modules><module>app</module><module>lib</module></modules>";
    let app = "package app;\n\nclass App {\n    lib.Lib lib;\n    Missing missing;\n}\n";
    let dir = Dir::maven(&[
        ("pom.xml", &pom("root", modules)),
        ("app/pom.xml", &pom("app", &dependency("lib", V1))),
        ("lib/pom.xml", &pom("lib", "")),
        ("app/src/main/java/app/App.java", app),
        (
            "app/src/main/java/app/Other.java",
            "package app;\n\nclass Other {\n    Gone gone;\n}\n",
        ),
        ("app/src/test/resources/Template.java", "class ${name} {}\n"),
        (
            "lib/src/main/java/lib/Lib.java",
            "package lib;\n\npublic class Lib {\n    Lost lost;\n}\n",
        ),
    ]);
    let places = |args: &[&str]| {
        let (code, out, err) = dir.check(args);
        let files = out
            .lines()
            .map(|line| line.split(':').next().unwrap().to_owned());
        (code, files.collect::<Vec<_>>(), err)
    };
    let (app, other, lib) = (
        "app/src/main/java/app/App.java",
        "app/src/main/java/app/Other.java",
        "lib/src/main/java/lib/Lib.java",
    );
    // One line each: the other module is known, `lib.Lib` is not an error
    let cases: [(&[&str], &[&str]); 7] = [
        (&["."], &[app, other, lib]),
        (&[app], &[app]),
        (&[app, lib], &[app, lib]),
        (&["app"], &[app, other]),
        (&["app/src"], &[app, other]),
        (&["app", app], &[app, other]),
        (&["lib/src/main/java/lib"], &[lib]),
    ];
    for (args, expected) in cases {
        let (code, files, err) = places(args);
        assert_eq!(code, 1, "{args:?}: {err}");
        assert_eq!(files, expected, "{args:?}");
        // The project that was found is named once, and the summary is the only other line
        let notes = err
            .lines()
            .filter(|line| line.contains(" belongs to the project "));
        assert_eq!(notes.count(), usize::from(args != ["."]), "{args:?}: {err}");
        let reasons = err.lines().filter(|line| !line.starts_with("checked "));
        assert_eq!(reasons.count(), usize::from(args != ["."]), "{err}");
    }

    let template = "app/src/test/resources/Template.java";
    let (code, files, err) = places(&[template, lib]);
    assert_eq!((code, files.as_slice()), (1, &[lib.to_owned()][..]));
    let skipped = err.lines().find(|line| line.starts_with("skipped "));
    assert!(skipped.is_some_and(|line| line.contains(template)), "{err}");
    assert_eq!(places(&[template]).0, 2);

    // What another module lacks does not matter, unless the module of the path uses it
    write(
        &dir.path("app/pom.xml"),
        pom("app", &dependency("gone", V1)),
    );
    let (code, files, err) = places(&["lib"]);
    assert_eq!((code, files.as_slice()), (1, &[lib.to_owned()][..]));
    assert!(!err.contains("error: "), "{err}");
    let (code, files, err) = places(&[app]);
    assert_eq!((code, files.len()), (2, 0), "{err}");
    write(&dir.path("app/pom.xml"), pom("app", &dependency("lib", V1)));
    write(
        &dir.path("lib/pom.xml"),
        pom("lib", &dependency("gone", V1)),
    );
    let (code, files, err) = places(&[app]);
    assert_eq!((code, files.len()), (2, 0), "{err}");
    assert!(err.contains("module app ("), "{err}");
}

/// Modules beside each other: the POM that lists them is in none of the directories above.
#[test]
fn flat_modules_are_checked_alone() {
    let parent = "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version><relativePath>../parent/pom.xml</relativePath></parent>";
    let modules =
        "<packaging>pom</packaging><modules><module>../a</module><module>../b</module></modules>";
    let config = "[maven]\nlocal_repository = \"../../m2\"\n";
    let uses_b = "package app;\n\nclass App {\n    b.B b;\n    Missing missing;\n}\n";
    let b = "package b;\n\npublic class B {\n    Lost lost;\n}\n";
    // With the POM that lists them, and with modules that only share a parent from the repository
    for listed in [true, false] {
        let dir = Dir::new(&[
            ("parent/java-analyzer.toml", config),
            (
                "a/pom.xml",
                &pom("a", &(parent.to_owned() + &dependency("b", V1))),
            ),
            ("b/pom.xml", &pom("b", parent)),
            ("a/src/main/java/app/App.java", uses_b),
            ("b/src/main/java/b/B.java", b),
        ]);
        if listed {
            write(&dir.path("parent/pom.xml"), pom("parent", modules));
        } else {
            write(&dir.path("a/java-analyzer.toml"), config);
            write(&dir.path("b/java-analyzer.toml"), config);
            dir.install("parent", &pom("parent", "<packaging>pom</packaging>"));
        }
        for args in ["a", "a/src/main/java/app/App.java"] {
            let (code, out, err) = dir.check(&[args]);
            assert_eq!(code, 1, "{listed} {args}: {err}");
            assert_eq!(out.lines().count(), 1, "{listed} {args}: {out}");
            assert!(out.starts_with("a/src/main/java/app/App.java:5:"), "{out}");
            assert_eq!(err.contains("/parent"), listed, "{args}: {err}");
        }
        if listed {
            // Also when another POM lists the one that lists them
            let all = "<packaging>pom</packaging><modules><module>parent</module></modules>";
            write(&dir.path("pom.xml"), pom("all", all));
            let (code, out, err) = dir.check(&["parent"]);
            assert_eq!((code, out.lines().count()), (1, 2), "{err}");
            assert_eq!(err, "checked 2 files: 2 errors, 0 warnings\n");
            fs::remove_file(dir.path("pom.xml")).unwrap();
        }
        // The one that is used does not have to be given when a POM lists it
        write(&dir.path("c/pom.xml"), pom("c", parent));
        write(
            &dir.path("c/src/main/java/C.java"),
            "class C {\n    Lost lost;\n}\n",
        );
        if listed {
            let modules = modules.replace("</modules>", "<module>../c</module></modules>");
            write(&dir.path("parent/pom.xml"), pom("parent", &modules));
        } else {
            write(&dir.path("c/java-analyzer.toml"), config);
        }
        let (code, out, err) = files(&dir, &["a", "c"]);
        let both = ["a/src/main/java/app/App.java", "c/src/main/java/C.java"];
        let expected = if listed {
            (1, &both[..])
        } else {
            (2, &both[1..])
        };
        assert_eq!(code, expected.0, "{listed}: {err}");
        assert_eq!(out, expected.1, "{listed}");
        // What only the other module lacks does not matter
        write(
            &dir.path("a/pom.xml"),
            pom("a", &(parent.to_owned() + &dependency("gone", V1))),
        );
        let (code, out, err) = dir.check(&["b"]);
        assert_eq!((code, out.lines().count()), (1, 1), "{listed}: {err}");
        assert!(!err.contains("error: "), "{listed}: {err}");
        assert_eq!(dir.check(&["a"]).0, 2, "{listed}");
    }
}

/// A module of the build that has no usable POM only matters to the paths in it.
#[test]
fn modules_that_were_not_imported_matter_to_their_paths() {
    let modules =
        "<packaging>pom</packaging><modules><module>good</module><module>torn</module></modules>";
    let (good, torn) = (format!("good/{APP}"), format!("torn/{APP}"));
    let dir = Dir::maven(&[
        ("pom.xml", &pom("root", modules)),
        ("good/pom.xml", &pom("good", "")),
        ("torn/pom.xml", "<project>"),
        (&good, BROKEN),
        (&torn, BROKEN),
    ]);
    write(
        &dir.path("user/pom.xml"),
        pom("user", &dependency("torn", V1)),
    );
    write(&dir.path(&format!("user/{APP}")), BROKEN);
    let with_user = modules.replace("</modules>", "<module>user</module></modules>");
    write(&dir.path("pom.xml"), pom("root", &with_user));
    assert_eq!(dir.check(&["user"]).0, 2);
    for (path, expected) in [(".", 2), ("good", 1), (&good, 1), ("torn", 2), (&torn, 2)] {
        let (code, _, err) = dir.check(&[path]);
        assert_eq!(code, expected, "{path}: {err}");
        assert_eq!(
            err.contains("was not imported"),
            expected == 2,
            "{path}: {err}"
        );
    }
}

/// Only the paths of one project are looked for in it when several are given.
#[test]
fn a_project_and_a_file_of_another_one() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\ndependencies = []\n";
    let other = "[[module]]\nname = \"other\"\nsources = [\"other\"]\nclasspath = [\"none.jar\"]\n";
    let (a, b) = (format!("a/{APP}"), format!("b/{APP}"));
    let dir = Dir::new(&[
        ("a/java-analyzer.toml", config),
        ("b/java-analyzer.toml", &format!("{config}\n{other}")),
        (&a, BROKEN),
        (&b, BROKEN),
        (
            "b/other/Other.java",
            "class Other {\n    Missing missing;\n}\n",
        ),
    ]);
    let (code, out, err) = dir.check(&["a", &b]);
    assert_eq!((code, out.lines().count()), (1, 2), "{out}{err}");
    assert_eq!(dir.check(&["a", "b"]).0, 2);
}

/// Which of the build files above a path is that of its project.
#[test]
fn the_nearest_build_is_imported() {
    let manual = "[[module]]\nsources = [\"src\"]\n";
    let dir = Dir::new(&[
        ("pom.xml", &pom("root", "")),
        ("src/A.java", "class A {\n}\n"),
        ("src/it/fixture/pom.xml", "<project>"),
        ("src/it/fixture/src/main/java/F.java", "class F {\n}\n"),
        ("src/module/pom.xml", &pom("module", "")),
        ("src/module/src/main/java/N.java", "class N {\n}\n"),
        ("gradle/build.gradle", ""),
        ("gradle/src/main/java/G.java", "class G {\n}\n"),
        ("manual/java-analyzer.toml", manual),
        ("manual/src/M.java", "class M {\n}\n"),
    ]);
    let project = |path: &str| {
        let (_, _, err) = dir.check(&[path]);
        let line = err
            .lines()
            .find(|line| line.contains(" belongs to the project "));
        let root = line.map(|line| line.rsplit(' ').next().unwrap().to_owned());
        root.map(|root| root.rsplit('/').next().unwrap().to_owned())
    };
    for (path, expected) in [
        // Neither a fixture nor a Gradle build is part of the Maven project around it
        ("src/it/fixture/src/main/java/F.java", Some("project")),
        ("src/it/fixture", None),
        ("src/module/src/main/java/N.java", Some("module")),
        ("gradle/src/main/java/G.java", Some("gradle")),
        // Imported with the Maven project around it, as in a check of all of it
        ("manual/src/M.java", Some("project")),
        (".", None),
    ] {
        assert_eq!(project(path).as_deref(), expected, "{path}");
    }
}

/// Exit code, printed files and stderr.
fn files(dir: &Dir, args: &[&str]) -> (i32, Vec<String>, String) {
    let (code, out, err) = dir.check(args);
    let files = out
        .lines()
        .map(|line| line.split(':').next().unwrap().to_owned());
    (code, files.collect(), err)
}

/// The build above a path is only used when it has the path; what a directory holds is found as before.
#[test]
fn builds_that_do_not_have_the_path_are_passed_over() {
    let module = "[[module]]\nname = \"app\"\nsources = [\"app/src/main/java\"]\n";
    let (app, inner) = (format!("app/{APP}"), format!("examples/inner/{APP}"));
    let example = format!("example/{APP}");
    for outer in ["pom.xml", "java-analyzer.toml", "settings.gradle"] {
        let outer_pom = pom("outer", "");
        let text = match outer {
            "pom.xml" => outer_pom.as_str(),
            "java-analyzer.toml" => module,
            _ => "",
        };
        let dir = Dir::new(&[
            (outer, text),
            ("examples/inner/pom.xml", &pom("inner", "")),
            (&inner, BROKEN),
            // A POM comes before a Gradle build in the same directory
            ("example/pom.xml", &pom("example", "")),
            ("example/build.gradle", ""),
            (&example, BROKEN),
            ("app/build.gradle", ""),
            (&app, BROKEN),
        ]);
        for (path, file) in [
            ("examples", &inner),
            ("example", &example),
            (&example, &example),
        ] {
            let (code, files, err) = files(&dir, &[path]);
            assert_eq!(
                (code, &files),
                (1, &vec![file.clone()]),
                "{outer} {path}: {err}"
            );
        }
        // The configuration has the module, so Gradle does not have to run
        let expected = if outer == "java-analyzer.toml" { 1 } else { 2 };
        assert_eq!(files(&dir, &["app"]).0, expected, "{outer}");
        assert_eq!(files(&dir, &[&app, &inner]).0, expected, "{outer}");
    }
}

/// The modules of a profile that is active in the import.
#[test]
fn modules_of_active_profiles_belong_to_the_project() {
    let profile = |activation: &str| {
        let modules = "<modules><module>app</module><module>lib</module></modules>";
        format!("<packaging>pom</packaging><profiles><profile><id>p</id>{activation}{modules}</profile></profiles>")
    };
    let app = "package app;\n\nclass App {\n    lib.Lib lib;\n}\n";
    for (activation, config) in [
        ("<activation><jdk>1.8</jdk></activation>", ""),
        ("", "profiles = [\"p\"]\n"),
    ] {
        let dir = Dir::maven(&[
            ("pom.xml", &pom("root", &profile(activation))),
            ("app/pom.xml", &pom("app", &dependency("lib", V1))),
            ("lib/pom.xml", &pom("lib", "")),
            ("app/src/main/java/app/App.java", app),
            (
                "lib/src/main/java/lib/Lib.java",
                "package lib;\n\npublic class Lib {\n    Lost lost;\n}\n",
            ),
        ]);
        let text = format!("[maven]\nlocal_repository = \"../m2\"\n{config}");
        write(&dir.path("java-analyzer.toml"), text);
        let (code, out, err) = files(&dir, &["app"]);
        assert_eq!((code, out.len()), (0, 0), "{activation}: {err}");
    }
}

/// A module compiles a directory outside its own.
#[test]
fn sources_beside_a_module_are_those_of_the_module() {
    let plugin = "<build><plugins><plugin><groupId>org.codehaus.mojo</groupId><artifactId>build-helper-maven-plugin</artifactId><executions><execution><goals><goal>add-source</goal></goals><configuration><sources><source>../generated</source></sources></configuration></execution></executions></plugin></plugins></build>";
    let modules =
        "<packaging>pom</packaging><modules><module>app</module><module>lib</module></modules>";
    let dir = Dir::maven(&[
        ("pom.xml", &pom("root", modules)),
        (
            "app/pom.xml",
            &pom("app", &(dependency("lib", V1) + plugin)),
        ),
        ("lib/pom.xml", &pom("lib", "")),
        (
            "generated/Made.java",
            "class Made {\n    Missing missing;\n}\n",
        ),
        (
            "lib/src/main/java/Lib.java",
            "class Lib {\n    Missing missing;\n}\n",
        ),
    ]);
    let (code, out, err) = files(&dir, &["app"]);
    assert_eq!((code, out.len()), (1, 1), "{err}");
    assert!(out[0].ends_with("generated/Made.java"), "{out:?}");
    assert_eq!(files(&dir, &["lib"]).1, ["lib/src/main/java/Lib.java"]);
}

/// What could not be imported is not passed over when another path can be checked.
#[test]
fn a_failed_import_is_not_a_skipped_path() {
    let broken = format!("broken/app/{APP}");
    let good = format!("good/{APP}");
    let modules =
        "<packaging>pom</packaging><modules><module>lib</module><module>gone</module></modules>";
    let lib = format!("partial/lib/{APP}");
    let dir = Dir::new(&[
        ("good/pom.xml", &pom("good", "")),
        (&good, "package app;\n\nclass App {\n}\n"),
        ("broken/settings.gradle", ""),
        (&broken, BROKEN),
        ("partial/pom.xml", &pom("partial", modules)),
        ("partial/lib/pom.xml", &pom("lib", "")),
        (&lib, "package app;\n\nclass App {\n}\n"),
    ]);
    let (code, _, err) = files(&dir, &["good", &broken]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("was not imported"), "{err}");
    // A listed module without a directory does not matter to the others
    for args in [
        &["partial/lib"][..],
        &["good", "partial/lib"],
        &["good", &lib],
    ] {
        assert_eq!(files(&dir, args).0, 0, "{args:?}");
    }
    assert_eq!(files(&dir, &["good", "partial"]).0, 2);
    // Now it has sources, but no POM
    write(
        &dir.path("partial/gone/src/main/java/G.java"),
        "class G {\n}\n",
    );
    for path in [
        "partial/gone",
        "partial/gone/src",
        "partial/gone/src/main/java/G.java",
    ] {
        let (code, _, err) = files(&dir, &["good", path]);
        assert_eq!(code, 2, "{path}: {err}");
        assert!(err.contains("the POM does not exist"), "{path}: {err}");
    }
}

/// Files outside every project do not stop the check of the others.
#[test]
fn files_without_a_project_are_skipped() {
    let dir = Dir::new(&[
        ("one/pom.xml", &pom("one", "")),
        (&format!("one/{APP}"), BROKEN),
        ("other/Template.java", "a template\n"),
    ]);
    let (code, out, err) = files(&dir, &["other/Template.java", "one"]);
    assert_eq!((code, out.len()), (1, 1), "{err}");
    assert!(err.starts_with("skipped "), "{err}");
    assert_eq!(files(&dir, &["other/Template.java"]).0, 2);
}

/// The file that is committed is the one that a link in the sources leads to.
#[cfg(unix)]
#[test]
fn linked_sources_are_found_by_both_paths() {
    let dir = Dir::new(&[
        ("java-analyzer.toml", "[[module]]\nsources = [\"src\"]\n"),
        ("src/Ok.java", "class Ok {\n}\n"),
        ("shared/A.java", "class A {\n    Missing missing;\n}\n"),
        ("../outside/B.java", "class B {\n    Missing missing;\n}\n"),
    ]);
    std::os::unix::fs::symlink("../shared", dir.path("src/link")).unwrap();
    std::os::unix::fs::symlink("../../outside", dir.path("src/out")).unwrap();
    for (path, file) in [
        ("shared/A.java", "src/link/A.java"),
        ("src/link/A.java", "src/link/A.java"),
        ("src/out/B.java", "src/out/B.java"),
        ("src/out", "src/out/B.java"),
    ] {
        let (code, out, err) = files(&dir, &[path, "src/Ok.java"]);
        assert_eq!((code, out), (1, vec![file.to_owned()]), "{path}: {err}");
    }
}

/// A build above that is not in the repository or below the current directory is not run.
#[test]
fn builds_outside_the_current_directory_are_not_imported() {
    let dir = Dir::new(&[("../settings.gradle", ""), ("A.java", BROKEN)]);
    for args in [".", "A.java", "../project"] {
        let (_, _, err) = dir.check(&[args]);
        assert!(!err.contains("Gradle"), "{args}: {err}");
    }
    assert_eq!(dir.check(&["."]).0, 1);

    // Nor is a POM beside it that lists it
    let list = "<packaging>pom</packaging><modules><module>../project</module></modules>";
    let dir = Dir::new(&[
        ("../parent/pom.xml", &pom("parent", list)),
        ("pom.xml", &pom("app", "")),
        (APP, BROKEN),
    ]);
    let (code, _, err) = dir.check(&["."]);
    assert_eq!(
        (code, err.as_str()),
        (1, "checked 1 files: 1 errors, 0 warnings\n")
    );
    write(&dir.0.join(".git/HEAD"), "");
    assert!(dir.check(&["."]).2.contains("/parent"));
}

/// The POM that lists the modules does not have to be their parent.
#[test]
fn flat_modules_without_the_parent_are_checked_alone() {
    let list = "<packaging>pom</packaging><modules><module>../a</module><module>../b</module><module>../torn</module></modules>";
    let other = format!("other/{APP}");
    let dir = Dir::new(&[
        ("all/pom.xml", &pom("all", list)),
        ("a/pom.xml", &pom("a", &dependency("b", V1))),
        ("b/pom.xml", &pom("b", "")),
        ("torn/pom.xml", "<project>"),
        ("a/src/main/java/A.java", "class A {\n    b.B b;\n}\n"),
        (
            "b/src/main/java/b/B.java",
            "package b;\n\npublic class B {\n    Lost lost;\n}\n",
        ),
        ("other/pom.xml", &pom("other", "")),
        (&other, BROKEN),
    ]);
    assert_eq!(files(&dir, &["a"]).0, 0, "{}", files(&dir, &["a"]).2);
    let (code, out, err) = files(&dir, &["other", "a"]);
    assert_eq!((code, out), (1, vec![other.clone()]), "{err}");
    assert_eq!(files(&dir, &["other", "torn"]).0, 2);
    assert_eq!(files(&dir, &["all"]).0, 2);
}

/// Modules and projects in the directories of others.
#[test]
fn nested_modules_and_projects() {
    let modules = "<packaging>pom</packaging><modules><module>app</module><module>app/lib</module><module>examples/one</module></modules>";
    let manual = "[[module]]\nname = \"two\"\nsources = [\"src\"]\n";
    let (app, lib) = (format!("app/{APP}"), format!("app/lib/{APP}"));
    let one = format!("examples/one/{APP}");
    let dir = Dir::maven(&[
        ("pom.xml", &pom("root", modules)),
        ("app/pom.xml", &pom("app", "")),
        ("app/lib/pom.xml", &pom("lib", &dependency("gone", V1))),
        ("examples/one/pom.xml", &pom("one", "")),
        ("examples/two/java-analyzer.toml", manual),
        (
            "examples/two/src/Two.java",
            "class Two {\n    Missing missing;\n}\n",
        ),
        ("examples/three/build.gradle", ""),
        (&app, BROKEN),
        (&lib, BROKEN),
        (&one, BROKEN),
    ]);
    // What the other module lacks does not matter either
    assert_eq!(
        files(&dir, &["app"]),
        (1, vec![app.clone()], files(&dir, &["app"]).2)
    );
    assert_eq!(files(&dir, &["app/lib"]).0, 2);
    // The Gradle build cannot run
    let (code, out, err) = files(&dir, &["examples"]);
    let two = "examples/two/src/Two.java".to_owned();
    assert_eq!((code, &out), (2, &vec![one, two]), "{err}");
    assert!(err.contains("examples/three was not imported"), "{err}");
}

/// A project below the root that cannot be imported only matters to what is in it.
#[test]
fn unrelated_projects_that_were_not_imported_do_not_matter() {
    let modules = "<packaging>pom</packaging><modules><module>app</module></modules>";
    let dir = Dir::new(&[
        ("pom.xml", &pom("root", modules)),
        ("app/pom.xml", &pom("app", "")),
        (&format!("app/{APP}"), BROKEN),
        ("data/broken/pom.xml", "<project>"),
        (&format!("data/broken/{APP}"), BROKEN),
    ]);
    for (path, expected) in [
        (".", 2),
        ("app", 1),
        ("app/src", 1),
        ("data", 2),
        ("data/broken/src", 2),
    ] {
        let (code, _, err) = files(&dir, &[path]);
        assert_eq!(code, expected, "{path}: {err}");
    }
}

/// A flat module can list modules of its own.
#[test]
fn flat_modules_with_modules() {
    let list = "<packaging>pom</packaging><modules><module>../group</module><module>../web</module></modules>";
    let group = "<packaging>pom</packaging><modules><module>api</module></modules>";
    let up = |body: &str| {
        let parent = "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version><relativePath>../parent/pom.xml</relativePath></parent>";
        format!("{parent}{body}")
    };
    let (api, web) = (format!("group/api/{APP}"), format!("web/{APP}"));
    let dir = Dir::new(&[
        ("parent/pom.xml", &pom("parent", list)),
        ("group/pom.xml", &pom("group", &up(group))),
        ("group/api/pom.xml", &pom("api", "")),
        ("web/pom.xml", &pom("web", &up(&dependency("api", V1)))),
        (&api, BROKEN),
        (&web, BROKEN),
    ]);
    let both = vec![api.clone(), web.clone()];
    for args in [
        &["parent", "group"][..],
        &["group", "parent"],
        &["group/api", "web"],
        &[&api, &web],
    ] {
        let (code, out, err) = files(&dir, args);
        assert_eq!((code, &out), (1, &both), "{args:?}: {err}");
    }
    let (_, out, err) = files(&dir, &[&api]);
    assert_eq!(out, [api]);
    assert!(
        err.lines().any(|line| line.trim_end().ends_with("/parent")),
        "{err}"
    );
}

/// A POM that lists only some modules of a project beside it is not the project of the others.
#[test]
fn projects_that_are_listed_in_part() {
    let group = "<packaging>pom</packaging><modules><module>a</module><module>b</module></modules>";
    let list = "<packaging>pom</packaging><modules><module>../group/a</module></modules>";
    let (a, b) = (format!("group/a/{APP}"), format!("group/b/{APP}"));
    let dir = Dir::new(&[
        ("group/pom.xml", &pom("group", group)),
        ("group/a/pom.xml", &pom("a", "")),
        ("group/b/pom.xml", &pom("b", "")),
        ("dist/pom.xml", &pom("dist", list)),
        (&a, BROKEN),
        (&b, BROKEN),
    ]);
    let both = vec![a, b];
    for args in [
        &["."][..],
        &["group"],
        &["group", "dist"],
        &[&both[0], &both[1]],
    ] {
        let (code, out, err) = files(&dir, args);
        assert_eq!((code, &out), (1, &both), "{args:?}: {err}");
    }
}

/// Gradle builds `buildSrc` on its own, other directories without settings are part of the build above.
#[test]
fn build_src_is_a_build_of_its_own() {
    let dir = Dir::new(&[
        ("settings.gradle", ""),
        ("buildSrc/build.gradle", ""),
        ("buildSrc/src/main/java/B.java", "class B {\n}\n"),
        ("app/build.gradle", ""),
        ("app/src/main/java/A.java", "class A {\n}\n"),
    ]);
    // There is no Gradle to run
    for (path, root) in [("buildSrc/src", "project/buildSrc"), ("app/src", "project")] {
        let (code, _, err) = files(&dir, &[path]);
        assert_eq!(code, 2, "{path}: {err}");
        let line = err
            .lines()
            .find(|line| line.contains(" belongs to the project "));
        assert!(
            line.is_some_and(|line| line.ends_with(root)),
            "{path}: {err}"
        );
    }
}

/// Test fixtures are not checked in place of the project when it cannot be imported.
#[test]
fn fixtures_do_not_stand_in_for_the_project() {
    let dir = Dir::new(&[
        ("settings.gradle", ""),
        (APP, BROKEN),
        ("src/test/resources/example/pom.xml", &pom("example", "")),
        (
            "src/test/resources/example/src/main/java/E.java",
            "class E {\n}\n",
        ),
    ]);
    for path in ["src", "src/main", APP] {
        let (code, _, err) = files(&dir, &[path]);
        assert_eq!(code, 2, "{path}: {err}");
        assert!(err.contains("was not imported"), "{path}: {err}");
    }
}

/// The build that is imported decides, not the kind of the nearest build file.
#[test]
fn modules_with_several_build_files() {
    let modules =
        "<packaging>pom</packaging><modules><module>app</module><module>lib</module></modules>";
    let app = "package app;\n\nclass App {\n    lib.Lib lib;\n}\n";
    for (file, text) in [
        ("settings.gradle", ""),
        ("java-analyzer.toml", "[maven]\nprofiles = [\"p\"]\n"),
    ] {
        let dir = Dir::maven(&[
            ("pom.xml", &pom("root", modules)),
            ("app/pom.xml", &pom("app", &dependency("lib", V1))),
            (&format!("app/{file}"), text),
            ("lib/pom.xml", &pom("lib", "")),
            (APP.replacen("src", "app/src", 1).as_str(), app),
            (
                "lib/src/main/java/lib/Lib.java",
                "package lib;\n\npublic class Lib {\n}\n",
            ),
        ]);
        for path in ["app", "app/src"] {
            assert_eq!(
                files(&dir, &[path]).0,
                0,
                "{file} {path}: {}",
                files(&dir, &[path]).2
            );
        }
    }
    // Broken settings do not hide which project the module is in
    let dir = Dir::new(&[
        ("java-analyzer.toml", "[maven"),
        ("pom.xml", &pom("root", modules)),
        ("app/pom.xml", &pom("app", "")),
        ("app/src/main/java/A.java", "class A {\n}\n"),
        ("lib/pom.xml", &pom("lib", "")),
    ]);
    for path in ["app", "app/src/main/java/A.java"] {
        let (code, _, err) = files(&dir, &[path]);
        assert_eq!(code, 2, "{path}: {err}");
        assert!(
            err.contains("java-analyzer.toml was not imported"),
            "{path}: {err}"
        );
    }
    let dir = Dir::new(&[
        ("java-analyzer.toml", "[[module]]\nsources = [\"a/gen\"]\n"),
        ("a/pom.xml", &pom("a", "")),
        ("a/gen/G.java", "class G {\n    Missing missing;\n}\n"),
    ]);
    assert_eq!(files(&dir, &["a/gen"]).1, ["a/gen/G.java"]);
}

/// Two modules compile one directory, one of them through a link.
#[cfg(unix)]
#[test]
fn source_roots_can_be_links() {
    let config = "[[module]]\nname = \"m\"\nsources = [\"src\"]\n";
    let dir = Dir::new(&[
        ("a/java-analyzer.toml", config),
        ("a/src/A.java", "class A {\n    Missing missing;\n}\n"),
        ("a/own/O.java", "class O {\n}\n"),
        ("b/java-analyzer.toml", config),
        ("c/java-analyzer.toml", config),
        ("c/gen/C.java", "class C {\n    Missing missing;\n}\n"),
    ]);
    std::os::unix::fs::symlink("../a/src", dir.path("b/src")).unwrap();
    std::os::unix::fs::symlink("gen", dir.path("c/src")).unwrap();
    for args in [
        &["b"][..],
        &["b", "a/own"],
        &["c/gen"],
        &["c/gen/C.java", "a/own/O.java"],
    ] {
        let (code, out, err) = files(&dir, args);
        assert_eq!((code, out.len()), (1, 1), "{args:?}: {err}");
    }
}

/// A file that cannot be read was not checked.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_read_are_not_skipped() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new(&[
        ("java-analyzer.toml", "[[module]]\nsources = [\"src\"]\n"),
        ("src/Ok.java", "class Ok {\n}\n"),
        ("src/Closed.java", "class Closed {\n}\n"),
    ]);
    let closed = dir.path("src/Closed.java");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    // root can read it
    if fs::File::open(&closed).is_err() {
        let (code, _, err) = files(&dir, &["src/Closed.java", "src/Ok.java"]);
        assert_eq!(code, 2, "{err}");
        assert!(err.contains("Closed.java: "), "{err}");
    }
}

/// The search for the project stops at the repository.
#[test]
fn the_project_is_searched_up_to_the_repository() {
    let dir = Dir::new(&[
        ("java-analyzer.toml", "[[module]]\nsources = [\"src\"]\n"),
        ("src/A.java", "class A {\n    Missing missing;\n}\n"),
        ("nested/.git/HEAD", ""),
        ("nested/B.java", "class B {\n    Missing missing;\n}\n"),
    ]);
    assert_eq!(dir.check(&["src/A.java"]).0, 1);
    let (code, _, err) = dir.check(&["nested/B.java"]);
    assert_eq!(code, 2);
    assert!(err.contains("it is in no project"), "{err}");
    let (code, out, _) = dir.check(&["nested"]);
    assert_eq!(code, 1);
    assert!(out.starts_with("nested/B.java:2:"), "{out}");
}

/// What `check` writes to stderr, without the summary at the end.
fn without_summary(err: &str) -> String {
    let lines = err.split_inclusive('\n');
    lines.filter(|line| !line.starts_with("checked ")).collect()
}

/// The severities that `[rules]` sets, and the entries that have no effect.
#[test]
fn rules_set_the_severity() {
    let java = r#"package a;

import java.lang.Override;

class A {
    Missing missing;
    void run(int x) {
        x = x;
    }
    @SuppressWarnings("all")
    void annotated(int x) {
        x = x;
    }
    void commented(int x) {
        //noinspection all
        x = x;
    }
}
"#;
    let module = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";
    let dir = Dir::new(&[
        ("src/a/A.java", java),
        ("src/a/B.java", "package a;\n\nclass B {\n    int x\n}\n"),
    ]);
    let check = |rules: &str| {
        write(&dir.path("java-analyzer.toml"), format!("{module}{rules}"));
        let (code, out, err) = dir.check(&["."]);
        let lines = out.lines().map(|line| {
            let (place, rest) = line.split_once(": ").unwrap();
            let line = place.split(':').nth(1).unwrap();
            format!("{line} {}", rest.split_once(' ').unwrap().0)
        });
        (code, lines.collect::<Vec<_>>(), without_summary(&err))
    };
    let (import, hint) = ("3 warning[unused-import]", "3 error[unused-import]");
    let (missing, syntax) = ("6 error[unresolved-type]", "4 error[syntax-error]");
    let (own, store) = ("8 warning[self-assignment]", "8 warning[unused-assignment]");
    let raised = "8 error[self-assignment]";
    let all: &[&str] = &[missing, own, store, syntax];
    let cases: [(&str, i32, &[&str], &str); 11] = [
        ("", 1, all, ""),
        ("[rules]\n", 1, all, ""),
        // `@SuppressWarnings` and `//noinspection` still excuse a place
        (
            "self-assignment = 'error'",
            1,
            &[missing, raised, store, syntax],
            "",
        ),
        ("self-assignment = 'off'", 1, &[missing, store, syntax], ""),
        ("self-assignment = 'warning'", 1, all, ""),
        // Hints are printed once they are raised
        (
            "unused-import = 'warning'",
            1,
            &[import, missing, own, store, syntax],
            "",
        ),
        (
            "unused-import = 'error'",
            1,
            &[hint, missing, own, store, syntax],
            "",
        ),
        // The other entries still apply
        (
            "self-asignment = 'error'\nunused-assignment = 'off'",
            2,
            &[missing, own, syntax],
            "unknown code `self-asignment` in [rules]",
        ),
        (
            "unresolved-type = 'off'\nsyntax-error = 'warning'\nunused-assignment = 'off'",
            2,
            &[missing, own, syntax],
            "`unresolved-type` in [rules] is always an error and cannot be changed",
        ),
        (
            "self-assignment = 'warn'\nunused-assignment = 'off'",
            2,
            &[missing, own, syntax],
            "unknown value `warn` for `self-assignment` in [rules], expected error, warning or off",
        ),
        (
            "self-assignment = false",
            2,
            all,
            "unknown value `false` for `self-assignment` in [rules]",
        ),
    ];
    for (rules, code, lines, problem) in cases {
        let header = if rules.contains('=') { "[rules]\n" } else { "" };
        let (actual, printed, err) = check(&format!("{header}{rules}"));
        assert_eq!(
            (actual, printed.as_slice()),
            (
                code,
                lines
                    .iter()
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            ),
            "{rules}: {err}"
        );
        assert!(err.contains(problem), "{rules}: {err}");
        assert_eq!(err.is_empty(), problem.is_empty(), "{rules}: {err}");
        assert_eq!(
            err.contains("java-analyzer.toml: "),
            !problem.is_empty(),
            "{err}"
        );
        if rules.contains("syntax-error") {
            assert!(
                err.contains("`syntax-error` in [rules] is always an error"),
                "{err}"
            );
        }
    }

    // Not a table: the rest of the file still applies
    for rules in ["[[rules]]\nself-assignment = 'error'\n", "rules = false\n"] {
        write(&dir.path("java-analyzer.toml"), format!("{rules}{module}"));
        let (code, out, err) = dir.check(&["."]);
        assert_eq!((code, out.lines().count()), (2, all.len()), "{err}");
        assert!(err.contains("rules has to be a table"), "{err}");
    }

    // Both ways to compute the diagnostics follow the rules
    check("[rules]\nself-assignment = 'error'\nunused-assignment = 'off'\n");
    let mut stats = dir.command();
    stats
        .args(["analysis-stats", "."])
        .env("JA_DIAG_VERIFY", "1");
    let out = String::from_utf8(stats.output().unwrap().stdout).unwrap();
    assert!(out.contains("Diagnostics check: 0 files differ"), "{out}");

    // Only warnings are left: a rule that is an error fails the check
    fs::remove_file(dir.path("src/a/B.java")).unwrap();
    write(
        &dir.path("src/a/A.java"),
        java.replace("    Missing missing;\n", ""),
    );
    assert_eq!(check("").0, 0);
    assert_eq!(check("[rules]\nself-assignment = 'error'\n").0, 1);
    assert_eq!(check("[rules]\nself-asignment = 'error'\n").0, 2);
}

/// Each project has its own `[rules]`, for all of its modules.
#[test]
fn projects_follow_their_own_rules() {
    let java = |package: &str| {
        format!("package {package};\n\nclass A {{\n    void run(int x) {{\n        x = x;\n    }}\n}}\n")
    };
    let modules =
        "<packaging>pom</packaging><modules><module>app</module><module>lib</module></modules>";
    let dir = Dir::new(&[
        ("one/pom.xml", &pom("one", modules)),
        ("one/app/pom.xml", &pom("app", "")),
        ("one/app/src/main/java/app/A.java", &java("app")),
        ("one/lib/pom.xml", &pom("lib", "")),
        ("one/lib/src/main/java/lib/A.java", &java("lib")),
        // The file of a module is not read
        (
            "one/lib/java-analyzer.toml",
            "[rules]\nself-assignment = 'off'\nmodule-typo = 'off'\n",
        ),
        ("two/pom.xml", &pom("two", "")),
        ("two/src/main/java/two/A.java", &java("two")),
    ]);
    write(
        &dir.path("one/java-analyzer.toml"),
        "[rules]\nself-assignment = 'error'\nunused-assignment = 'off'\n",
    );
    write(
        &dir.path("two/java-analyzer.toml"),
        "[rules]\nself-assignment = 'off'\ntypo = 'off'\n",
    );
    let check = |args: &[&str]| {
        let (code, out, err) = dir.check(args);
        let lines = out.lines().map(|line| {
            let (file, rest) = line.split_once(':').unwrap();
            format!(
                "{} {}",
                file.split('/').rev().nth(1).unwrap(),
                rest.split(' ').nth(1).unwrap()
            )
        });
        (code, lines.collect::<Vec<_>>(), err)
    };
    let (app, lib) = ("app error[self-assignment]", "lib error[self-assignment]");
    let two = "two warning[unused-assignment]";
    for (args, code, lines) in [
        (&["one"][..], 1, &[app, lib][..]),
        (&["two"], 2, &[two]),
        (&["one", "two"], 2, &[app, lib, two]),
        (&["."], 2, &[app, lib, two]),
        (&["one/lib/src/main/java/lib/A.java"], 1, &[lib]),
        (&["two/src/main/java/two/A.java"], 2, &[two]),
    ] {
        let (actual, printed, err) = check(args);
        assert_eq!(
            (
                actual,
                printed
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice()
            ),
            (code, lines),
            "{args:?}: {err}"
        );
        assert_eq!(
            err.matches("`typo`").count(),
            usize::from(code == 2),
            "{args:?}: {err}"
        );
        assert!(!err.contains("module-typo"), "{err}");
    }
}

/// A module that is also found as a project of its own follows the project that lists it.
#[test]
fn modules_follow_the_project_that_lists_them() {
    let java = "class A {\n    void run(int x) {\n        x = x;\n    }\n}\n";
    let list = |modules: &str| format!("<packaging>pom</packaging>{modules}");
    let flat = "<modules><module>../lib</module></modules>";
    let nested = "<modules><module>inner</module></modules>";
    let profile = "<profiles><profile><id>p</id><activation><jdk>1.8</jdk></activation><modules><module>lib</module></modules></profile></profiles>";
    for (parent, body) in [("parent/", flat), ("", profile)] {
        let dir = Dir::new(&[
            ("lib/pom.xml", &pom("lib", &list(nested))),
            ("lib/inner/pom.xml", &pom("inner", "")),
            ("lib/inner/src/main/java/A.java", java),
            // The file of a module is not read
            (
                "lib/java-analyzer.toml",
                "[rules]\nself-assignment = 'off'\ntypo = 'off'\n",
            ),
        ]);
        write(
            &dir.path(&format!("{parent}pom.xml")),
            pom("parent", &list(body)),
        );
        write(
            &dir.path(&format!("{parent}java-analyzer.toml")),
            "[rules]\nself-assignment = 'error'\nunused-assignment = 'off'\n",
        );
        let (code, out, err) = dir.check(&["."]);
        assert_eq!((code, without_summary(&err)), (1, String::new()), "{out}");
        assert!(
            out.starts_with("lib/inner/src/main/java/A.java:3:9: error[self-assignment]"),
            "{out}"
        );
        assert_eq!(out.lines().count(), 1, "{out}");
    }
}

/// Only the modules that the outer project imports too follow it.
#[test]
fn modules_that_only_the_inner_project_imports_follow_it() {
    let java = "class A {\n    void run(int x) {\n        x = x;\n    }\n}\n";
    let list = |modules: &str| format!("<packaging>pom</packaging>{modules}");
    let profile = "<profiles><profile><id>testing</id><modules><module>app</module></modules></profile></profiles>";
    let dir = Dir::new(&[
        (
            "parent/pom.xml",
            &pom(
                "parent",
                &list("<modules><module>core</module><module>../lib</module></modules>"),
            ),
        ),
        ("parent/core/pom.xml", &pom("core", "")),
        ("parent/core/src/main/java/A.java", java),
        ("lib/pom.xml", &pom("lib", &list(profile))),
        ("lib/.mvn/maven.config", "-Ptesting\n"),
        ("lib/app/pom.xml", &pom("app", "")),
        ("lib/app/src/main/java/A.java", java),
        (
            "lib/java-analyzer.toml",
            "[rules]\nself-assignment = 'error'\nunused-assignment = 'off'\nraw-typ = 'error'\n",
        ),
    ]);
    for args in [&["."][..], &["parent", "lib/app"], &["lib/app", "parent"]] {
        let (code, out, err) = dir.check(args);
        assert_eq!(code, 2, "{args:?}: {out}");
        assert!(err.contains("unknown code `raw-typ`"), "{args:?}: {err}");
        let lines: Vec<&str> = out
            .lines()
            .map(|line| line.split_once(']').unwrap().0)
            .collect();
        let expected = [
            "lib/app/src/main/java/A.java:3:9: error[self-assignment",
            "parent/core/src/main/java/A.java:3:9: warning[self-assignment",
            "parent/core/src/main/java/A.java:3:13: warning[unused-assignment",
        ];
        assert_eq!(lines, expected, "{args:?}");
    }
}

/// The result of checking both, which does not depend on the order.
fn in_any_order(dir: &Dir, one: &str, two: &str) -> (i32, String, String) {
    let result = dir.check(&[one, two]);
    let order = |text: &str| {
        let text = text.replace("a/../", "").replace("b/../", "");
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    let other = dir.check(&[two, one]);
    assert_eq!(
        (result.0, order(&result.1), order(&result.2)),
        (other.0, order(&other.1), order(&other.2))
    );
    result
}

const SELF_ASSIGNMENT: &str = "class A {\n    void run(int x) {\n        x = x;\n    }\n}\n";
const STRICT: &str = "[rules]\nself-assignment = 'error'\nunused-assignment = 'off'\n";

/// Files that several projects compile have the highest severity that one of them gives.
#[test]
fn shared_sources_follow_the_strictest_project() {
    let shared = "[[module]]\nname = 'app'\nsources = ['../common', 'src']\n";
    let dir = Dir::new(&[
        ("a/java-analyzer.toml", shared),
        ("b/java-analyzer.toml", &format!("{shared}{STRICT}")),
        ("common/A.java", SELF_ASSIGNMENT),
        ("a/src/Own.java", &SELF_ASSIGNMENT.replace('A', "Own")),
    ]);
    let (code, out, err) = in_any_order(&dir, "a", "b");
    assert_eq!((code, without_summary(&err)), (1, String::new()), "{out}");
    assert!(
        out.contains("common/A.java:3:9: error[self-assignment]"),
        "{out}"
    );
    // Not off in the other project
    assert!(
        out.contains("common/A.java:3:13: warning[unused-assignment]"),
        "{out}"
    );
    assert!(
        out.contains("a/src/Own.java:3:9: warning[self-assignment]"),
        "{out}"
    );
}

/// The file of each project is checked, also when they have the same module.
#[test]
fn projects_with_the_same_module_are_all_checked() {
    let dir = Dir::new(&[("common/A.java", SELF_ASSIGNMENT)]);
    let root = dir.path("common").display().to_string().replace('\\', "/");
    let module = format!("[[module]]\nname = 'app'\nroot = '{root}'\nsources = ['.']\n");
    write(&dir.path("a/java-analyzer.toml"), &module);
    write(
        &dir.path("b/java-analyzer.toml"),
        format!("{module}{STRICT}mispelled = 'error'\n"),
    );
    let (code, out, err) = in_any_order(&dir, "a", "b");
    assert_eq!(code, 2, "{out}");
    assert!(err.contains("unknown code `mispelled`"), "{err}");
    assert!(
        out.contains("common/A.java:3:9: error[self-assignment]"),
        "{out}"
    );
}

/// A module in the directory of another project, with other sources or with some of the same.
#[test]
fn borrowed_directories_follow_their_own_project() {
    for source in ["generated", "src/main/java"] {
        let borrowed =
            format!("[[module]]\nname = 'user'\nroot = '../home'\nsources = ['{source}']\n");
        let dir = Dir::new(&[
            ("home/pom.xml", &pom("home", "")),
            (
                "home/java-analyzer.toml",
                "[rules]\nself-assignment = 'error'\nraw-typ = 'error'\n",
            ),
            ("home/src/main/java/A.java", SELF_ASSIGNMENT),
            ("home/src/test/java/Test.java", "class Test {\n}\n"),
            ("home/generated/G.java", "class G {\n}\n"),
            (
                "user/java-analyzer.toml",
                &format!("{borrowed}[rules]\nmispelled = 'off'\n"),
            ),
        ]);
        let (code, out, err) = in_any_order(&dir, "home", "user");
        assert_eq!(code, 2, "{source}: {out}");
        assert!(err.contains("unknown code `raw-typ`"), "{source}: {err}");
        assert!(err.contains("unknown code `mispelled`"), "{source}: {err}");
        assert!(
            out.contains("home/src/main/java/A.java:3:9: error[self-assignment]"),
            "{source}: {out}"
        );
    }
}

/// A file with just `[rules]` in the root does not end the search for the projects below it that its POM does
/// not list. With other settings it does.
#[test]
fn rules_do_not_hide_separate_projects() {
    let dir = Dir::new(&[
        ("pom.xml", &pom("root", "")),
        (APP, BROKEN),
        ("tools/pom.xml", &pom("tools", "")),
        (
            "tools/src/main/java/tools/Tool.java",
            "package tools;\n\nclass Tool {\n    Gone gone;\n}\n",
        ),
    ]);
    let rules = "[rules]\nself-assignment = 'error'\n";
    for (config, both) in [
        (None, true),
        (Some(rules.to_owned()), true),
        (
            Some(format!("[maven]\nlocal_repository = '../m2'\n{rules}")),
            false,
        ),
    ] {
        if let Some(config) = &config {
            write(&dir.path("java-analyzer.toml"), config);
        }
        for args in [&["."][..], &["tools/src/main/java/tools/Tool.java"]] {
            let (code, out, err) = dir.check(args);
            assert_eq!(
                out.contains("Tool.java:4:5: error"),
                both || args != ["."],
                "{config:?}: {out}{err}"
            );
            assert_eq!(
                out.contains(APP_ERROR),
                args == ["."],
                "{config:?}: {out}{err}"
            );
            assert_eq!(code, 1, "{config:?}: {err}");
        }
    }
}

/// The summary counts the files of the given paths, and the files of the modules that were not
/// checked are the denominator.
#[test]
fn the_summary_counts_the_files_and_the_left_out_modules() {
    let app = "[[module]]\nname = \"app\"\nsources = [\"src/main/java\"]\ndependencies = []\n";
    let lib = "[[module]]\nname = \"lib\"\nsources = [\"lib\"]\nclasspath = [\"none.jar\"]\n";
    let dir = Dir::new(&[
        ("java-analyzer.toml", &format!("{app}\n{lib}")),
        ("src/main/java/app/Broken.java", BROKEN),
        (
            "src/main/java/app/Warn.java",
            "class Warn {\n    void run(int x) {\n        x = x;\n    }\n}\n",
        ),
        ("lib/Lib.java", "package lib;\n\nclass Lib {\n}\n"),
        ("none.jar", "PK"),
    ]);
    let (code, out, err) = dir.check(&["."]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(out.lines().count(), 3, "{out}");
    assert!(err.contains("module lib ("), "{err}");
    assert!(
        err.ends_with("checked 2 of 3 files: 1 errors, 2 warnings\n"),
        "{err}"
    );

    // A path inside the project counts only its own files
    let (code, out, err) = dir.check(&["src"]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(out.lines().count(), 3, "{out}");
    assert!(
        err.ends_with("checked 2 files: 1 errors, 2 warnings\n"),
        "{err}"
    );
}

/// An import that takes a while prints a notice on stderr once: a fake `mvn` that is slower than
/// the two seconds the notice waits for.
#[cfg(unix)]
#[test]
fn a_long_import_prints_a_notice_once() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::maven(&[
        (APP, BROKEN),
        ("pom.xml", &pom("app", &dependency("lib", V1))),
    ]);
    let bin = dir.0.join("bin");
    write(&bin.join("mvn"), "#!/bin/sh\nsleep 3\nexit 1\n");
    std::fs::set_permissions(bin.join("mvn"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = dir.command();
    // The real PATH comes after `bin`: the fake `mvn` is found first, `sleep` still is
    let real = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::split_paths(&real);
    let path = std::iter::once(bin).chain(path).collect::<Vec<_>>();
    command.env("PATH", std::env::join_paths(path).unwrap());
    let output = command.arg("check").arg(".").output().unwrap();
    let err = String::from_utf8(output.stderr).unwrap().replace('\\', "/");
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert_eq!(
        err.lines()
            .filter(|line| line.contains("importing the project"))
            .count(),
        1,
        "{err}"
    );
    assert!(err.contains("module app ("), "{err}");
    assert!(!err.contains("checked "), "{err}");
}

/// Without locale variables the output is English; a `zh` locale turns it Chinese.
#[test]
fn without_locale_variables_the_output_is_english() {
    let dir = Dir::new(&[]);
    let stderr = |lang: Option<&str>| {
        let mut command = dir.command();
        for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            command.env_remove(name);
        }
        if let Some(lang) = lang {
            command.env("LANG", lang);
        }
        let output = command.arg("check").output().unwrap();
        String::from_utf8(output.stderr).unwrap()
    };
    let none = stderr(None);
    assert!(none.contains("check needs at least one project"), "{none}");
    let english = stderr(Some("en_US.UTF-8"));
    assert!(
        english.contains("check needs at least one project"),
        "{english}"
    );
    assert!(stderr(Some("zh_CN.UTF-8")).contains("至少一个工程"));
}

/// Only a terminal gets the source: everything else on stdout and stderr stays as it is in a pipe.
#[cfg(unix)]
#[test]
fn a_terminal_shows_the_source() {
    let wide =
        "class Wide {\n\t/* 中文 */ Missing one;\n\tString s = \"\u{1b}[31m😀\"; Missing two;\n}\n";
    let dir = Dir::new(&[
        (
            "src/main/java/End.java",
            "class End {\r\n    int b = 1  \r\n}",
        ),
        (
            "src/main/java/Lines.java",
            "class Lines {\r\n    int a = \"中\"  \r\n        + \"b\";\r\n}\r\n",
        ),
        (
            "src/main/java/Marked.java",
            "\u{feff}class Marked { Missing missing; }",
        ),
        ("src/main/java/Wide.java", wide),
    ]);
    let (code, piped, err) = dir.check(&["."]);

    let (terminal_code, shown, terminal_err) = in_terminal(dir.command());
    assert_eq!((terminal_code, terminal_err), (code, err));
    let lines: Vec<&str> = shown.lines().collect();
    let firsts: String = lines
        .chunks(3)
        .map(|lines| format!("{}\n", lines[0]))
        .collect();
    assert_eq!(firsts, piped);
    let snippets: Vec<String> = lines.chunks(3).map(|lines| lines[1..].join("\n")).collect();
    let expected = [
        // At the end of the line, spaces after it are not shown
        "2 |     int b = 1\n  |              ^",
        // The first line of a range over two lines
        "2 |     int a = \"中\"\n  |             ^^^^",
        "1 | class Marked { Missing missing; }\n  | ^",
        "1 | class Marked { Missing missing; }\n  |                ^^^^^^^",
        "2 | \t/* 中文 */ Missing one;\n  | \t           ^^^^^^^",
        "3 | \tString s = \"�[31m😀\"; Missing two;\n  | \t                      ^^^^^^^",
    ];
    assert_eq!(snippets, expected);

    // The decoder removes the byte order mark when the encoding of the project is another one
    let utf16 = "<properties><project.build.sourceEncoding>UTF-16</project.build.sourceEncoding></properties>";
    let other = Dir::maven(&[
        ("pom.xml", &pom("app", utf16)),
        (
            "src/main/java/Other.java",
            "\u{feff}/*中*/ class Other { Missing f; }\n",
        ),
    ]);
    let (code, shown, _) = in_terminal(other.command());
    assert_eq!(code, 1, "{shown}");
    let snippet = "\n1 | /*中*/ class Other { Missing f; }\n  |                      ^^^^^^^\n";
    assert!(shown.ends_with(snippet), "{shown}");
}

/// Exit code, output in a terminal and stderr of `check .`.
#[cfg(unix)]
fn in_terminal(mut command: Command) -> (i32, String, String) {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::ptr::null_mut;
    let (mut master, mut terminal) = (0, 0);
    // SAFETY: both file descriptors are written before they are read, and owned once below
    let (mut master, terminal) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut terminal,
                null_mut(),
                null_mut(),
                null_mut()
            ),
            0
        );
        // Programs that other tests start must not keep the terminal open
        libc::fcntl(terminal, libc::F_SETFD, libc::FD_CLOEXEC);
        (
            fs::File::from_raw_fd(master),
            OwnedFd::from_raw_fd(terminal),
        )
    };
    command.args(["check", "."]).stdout(terminal);
    let child = command.stderr(Stdio::piped()).spawn().unwrap();
    // The last copy of the terminal in this process, reading ends when the child exits
    drop(command);
    let mut shown = Vec::new();
    // Linux reports the end as an error
    let _ = master.read_to_end(&mut shown);
    let output = child.wait_with_output().unwrap();
    let shown = String::from_utf8(shown).unwrap().replace("\r\n", "\n");
    let err = String::from_utf8(output.stderr).unwrap();
    (output.status.code().unwrap(), shown, err)
}
