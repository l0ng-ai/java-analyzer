//! `java-analyzer format` as a commit hook runs it: exit codes, output and what happens to the files.

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, SystemTime},
};

const UGLY: &str = "class A {\n  int x=1;\n}\n";
const PRETTY: &str = "class A {\n    int x = 1;\n}\n";

struct Dir(PathBuf);

impl Dir {
    fn new(files: &[(&str, &[u8])]) -> Dir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = Dir(std::env::temp_dir().join(format!(
            "java-analyzer-format-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )));
        // The search for .editorconfig ends here
        fs::create_dir_all(dir.0.join(".git")).unwrap();
        for (name, bytes) in files {
            let path = dir.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        dir
    }

    fn read(&self, name: &str) -> Vec<u8> {
        fs::read(self.0.join(name)).unwrap()
    }

    fn text(&self, name: &str) -> String {
        String::from_utf8(self.read(name)).unwrap()
    }

    /// Exit code, stdout and stderr of `java-analyzer <args>` run in the directory.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_java-analyzer"))
            .args(args)
            .current_dir(&self.0)
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn check_lists_files_and_writes_nothing() {
    let dir = Dir::new(&[
        ("Ugly.java", UGLY.as_bytes()),
        ("Pretty.java", PRETTY.as_bytes()),
    ]);
    let check = ["format", "--check", "Ugly.java", "Pretty.java"];
    assert_eq!(dir.run(&check), (1, "Ugly.java\n".into(), String::new()));
    assert_eq!(dir.text("Ugly.java"), UGLY);

    let write = ["format", "Ugly.java", "Pretty.java"];
    assert_eq!(dir.run(&write), (0, String::new(), String::new()));
    assert_eq!(dir.text("Ugly.java"), PRETTY);
    assert_eq!(dir.run(&check), (0, String::new(), String::new()));
}

#[test]
fn formatted_file_is_not_rewritten() {
    let dir = Dir::new(&[("A.java", PRETTY.as_bytes())]);
    let path = dir.0.join("A.java");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(old).unwrap();
    drop(file);
    assert_eq!(dir.run(&["format", "A.java"]).0, 0);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), old);
}

#[test]
fn failures_do_not_hide_other_files() {
    let broken = "class B {\n  int x=;\n}\n";
    // As in javac, a byte order mark is a syntax error
    let bom = format!("\u{feff}{UGLY}");
    let not_utf8 = b"class C {\n  // \xd6\xd0\n}\n";
    let dir = Dir::new(&[
        ("Broken.java", broken.as_bytes()),
        ("Bom.java", bom.as_bytes()),
        ("Gbk.java", not_utf8),
        ("Ugly.java", UGLY.as_bytes()),
    ]);
    let files = [
        "Broken.java",
        "Bom.java",
        "Gbk.java",
        "Missing.java",
        "Ugly.java",
    ];

    let (code, stdout, stderr) = dir.run(&[&["format", "--check"][..], &files].concat());
    assert_eq!((code, stdout.as_str()), (2, "Ugly.java\n"));
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 4, "{stderr}");
    assert!(lines[..3].concat().is_ascii(), "{stderr}");
    assert!(lines[0].starts_with("Broken.java:2:"), "{stderr}");
    assert!(lines[1].starts_with("Bom.java:1:1: "), "{stderr}");
    assert!(lines[2].starts_with("Gbk.java: "), "{stderr}");
    assert!(lines[3].starts_with("Missing.java: "), "{stderr}");
    assert_eq!(dir.text("Ugly.java"), UGLY);

    assert_eq!(dir.run(&[&["format"][..], &files].concat()).0, 2);
    assert_eq!(dir.text("Ugly.java"), PRETTY);
    assert_eq!(dir.text("Broken.java"), broken);
    assert_eq!(dir.text("Bom.java"), bom);
    assert_eq!(dir.read("Gbk.java"), not_utf8);
}

#[test]
fn bad_arguments_exit_with_2() {
    let dir = Dir::new(&[("A.java", UGLY.as_bytes())]);
    for args in [
        &["format"][..],
        &["format", "--check"],
        &["format", "--chekc", "A.java"],
        &["format", "."],
    ] {
        let (code, stdout, stderr) = dir.run(args);
        assert_eq!((code, stdout.as_str()), (2, ""), "{args:?}");
        assert!(!stderr.is_empty(), "{args:?}");
    }
    assert_eq!(dir.text("A.java"), UGLY);
}

#[test]
fn line_endings_permissions_and_other_text_are_kept() {
    let ugly = "class A {\r\n  String s=\"中文 𝄞\"; // 註解\r\n}\r\n";
    let dir = Dir::new(&[("A.java", ugly.as_bytes())]);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.0.join("A.java");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
        move || fs::metadata(&path).unwrap().permissions().mode() & 0o777
    };
    assert_eq!(dir.run(&["format", "A.java"]).0, 0);
    assert_eq!(
        dir.text("A.java"),
        "class A {\r\n    String s = \"中文 𝄞\"; // 註解\r\n}\r\n"
    );
    #[cfg(unix)]
    assert_eq!(mode(), 0o750);
}

#[cfg(unix)]
#[test]
fn failed_write_keeps_the_file() {
    let depth = 20;
    let ugly = format!(
        "class A {{\n{}{}}}\n",
        "{\n".repeat(depth),
        "}\n".repeat(depth)
    );
    let dir = Dir::new(&[("A.java", ugly.as_bytes())]);
    // The formatted file is over the size limit of 512 or 1024 bytes, the original is not
    let output = Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 1; exec \"$0\" format A.java"])
        .arg(env!("CARGO_BIN_EXE_java-analyzer"))
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(dir.text("A.java"), ugly);
    // No temporary file is left behind
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn symlink_target_is_written_and_read_only_file_is_kept() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = Dir::new(&[
        ("real/A.java", UGLY.as_bytes()),
        ("B.java", UGLY.as_bytes()),
    ]);
    symlink("real/A.java", dir.0.join("Link.java")).unwrap();
    fs::set_permissions(dir.0.join("B.java"), fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(dir.run(&["format", "Link.java", "B.java"]).0, 2);
    assert!(dir.0.join("Link.java").is_symlink());
    assert_eq!(dir.text("real/A.java"), PRETTY);
    assert_eq!(dir.text("B.java"), UGLY);
}

#[cfg(unix)]
#[test]
fn existing_temporary_file_is_kept() {
    let dir = Dir::new(&[("A.java", UGLY.as_bytes())]);
    let output = Command::new("sh")
        .args([
            "-c",
            "echo mine > .java-analyzer-$$.tmp; exec \"$0\" format A.java",
        ])
        .arg(env!("CARGO_BIN_EXE_java-analyzer"))
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(dir.text("A.java"), UGLY);
    // .git, A.java and the file that was there before
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 3);
}

#[cfg(target_os = "linux")]
#[test]
fn file_name_that_is_not_unicode_is_formatted() {
    use std::os::unix::ffi::OsStrExt;
    // The second name is what the first one looks like when printed
    let dir = Dir::new(&[("Bad\u{fffd}.java", UGLY.as_bytes())]);
    let name = std::ffi::OsStr::from_bytes(b"Bad\xff.java");
    fs::write(dir.0.join(name), UGLY).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_java-analyzer"))
        .arg("format")
        .arg(name)
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(fs::read_to_string(dir.0.join(name)).unwrap(), PRETTY);
    assert_eq!(dir.text("Bad\u{fffd}.java"), UGLY);
}

#[test]
fn editorconfig_files_above_each_file_apply() {
    let dir = Dir::new(&[
        (".editorconfig", b"[*]\nindent_size = 2\n"),
        ("two/A.java", UGLY.as_bytes()),
        ("tabs/.editorconfig", b"[*.java]\nindent_style = tab\n"),
        ("tabs/deep/A.java", UGLY.as_bytes()),
        ("own/.editorconfig", b"root = true\n"),
        ("own/A.java", UGLY.as_bytes()),
        // Another repository inside this one
        ("nested/.git/HEAD", b""),
        ("nested/A.java", UGLY.as_bytes()),
    ]);
    // `..` must not make the directory it leaves count as a parent
    let args = [
        "format",
        "tabs/../two/A.java",
        "tabs/deep/A.java",
        "own/A.java",
        "nested/A.java",
    ];
    assert_eq!(dir.run(&args), (0, String::new(), String::new()));
    let indented = |indent: &str| format!("class A {{\n{indent}int x = 1;\n}}\n");
    assert_eq!(dir.text("two/A.java"), indented("  "));
    assert_eq!(dir.text("tabs/deep/A.java"), indented("\t"));
    assert_eq!(dir.text("own/A.java"), PRETTY);
    assert_eq!(dir.text("nested/A.java"), PRETTY);
}

#[test]
fn help_names_the_style() {
    let (code, help, _) = Dir::new(&[]).run(&["--help"]);
    assert_eq!(code, 0);
    for text in [
        "format [--check] <file>...",
        ".editorconfig",
        "4 spaces",
        "google-java-format",
    ] {
        assert!(help.contains(text), "{text}");
    }
}

#[test]
fn subcommands_print_their_own_help() {
    let dir = Dir::new(&[]);
    let (_, all, _) = dir.run(&["--help"]);
    let commands = [
        "lsp",
        "dap",
        "format",
        "check",
        "parse",
        "analysis-stats",
        "classpath",
        "decompile",
    ];
    for command in commands {
        for args in [&[command, "--help"][..], &[command, "x", "-h"]] {
            let (code, help, errors) = dir.run(args);
            assert_eq!((code, errors.as_str()), (0, ""), "{args:?}");
            let help = help.strip_prefix("Usage:\n").expect("no heading");
            assert!(all.contains(help), "{help}");
            assert_eq!(help.matches("  java-analyzer ").count(), 1, "{help}");
            assert!(help.contains(command), "{help}");
        }
    }
}

// 1 表示代码有问题：CI 里写错子命令不能看起来像检查出了错误
#[test]
fn unknown_subcommand_exits_with_2() {
    let dir = Dir::new(&[]);
    for args in [&["chekc", "."][..], &["chekc", "--help"]] {
        let (code, out, errors) = dir.run(args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}");
        assert!(errors.contains("Unknown subcommand `chekc`"), "{errors}");
    }
}
