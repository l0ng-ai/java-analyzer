//! 增量计算的失效范围：编辑之后哪些查询会重新执行。
//!
//! 打字时最常见的是在方法体里编辑。这里锁住的约定：方法体内的编辑只让这个体重新推断，
//! 同一文件的其它体（哪怕位置挪动了）、别的文件的推断和诊断都直接复用。

use std::sync::Arc;

use base_db::{salsa::Setter, SourceFile, SourceRootKind};
use ide_db::{record_executions, QueryExecutions, RootDatabase};
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use test_fixture::{fixture, split_fixture, Fixture, MINICORE};

use crate::{highlight, AnalysisHost, Change, FileChange, FileId, FileKind, WindowScope};

const MAIN: &str = r#"
//- /p/Main.java
package p;

public class Main {
    public static final int LIMIT = 10;

    int first(int a) {
        int x = a + 1;
        return x;
    }

    int second() {
        String s = "abc";
        return s.length() + missing;
    }

    int third() {
        return first(LIMIT);
    }
}
//- /p/Other.java
package p;

class Other {
    int use(Main m) {
        if (Main.LIMIT > 5) {
            return m.third();
        }
        return 0;
    }
}
"#;

fn source(fx: &Fixture, path: &str) -> SourceFile {
    fx.file_by_path(path).source
}

/// 把 `file` 里第一处 `from` 换成 `to`。
fn replace(db: &mut RootDatabase, file: SourceFile, from: &str, to: &str) {
    let text = file.text(db).to_string();
    assert!(text.contains(from), "文件里没有 {from:?}");
    let new: Arc<str> = Arc::from(text.replacen(from, to, 1));
    hir::edit_text(db, file, new, base_db::salsa::Durability::LOW);
}

#[test]
fn escaped_reference_index_tracks_file_edits() {
    let mut fx = fixture(
        r#"
//- /p/Counter.java
package p;
class Counter { int value; int other; }
//- /p/Use.java
package p;
class Use { int get(Counter c) { return c.value; } }
"#,
    );
    let counter = source(&fx, "/p/Counter.java");
    let use_file = source(&fx, "/p/Use.java");
    let raw = |db: &RootDatabase| {
        let offset = counter.text(db).find("value;").unwrap();
        let (_, def) =
            crate::navigation::definition_at(db, counter, syntax::TextSize::from(offset as u32))
                .unwrap();
        let text = use_file.text(db);
        ide_db::search::find_references(db, crate::WindowScope::All, &def)
            .into_iter()
            .map(|reference| text[reference.range].to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(raw(&fx.db), ["value"]);
    replace(&mut fx.db, use_file, "c.value", r"c.\u0076alue");
    assert_eq!(raw(&fx.db), [r"\u0076alue"]);
    replace(&mut fx.db, use_file, r"c.\u0076alue", r"c.\u006fther");
    assert!(raw(&fx.db).is_empty());
    replace(&mut fx.db, use_file, r"c.\u006fther", "c.value");
    assert_eq!(raw(&fx.db), ["value"]);
}

fn diagnostics_of(db: &RootDatabase, file: SourceFile) -> (Vec<String>, QueryExecutions) {
    let (diags, executions) = record_executions(db, || {
        ide_diagnostics::diagnostics(db, file, &DiagnosticsConfig::default())
    });
    let text = file.text(db);
    let rendered = diags
        .iter()
        .filter(|d| d.code != DiagnosticCode::UnusedImport)
        .map(|d| format!("{:?} {}", d.code, &text[d.range]))
        .collect();
    (rendered, executions)
}

/// 窗口的范围：内容一样的共用一个，变了沿用原来的，空出来的给后来的窗口。改范围不让推断和诊断
/// 重新执行。
#[test]
fn window_scopes_are_reused_and_do_not_invalidate() {
    let fx = fixture(MAIN);
    let main = source(&fx, "/p/Main.java");
    let mut host = AnalysisHost::new();
    host.db = fx.db;
    let window = |window: u64, modules: &[u32]| {
        let project = base_db::WindowProject {
            modules: modules.iter().copied().map(base_db::ModuleId).collect(),
            ..Default::default()
        };
        (window, Arc::new(project), base_db::WindowFiles::default())
    };
    host.set_windows(vec![window(1, &[0]), window(2, &[0]), window(3, &[1])]);
    let shared = host.window_scope(1);
    let third = host.window_scope(3);
    assert_eq!(host.window_scope(2), shared);
    assert_ne!(third, shared);
    let (before, _) = diagnostics_of(&host.db, main);

    host.set_windows(vec![window(1, &[0, 1]), window(2, &[0]), window(3, &[2])]);
    assert_eq!(host.window_scope(2), shared);
    assert_eq!(host.window_scope(3), third);
    let first = host.window_scope(1);
    assert!(first != shared && first != third);
    let (after, executions) = diagnostics_of(&host.db, main);
    assert_eq!(after, before);
    for query in ["infer_tracked", "body_basic", "body_full"] {
        assert_eq!(executions.count(query), 0, "{executions:?}");
    }

    host.set_windows(vec![window(1, &[0, 1]), window(2, &[0])]);
    assert_eq!(host.window_scope(3), crate::WindowScope::Nothing);
    host.set_windows(vec![window(1, &[0, 1]), window(2, &[0]), window(4, &[3])]);
    assert_eq!(host.window_scope(4), third);
}

/// 预热时对全部文件算条目树，不经过 `parse` 查询：语法树用完即丢，不会留到下一个 revision。
/// 编辑时宿主已经解析过（[`hir::edit_text`]）：方法体内的编辑不重建条目树，声明变了才重建，都不再解析。
#[test]
fn item_trees_of_cold_files_keep_no_syntax_trees() {
    let mut fx = fixture(MAIN);
    let main = source(&fx, "/p/Main.java");
    let other = source(&fx, "/p/Other.java");
    let (_, executions) = record_executions(&fx.db, || {
        for file in [main, other] {
            hir::item_tree(&fx.db, file);
        }
    });
    assert_eq!(executions.count("item_tree_and_map"), 2, "{executions:?}");
    assert_eq!(executions.count("parse"), 0, "{executions:?}");

    base_db::parse(&fx.db, main);
    replace(&mut fx.db, main, "a + 1", "a + 2");
    let (_, executions) = record_executions(&fx.db, || hir::item_tree(&fx.db, main));
    assert_eq!(executions.count("item_tree_and_map"), 0, "{executions:?}");
    assert_eq!(executions.count("parse"), 0, "{executions:?}");

    replace(&mut fx.db, main, "class Main {", "class Main { int added;");
    let (_, executions) = record_executions(&fx.db, || hir::item_tree(&fx.db, main));
    assert_eq!(executions.count("item_tree_and_map"), 1, "{executions:?}");
    assert_eq!(executions.count("parse"), 0, "{executions:?}");
}

fn warm(fx: &Fixture) {
    for file in [source(fx, "/p/Main.java"), source(fx, "/p/Other.java")] {
        ide_diagnostics::diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        highlight::highlight(&fx.db, file, None);
    }
}

#[test]
fn body_edit_reinfers_only_that_body() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    let (before, _) = diagnostics_of(&fx.db, main);

    // 在第一个方法体里插入一条语句：后面两个方法整体挪了位置
    replace(
        &mut fx.db,
        main,
        "int x = a + 1;",
        "int y = 0; int x = a + 1;",
    );

    let (after, executions) = diagnostics_of(&fx.db, main);
    assert_eq!(executions.count("infer_tracked"), 1, "{executions:?}");
    // 签名级的摘要没变：类的签名、类索引都不重新计算
    assert_eq!(executions.count("class_data_tracked"), 0, "{executions:?}");
    assert_eq!(executions.count("source_class_index"), 0, "{executions:?}");
    // 挪了位置的方法里的诊断换算到新位置上，内容不变
    assert!(
        after.contains(&"UnresolvedName missing".to_owned()),
        "{after:?}"
    );
    assert_eq!(
        before.iter().filter(|d| d.contains("missing")).count(),
        after.iter().filter(|d| d.contains("missing")).count()
    );

    // 依赖它的文件（用到了它的常量和方法）的诊断直接复用
    let other = source(&fx, "/p/Other.java");
    let (_, executions) = diagnostics_of(&fx.db, other);
    assert_eq!(executions.count("default_diagnostics"), 0, "{executions:?}");
    assert_eq!(executions.count("infer_tracked"), 0, "{executions:?}");
}

/// 方法体都够大，各自单独缓存检查结果（很小的体和体之外的部分一起检查）。
fn large_bodies() -> String {
    // 每个方法里加一段注释，让体足够大
    let pad = "        // 这段注释只是为了让方法体足够大，单独缓存它的检查结果。\n".repeat(8);
    format!(
        r#"
//- /p/Main.java
package p;

public class Main {{
    public static final int LIMIT = 10;

    int first(int a) {{
{pad}        int x = a + 1;
        int total = 0;
        for (int i = 0; i < LIMIT; i++) {{
            total += i * x;
        }}
        return total + x;
    }}

    int second() {{
{pad}        String s = "abc";
        int total = 0;
        for (int i = 0; i < LIMIT; i++) {{
            total += s.length();
        }}
        return total + missing;
    }}

    int third() {{
{pad}        int total = 0;
        for (int i = 0; i < LIMIT; i++) {{
            total += first(i);
        }}
        return total;
    }}
}}
"#
    )
}

#[test]
fn body_edit_rechecks_only_that_body() {
    let mut fx = fixture(&large_bodies());
    let main = source(&fx, "/p/Main.java");
    ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default());
    let whole = |db: &RootDatabase| {
        ide_diagnostics::whole_file_diagnostics(db, main, &DiagnosticsConfig::default())
    };

    // 在第一个方法体里插入一条语句：后面两个方法整体挪了位置
    replace(
        &mut fx.db,
        main,
        "int x = a + 1;",
        "int y = 0; int x = a + 1;",
    );
    let (diags, executions) = record_executions(&fx.db, || {
        ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default())
    });
    // 按体缓存的检查只在被编辑的体上重新执行，挪了位置的体直接复用
    assert_eq!(executions.count("body_full"), 1, "{executions:?}");
    assert_eq!(executions.count("body_basic"), 0, "{executions:?}");
    // 拼起来的结果和整个文件一起检查的完全相同
    assert_eq!(diags, whole(&fx.db));
    let text = main.text(&fx.db);
    assert!(
        diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnusedLocal && &text[d.range] == "y"),
        "{diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnresolvedName && &text[d.range] == "missing"),
        "{diags:?}"
    );

    // 打字途中语句写了一半（文件有语法错误）：接着在同一个体里打字，也只重新检查这个体
    replace(&mut fx.db, main, "int y = 0;", "int y = ");
    ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default());
    replace(&mut fx.db, main, "int y = ", "int y = a");
    let (diags, executions) = record_executions(&fx.db, || {
        ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default())
    });
    assert_eq!(executions.count("body_basic"), 1, "{executions:?}");
    assert_eq!(executions.count("body_full"), 0, "{executions:?}");
    assert_eq!(diags, whole(&fx.db));
    replace(&mut fx.db, main, "int y = a", "int y = 0;");

    // 加了一个方法（类的签名变了，各个体都要重新检查）：结果同样和整个文件一起检查的相同
    replace(
        &mut fx.db,
        main,
        "        return total;\n    }\n",
        "        return total;\n    }\n\n    void added() { int z; }\n",
    );
    let diags = ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default());
    assert_eq!(diags, whole(&fx.db));
}

#[test]
fn shifted_bodies_keep_their_results_at_new_positions() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    let highlights = |db: &RootDatabase| {
        let text = main.text(db).to_string();
        highlight::highlight(db, main, None)
            .into_iter()
            .map(|h| format!("{} {:?}", &text[h.range], h.tag))
            .collect::<Vec<_>>()
    };
    let before = highlights(&fx.db);

    replace(&mut fx.db, main, "return x;", "return  x;");
    let (after, executions) = record_executions(&fx.db, || highlights(&fx.db));
    assert_eq!(executions.count("infer_tracked"), 1, "{executions:?}");
    assert_eq!(before, after);

    // 再改回去：只有被编辑的那个体重新推断
    replace(&mut fx.db, main, "return  x;", "return x;");
    let (_, executions) = record_executions(&fx.db, || highlights(&fx.db));
    assert!(executions.count("infer_tracked") <= 1, "{executions:?}");
}

#[test]
fn signature_edit_reinfers_dependents() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    // 改了方法签名：用到它的别的文件要重新检查，并报出实参不匹配
    replace(&mut fx.db, main, "int third()", "int third(int k)");
    let other = source(&fx, "/p/Other.java");
    let (diags, executions) = diagnostics_of(&fx.db, other);
    assert!(executions.count("infer_tracked") >= 1, "{executions:?}");
    assert!(
        diags.iter().any(|d| d.starts_with("ArgumentMismatch")),
        "{diags:?}"
    );
}

/// 四个够大的体（各自单独缓存检查结果）：`third` 调用 `first`，`fourth` 读字段 `count`，
/// `second` 两个都不用。
fn members_and_users() -> String {
    let pad = "        // 这段注释只是为了让方法体足够大，单独缓存它的检查结果。\n".repeat(8);
    format!(
        r#"
//- /p/Main.java
package p;

import java.util.List;

public class Main {{
    private int count = 0;

    int first(int a) {{
{pad}        return a + 1;
    }}

    int second(List<String> names) {{
{pad}        int total = 0;
        for (String name : names) {{
            total += name.length();
        }}
        return total;
    }}

    int third() {{
{pad}        return first(2) * 3;
    }}

    int fourth() {{
{pad}        return count * 2;
    }}
}}
"#
    )
}

/// 签名级的编辑之后，没用到被改动的成员的体既不重新推断，也不重新检查。
#[test]
fn signature_edit_reinfers_only_users() {
    let mut fx = fixture(&members_and_users());
    let main = source(&fx, "/p/Main.java");
    let config = DiagnosticsConfig::default();
    let check = |db: &RootDatabase| {
        let (diags, executions) =
            record_executions(db, || ide_diagnostics::diagnostics(db, main, &config));
        // 按体缓存拼起来的结果和整个文件一起检查的完全相同
        assert_eq!(
            diags,
            ide_diagnostics::whole_file_diagnostics(db, main, &config)
        );
        executions
    };
    check(&fx.db);

    // 给 `first` 加一个形参：`first` 自己和调用它的 `third` 重新推断，`second`、`fourth` 不动
    replace(
        &mut fx.db,
        main,
        "int first(int a)",
        "int first(int a, int b)",
    );
    let executions = check(&fx.db);
    assert_eq!(executions.count("infer_tracked"), 2, "{executions:?}");
    assert_eq!(executions.count("body_full"), 2, "{executions:?}");

    // 改字段的类型：只有读它的 `fourth`（和字段自己的初值）重新推断
    replace(&mut fx.db, main, "private int count", "private long count");
    let executions = check(&fx.db);
    assert_eq!(executions.count("infer_tracked"), 2, "{executions:?}");
    assert_eq!(executions.count("body_full"), 1, "{executions:?}");
}

const LOMBOK: &str = r#"
//- /a/A.java
package a;

@lombok.Getter
@lombok.Setter
class A {
    private String name;
}
//- /a/sub/S.java
package a.sub;

@lombok.Getter
class S {
    private String name;
}
//- /b/B.java
package b;

@lombok.Getter
class B {
    private String name;
}
"#;

const ROOT_CONFIG: &str = "lombok.accessors.prefix += m\nlombok.accessors.chain = true\n";
const SUB_CONFIG: &str = "config.stopBubbling = true\nlombok.accessors.prefix += _\n";

/// 换掉全部资源文件：`(目录, 文件名, 文本)`。
fn set_resources(db: &mut RootDatabase, files: &[(&str, &str, &str)]) {
    let resources = files
        .iter()
        .enumerate()
        .map(|(idx, (dir, name, text))| base_db::ResourceFile {
            file_id: base_db::FileId(1000 + idx as u32),
            name: (*name).into(),
            dir: (*dir).into(),
            module: None,
            text: Arc::from(*text),
        })
        .collect();
    base_db::workspace(db)
        .set_resources(db)
        .to(Arc::new(resources));
}

/// 文件里第一个类的方法名（不含构造器，排序）。
fn method_names(db: &RootDatabase, file: SourceFile) -> Vec<String> {
    let tree = hir::item_tree(db, file);
    let mut names: Vec<String> = tree.classes[0]
        .methods
        .iter()
        .filter(|m| !m.is_constructor)
        .map(|m| m.name.to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn lombok_config_applies_per_directory() {
    let mut fx = fixture(LOMBOK);
    let (a, s, b) = (
        source(&fx, "/a/A.java"),
        source(&fx, "/a/sub/S.java"),
        source(&fx, "/b/B.java"),
    );
    let a_config = "clear lombok.accessors.prefix\nlombok.accessors.fluent = true\n";
    set_resources(
        &mut fx.db,
        &[
            ("", "lombok.config", ROOT_CONFIG),
            ("/a", "lombok.config", a_config),
            ("/a/sub", "lombok.config", SUB_CONFIG),
            ("/a", "application.yml", "server:\n  port: 1\n"),
        ],
    );
    // 里层的覆盖外层的（`clear` 清掉外层加的前缀）；`stopBubbling` 之后外层的不再生效
    assert_eq!(method_names(&fx.db, a), ["name", "name"]);
    assert_eq!(method_names(&fx.db, s), Vec::<String>::new());
    assert_eq!(method_names(&fx.db, b), Vec::<String>::new());

    // 只改 `/a` 下的配置：`/b`、`/a/sub` 的条目树不重新计算
    let a_config = "clear lombok.accessors.prefix\n";
    set_resources(
        &mut fx.db,
        &[
            ("", "lombok.config", ROOT_CONFIG),
            ("/a", "lombok.config", a_config),
            ("/a/sub", "lombok.config", SUB_CONFIG),
            ("/a", "application.yml", "server:\n  port: 1\n"),
        ],
    );
    let (names, executions) =
        record_executions(&fx.db, || [a, s, b].map(|file| method_names(&fx.db, file)));
    assert_eq!(names[0], ["getName", "setName"]);
    assert_eq!(executions.count("item_tree_and_map"), 1, "{executions:?}");

    // 改别的资源文件（Spring 配置）：各目录的配置和条目树都不重新计算
    set_resources(
        &mut fx.db,
        &[
            ("", "lombok.config", ROOT_CONFIG),
            ("/a", "lombok.config", a_config),
            ("/a/sub", "lombok.config", SUB_CONFIG),
            ("/a", "application.yml", "server:\n  port: 2\n"),
        ],
    );
    let (_, executions) =
        record_executions(&fx.db, || [a, s, b].map(|file| method_names(&fx.db, file)));
    assert_eq!(executions.count("item_tree_and_map"), 0, "{executions:?}");
    assert_eq!(
        executions.count("lombok_config_tracked"),
        0,
        "{executions:?}"
    );
}

/// 从带构建器的类里删掉一个字段，别的文件里的用法都要报，改回来又都不报（l0ng-ai/java-analyzer#890）。
#[test]
fn deleted_field_of_a_builder_class_reaches_other_files() {
    for annotations in [
        "@lombok.Data",
        "@lombok.Data @lombok.Builder",
        "@lombok.Data @lombok.experimental.SuperBuilder",
    ] {
        let mut fx = fixture(&format!(
            "{MINICORE}//- /a/Dto.java\npackage a; {annotations} class Dto {{ public String name; private int age; }}\n\
             //- /a/Impl.java\npackage a; class Impl {{ void run(Dto x) {{ Object o = x.name; x.getName(); x.setName(null);{} }} }}\n",
            if annotations == "@lombok.Data" {
                ""
            } else {
                " Dto.builder().age(1).name(null).build();"
            },
        ));
        let (dto, user) = (source(&fx, "/a/Dto.java"), source(&fx, "/a/Impl.java"));
        let unresolved = |db: &RootDatabase| {
            let mut found = diagnostics_of(db, user).0;
            found.retain(|d| d.starts_with("Unresolved"));
            found
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(unresolved(&fx.db), none, "{annotations}");
        replace(&mut fx.db, dto, "public String name; ", "");
        let mut expected = vec![
            "UnresolvedField name",
            "UnresolvedMethod getName",
            "UnresolvedMethod setName",
        ];
        if annotations != "@lombok.Data" {
            expected.push("UnresolvedMethod name");
        }
        assert_eq!(unresolved(&fx.db), expected, "{annotations}");
        replace(
            &mut fx.db,
            dto,
            "private int age;",
            "public String name; private int age;",
        );
        assert_eq!(unresolved(&fx.db), none, "{annotations}");
    }
}

/// 工程外面的 `lombok.config` 只决定构造器和成员是否确定，不改变生成的成员。
#[test]
fn outer_lombok_configs_only_affect_what_is_known() {
    let mut fx = fixture("//- /a/A.java\npackage a; @lombok.Data class A { String name; }\n");
    let a = source(&fx, "/a/A.java");
    let class = |db: &RootDatabase| {
        let mut class = (*hir::item_tree(db, a).classes[0]).clone();
        let has = |flag| class.flags.contains(flag);
        let known = [
            has(hir::Modifiers::LOMBOK_KNOWN_CONSTRUCTORS),
            has(hir::Modifiers::LOMBOK_KNOWN_MEMBERS),
            !has(hir::Modifiers::LOMBOK_UNKNOWN_MEMBERS),
        ];
        class.flags.remove(
            hir::Modifiers::LOMBOK_KNOWN_CONSTRUCTORS
                | hir::Modifiers::LOMBOK_KNOWN_MEMBERS
                | hir::Modifiers::LOMBOK_UNKNOWN_MEMBERS,
        );
        (class, known)
    };
    let (before, known) = class(&fx.db);
    assert_eq!(known, [true, true, true]);
    for (text, expected) in [
        ("lombok.accessors.fluent = true", [true, true, false]),
        ("lombok.builder.className = *Maker", [true, false, false]),
        (
            "lombok.fieldDefaults.defaultFinal = true",
            [false, false, false],
        ),
        ("", [true, true, true]),
    ] {
        base_db::workspace(&fx.db)
            .set_lombok_configs(&mut fx.db)
            .to(Arc::new(vec![Arc::from(text)]));
        let (after, known) = class(&fx.db);
        assert_eq!(known, expected, "{text}");
        assert_eq!(after, before, "{text}");
    }
}

/// 同一个二进制名在两个文件里都有声明：符号索引按文件建立（不读全局的类索引），检索到的
/// 类和成员仍然指向各自文件里的那一份。
#[test]
fn symbol_index_keeps_duplicate_classes_apart() {
    let fx = fixture(
        r#"
//- /a/p/Dup.java
package p;

public class Dup {
    int alpha;
}
//- /b/p/Dup.java
package p;

public class Dup {
    int beta;
}
"#,
    );
    let file_of = |def: &hir::Definition| match def {
        hir::Definition::Class(class) => hir::class_source_file(&fx.db, *class),
        hir::Definition::Field(field) => hir::class_source_file(&fx.db, field.class),
        _ => None,
    };
    let search = |query: &str| {
        ide_db::symbol_index::search_symbols(&fx.db, crate::WindowScope::All, query, 10, false)
    };

    let classes: Vec<_> = search("Dup")
        .iter()
        .filter_map(|symbol| file_of(&symbol.entry.def))
        .collect();
    assert_eq!(
        classes,
        [source(&fx, "/a/p/Dup.java"), source(&fx, "/b/p/Dup.java")]
    );
    for (field, path) in [("alpha", "/a/p/Dup.java"), ("beta", "/b/p/Dup.java")] {
        let found = search(field);
        assert_eq!(file_of(&found[0].entry.def), Some(source(&fx, path)));
    }
}

/// 同名的类有多份时，外层类跟着**声明它的那个文件**走，而不是按名字全局取主副本。
///
/// `Dup$Inner` 只在第二份里声明，所以它是自己的主副本（`is_copy()` 为假）；但它的外层类
/// `Dup` 有两份，全局查会拿到第一份——那里没有 `Inner` 的外层成员，裸调 `m()` 就解析不到。
#[test]
fn nested_class_resolves_outer_members_from_its_own_file() {
    let fx = fixture(
        r#"
//- /a/p/Dup.java
package p;

public class Dup {
    void only() {}
}
//- /b/p/Dup.java
package p;

public class Dup {
    static String m() { return "t"; }
    static final String C = "c";

    public static class Inner {
        void run() {
            System.out.println(m() + C);
        }
    }
}
"#,
    );
    let file = source(&fx, "/b/p/Dup.java");
    // diagnostics_of 用 Debug 格式渲染代码，所以这里匹配 DiagnosticCode 的名字
    let (messages, _) = diagnostics_of(&fx.db, file);
    let unresolved: Vec<&String> = messages
        .iter()
        .filter(|m| m.starts_with("UnresolvedMethod") || m.starts_with("UnresolvedName"))
        .collect();
    assert!(
        unresolved.is_empty(),
        "外层类的成员应当解析得到: {unresolved:?}"
    );
}

/// 取消以 panic 展开穿过 `direct_supers`。工作线程常驻，展开后它的线程局部栈里不能留下这个类，
/// 否则这个线程之后再查它的父类型都得到空：类型层次里看不到父类。
#[test]
fn cancelled_query_leaves_no_stale_supers_on_the_thread() {
    use std::{panic::AssertUnwindSafe, sync::mpsc, thread};

    use base_db::salsa::Cancelled;

    let mut fx = fixture(
        r#"
//- /p/Base.java
package p;
class Base {}
//- /p/Child.java
package p;
class Chi$0ld extends Base {}
"#,
    );
    let base = source(&fx, "/p/Base.java");
    let child_id =
        hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/Child").unwrap();
    let (_, file_id, offset) = fx.position();
    let items =
        crate::hierarchy::prepare_type_hierarchy(&fx.db, crate::FilePosition { file_id, offset })
            .unwrap();
    let key = items[0].key.clone().unwrap();
    let supertypes = move |db: &RootDatabase| -> Vec<String> {
        crate::hierarchy::supertypes(db, hir::Platform::of_workspace(db), &key)
            .into_iter()
            .map(|n| n.name.to_string())
            .collect()
    };

    let (db_tx, db_rx) = mpsc::channel::<RootDatabase>();
    let (done_tx, done_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let db = db_rx.recv().unwrap();
        // 循环里唯一的取消检查点在 `direct_supers` 压栈之后，所以取消一定在它出栈前展开
        let cancelled = Cancelled::catch(AssertUnwindSafe(|| loop {
            hir::direct_supers(&db, child_id);
        }));
        assert!(cancelled.is_err());
        drop(db);
        let db = db_rx.recv().unwrap();
        done_tx.send(supertypes(&db)).unwrap();
    });

    db_tx.send(fx.db.clone()).unwrap();
    // 写入会取消工作线程上的查询，并等它的快照释放
    replace(&mut fx.db, base, "class Base {", "class Base { int x;");
    db_tx.send(fx.db.clone()).unwrap();
    let on_worker = done_rx.recv().unwrap();
    worker.join().unwrap();

    assert_eq!(on_worker, ["Base"]);
}

/// 换掉依赖库不会让源码的符号重新收集：文件的平台只取决于各个根用哪个 JDK。
#[test]
fn replacing_libraries_keeps_the_source_symbols() {
    let mut fx = fixture(MAIN);
    let symbols = |db: &RootDatabase| {
        record_executions(db, || {
            ide_db::symbol_index::search_symbols(db, crate::WindowScope::All, "Main", 10, false)
        })
        .1
    };
    assert!(symbols(&fx.db).count("file_symbols") > 0);
    base_db::workspace(&fx.db)
        .set_class_paths(&mut fx.db)
        .to(Arc::new(base_db::ClassPaths::default()));
    assert_eq!(symbols(&fx.db).count("file_symbols"), 0);
}

const MAIN_SOURCE: FileKind = FileKind::Workspace {
    module: None,
    root: SourceRootKind::Main,
};

/// fixture 的文件从 FileId(0) 起依次编号，后面补上空类，使文件数超过
/// [`crate::LARGE_WORKSPACE_FILES`]：源码以高耐久度导入。
fn large_workspace(fixture: &str) -> AnalysisHost {
    let mut text = String::from(fixture);
    for i in 0..crate::LARGE_WORKSPACE_FILES {
        text.push_str(&format!("//- /p/filler/F{i}.java\nclass F{i} {{}}\n"));
    }
    let files = split_fixture(&text)
        .into_iter()
        .chain(split_fixture(MINICORE))
        .enumerate()
        .map(|(i, (path, content))| {
            let change = FileChange::at_path(&path, Arc::from(content.as_str()), MAIN_SOURCE);
            (FileId(i as u32), Some(change))
        })
        .collect();
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        ..Change::default()
    });
    host
}

/// 大工程（文件数超过 [`crate::LARGE_WORKSPACE_FILES`]）里源码导入时是高耐久度，文件第一次被
/// 编辑时才降低，由它派生的缓存那时要重算（见 [`AnalysisHost::apply_change`]）。
/// 宿主用 [`Change::opened`] 报告刚打开的文件，耐久度在打开时就降下来：那次重算由打开后的
/// 第一个请求承担，用户的第一次按键和之后的按键一样快。重算只到这个文件所在的那一组为止：
/// 类名没变，全局类索引不重建。
#[test]
fn opening_a_file_takes_the_first_edit_cost() {
    let mut host = large_workspace(MAIN);
    let (main, other) = (FileId(0), FileId(1));
    let config = DiagnosticsConfig::default();
    for file in [main, other] {
        host.analysis(crate::WindowScope::All)
            .diagnostics(file, &config)
            .unwrap();
    }

    // 打开：文本不变。耐久度下降引起的重算在这里做掉
    host.apply_change(Change {
        opened: vec![main],
        ..Change::default()
    });
    let (_, executed, validated) = host
        .analysis(crate::WindowScope::All)
        .record_query_events(|a| a.diagnostics(main, &config));
    assert_eq!(executed.count("class_names_chunk"), 1, "{executed:?}");
    assert_eq!(
        executed.count("source_class_index_tracked"),
        0,
        "{executed:?}"
    );
    assert_eq!(
        validated.count("source_class_index_tracked"),
        1,
        "{validated:?}"
    );
    // 内容没变，别的文件的方法体不跟着重新推断
    let (_, executed, _) = host
        .analysis(WindowScope::All)
        .record_query_events(|a| a.diagnostics(other, &config));
    assert_eq!(executed.count("infer_tracked"), 0, "{executed:?}");

    // 第一次按键：和在编辑过的文件上一样，只重新推断被编辑的那个体，类名和类索引都不重算
    let edited: Arc<str> = Arc::from(
        host.analysis(crate::WindowScope::All)
            .file_text(main)
            .unwrap()
            .unwrap()
            .replace("int x = a + 1;", "int y = 0; int x = a + 1;")
            .as_str(),
    );
    host.apply_change(Change {
        files: vec![(
            main,
            Some(FileChange::at_path("/p/Main.java", edited, MAIN_SOURCE)),
        )],
        ..Change::default()
    });
    let (_, executed, _) = host
        .analysis(crate::WindowScope::All)
        .record_query_events(|a| a.diagnostics(main, &config));
    assert_eq!(executed.count("infer_tracked"), 1, "{executed:?}");
    assert_eq!(executed.count("class_names_chunk"), 0, "{executed:?}");
    assert_eq!(
        executed.count("source_class_index_tracked"),
        0,
        "{executed:?}"
    );

    // 已经是低耐久度的文件再报告"打开"什么也不做：没有新版本，请求既不执行也不核对任何缓存
    host.apply_change(Change {
        opened: vec![main],
        ..Change::default()
    });
    let (_, executed, validated) = host
        .analysis(crate::WindowScope::All)
        .record_query_events(|a| a.diagnostics(main, &config));
    assert_eq!(executed.0.values().sum::<usize>(), 0, "{executed:?}");
    assert_eq!(validated.0.values().sum::<usize>(), 0, "{validated:?}");
}

/// 大工程里类名真的变了，类索引就跟着变：改名、不保存就关闭（文本回到磁盘上的内容）、
/// 换包、没打开过的文件在磁盘上被改、新增、删除。
#[test]
fn class_index_follows_the_sources_of_a_large_workspace() {
    let mut host = large_workspace("//- /p/A.java\npackage p;\nclass A {}\n");
    // F999 和 A 不在同一组，从没打开过
    let (a, unopened, added) = (FileId(0), FileId(1000), FileId(1_000_000));
    let classes = |host: &AnalysisHost| {
        let platform = hir::Platform::of_workspace(&host.db);
        ["F999", "OnDisk", "p/A", "p/Added", "p/Renamed", "q/A"]
            .into_iter()
            .filter(|name| hir::lookup_class(&host.db, platform, name).is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(classes(&host), ["F999", "p/A"]);
    host.apply_change(Change {
        opened: vec![a],
        ..Change::default()
    });
    assert_eq!(classes(&host), ["F999", "p/A"]);

    let steps: [(FileId, &str, &str, &[&str]); 5] = [
        (
            a,
            "/p/A.java",
            "package p; class Renamed {}",
            &["F999", "p/Renamed"],
        ),
        (a, "/p/A.java", "package p;\nclass A {}\n", &["F999", "p/A"]),
        (a, "/q/A.java", "package q; class A {}", &["F999", "q/A"]),
        (
            unopened,
            "/p/filler/F999.java",
            "class OnDisk {}",
            &["OnDisk", "q/A"],
        ),
        (
            added,
            "/p/Added.java",
            "package p; class Added {}",
            &["OnDisk", "p/Added", "q/A"],
        ),
    ];
    for (file, path, text, expected) in steps {
        let change = FileChange::at_path(path, Arc::from(text), MAIN_SOURCE);
        host.apply_change(Change {
            files: vec![(file, Some(change))],
            ..Change::default()
        });
        assert_eq!(classes(&host), expected);
    }
    host.apply_change(Change {
        files: vec![(a, None)],
        ..Change::default()
    });
    assert_eq!(classes(&host), ["OnDisk", "p/Added"]);
}

/// AOP 标记按文件缓存：两次编辑之间的重复请求不再重新匹配工作区。
#[test]
fn aop_markers_are_cached_between_requests() {
    let mut fx = fixture(
        r#"
//- /p/org/aspectj/lang/annotation/Aspect.java
package org.aspectj.lang.annotation;
public @interface Aspect {}
//- /p/org/aspectj/lang/annotation/Before.java
package org.aspectj.lang.annotation;
public @interface Before { String value(); }
//- /p/Service.java
package p;
@Component
public class Service {
    public void first() {}
    public void second() {}
}
//- /p/AuditAspect.java
package p;

import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;

@Component
@Aspect
public class AuditAspect {
    @Before("execution(* p.Service.*(..))")
    public void audit() {}
}
"#,
    );
    let aspect = source(&fx, "/p/AuditAspect.java");
    let (first, executions) =
        record_executions(&fx.db, || crate::aop_markers::aop_markers(&fx.db, aspect));
    assert_eq!(executions.count("aop_markers"), 1, "{executions:?}");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].target_count, 2);

    // 没有编辑：直接命中缓存，不再重新匹配
    let (second, executions) =
        record_executions(&fx.db, || crate::aop_markers::aop_markers(&fx.db, aspect));
    assert_eq!(executions.count("aop_markers"), 0, "{executions:?}");
    assert_eq!(second, first);

    // 改了切面里的 pointcut：查询重新执行，数量跟着变
    replace(
        &mut fx.db,
        aspect,
        "execution(* p.Service.*(..))",
        "execution(* p.Service.first(..))",
    );
    let (third, executions) =
        record_executions(&fx.db, || crate::aop_markers::aop_markers(&fx.db, aspect));
    assert_eq!(executions.count("aop_markers"), 1, "{executions:?}");
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].target_count, 1);
}

/// 懒加载的 AOP 目标按 `(文件, 位置)` 缓存：两次编辑之间的重复请求不再重新匹配工作区。
#[test]
fn aop_advised_is_cached_between_requests() {
    let mut fx = fixture(
        r#"
//- /p/org/aspectj/lang/annotation/Aspect.java
package org.aspectj.lang.annotation;
public @interface Aspect {}
//- /p/org/aspectj/lang/annotation/Before.java
package org.aspectj.lang.annotation;
public @interface Before { String value(); }
//- /p/Service.java
package p;
@Component
public class Service {
    public void first() {}
    public void second() {}
}
//- /p/AuditAspect.java
package p;

import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;

@Component
@Aspect
public class AuditAspect {
    @Before("execution(* p.Service.*(..))")
    public void audit() {}
}
"#,
    );
    let aspect = source(&fx, "/p/AuditAspect.java");
    let service = source(&fx, "/p/Service.java");
    let offset = aspect.text(&fx.db).find("audit()").unwrap() as u32;
    let (first, executions) = record_executions(&fx.db, || {
        crate::aop_markers::spring_aop_advised(&fx.db, aspect, offset)
    });
    assert_eq!(executions.count("spring_aop_advised"), 1, "{executions:?}");
    assert_eq!(first.len(), 2);

    // 没有编辑：直接命中缓存，不再重新匹配
    let (second, executions) = record_executions(&fx.db, || {
        crate::aop_markers::spring_aop_advised(&fx.db, aspect, offset)
    });
    assert_eq!(executions.count("spring_aop_advised"), 0, "{executions:?}");
    assert_eq!(second, first);

    // 改了被通知的类：查询重新执行，目标跟着变（advice 文件和位置都没动）
    replace(&mut fx.db, service, "public void second() {}", "");
    let (third, executions) = record_executions(&fx.db, || {
        crate::aop_markers::spring_aop_advised(&fx.db, aspect, offset)
    });
    assert_eq!(executions.count("spring_aop_advised"), 1, "{executions:?}");
    assert_eq!(third.len(), 1);
}

/// 事件标记按文件缓存；没有 Spring 的工程连文件都不扫描。
#[test]
fn event_markers_are_cached_between_requests() {
    let publisher = r#"
//- /p/org/springframework/context/ApplicationEventPublisher.java
package org.springframework.context;
public interface ApplicationEventPublisher { void publishEvent(Object event); }
"#;
    let sources = r#"
//- /p/org/springframework/context/event/EventListener.java
package org.springframework.context.event;
public @interface EventListener {}
//- /p/Placed.java
package p;
public class Placed {}
//- /p/Orders.java
package p;
import org.springframework.context.ApplicationEventPublisher;
class Orders {
    void place(ApplicationEventPublisher events) { events.publishEvent(new Placed()); }
}
//- /p/Mail.java
package p;
import org.springframework.context.event.EventListener;
class Mail {
    @EventListener void on(Placed event) {}
}
"#;
    let mut fx = fixture(&format!("{publisher}{sources}"));
    let mail = source(&fx, "/p/Mail.java");
    let orders = source(&fx, "/p/Orders.java");
    let markers = |fx: &Fixture| {
        record_executions(&fx.db, || crate::event_markers::event_markers(&fx.db, mail))
    };
    let (first, executions) = markers(&fx);
    assert_eq!(first.len(), 1);
    assert!(executions.count("file_events") > 1, "{executions:?}");

    let (second, executions) = markers(&fx);
    assert_eq!(second, first);
    assert_eq!(executions.count("event_markers"), 0, "{executions:?}");

    // 改了发布处所在的文件：只重新看那一个文件
    replace(&mut fx.db, orders, "new Placed()", "new Object()");
    let (third, executions) = markers(&fx);
    assert!(third.is_empty());
    assert_eq!(executions.count("file_events"), 1, "{executions:?}");

    let fx = fixture(sources);
    let mail = source(&fx, "/p/Mail.java");
    let (found, executions) =
        record_executions(&fx.db, || crate::event_markers::event_markers(&fx.db, mail));
    assert!(found.is_empty());
    assert_eq!(executions.count("file_events"), 0, "{executions:?}");
}

/// 静态成员索引（补全未导入的静态成员用）的失效范围：别处的签名编辑不让它重建，
/// import 没变时不重新解析路径，多一条 import 也不重读已经读过的类。
#[test]
fn static_member_index_survives_unrelated_signature_edits() {
    let mut fx = fixture(
        r#"
//- /lib/Helper.java
package lib;

public class Helper {
    public static int helperValue() { return 1; }
}
//- /app/User.java
package app;

import lib.Helper;

class User {
    int f() { return Helper.helperValue(); }
}
//- /app/Other.java
package app;

class Other {
    int g() { return 1; }
}
"#,
    );
    let search = |db: &RootDatabase| {
        ide_db::symbol_index::search_static_members(
            db,
            hir::Platform::of_workspace(db),
            crate::WindowScope::All,
            "helper",
            20,
        )
    };
    let first = search(&fx.db);
    assert_eq!(first.len(), 1, "{first:?}");

    // 另一个文件加一个方法：它的 import 没变
    let other = source(&fx, "/app/Other.java");
    replace(
        &mut fx.db,
        other,
        "int g() { return 1; }",
        "int g() { return 1; }\n    int h() { return 2; }",
    );
    let (again, executions) = record_executions(&fx.db, || search(&fx.db));
    assert_eq!(again, first);
    assert_eq!(
        executions.count("file_imported_class_paths"),
        1,
        "{executions:?}"
    );
    for query in [
        "static_member_library_classes",
        "library_class_static_names",
        "library_static_members",
        "static_member_chunk",
    ] {
        assert_eq!(executions.count(query), 0, "{query}: {executions:?}");
    }

    // 加一条 import：重新收集类，但每个类的成员名和合并出的索引都不用重算
    replace(
        &mut fx.db,
        other,
        "class Other {",
        "import java.util.List;\n\nclass Other {",
    );
    let (again, executions) = record_executions(&fx.db, || search(&fx.db));
    assert_eq!(again, first);
    assert_eq!(
        executions.count("file_imported_class_paths"),
        1,
        "{executions:?}"
    );
    assert_eq!(
        executions.count("static_member_library_classes"),
        1,
        "{executions:?}"
    );
    assert_eq!(
        executions.count("library_class_static_names"),
        0,
        "{executions:?}"
    );
    assert_eq!(
        executions.count("library_static_members"),
        0,
        "{executions:?}"
    );

    // 新增的静态成员只重建所在文件那一组
    replace(
        &mut fx.db,
        other,
        "int g()",
        "static int helperExtra() { return 3; }\n    int g()",
    );
    let (found, executions) = record_executions(&fx.db, || search(&fx.db));
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(executions.count("static_member_chunk"), 1, "{executions:?}");
    assert_eq!(
        executions.count("library_static_members"),
        0,
        "{executions:?}"
    );
}

/// 转发来的方法不在类的头部里：加上、去掉 `@Delegate`，改被委派的接口，别的文件里的调用都要重算。
#[test]
fn edits_of_delegates_reach_calls_in_other_files() {
    let mut fx = fixture(
        r#"
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /p/Finder.java
package p;
interface Finder { String find(int key); }
//- /p/Service.java
package p;
class Service { Finder finder; }
//- /p/Use.java
package p;
class Use { int use(Service service) { return service.find(1); } }
"#,
    );
    let finder = source(&fx, "/p/Finder.java");
    let service = source(&fx, "/p/Service.java");
    let use_file = source(&fx, "/p/Use.java");
    let unresolved = diagnostics_of(&fx.db, use_file).0;
    assert!(
        unresolved.iter().any(|d| d.contains("UnresolvedMethod")),
        "{unresolved:?}"
    );

    let annotation = "@lombok.experimental.Delegate ";
    replace(
        &mut fx.db,
        service,
        "Finder finder",
        &format!("{annotation}Finder finder"),
    );
    let mismatched = diagnostics_of(&fx.db, use_file).0;
    assert!(
        mismatched.iter().any(|d| d.contains("TypeMismatch")),
        "{mismatched:?}"
    );

    replace(&mut fx.db, finder, "String find", "int find");
    assert_eq!(diagnostics_of(&fx.db, use_file).0, Vec::<String>::new());

    replace(&mut fx.db, service, annotation, "");
    assert_eq!(diagnostics_of(&fx.db, use_file).0, unresolved);
}

/// `import static p.Tree.*` 让 `Tree` 的父类型解析回到 `Tree` 自己的成员类型。编辑后 salsa
/// 验证旧的祖先表时直接重算父类型查询，回到自己的递归要照样截断，不能报依赖循环。
#[test]
fn edit_revalidates_supers_resolved_through_own_static_import() {
    let mut fx = fixture(
        r#"
//- /p/Tree.java
package p;

import q.*;
import static p.Tree.*;

public interface Tree extends Base {}
//- /q/Base.java
package q;

public interface Base {}
"#,
    );
    let tree = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/Tree").unwrap();
    let base = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "q/Base").unwrap();
    assert!(hir::all_supers(&fx.db, tree).contains(&base));

    let file = source(&fx, "/p/Tree.java");
    replace(&mut fx.db, file, "Base {", "Base, Runnable {");
    assert!(hir::all_supers(&fx.db, tree).contains(&base));
}

/// 两个类互相 `import static` 对方：先后编辑两边，祖先表都能重新验证。
#[test]
fn edit_revalidates_supers_resolved_through_each_others_static_import() {
    let mut fx = fixture(
        r#"
//- /p/A.java
package p;

import q.*;
import static p.B.*;

public class A implements Left {}
//- /p/B.java
package p;

import q.*;
import static p.A.*;

public class B implements Right {}
//- /q/Left.java
package q;

public interface Left {}
//- /q/Right.java
package q;

public interface Right {}
"#,
    );
    let a = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/A").unwrap();
    let b = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/B").unwrap();
    let left = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "q/Left").unwrap();
    let right = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "q/Right").unwrap();
    assert!(hir::all_supers(&fx.db, b).contains(&right));
    assert!(hir::all_supers(&fx.db, a).contains(&left));

    let file = source(&fx, "/p/A.java");
    replace(&mut fx.db, file, "Left {", "Left, Runnable {");
    assert!(hir::all_supers(&fx.db, a).contains(&left));
    assert!(hir::all_supers(&fx.db, b).contains(&right));

    let file = source(&fx, "/p/B.java");
    replace(&mut fx.db, file, "Right {", "Right, Runnable {");
    assert!(hir::all_supers(&fx.db, a).contains(&left));
    assert!(hir::all_supers(&fx.db, b).contains(&right));
}

/// 重新导入换掉类路径之后，旧的一整代结果（连同旧的类路径）不必等到下一次编辑才释放：
/// 没有快照时 [`AnalysisHost::release_replaced_results`] 就放掉它们，而且不开新版本，
/// 现有缓存照常复用；还有快照时什么也不做，不打断快照上的查询。
#[test]
fn replaced_class_path_is_released_without_a_new_revision() {
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    // 比语法树的 LRU 上限（256）多的文件：释放旧结果时不提前淘汰超出上限的语法树
    let mut text = String::from(MAIN);
    for i in 0..300 {
        text.push_str(&format!(
            "//- /p/filler/F{i}.java
class F{i} {{}}
"
        ));
    }
    let files: Vec<(FileId, Option<FileChange>)> = split_fixture(&text)
        .into_iter()
        .chain(split_fixture(MINICORE))
        .enumerate()
        .map(|(i, (path, content))| {
            (
                FileId(i as u32),
                Some(FileChange::at_path(
                    &path,
                    Arc::from(content.as_str()),
                    kind,
                )),
            )
        })
        .collect();
    let old = Arc::new(base_db::ClassPaths::default());
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        class_paths: Some(old.clone()),
        ..Change::default()
    });
    host.analysis(crate::WindowScope::All)
        .prime_caches()
        .unwrap();

    // 重新导入：新的类路径，预热算出新一代结果，旧的那一代还留在 salsa 里
    host.apply_change(Change {
        class_paths: Some(Arc::new(base_db::ClassPaths::single(
            classfile::ClassPath::default(),
        ))),
        ..Change::default()
    });
    host.analysis(crate::WindowScope::All)
        .prime_caches()
        .unwrap();
    let config = DiagnosticsConfig::default();
    let all: Vec<FileId> = (0..302).map(FileId).collect();
    for &file in &all {
        host.analysis(crate::WindowScope::All)
            .diagnostics(file, &config)
            .unwrap();
        host.analysis(crate::WindowScope::All)
            .file_structure(file)
            .unwrap();
    }
    // 查询结果里留着的是平台的类路径（`SymbolIndex` 等），不是外面的 `ClassPaths`
    let old = {
        let weak = Arc::downgrade(old.view(0));
        drop(old);
        weak
    };
    assert!(old.upgrade().is_some());

    let snapshot = host.analysis(crate::WindowScope::All);
    assert!(!host.release_replaced_results());
    assert!(old.upgrade().is_some());
    drop(snapshot);

    assert!(host.release_replaced_results());
    assert!(old.upgrade().is_none());
    let (_, executed, _) = host
        .analysis(crate::WindowScope::All)
        .record_query_events(|a| {
            for &file in &all {
                a.diagnostics(file, &config).unwrap();
                a.file_structure(file).unwrap();
            }
        });
    assert_eq!(executed.0.values().sum::<usize>(), 0, "{executed:?}");
}

/// 命令行整个跑在自己的 rayon 线程池里，那里也要并行预热。
#[test]
fn source_warmup_is_parallel_on_a_rayon_pool() {
    let workers = |threads: usize, files: usize| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
        let pool = pool.build().unwrap();
        pool.install(|| super::source_warmup_workers(files))
    };
    assert_eq!(workers(8, 512), 4);
    assert_eq!(workers(3, 512), 2);
    assert_eq!(workers(1, 512), 1);
    assert_eq!(workers(8, 511), 1);
}

#[test]
fn parallel_source_warmup_preserves_symbol_order_and_observes_edits() {
    fn host() -> AnalysisHost {
        let kind = FileKind::Workspace {
            module: None,
            root: SourceRootKind::Main,
        };
        let mut host = AnalysisHost::new();
        let files = (0..517)
            .map(|i| {
                let source =
                    format!("package p; class Warmup{i:03} {{ int value() {{ return {i}; }} }}");
                let file =
                    FileChange::at_path(&format!("/p/Warmup{i:03}.java"), Arc::from(source), kind);
                (FileId(i), Some(file))
            })
            .collect();
        host.apply_change(Change {
            files,
            ..Change::default()
        });
        host
    }

    let sequential = host();
    let mut parallel = host();
    for (host, workers) in [(&sequential, 1), (&parallel, 3)] {
        let analysis = host.analysis(crate::WindowScope::All);
        analysis
            .with_db(|db| {
                let files = base_db::workspace(db).files(db).workspace_files();
                super::warm_source_declarations(db, &files, workers);
                let (_, executions) = record_executions(db, || {
                    ide_db::symbol_index::source_symbol_index(db, crate::WindowScope::All)
                });
                assert_eq!(executions.count("item_tree_and_map"), 0, "{executions:?}");
            })
            .unwrap();
    }
    let query = |host: &AnalysisHost, name: &str| {
        host.analysis(crate::WindowScope::All)
            .workspace_symbols(name, 600)
            .unwrap()
            .into_iter()
            .map(|target| (target.name, target.file, target.focus_range))
            .collect::<Vec<_>>()
    };
    let expected = query(&sequential, "Warmup");
    assert_eq!(expected.len(), 517);
    assert_eq!(query(&parallel, "Warmup"), expected);

    parallel.apply_change(Change {
        files: vec![(
            FileId(516),
            Some(FileChange::at_path(
                "/p/Warmup516.java",
                Arc::from("package p; class RenamedAfterWarmup {}"),
                FileKind::Workspace {
                    module: None,
                    root: SourceRootKind::Main,
                },
            )),
        )],
        ..Change::default()
    });
    let renamed = query(&parallel, "RenamedAfterWarmup");
    assert_eq!(renamed.len(), 1);
    assert_eq!(renamed[0].0.as_str(), "RenamedAfterWarmup");
}

/// 有几个平台变成一个之后，不存在的平台的类路径（映射着它的 JDK）要放掉。
#[test]
fn class_paths_of_removed_platforms_are_released() {
    let jdk = |version: u32| base_db::JdkInfo {
        home: format!("/jdk-{version}").into(),
        version,
        java_version: version.to_string(),
        src_zip: None,
    };
    let class_paths = |others: Vec<base_db::JdkInfo>| {
        let platforms = others.len() + 1;
        let plan = base_db::PlatformPlan {
            jdks: others,
            api_releases: vec![None; platforms],
            ..Default::default()
        };
        let class_paths = (0..platforms).map(|_| classfile::ClassPath::default());
        Arc::new(base_db::ClassPaths::new(
            class_paths.collect(),
            Some(&jdk(21)),
            plan,
            Vec::new(),
        ))
    };
    let mut host = AnalysisHost::new();
    let two = class_paths(vec![jdk(8)]);
    let removed = Arc::downgrade(two.view(1));
    host.apply_change(Change {
        class_paths: Some(two),
        ..Change::default()
    });
    host.analysis(crate::WindowScope::All)
        .prime_caches()
        .unwrap();
    assert!(removed.upgrade().is_some());
    host.apply_change(Change {
        class_paths: Some(class_paths(Vec::new())),
        ..Change::default()
    });
    host.analysis(crate::WindowScope::All)
        .prime_caches()
        .unwrap();
    assert!(host.release_replaced_results());
    assert!(removed.upgrade().is_none());
}

/// Exercise repeated revision invalidation and parallel readers through a
/// potentially cyclic static-import resolution path. Both snapshots must see
/// the current supertype, not a cached provisional result from an older edit.
#[test]
fn parallel_readers_observe_repeated_supertype_revisions() {
    let mut fx = fixture(
        r#"
//- /p/Tree.java
package p;
import q.*;
import static p.Tree.*;
public interface Tree extends Left {}
//- /q/Left.java
package q;
public interface Left {}
//- /q/Right.java
package q;
public interface Right {}
"#,
    );
    let file = source(&fx, "/p/Tree.java");
    let platform = hir::Platform::of_workspace(&fx.db);
    let tree = hir::lookup_class(&fx.db, platform, "p/Tree").unwrap();
    let left = hir::lookup_class(&fx.db, platform, "q/Left").unwrap();
    let right = hir::lookup_class(&fx.db, platform, "q/Right").unwrap();
    for revision in 0..32 {
        let (present, absent, from, to) = if revision % 2 == 0 {
            (left, right, "extends Left", "extends Right")
        } else {
            (right, left, "extends Right", "extends Left")
        };
        std::thread::scope(|scope| {
            let first = fx.db.clone();
            let second = fx.db.clone();
            for db in [first, second] {
                scope.spawn(move || {
                    let supers = hir::all_supers(&db, tree);
                    assert!(supers.contains(&present), "revision {revision}: {supers:?}");
                    assert!(!supers.contains(&absent), "revision {revision}: {supers:?}");
                });
            }
        });
        replace(&mut fx.db, file, from, to);
    }
}

/// 重新导入常常得到一样的工程结构和类路径：不能让推断过的结果全部作废。
#[test]
fn unchanged_reimport_keeps_every_result() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    let ws = base_db::workspace(&fx.db);
    let project = (**ws.project(&fx.db)).clone();
    let class_paths = ws.class_paths(&fx.db).clone();
    let mut host = AnalysisHost::new();
    std::mem::swap(&mut host.db, &mut fx.db);
    host.apply_change(Change {
        project: Some(Arc::new(project.clone())),
        class_paths: Some(class_paths),
        ..Change::default()
    });
    let (_, executions) = diagnostics_of(&host.db, main);
    assert_eq!(executions.0.values().sum::<usize>(), 0, "{executions:?}");

    // 只给工程结构（重新挂上同一路径的源码包）：没有比较过文件，照旧重算
    host.apply_change(Change {
        project: Some(Arc::new(project)),
        ..Change::default()
    });
    let (_, executions) = diagnostics_of(&host.db, main);
    assert!(executions.0.values().sum::<usize>() > 0, "{executions:?}");
}

/// 一个有 `files` 个文件的工程：编号从 0 开始，JDK 的类排在后面。
fn host_with(files: &[(String, String)]) -> AnalysisHost {
    let files = files
        .iter()
        .cloned()
        .chain(split_fixture(MINICORE))
        .enumerate()
        .map(|(i, (path, text))| (FileId(i as u32), Some(main_file(&path, &text))))
        .collect();
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        ..Change::default()
    });
    host
}

fn main_file(path: &str, text: &str) -> FileChange {
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    FileChange::at_path(path, Arc::from(text), kind)
}

fn set_file(host: &mut AnalysisHost, file: u32, path: &str, text: &str) {
    host.apply_change(Change {
        files: vec![(FileId(file), Some(main_file(path, text)))],
        ..Change::default()
    });
}

fn executions_of_diagnostics(host: &AnalysisHost, file: u32) -> QueryExecutions {
    let config = DiagnosticsConfig::default();
    let (_, executed, _) = host
        .analysis(WindowScope::All)
        .record_query_events(|a| a.diagnostics(FileId(file), &config).unwrap());
    executed
}

/// 不管类改名多少次，旧名字的缓存都跟着声明一起释放。
#[test]
fn caches_of_renamed_classes_are_released() {
    let text = |i: usize| {
        format!("package p; class C{i} extends Base {{ C{i} self; int id() {{ return size(); }} }}")
    };
    let mut host = host_with(&[
        ("/p/C.java".into(), text(0)),
        (
            "/p/Base.java".into(),
            "package p; class Base { int size() { return 1; } }".into(),
        ),
    ]);
    let mut supers = Vec::new();
    let mut inferred = Vec::new();
    for i in 1..=1200 {
        set_file(&mut host, 0, "/p/C.java", &text(i));
        executions_of_diagnostics(&host, 0);
        let db = host.raw_database();
        let class = hir::ClassId::primary(db, hir::Platform::of_workspace(db), &format!("p/C{i}"));
        supers.push(Arc::downgrade(&hir::direct_supers(db, class)));
        let method = hir::MethodId { class, idx: 0 };
        inferred.push(Arc::downgrade(&hir::infer(db, hir::BodyId::Method(method))));
    }
    set_file(&mut host, 0, "/p/C.java", &text(0));
    executions_of_diagnostics(&host, 0);
    host.release_replaced_results();
    let alive = |count: usize, what: &str| assert!(count <= 2, "{what}: {count}");
    alive(
        supers.iter().filter(|w| w.strong_count() > 0).count(),
        "direct_supers",
    );
    alive(
        inferred.iter().filter(|w| w.strong_count() > 0).count(),
        "infer",
    );
}

/// 互相继承的类里删掉一个，再加回来：键随声明释放，依赖它的缓存不能再去读它。
#[test]
fn classes_in_an_inheritance_cycle_can_be_removed() {
    let a = "package p; class A extends B { int a() { return b(); } }";
    let b = "package p; class B extends A { int b() { return a(); } }";
    let mut host = host_with(&[
        ("/p/A.java".into(), a.into()),
        ("/p/B.java".into(), b.into()),
    ]);
    let count = |host: &AnalysisHost| {
        let config = DiagnosticsConfig::default();
        host.analysis(WindowScope::All)
            .diagnostics(FileId(0), &config)
            .unwrap()
            .len()
    };
    let with_both = count(&host);
    executions_of_diagnostics(&host, 1);
    for _ in 0..3 {
        host.apply_change(Change {
            files: vec![(FileId(1), None)],
            ..Change::default()
        });
        assert!(count(&host) > 0);
        set_file(&mut host, 1, "/p/B.java", "package p; class C {}");
        assert!(count(&host) > 0);
        set_file(&mut host, 1, "/p/B.java", b);
        assert_eq!(count(&host), with_both);
        executions_of_diagnostics(&host, 1);
    }
}

fn remove_file(host: &mut AnalysisHost, file: u32) {
    host.apply_change(Change {
        files: vec![(FileId(file), None)],
        ..Change::default()
    });
}

/// 文件删掉之后，里面的类和方法体的缓存一起释放。
#[test]
fn caches_of_removed_files_are_released() {
    let text = "package p; class C extends Base { int id() { return size(); } }";
    let base = "package p; class Base { int size() { return 1; } }";
    let mut host = host_with(&[
        ("/p/C.java".into(), text.into()),
        ("/p/Base.java".into(), base.into()),
    ]);
    let mut supers = Vec::new();
    let mut inferred = Vec::new();
    for _ in 0..50 {
        executions_of_diagnostics(&host, 0);
        let db = host.raw_database();
        let class = hir::ClassId::primary(db, hir::Platform::of_workspace(db), "p/C");
        supers.push(Arc::downgrade(&hir::direct_supers(db, class)));
        let method = hir::MethodId { class, idx: 0 };
        inferred.push(Arc::downgrade(&hir::infer(db, hir::BodyId::Method(method))));
        remove_file(&mut host, 0);
        executions_of_diagnostics(&host, 1);
        set_file(&mut host, 0, "/p/C.java", text);
    }
    remove_file(&mut host, 0);
    executions_of_diagnostics(&host, 1);
    host.release_replaced_results();
    let alive = |weak: usize, what: &str| assert!(weak <= 1, "{what}: {weak}");
    alive(
        supers.iter().filter(|w| w.strong_count() > 0).count(),
        "direct_supers",
    );
    alive(
        inferred.iter().filter(|w| w.strong_count() > 0).count(),
        "infer",
    );
}

/// 80 个各自单独缓存检查结果的方法，加上会互相查看的字段和构造器。
fn class_with_long_methods(first_body: &str, tail: &str) -> String {
    let pad = "x".repeat(520);
    let methods: String = (1..80)
        .map(|i| format!("int m{i}(int v) {{ /* {pad} */ return v + size + {i}; }}\n"))
        .collect();
    format!(
        "package p; class Main {{ final int size; Object made = new Object();\n\
         Main(int size) {{ /* {pad} */ this.size = size; }}\n\
         Main() {{ /* {pad} */ this(1); }}\n\
         int m0(int v) {{ /* {pad} */ return {first_body}; }}\n{methods}{tail}}}"
    )
}

fn body_checks_after_edit(before: &str, after: &str) -> usize {
    let mut host = host_with(&[("/p/Main.java".into(), before.into())]);
    executions_of_diagnostics(&host, 0);
    set_file(&mut host, 0, "/p/Main.java", after);
    executions_of_diagnostics(&host, 0).count("body_full")
}

/// 文件里第一次出现某个运算符，只重新检查关心它的方法。
#[test]
fn text_precheck_changes_keep_unrelated_bodies() {
    let checked = body_checks_after_edit(
        &class_with_long_methods("v - 1", ""),
        &class_with_long_methods("v << 1", ""),
    );
    assert!(checked <= 2, "{checked}");
}

/// 增减初始化块不影响别的方法。
#[test]
fn new_initializers_keep_other_bodies() {
    let checked = body_checks_after_edit(
        &class_with_long_methods("v - 1", ""),
        &class_with_long_methods("v - 1", "static { }"),
    );
    assert!(checked <= 3, "{checked}");
}

/// 重名的类里删掉起作用的那一个，另一个接替它；同一个文件里重名的也一样。
#[test]
fn duplicate_classes_take_over() {
    let user = "package p; class User { int f() { return new Dup().only(); } }";
    let one = "package p; class Dup { int only() { return 1; } }";
    let other = "package p; class Dup { String only() { return null; } }";
    let mut host = host_with(&[
        ("/p/User.java".into(), user.into()),
        ("/p/A.java".into(), one.into()),
        ("/p/B.java".into(), other.into()),
    ]);
    let errors = |host: &AnalysisHost| {
        for file in 1..=2 {
            let _ = host
                .analysis(WindowScope::All)
                .diagnostics(FileId(file), &DiagnosticsConfig::default());
        }
        host.analysis(WindowScope::All)
            .diagnostics(FileId(0), &DiagnosticsConfig::default())
            .unwrap()
            .len()
    };
    for _ in 0..3 {
        assert_eq!(errors(&host), 0);
        remove_file(&mut host, 1);
        assert_eq!(errors(&host), 1);
        set_file(
            &mut host,
            1,
            "/p/A.java",
            &format!("{one} class Dup {{ String only() {{ return null; }} }}"),
        );
        assert_eq!(errors(&host), 0);
        set_file(
            &mut host,
            1,
            "/p/A.java",
            "package p; class Dup { String only() { return null; } }",
        );
        assert_eq!(errors(&host), 1);
        set_file(&mut host, 1, "/p/A.java", one);
    }
}

/// 先打开文件、后导入工程时所有文件一起换角色，切换分支时成批删除没看过的文件：
/// 主线程写入这些改动时不做任何查询。
#[test]
fn applying_changes_does_not_query_unrelated_files() {
    let files: Vec<_> = (0..20)
        .map(|i| {
            let text = format!("package p; class C{i} {{ int f() {{ return {i}; }} }}");
            (format!("/p/C{i}.java"), text)
        })
        .collect();
    let mut host = host_with(&files);
    executions_of_diagnostics(&host, 0);
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Test,
    };
    let imported = Change {
        kinds: (0..20).map(|i| (FileId(i), kind)).collect(),
        ..Change::default()
    };
    let removed = Change {
        files: (1..20).map(|i| (FileId(i), None)).collect(),
        ..Change::default()
    };
    for change in [imported, removed] {
        let (_, executed, validated) = ide_db::record_query_events_in(|| {
            host.apply_change(change);
            ((), host.raw_database())
        });
        assert!(executed.0.is_empty(), "{executed:?}");
        assert!(validated.0.is_empty(), "{validated:?}");
        executions_of_diagnostics(&host, 0);
    }
}

/// 编辑方法体之后查子类型，不逐个类重新找它的键：大工程里这一步要核对每个类。
#[test]
fn subtypes_after_an_edit_do_not_look_up_every_class() {
    let text = |i: usize, value: usize| {
        format!("package p; class C{i} extends Base {{ int f() {{ return {value}; }} }}")
    };
    let mut files: Vec<_> = (0..200)
        .map(|i| (format!("/p/C{i}.java"), text(i, 0)))
        .collect();
    files.push(("/p/Base.java".into(), "package p; class Base {}".into()));
    let mut host = host_with(&files);
    let subclasses = |host: &AnalysisHost| {
        let db = host.raw_database();
        let base = hir::ClassId::primary(db, hir::Platform::of_workspace(db), "p/Base");
        ide_db::record_query_events(db, || {
            hir::source_subclasses(db, crate::WindowScope::All, base).len()
        })
    };
    assert_eq!(subclasses(&host).0, 200);
    set_file(&mut host, 0, "/p/C0.java", &text(0, 1));
    let (found, executed, validated) = subclasses(&host);
    assert_eq!(found, 200);
    assert_eq!(
        executed.count("direct_supers_query_tracked"),
        0,
        "{executed:?}"
    );
    let looked_up = executed.count("class_key") + validated.count("class_key");
    assert!(looked_up < 50, "{executed:?} {validated:?}");
}

/// 没有查过的类不登记名字：类名表只增不减，生成代码反复换名字时不能跟着变大。
#[test]
fn unused_class_names_are_not_interned() {
    let generated = |round: usize| format!("package gen; class Gen{round} {{}}");
    // 同一个文件里只查过外层类
    let outer = |round: usize| {
        format!(
            "package p; class Outer {{ static int size() {{ return 1; }} static class G{round} {{}} \
             Object made() {{ return new Object() {{}}; }} }}"
        )
    };
    let mut host = host_with(&[
        (
            "/p/User.java".into(),
            "package p; class User { int f() { return Outer.size(); } }".into(),
        ),
        ("/gen/Gen.java".into(), generated(0)),
        ("/p/Outer.java".into(), outer(0)),
    ]);
    for round in 1..=5 {
        executions_of_diagnostics(&host, 0);
        set_file(&mut host, 1, "/gen/Gen.java", &generated(round));
        set_file(&mut host, 2, "/p/Outer.java", &outer(round));
    }
    executions_of_diagnostics(&host, 0);
    let names = hir::Db::interner(host.raw_database());
    assert!(names.get("p/User").is_some());
    assert!(names.get("p/Outer").is_some());
    assert_eq!(names.get("p/Outer$1"), None);
    for round in 0..=5 {
        assert_eq!(names.get(&format!("gen/Gen{round}")), None);
        assert_eq!(names.get(&format!("p/Outer$G{round}")), None);
    }
}

/// 别处增减一个类：Bean 和注入点只重新解析名字，不重新解析没有变过的文件。
#[test]
fn new_class_does_not_reparse_bean_files() {
    let mut text = String::from(
        "//- /p/Plain.java\npackage p;\nclass Plain {}\n\
         //- /p/Annotations.java\npackage p;\n@interface Service {}\n@interface Bean {}\n@interface Autowired {}\n",
    );
    // 多于 `parse` 保留的语法树份数，不然旧的树还在，看不出要不要重新解析
    for i in 0..300 {
        text.push_str(&format!(
            "//- /p/S{i}.java\npackage p;\n@Service class S{i} {{ @Autowired T{i} t; @Bean T{i} make() {{ return null; }} }}\nclass T{i} {{}}\n"
        ));
    }
    let mut fx = fixture(&text);
    let plain = source(&fx, "/p/Plain.java");
    let first = source(&fx, "/p/S0.java");
    let before = crate::beans::bean_markers(&fx.db, first);
    assert!(!before.is_empty());

    replace(
        &mut fx.db,
        plain,
        "class Plain {}",
        "class Plain {}\nclass Fresh {}",
    );
    let (after, executions) =
        record_executions(&fx.db, || crate::beans::bean_markers(&fx.db, first));
    assert_eq!(after, before);
    assert!(executions.count("file_beans") >= 300, "{executions:?}");
    assert!(executions.count("parse") <= 1, "{executions:?}");
    assert!(executions.count("file_bean_syntax") <= 1, "{executions:?}");
    assert!(executions.count("file_point_syntax") <= 1, "{executions:?}");

    // 新增的类正好是缺的那个类型：结果要跟着变
    replace(&mut fx.db, first, "class T0 {}", "");
    assert_ne!(crate::beans::bean_markers(&fx.db, first), before);
    replace(&mut fx.db, plain, "class Fresh {}", "class T0 {}");
    let moved = crate::beans::bean_markers(&fx.db, first);
    assert_eq!(moved.len(), before.len());
}

/// Spring beans in every shape the summaries read, then `fillers` classes without any.
fn bean_sources(fillers: usize) -> Vec<(String, String)> {
    let beans = [
        ("Repo", "@Service class Repo {}"),
        ("Clock", "class Clock {}"),
        ("Domain", "@Service @interface Domain {}"),
        ("Order", "class Order { @Domain static class Line {} }"),
        (
            "Config",
            "@Configuration class Config { @Bean Clock clock() { class Local { @Bean Repo no() { return null; } } return null; } }",
        ),
        (
            "Use",
            "@Service class Use { @Autowired Repo repo; @Autowired Clock clock; Use(Order.Line line) {} }",
        ),
    ];
    let mut files: Vec<_> = beans
        .map(|(name, body)| (format!("/p/{name}.java"), bean_source(body)))
        .into();
    files.extend((0..fillers).map(|i| {
        let body = format!("class Filler{i} {{ int value() {{ return 1; }} }}");
        (format!("/p/Filler{i}.java"), bean_source(&body))
    }));
    files
}

fn bean_source(body: &str) -> String {
    format!("package p; import org.springframework.stereotype.*; {body}")
}

fn bean_files(sources: &[(String, String)]) -> Vec<(FileId, Option<FileChange>)> {
    let files = sources.iter().enumerate();
    files
        .map(|(i, (path, text))| (FileId(i as u32), bean_file(path, text)))
        .collect()
}

fn bean_file(path: &str, text: &str) -> Option<FileChange> {
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    Some(FileChange::at_path(path, Arc::from(text), kind))
}

fn bean_host(files: Vec<(FileId, Option<FileChange>)>) -> AnalysisHost {
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        ..Change::default()
    });
    host
}

/// The bean markers of the files that [`bean_sources`] starts with, and what ran to compute them.
fn bean_markers(host: &AnalysisHost) -> (Vec<Vec<crate::BeanMarker>>, QueryExecutions) {
    host.analysis(WindowScope::All).record_executions(|a| {
        (0..6)
            .map(|i| a.spring_bean_markers(FileId(i)).unwrap())
            .collect()
    })
}

fn prime(host: &AnalysisHost) -> QueryExecutions {
    let analysis = host.analysis(WindowScope::All);
    analysis.record_executions(|a| a.prime_caches().unwrap()).1
}

/// Warms the first `count` files, as an index does before it is cancelled.
fn warm_first(host: &AnalysisHost, count: usize, workers: usize) -> QueryExecutions {
    let analysis = host.analysis(WindowScope::All);
    let warm = |db: &RootDatabase| {
        let files = base_db::workspace(db).files(db).workspace_files();
        record_executions(db, || {
            super::warm_source_declarations(db, &files[..count], workers)
        })
        .1
    };
    analysis.with_db(warm).unwrap()
}

#[test]
fn index_leaves_no_bean_syntax_to_the_first_request() {
    let files = || bean_files(&bean_sources(100));
    let (expected, _) = bean_markers(&bean_host(files()));
    let counts: Vec<usize> = expected.iter().map(Vec::len).collect();
    assert_eq!(counts, [1, 0, 0, 1, 1, 3], "{expected:?}");

    for workers in [1, 3] {
        let host = bean_host(files());
        let index = warm_first(&host, files().len(), workers);
        if workers == 1 {
            // The summaries used the tree of the item tree, and left none behind
            assert_eq!(index.count("file_bean_syntax"), files().len());
            assert_eq!(index.count("parse"), 0, "{index:?}");
        }
        let (markers, executed) = bean_markers(&host);
        assert_eq!(markers, expected);
        for query in ["file_bean_syntax", "file_point_syntax"] {
            assert_eq!(executed.count(query), 0, "{executed:?}");
        }
    }
}

/// 另一个窗口加入，看得到的注解没有变：不重新解析 Bean 的语法。
#[test]
fn a_window_that_joins_keeps_the_bean_syntax() {
    let mut host = bean_host(bean_files(&bean_sources(20)));
    let (expected, _) = bean_markers(&host);
    let window = |window: u64, module: u32, root: &str| {
        let project = base_db::WindowProject {
            modules: [base_db::ModuleId(module)].into_iter().collect(),
            ..Default::default()
        };
        let files = base_db::WindowFiles {
            roots: vec![root.into()],
            ..Default::default()
        };
        (window, Arc::new(project), files)
    };
    host.set_windows(vec![window(1, 0, ""), window(2, 90, "/elsewhere")]);
    let groups = base_db::workspace(&host.db).window_groups(&host.db);
    assert_ne!(*groups, base_db::WindowGroups::default());
    let (markers, executed) = bean_markers(&host);
    assert_eq!(markers, expected);
    for query in ["file_bean_syntax", "file_point_syntax"] {
        assert_eq!(executed.count(query), 0, "{executed:?}");
    }
}

#[test]
fn index_does_not_look_for_beans_without_spring() {
    let mut sources = bean_sources(3);
    for (_, text) in &mut sources {
        *text = text.replace("import org.springframework.stereotype.*;", "");
    }
    let executed = prime(&bean_host(bean_files(&sources)));
    assert_eq!(executed.count("item_tree_and_map"), sources.len());
    assert_eq!(executed.count("file_bean_syntax"), 0, "{executed:?}");
    assert_eq!(executed.count("file_point_syntax"), 0, "{executed:?}");
}

/// A large workspace is imported with high durability; opening a file lowers its own.
#[test]
fn opening_a_file_keeps_the_bean_syntax_of_the_others() {
    let mut host = bean_host(bean_files(&bean_sources(crate::LARGE_WORKSPACE_FILES)));
    prime(&host);
    host.apply_change(Change {
        opened: vec![FileId(1)],
        ..Change::default()
    });
    // Repo.java is not the opened file
    let analysis = host.analysis(WindowScope::All);
    let (markers, executed) =
        analysis.record_executions(|a| a.spring_bean_markers(FileId(0)).unwrap());
    assert_eq!(markers.len(), 1);
    assert!(executed.count("file_bean_syntax") <= 1, "{executed:?}");
    assert!(executed.count("file_point_syntax") <= 1, "{executed:?}");
}

/// The import runs again when Maven has fetched the libraries: another class path, and the sources
/// as they are on disk by then.
#[test]
fn reimport_updates_the_bean_syntax_of_changed_files_only() {
    let mut files = bean_files(&bean_sources(3));
    let mut host = bean_host(files.clone());
    prime(&host);
    files[5].1 = bean_file(
        "/p/Use.java",
        &bean_source("@Service class Use { @Autowired Repo repo; }"),
    );
    let class_paths = base_db::ClassPaths::single(classfile::ClassPath::default());
    host.apply_change(Change {
        files: files.clone(),
        class_paths: Some(Arc::new(class_paths)),
        ..Change::default()
    });
    let executed = prime(&host);
    assert_eq!(executed.count("file_bean_syntax"), 1, "{executed:?}");
    assert_eq!(executed.count("file_point_syntax"), 1, "{executed:?}");
    assert_eq!(bean_markers(&host).0, bean_markers(&bean_host(files)).0);
}

/// Whatever changes after the index, the markers are those of a fresh import.
#[test]
fn bean_markers_after_the_index_follow_changes() {
    /// The files to replace by a class of that name and source, or to delete
    type Step = &'static [(u32, Option<(&'static str, &'static str)>)];
    let steps: [Step; 7] = [
        // Edits of an injection point and of a bean
        &[(
            5,
            Some((
                "Use",
                "@Service class Use { @Autowired Repo repo; Use(Order.Line line) {} }",
            )),
        )],
        &[(3, Some(("Order", "class Order { static class Line {} }")))],
        // A deleted bean, in use by a file that stays as it is; then it is back under another name
        &[(0, None)],
        &[(
            0,
            Some((
                "Store",
                "@Service class Store extends Repo {} class Repo {}",
            )),
        )],
        // An annotation becomes a stereotype, which changes a file that was not edited
        &[
            (1, Some(("Clock", "@Mine class Clock {}"))),
            (
                5,
                Some(("Use", "@Service class Use { @Autowired Clock clock; }")),
            ),
            (2, Some(("Mine", "@interface Mine {}"))),
            (4, None),
        ],
        &[(2, Some(("Mine", "@Service @interface Mine {}")))],
        // Another branch
        &[
            (0, Some(("Repo", "@Service class Repo {}"))),
            (1, Some(("Clock", "class Clock {}"))),
            (2, Some(("Domain", "@Service @interface Domain {}"))),
            (
                3,
                Some(("Order", "class Order { @Domain static class Line {} }")),
            ),
            (
                5,
                Some((
                    "Use",
                    "@Service class Use { @Autowired Repo repo; Use(Order.Line line) {} }",
                )),
            ),
        ],
    ];
    let mut files = bean_files(&bean_sources(3));
    let mut host = bean_host(files.clone());
    prime(&host);
    let mut before = bean_markers(&host).0;
    for step in steps {
        let mut changed = Vec::new();
        for &(id, new) in step {
            let change = new
                .and_then(|(name, body)| bean_file(&format!("/p/{name}.java"), &bean_source(body)));
            changed.push((FileId(id), change.clone()));
            files[id as usize].1 = change;
        }
        host.apply_change(Change {
            files: changed,
            ..Change::default()
        });
        let fresh = files.iter().filter(|(_, file)| file.is_some());
        let expected = bean_markers(&bean_host(fresh.cloned().collect())).0;
        assert_ne!(expected, before, "{step:?} changes nothing");
        assert_eq!(bean_markers(&host).0, expected, "{step:?}");
        before = expected;
    }
}

/// Opening or editing a file cancels the index, which then starts again.
#[test]
fn bean_markers_are_right_after_a_cancelled_index() {
    let mut files = bean_files(&bean_sources(20));
    // Stops before Config.java and Use.java, or after them
    for done in [4, 10] {
        let mut host = bean_host(files.clone());
        warm_first(&host, done, 1);
        files[5].1 = bean_file(
            "/p/Use.java",
            &bean_source("@Service class Use { @Autowired Repo repo; }"),
        );
        host.apply_change(Change {
            files: vec![files[5].clone()],
            opened: vec![FileId(0)],
            ..Change::default()
        });
        let executed = prime(&host);
        let left = files.len() - done + usize::from(done > 5);
        assert_eq!(executed.count("file_bean_syntax"), left, "{executed:?}");
        assert_eq!(
            bean_markers(&host).0,
            bean_markers(&bean_host(files.clone())).0
        );
        files = bean_files(&bean_sources(20));
    }
}

#[test]
fn shared_parse_is_of_one_text_and_ends_with_the_call() {
    let mut fx = fixture("\n//- /p/A.java\nclass A {}\n//- /p/B.java\nclass B {}\n");
    let (a, b) = (source(&fx, "/p/A.java"), source(&fx, "/p/B.java"));
    let same =
        |x: &syntax::Parse<_>, y: &syntax::Parse<_>| std::ptr::eq(&**x.green(), &**y.green());
    base_db::sharing_parse(a, || {
        let first = base_db::parse_uncached(&fx.db, a);
        assert!(same(&first, &base_db::parse_shared(&fx.db, a)));
        base_db::sharing_parse(b, || {
            let inner = base_db::parse_shared(&fx.db, b);
            assert!(inner.syntax_node().text().to_string().contains("class B"));
            assert!(same(&inner, &base_db::parse_uncached(&fx.db, b)));
        });
        assert!(same(&first, &base_db::parse_shared(&fx.db, a)));

        replace(&mut fx.db, a, "class A", "class C");
        let edited = base_db::parse_shared(&fx.db, a);
        assert!(edited.syntax_node().text().to_string().contains("class C"));
    });
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        base_db::sharing_parse(a, || {
            base_db::parse_shared(&fx.db, a);
            panic!("cancelled")
        })
    }));
    assert!(unwound.is_err());
    let first = base_db::parse_uncached(&fx.db, a);
    assert!(!same(&first, &base_db::parse_uncached(&fx.db, a)));
}

/// 查成员绑定的配置键：结果和键的写法、依赖库里有没有同名配置项无关，也不去读依赖库和元数据文件里的配置项。
#[test]
fn config_keys_of_a_member_only_read_source_metadata() {
    const METADATA: &str = r#"{"properties": [{"name": "db.max-pool-size", "type": "java.lang.Integer"}, {"name": "db.min-idle", "type": "java.lang.Integer"}]}"#;
    struct Jar;
    impl classfile::ClassContainer for Jar {
        fn display_name(&self) -> String {
            "db.jar".into()
        }
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("/nonexistent/db.jar")
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
        fn read_resource(&self, name: &str) -> Option<Vec<u8>> {
            (name == "META-INF/spring-configuration-metadata.json").then(|| METADATA.into())
        }
    }

    let mut fx = fixture(
        r#"
//- /p/DbProperties.java
package p;
@ConfigurationProperties(prefix = "db")
class DbProperties {
    private Integer maxPoolSize;
    public void setMaxPoolSize(Integer value) { maxPoolSize = value; }
}
@interface ConfigurationProperties { String prefix(); }
"#,
    );
    let file = source(&fx, "/p/DbProperties.java");
    base_db::workspace(&fx.db)
        .set_class_paths(&mut fx.db)
        .to(Arc::new(base_db::ClassPaths::single(
            classfile::ClassPath::build(vec![Arc::new(Jar)]),
        )));
    let config = "db.max-pool-size=1\ndb.maxPoolSize=2\ndb.max_pool_size=3\nDB.MAXPOOLSIZE=4\ndb.min-idle=5\n";
    set_resources(
        &mut fx.db,
        &[
            ("/p", "application.properties", config),
            ("/p", "spring-configuration-metadata.json", METADATA),
        ],
    );
    let keys = |db: &RootDatabase, member: &str| -> Vec<&str> {
        let position = crate::FilePosition {
            file_id: file.file_id(db),
            offset: syntax::TextSize::from(file.text(db).find(member).unwrap() as u32),
        };
        crate::references::config_keys_of(db, WindowScope::All, position)
            .into_iter()
            .map(|key| &config[key.range])
            .collect()
    };
    let spellings = [
        "db.max-pool-size",
        "db.maxPoolSize",
        "db.max_pool_size",
        "DB.MAXPOOLSIZE",
    ];
    let (found, executions) = record_executions(&fx.db, || keys(&fx.db, "maxPoolSize"));
    assert_eq!(found, spellings);
    assert_eq!(executions.count("library_metadata"), 0, "{executions:?}");
    assert_eq!(executions.count("resource_metadata"), 0, "{executions:?}");
    assert_eq!(keys(&fx.db, "setMaxPoolSize"), spellings);

    // 源码里的键改了：结果跟着变
    replace(&mut fx.db, file, "Integer maxPoolSize", "Integer minIdle");
    replace(
        &mut fx.db,
        file,
        "setMaxPoolSize(Integer value) { maxPoolSize",
        "setMinIdle(Integer value) { minIdle",
    );
    assert_eq!(keys(&fx.db, "minIdle"), ["db.min-idle"]);
    replace(&mut fx.db, file, "prefix = \"db\"", "prefix = \"other\"");
    assert!(keys(&fx.db, "minIdle").is_empty());
}

/// 大工程里打开文件之后改声明：别的文件要看到新的声明，改回来也一样；没打开就改的也是。
#[test]
fn declarations_of_opened_files_reach_other_files_in_large_workspaces() {
    let mut text = String::from("//- /p/Main.java\npackage p;\nclass Main { int f; }\n//- /p/Other.java\npackage p;\nclass Other { Fresh a; int g(Main m) { return m.f + m.late(); } }\n");
    for i in 0..crate::LARGE_WORKSPACE_FILES {
        text.push_str(&format!("//- /p/filler/F{i}.java\nclass F{i} {{}}\n"));
    }
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    let change = |i: usize, path: &str, content: &str| {
        let change = FileChange::at_path(path, Arc::from(content), kind);
        (FileId(i as u32), Some(change))
    };
    for open in [true, false] {
        let files = split_fixture(&text)
            .into_iter()
            .chain(split_fixture(MINICORE))
            .enumerate()
            .map(|(i, (path, content))| change(i, &path, &content))
            .collect();
        let mut host = AnalysisHost::new();
        host.apply_change(Change {
            files,
            ..Change::default()
        });
        let errors = |host: &AnalysisHost| {
            host.analysis(WindowScope::All)
                .diagnostics(FileId(1), &DiagnosticsConfig::default())
                .unwrap()
                .iter()
                .filter(|d| format!("{:?}", d.code).contains("Unresolved"))
                .count()
        };
        assert_eq!(errors(&host), 2);
        if open {
            host.apply_change(Change {
                opened: vec![FileId(0)],
                ..Change::default()
            });
            assert_eq!(errors(&host), 2);
        }
        for (main, expected) in [
            ("package p;\nclass Main { int f; void b() { int x; } }\n", 2),
            (
                "package p;\nclass Main { int f; int late() { return 1; } }\n",
                1,
            ),
            (
                "package p;\nclass Main { int f; int late() { return 1; } }\nclass Fresh {}\n",
                0,
            ),
            (
                "package p;\nclass Main { int f; int late() { return 2; } }\nclass Fresh {}\n",
                0,
            ),
            (
                "package p;\nclass Main { int f; int late() { return 2; } }\n",
                1,
            ),
            ("package p;\nclass Main { int f; }\n", 2),
        ] {
            host.apply_change(Change {
                files: vec![change(0, "/p/Main.java", main)],
                ..Change::default()
            });
            assert_eq!(errors(&host), expected, "open {open}: {main}");
        }
    }
}

/// What other files read of an opened or moved file stays as it was, so their diagnostics are kept.
#[test]
fn opening_and_moving_files_keeps_the_diagnostics_of_others() {
    let mut host = large_workspace(
        "//- /p/Main.java\npackage p; public class Main { Object m(Object obj) { return obj; } \
         static final int VALUE = 1; @org.jetbrains.annotations.NotNull Object field; \
         static void all(java.util.List<String>... lists) {} }\n\
         //- /p/package-info.java\n@org.jspecify.annotations.NullMarked package p;\n\
         //- /p/Client.java\npackage p; class Client { \
         Object use(Main a, int i, java.util.List<String> list) { \
         a.field = null; Main.all(list, list); \
         switch (i) { case Main.VALUE: break; case 2: break; } return a.m(null); } }\n\
         //- /p/Moved.java\nclass Moved {}\n",
    );
    let diagnose = |host: &AnalysisHost| {
        host.analysis(WindowScope::All)
            .record_executions(|a| {
                a.diagnostics(FileId(2), &DiagnosticsConfig::default())
                    .unwrap()
            })
            .1
    };
    diagnose(&host);
    let open = |file| Change {
        opened: vec![FileId(file)],
        ..Change::default()
    };
    let moved = FileChange::at_path("/q/Moved.java", Arc::from("class Moved {}\n"), MAIN_SOURCE);
    let moved = Change {
        files: vec![(FileId(3), Some(moved))],
        ..Change::default()
    };
    for change in [open(0), open(1), moved] {
        host.apply_change(change);
        let executed = diagnose(&host);
        assert_eq!(executed.count("default_diagnostics"), 0, "{executed:?}");
        // The initializer of the constant
        assert!(executed.count("infer_tracked") <= 1, "{executed:?}");
    }
}

/// The text decides once a Lombok setting changes, also where it did not matter to other files before.
#[test]
fn lombok_settings_apply_to_edited_bodies() {
    let dto = "package a; @lombok.Data(staticConstructor = \"of\") class Dto { final int id; \
        @lombok.experimental.Tolerate Dto() { id = 0; } \
        static final Runnable JOB = new Runnable() { \
        public void run() { @org.jetbrains.annotations.NotNull String s = \"\"; } }; }";
    let client = "package a; class Use { Dto d = Dto.of(1); }";
    let mut host = host_with(&[
        ("/a/Dto.java".to_string(), dto.to_string()),
        ("/a/Use.java".to_string(), client.to_string()),
    ]);
    let configure = |host: &mut AnalysisHost, configs: Vec<Arc<str>>| {
        let resource = |text: &Arc<str>| base_db::ResourceFile {
            file_id: FileId(30000),
            name: "lombok.config".into(),
            dir: "/a".into(),
            module: None,
            text: text.clone(),
        };
        host.apply_change(Change {
            resources: Some(Arc::new(configs.iter().map(resource).collect())),
            lombok_configs: Some(Arc::new(configs)),
            ..Change::default()
        });
    };
    let at = crate::FilePosition {
        file_id: FileId(1),
        offset: (client.find("of(").unwrap() as u32).into(),
    };
    let target = |host: &AnalysisHost| {
        let file = base_db::source_file(&host.db, FileId(0)).unwrap();
        base_db::parse(&host.db, file);
        let found = host.analysis(WindowScope::All).goto_definition(at).unwrap();
        found.map_or(0, |found| found.info.len())
    };
    configure(
        &mut host,
        vec!["lombok.fieldDefaults.defaultFinal = true".into()],
    );
    target(&host);
    let edited = dto.replace("@org.jetbrains.annotations.NotNull ", "");
    set_file(&mut host, 0, "/a/Dto.java", &edited);
    target(&host);
    configure(&mut host, vec![]);
    assert_eq!(target(&host), 1);
}

/// Another branch replaces many files at once: that alone computes nothing.
#[test]
fn replacing_files_nobody_reads_is_lazy() {
    let mut sources = bean_sources(20);
    let mut host = bean_host(bean_files(&sources));
    prime(&host);
    // Nor is anything for a file that was parsed, deleted and created again with another text
    let id = sources
        .iter()
        .position(|(_, text)| text.contains("return "))
        .unwrap();
    base_db::parse(
        &host.db,
        base_db::source_file(&host.db, FileId(id as u32)).unwrap(),
    );
    sources[id].1.push(' ');
    for file in [None, bean_files(&sources).swap_remove(id).1] {
        host.apply_change(Change {
            files: vec![(FileId(id as u32), file)],
            ..Change::default()
        });
    }
    for (_, text) in &mut sources {
        *text = text.replace("return ", "int i = 0; return ");
    }
    let (_, executed, _) = ide_db::record_query_events_in(|| {
        host.apply_change(Change {
            files: bean_files(&sources),
            ..Change::default()
        });
        ((), &host.db)
    });
    assert_eq!(executed.0.values().sum::<usize>(), 0, "{executed:?}");
}

#[test]
fn body_bindings_follow_method_and_import_edits() {
    let input = r#"
//- /p/A.java
package p;
class A {
    int stable() { return 1; }
    int call() { return answer(); }
    int field() { return VALUE; }
}
//- /q/B.java
package q;
public class B { public static final int VALUE = 2; }
"#;
    let mut fx = fixture(input);
    let file = source(&fx, "/p/A.java");
    let mut expected = input.to_owned();
    let mut previous = diagnostics_of(&fx.db, file).0;
    for (from, to) in [
        ("\n}", "\n    int answer() { return 42; }\n}"),
        ("package p;", "package p; import static q.B.VALUE;"),
        (" import static q.B.VALUE;", ""),
        ("    int answer() { return 42; }\n", ""),
    ] {
        replace(&mut fx.db, file, from, to);
        expected = expected.replacen(from, to, 1);
        let fresh = fixture(&expected);
        let current = diagnostics_of(&fx.db, file).0;
        assert_ne!(previous, current);
        assert_eq!(
            current,
            diagnostics_of(&fresh.db, source(&fresh, "/p/A.java")).0
        );
        previous = current;
    }
}

#[test]
fn body_reuse_after_unrelated_method_and_import() {
    let mut fx = fixture("//- /A.java\nclass A { int stable() { return 1; } }");
    let file = source(&fx, "/A.java");
    diagnostics_of(&fx.db, file);
    replace(&mut fx.db, file, "} }", "} void other() {} }");
    let (_, added) = diagnostics_of(&fx.db, file);
    replace(
        &mut fx.db,
        file,
        "class A",
        "import java.util.List; class A",
    );
    let (_, imported) = diagnostics_of(&fx.db, file);
    assert_eq!(
        (
            added.count("infer_tracked"),
            imported.count("infer_tracked")
        ),
        (1, 0),
        "{added:?} {imported:?}"
    );
}

/// Reports the thread that frees it.
#[derive(Debug, PartialEq, Eq)]
struct EvictedProbe;

static PROBES_FREED_BY: std::sync::Mutex<Vec<std::thread::ThreadId>> =
    std::sync::Mutex::new(Vec::new());

impl Drop for EvictedProbe {
    fn drop(&mut self) {
        let thread = std::thread::current().id();
        PROBES_FREED_BY.lock().unwrap().push(thread);
    }
}

#[salsa::tracked(returns(ref), lru = 1)]
fn evicted_probe(db: &dyn base_db::Db, file: SourceFile) -> base_db::Evictable<EvictedProbe> {
    let _ = file.text(db);
    base_db::Evictable::new(EvictedProbe)
}

/// An edit does not wait until the results it evicts are freed.
#[test]
fn an_edit_frees_evicted_results_in_the_background() {
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    let change = |i: u32, text: &str| {
        let path = format!("/p/F{i}.java");
        (
            FileId(i),
            Some(FileChange::at_path(&path, Arc::from(text), kind)),
        )
    };
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files: (0..400).map(|i| change(i, "class F {}")).collect(),
        ..Change::default()
    });
    for i in 0..400 {
        evicted_probe(&host.db, base_db::source_file(&host.db, FileId(i)).unwrap());
    }
    host.apply_change(Change {
        files: vec![change(0, "class F { }")],
        ..Change::default()
    });
    let start = std::time::Instant::now();
    while PROBES_FREED_BY.lock().unwrap().len() < 399 {
        assert!(start.elapsed().as_secs() < 60);
        std::thread::yield_now();
    }
    let here = std::thread::current().id();
    assert!(PROBES_FREED_BY.lock().unwrap().iter().all(|&id| id != here));
}
